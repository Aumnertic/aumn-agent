use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use super::{Store, chat_message_text};

impl Store {
    /// Claim the mode before assembling any tools. Concurrent restores may only narrow it.
    pub(crate) fn bind_main_mode(
        &self,
        channel: &str,
        id: i64,
        current: crate::config::MainMode,
    ) -> Result<crate::config::MainMode> {
        use crate::config::MainMode;
        let full:bool=self.lock().query_row("UPDATE inbound_updates SET main_mode=
            CASE WHEN main_mode='workspace-write' THEN main_mode ELSE ?3 END
            WHERE channel=?1 AND update_id=?2 AND status='pending' RETURNING main_mode='full-access'",
            params![channel,id,current.as_str()],|r|r.get(0))?;
        Ok(if full {
            MainMode::FullAccess
        } else {
            MainMode::WorkspaceWrite
        })
    }

    /// Keep the original roles. Patrol summaries and synthetic compactions cannot grant access.
    pub(crate) fn approval_history(&self, session: &str) -> Result<Vec<(String, String)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT role, content_json, CASE WHEN json_valid(content_json) THEN json_extract(content_json,'$.author_text') END
             FROM chat_messages WHERE session_key=?1
             AND role IN ('user','assistant') ORDER BY rowid DESC LIMIT 8",
        )?;
        let mut rows = stmt
            .query_map([session], |r| {
                let raw = r.get(1)?;
                Ok((
                    r.get(0)?,
                    r.get::<_, Option<String>>(2)?
                        .unwrap_or_else(|| chat_message_text(raw)),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.reverse();
        Ok(rows)
    }

    /// Checking pending and claiming the exact action share the writer lock with /stop.
    pub(crate) fn put_review_receipt(
        &self,
        channel: &str,
        id: i64,
        key: &str,
        value: &impl serde::Serialize,
        replace: bool,
    ) -> Result<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = Self::write_review_receipt(&tx, channel, id, key, value, replace)?;
        tx.commit()?;
        Ok(rows)
    }

    pub(crate) fn write_review_receipt(
        tx: &rusqlite::Transaction<'_>,
        channel: &str,
        id: i64,
        key: &str,
        value: &impl serde::Serialize,
        replace: bool,
    ) -> Result<bool> {
        let status: Option<String> = tx
            .query_row(
                "SELECT status FROM inbound_updates WHERE channel=?1 AND update_id=?2",
                params![channel, id],
                |r| r.get(0),
            )
            .optional()?;
        ensure!(status.as_deref() == Some("pending"), "回合已取消");
        let json = serde_json::to_string(value)?;
        let rows = if replace {
            tx.execute(
                "UPDATE inbound_tool_results SET result_json=?2 WHERE operation_key=?1",
                params![key, json],
            )?
        } else {
            tx.execute("INSERT OR IGNORE INTO inbound_tool_results(operation_key,result_json) VALUES(?1,?2)", params![key,json])?
        };
        Ok(rows == 1)
    }

    pub(crate) fn clear_review_start(&self, key: &str) -> Result<()> {
        self.lock().execute("DELETE FROM inbound_tool_results WHERE operation_key=?1 AND json_extract(result_json,'$.state')='started'", [key])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v11_pending_commands_migrate_to_scoped_receipts_and_restricted_mode() -> Result<()> {
        let conn = rusqlite::Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE inbound_updates(channel TEXT,update_id INTEGER,status TEXT);
            CREATE TABLE inbound_tool_results(operation_key TEXT PRIMARY KEY,result_json TEXT);
            CREATE TABLE runtime_kv(key TEXT PRIMARY KEY, value_json TEXT);
            INSERT INTO inbound_updates VALUES('telegram',1,'pending'),('telegram',2,'done');
            INSERT INTO runtime_kv VALUES('shell_started:inbound:telegram:1:turn:1:tool:0','1'),
                ('shell_started:inbound:telegram:2:turn:1:tool:0','1'),('unrelated','keep');",
        )?;
        conn.execute_batch(include_str!(
            "../../migrations/0012_telegram_attachments_and_review.sql"
        ))?;
        assert_eq!(
            conn.query_row(
                "SELECT main_mode FROM inbound_updates WHERE update_id=1",
                [],
                |r| r.get::<_, String>(0)
            )?,
            "workspace-write"
        );
        let (key, state): (String, String) = conn.query_row(
            "SELECT operation_key,json_extract(result_json,'$.state') FROM inbound_tool_results",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(key, "inbound:telegram:1:turn:1:tool:0:review");
        assert_eq!(state, "started");
        assert_eq!(
            conn.query_row("SELECT group_concat(key) FROM runtime_kv", [], |r| r
                .get::<_, String>(0))?,
            "unrelated"
        );
        conn.execute(
            "UPDATE inbound_updates SET status='failed' WHERE update_id=1",
            [],
        )?;
        assert_eq!(
            conn.query_row("SELECT count(*) FROM inbound_tool_results", [], |r| r
                .get::<_, usize>(0))?,
            0
        );
        Ok(())
    }
}
