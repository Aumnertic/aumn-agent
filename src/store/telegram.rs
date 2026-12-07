use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use super::{InboundUpdateRecord, OutboundDeliveryRecord, Store, insert_delivery, now_ms};
use crate::channels::controls::{is_local_command, split_command};
use crate::main_agent::StoredChatReply;

pub(crate) const KV_TG_OFFSET: &str = "telegram.update_offset";
pub(crate) const STOPPED_CALENDAR_OUTBOX_PREFIX: &str = "outbox_calendar_after_telegram_stop_";

impl Store {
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
    pub(crate) fn stage_telegram_updates(
        &self,
        batch: &[InboundUpdateRecord],
        offset: i64,
    ) -> Result<Vec<String>> {
        self.stage_channel_updates("telegram", batch, Some((KV_TG_OFFSET, offset)))
    }

    pub(crate) fn stage_channel_updates(
        &self,
        channel: &str,
        batch: &[InboundUpdateRecord],
        offset_kv: Option<(&str, i64)>,
    ) -> Result<Vec<String>> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut acknowledgments = Vec::new();
        for record in batch {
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
            && !is_local_command(split_command(&text).0)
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
        setting: Option<(&str, &str)>,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(id) = id
            && !Self::finish_channel_command(&tx, channel, id)?
        {
            return Ok(());
        }
        if let Some((key, value)) = setting {
            Self::set_kv_in(&tx, key, value)?;
        }
        insert_delivery(&tx, reply, false)?;
        tx.commit()?;
        self.inbound_progress.notify_one();
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn complete_telegram_command(
        &self,
        id: Option<i64>,
        reply: &OutboundDeliveryRecord,
        setting: Option<(&str, &str)>,
    ) -> Result<()> {
        self.complete_control_command("telegram", id, reply, setting)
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
