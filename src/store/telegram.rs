use crate::channels::telegram::media::IncomingFile;
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::{
    InboundUpdateRecord, OutboundDeliveryRecord, PreparedHistorySummary, SessionEnd, Store,
    insert_delivery, now_ms,
};
use crate::channels::controls::{is_local_command, split_command};
use crate::main_agent::StoredChatReply;

pub(crate) const KV_TG_OFFSET: &str = "telegram.update_offset";
pub(crate) const STOPPED_CALENDAR_OUTBOX_PREFIX: &str = "outbox_calendar_after_telegram_stop_";

type TelegramFile = (i64, i64, IncomingFile, Option<(PathBuf, String)>);

pub(crate) enum ControlChange {
    Setting {
        key: String,
        value: String,
    },
    Session {
        chat_id: String,
        end: SessionEnd,
    },
    Compact {
        logical_key: String,
        session_key: String,
        summary: PreparedHistorySummary,
    },
    Model {
        chat_id: String,
        alias: Option<String>,
    },
    Dnd {
        chat_id: String,
        until: Option<i64>,
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct TelegramModelRoute {
    pub provider: String,
    pub model: String,
    pub fallback: bool,
}

fn model_override_key(chat_id: &str) -> String {
    format!("telegram.model_override:{chat_id}")
}

fn dnd_key(chat_id: &str) -> String {
    format!("telegram.dnd_until:{chat_id}")
}

impl Store {
    pub(crate) fn telegram_model_override(&self, chat_id: &str) -> Result<Option<String>> {
        let raw = self.get_kv(&model_override_key(chat_id))?;
        Ok(raw
            .map(|raw| serde_json::from_str(&raw))
            .transpose()?
            .flatten())
    }

    pub(crate) fn telegram_dnd_until(&self, chat_id: &str) -> Result<Option<i64>> {
        let raw = self.get_kv(&dnd_key(chat_id))?;
        Ok(raw
            .map(|raw| serde_json::from_str(&raw))
            .transpose()?
            .flatten())
    }

    pub(crate) fn telegram_last_model_route(
        &self,
        chat_id: &str,
    ) -> Result<Option<TelegramModelRoute>> {
        self.get_kv(&format!("telegram.last_model_route:{chat_id}"))?
            .map(|raw| Ok(serde_json::from_str(&raw)?))
            .transpose()
    }

    pub(crate) fn queue_telegram_model_switch(
        &self,
        update_id: i64,
        using_fallback: bool,
        provider: &str,
        model: &str,
    ) -> Result<Option<String>> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let chat_id = tx
            .query_row(
                "SELECT chat_id FROM inbound_updates
                 WHERE channel = 'telegram' AND update_id = ?1 AND status = 'pending'",
                [update_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let Some(chat_id) = chat_id else {
            return Ok(None);
        };
        let actual_route = TelegramModelRoute {
            provider: provider.to_owned(),
            model: model.to_owned(),
            fallback: using_fallback,
        };
        Self::set_kv_in(
            &tx,
            &format!("telegram.last_model_route:{chat_id}"),
            &serde_json::to_string(&actual_route)?,
        )?;

        let key = format!("telegram.main_model_fallback:{chat_id}");
        let changed = if using_fallback {
            tx.execute(
                "INSERT INTO runtime_kv (key, value_json, updated_at_ms) VALUES (?1, 'true', ?2)
                 ON CONFLICT(key) DO NOTHING",
                params![key, now_ms()],
            )?
        } else {
            tx.execute("DELETE FROM runtime_kv WHERE key = ?1", [key])?
        };
        let delivery_id = if changed > 0 {
            let text = if using_fallback {
                format!("已切换到备用模型 {model}，继续处理这条消息。")
            } else {
                format!("已切回主模型 {model}。")
            };
            let reply = StoredChatReply {
                channel: Some("telegram".into()),
                chat_id: Some(chat_id),
                text,
                messages: Vec::new(),
                tracked_item_id: None,
                briefing: None,
                reschedule_prompt: false,
                stopped_calendar_update: None,
            };
            let delivery = reply.into_outbox(format!(
                "outbox_model_switch_telegram_{}",
                uuid::Uuid::now_v7().simple()
            ))?;
            insert_delivery(&tx, &delivery, false)?;
            Some(delivery.delivery_id)
        } else {
            None
        };
        tx.commit()?;
        Ok(delivery_id)
    }

    pub(crate) async fn wait_for_inbound_stop(&self, channel: &str, id: i64) -> Result<()> {
        loop {
            // Register before checking SQLite so a stop between the check and await is visible.
            let stopped = self.telegram_stop.notified();
            if !self.is_inbound_update_pending(channel, id)? {
                return Ok(());
            }
            stopped.await;
        }
    }

    #[allow(dead_code)]
    pub(crate) async fn wait_for_telegram_stop(&self, id: i64) -> Result<()> {
        self.wait_for_inbound_stop("telegram", id).await
    }

    /// Stage one ordered poll batch, applying /stop before the normal dispatcher sees it.
    /// A restart sees the same cursor, stopped turns and acknowledgments.
    #[cfg(test)]
    pub(crate) fn stage_telegram_updates(
        &self,
        batch: &[InboundUpdateRecord],
        offset: i64,
    ) -> Result<Vec<String>> {
        self.stage_telegram_media(batch, offset, &BTreeMap::new())
    }

    pub(crate) fn stage_telegram_media(
        &self,
        batch: &[InboundUpdateRecord],
        offset: i64,
        files: &BTreeMap<i64, IncomingFile>,
    ) -> Result<Vec<String>> {
        self.stage_updates("telegram", batch, Some((KV_TG_OFFSET, offset)), files)
    }

    pub(crate) fn has_telegram_files(&self, id: i64) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM telegram_attachments WHERE owner_id=?1)",
            [id],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn telegram_files(&self, id: i64) -> Result<Vec<TelegramFile>> {
        let conn = self.lock();
        let mut stmt=conn.prepare("SELECT update_id,chat_id,file_json,local_path,sha256 FROM telegram_attachments WHERE owner_id=?1 ORDER BY update_id")?;
        stmt.query_map([id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?
        .map(|row| {
            let (update, chat, file, path, hash) = row?;
            Ok((
                update,
                chat.parse()?,
                serde_json::from_str(&file)?,
                path.map(PathBuf::from).zip(hash),
            ))
        })
        .collect()
    }

    pub(crate) fn cache_telegram_file(&self, id: i64, path: &Path, digest: &str) -> Result<()> {
        self.lock().execute(
            "UPDATE telegram_attachments SET local_path=?2,sha256=?3 WHERE update_id=?1",
            params![
                id,
                path.to_str().context("attachment path must be UTF-8")?,
                digest
            ],
        )?;
        Ok(())
    }

    fn stage_file(
        tx: &Transaction<'_>,
        record: &InboundUpdateRecord,
        file: &IncomingFile,
    ) -> Result<()> {
        let existing: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM telegram_attachments WHERE update_id=?1)",
            [record.update_id],
            |r| r.get(0),
        )?;
        if existing {
            return Ok(());
        }
        let group = file.group_id.as_deref().filter(|s| !s.is_empty());
        let owner:Option<i64> = tx.query_row(
            "SELECT a.owner_id FROM telegram_attachments a JOIN inbound_updates i ON i.channel='telegram' AND i.update_id=a.owner_id
             WHERE a.chat_id=?1 AND a.user_id=?2 AND a.group_id=?3 AND i.status='pending'
               AND i.claimed_at_ms IS NULL AND i.attempts=0 AND i.turn_json IS NULL ORDER BY a.owner_id DESC LIMIT 1",
            params![record.chat_id,record.user_id,group],|r|r.get(0)).optional()?;
        let owner = if let Some(id) = owner {
            let caption = file.authored_caption();
            if !caption.is_empty() {
                tx.execute("UPDATE inbound_updates SET payload_text=CASE WHEN payload_text='' THEN ?2 ELSE payload_text||char(10)||?2 END
                    WHERE channel='telegram' AND update_id=?1",params![id,caption])?;
            }
            id
        } else {
            Self::insert_inbound_update(tx, record)?;
            tx.execute(
                "UPDATE inbound_updates SET inbound_lane='agent' WHERE channel=?1 AND update_id=?2",
                params![record.channel, record.update_id],
            )?;
            record.update_id
        };
        tx.execute("INSERT INTO telegram_attachments(update_id,owner_id,chat_id,user_id,group_id,file_json) VALUES(?1,?2,?3,?4,?5,?6)",
            params![record.update_id,owner,record.chat_id,record.user_id,group,serde_json::to_string(file)?])?;
        if group.is_some() {
            // Telegram sends no album-end event. Reset the durable quiet window on each member.
            tx.execute("UPDATE inbound_updates SET retry_after_ms=?2 WHERE channel='telegram' AND update_id=?1",params![owner,now_ms()+1500])?;
        }
        Ok(())
    }

    fn stage_updates(
        &self,
        channel: &str,
        batch: &[InboundUpdateRecord],
        offset_kv: Option<(&str, i64)>,
        files: &BTreeMap<i64, IncomingFile>,
    ) -> Result<Vec<String>> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut acknowledgments = Vec::new();
        for record in batch {
            if let Some(file) = files.get(&record.update_id) {
                Self::stage_file(&tx, record, file)?;
                continue;
            }
            if Self::insert_inbound_update(&tx, record)?
                && record.channel == channel
                && record.kind == "message"
                && record.payload_text == "/stop"
            {
                acknowledgments.push(Self::stop_channel_turn(&tx, record)?);
            }
        }
        if let Some((kv_key, offset)) = offset_kv {
            tx.execute(
                "INSERT INTO runtime_kv (key, value_json, updated_at_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json, updated_at_ms=excluded.updated_at_ms
                 WHERE CAST(excluded.value_json AS INTEGER) > CAST(runtime_kv.value_json AS INTEGER)",
                params![kv_key, offset.to_string(), now_ms()],
            )?;
        }
        tx.commit()?;
        if !acknowledgments.is_empty() {
            self.telegram_stop.notify_waiters();
        }
        if !batch.is_empty() {
            self.inbound_progress.notify_one();
        }
        Ok(acknowledgments)
    }

    fn stop_channel_turn(tx: &Transaction<'_>, command: &InboundUpdateRecord) -> Result<String> {
        let head = tx
            .query_row(
                "SELECT update_id, kind, payload_text FROM inbound_updates
                 WHERE channel=?1 AND chat_id=?2 AND status='pending' AND update_id<?3
                   AND inbound_lane = 'agent'
                   AND (claimed_at_ms IS NOT NULL OR attempts > 0 OR turn_json IS NOT NULL)
                 ORDER BY update_id LIMIT 1",
                params![command.channel, command.chat_id, command.update_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let stopped_id = if let Some((id, kind, text)) = head
            && kind == "message"
            && (!is_local_command(split_command(&text).0) || tx.query_row("SELECT EXISTS(SELECT 1 FROM telegram_attachments WHERE owner_id=?1 AND ?2='telegram')",params![id,command.channel],|r|r.get::<_,bool>(0))?)
        {
            tx.execute(
                "UPDATE inbound_updates SET status='failed', claimed_at_ms=NULL, updated_at_ms=?3
                 WHERE channel=?1 AND update_id=?2",
                params![command.channel, id, now_ms()],
            )?;
            Some(id)
        } else {
            None
        };
        let stopped_calendar = match stopped_id {
            Some(id) if Self::unfinished_calendar_request(tx, &command.channel, id)? => Some(id),
            _ => None,
        };
        let reply = StoredChatReply {
            channel: Some(command.channel.clone()),
            chat_id: Some(command.chat_id.clone()),
            text: match (stopped_id, stopped_calendar) {
                (Some(_), Some(_)) => "已停止当前回合。已发起的日程操作会继续核对。",
                (Some(_), None) => "已停止当前回合。",
                (None, _) => "当前没有可停止的回合。",
            }
            .into(),
            messages: Vec::new(),
            tracked_item_id: None,
            briefing: None,
            reschedule_prompt: false,
            stopped_calendar_update: None,
        };
        let ack_id = if command.channel == "telegram" {
            format!("outbox_reply_telegram_{}", command.update_id)
        } else {
            format!("outbox_reply_{}_{}", command.channel, command.update_id)
        };
        let acknowledgment = reply.clone().into_outbox(ack_id)?;
        Self::finish_channel_command(tx, &command.channel, command.update_id)?;
        insert_delivery(tx, &acknowledgment, false)?;
        if let Some(id) = stopped_calendar {
            let check = StoredChatReply {
                text: String::new(),
                stopped_calendar_update: Some(id),
                ..reply
            }
            .into_outbox(format!("{STOPPED_CALENDAR_OUTBOX_PREFIX}{id}"))?;
            insert_delivery(tx, &check, false)?;
        }
        Ok(acknowledgment.delivery_id)
    }

    fn finish_channel_command(tx: &Transaction<'_>, channel: &str, id: i64) -> Result<bool> {
        Ok(tx.execute(
            "UPDATE inbound_updates SET status='done', claimed_at_ms=NULL, updated_at_ms=?3
             WHERE channel=?1 AND update_id=?2 AND status='pending'",
            params![channel, id, now_ms()],
        )? == 1)
    }

    pub(crate) fn complete_control_command(
        &self,
        channel: &str,
        id: Option<i64>,
        reply: &OutboundDeliveryRecord,
        change: Option<ControlChange>,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(id) = id
            && !Self::finish_channel_command(&tx, channel, id)?
        {
            return Ok(());
        }
        match change {
            Some(ControlChange::Setting { key, value }) => Self::set_kv_in(&tx, &key, &value)?,
            Some(ControlChange::Session { chat_id, end }) => {
                Self::end_telegram_session(&tx, &chat_id, end)?
            }
            Some(ControlChange::Compact {
                logical_key,
                session_key,
                summary,
            }) => {
                ensure!(
                    Self::current_active_session_key_in(&tx, &logical_key)? == session_key,
                    "active session changed during compaction"
                );
                ensure!(
                    Self::save_history_summary_in(
                        &tx,
                        &session_key,
                        summary.previous,
                        summary.through_rowid,
                        &summary.text
                    )?,
                    "history summary changed during compaction"
                );
            }
            Some(ControlChange::Model { chat_id, alias }) => Self::set_kv_in(
                &tx,
                &model_override_key(&chat_id),
                &serde_json::to_string(&alias)?,
            )?,
            Some(ControlChange::Dnd { chat_id, until }) => {
                Self::set_kv_in(&tx, &dnd_key(&chat_id), &serde_json::to_string(&until)?)?
            }
            None => {}
        }
        insert_delivery(&tx, reply, false)?;
        tx.commit()?;
        self.inbound_progress.notify_one();
        Ok(())
    }

    pub(crate) fn is_private_telegram_command(
        &self,
        id: i64,
        chat_id: &str,
        user_id: &str,
        text: &str,
    ) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM inbound_updates
             WHERE channel='telegram' AND update_id=?1 AND chat_id=?2 AND user_id=?3
               AND payload_text=?4 AND status='pending' AND telegram_private_command=1)",
            params![id, chat_id, user_id, text],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn issue_telegram_pairing_code(
        &self,
        update: &InboundUpdateRecord,
        bot_key: &str,
        code_hash: &str,
        expires_at_ms: i64,
        fallback_user_ids: &[i64],
    ) -> Result<bool> {
        let now = now_ms();
        let conn = self.lock();
        conn.execute(
            "DELETE FROM telegram_pairing_codes WHERE expires_at_ms<=?1",
            [now],
        )?;
        let changes = conn.execute(
            "INSERT INTO telegram_pairing_codes (bot_key, user_id, update_id, code_hash, expires_at_ms, fallback_user_ids_json)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6 WHERE ?5 > ?7 AND EXISTS (
                SELECT 1 FROM inbound_updates WHERE channel='telegram' AND update_id=?3
                  AND telegram_private_pair=1 AND status='pending'
             )
             ON CONFLICT (bot_key, user_id) DO UPDATE
             SET update_id=excluded.update_id, code_hash=excluded.code_hash,
                 expires_at_ms=excluded.expires_at_ms, fallback_user_ids_json=excluded.fallback_user_ids_json
             WHERE telegram_pairing_codes.update_id=excluded.update_id
                OR telegram_pairing_codes.expires_at_ms <= excluded.expires_at_ms - 30000",
            params![bot_key, update.user_id.parse::<i64>()?, update.update_id, code_hash,
                expires_at_ms, serde_json::to_string(fallback_user_ids)?, now],
        )?;
        Ok(changes != 0)
    }

    pub(crate) fn redeem_telegram_pairing_code(
        &self,
        bot_key: &str,
        code_hash: &str,
        persist: impl FnOnce(i64, Vec<i64>) -> Result<()>,
    ) -> Result<i64> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (user_id, update_id, fallback) = tx
            .query_row(
                "DELETE FROM telegram_pairing_codes
             WHERE bot_key=?1 AND code_hash=?2 AND expires_at_ms>?3
             RETURNING user_id, update_id, fallback_user_ids_json",
                params![bot_key, code_hash, now_ms()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?)),
            )
            .optional()?
            .context("配对码无效、已过期或已使用。请在对应 Bot 的私聊发送 /pair。")?;
        // Roll back code consumption on write failure. If the process crashes
        // after the rename, applying the same allowlist insertion is idempotent.
        persist(user_id, serde_json::from_str(&fallback)?)?;
        Self::finish_channel_command(&tx, "telegram", update_id)?;
        tx.commit()?;
        Ok(user_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn telegram_message(id: i64, kind: &str, text: &str) -> InboundUpdateRecord {
        InboundUpdateRecord {
            channel: "telegram".into(),
            update_id: id,
            kind: kind.into(),
            chat_id: "111".into(),
            user_id: "222".into(),
            callback_id: None,
            payload_text: text.into(),
            status: "pending".into(),
            created_at_ms: now_ms(),
            updated_at_ms: now_ms(),
        }
    }

    #[test]
    fn duplicate_stops_leave_the_queued_message_pending() -> Result<()> {
        let store = Store::open_in_memory()?;
        store.enqueue_inbound_update(&telegram_message(1, "message", "active"))?;
        assert!(store.try_claim_inbound_update("telegram", 1)?);
        let batch = [
            telegram_message(2, "message", "queued"),
            telegram_message(3, "message", "/stop"),
            telegram_message(4, "message", "/stop"),
        ];
        assert_eq!(store.stage_telegram_updates(&batch, 5)?.len(), 2);
        assert!(store.stage_telegram_updates(&batch, 5)?.is_empty());
        assert!(!store.is_inbound_update_pending("telegram", 1)?);
        assert!(store.is_inbound_update_pending("telegram", 2)?);
        Ok(())
    }

    #[test]
    fn pairing_redemption_uses_daemon_fallback_and_rejects_an_expired_code() -> Result<()> {
        let store = Store::open_in_memory()?;
        let request = telegram_message(1, "private_pair", "/pair");
        store.enqueue_inbound_update(&request)?;
        assert!(!store.issue_telegram_pairing_code(
            &request,
            "bot",
            "expired",
            now_ms() - 1,
            &[111]
        )?);
        assert!(
            store
                .redeem_telegram_pairing_code("bot", "expired", |_, _| unreachable!())
                .is_err()
        );
        assert!(store.issue_telegram_pairing_code(
            &request,
            "bot",
            "code",
            now_ms() + 300_000,
            &[111]
        )?);
        store.redeem_telegram_pairing_code("bot", "code", |id, fallback| {
            assert_eq!(id, 222);
            assert_eq!(fallback, [111]);
            Ok(())
        })?;
        assert!(!store.is_inbound_update_pending("telegram", 1)?);
        assert!(!store.issue_telegram_pairing_code(
            &request,
            "bot",
            "code",
            now_ms() + 300_000,
            &[111]
        )?);
        Ok(())
    }
}
