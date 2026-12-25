use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use super::{Store, model_chat_message_text};

const MAX_EXCERPTS_BYTES: usize = 16_000;

pub(crate) struct HistorySummary {
    pub through_rowid: i64,
    pub text: String,
}

pub(crate) struct HistoryMessage {
    rowid: i64,
    pub role: String,
    pub text: String,
    pub created_at_ms: i64,
}

pub(crate) struct CompactionBatch {
    pub through_rowid: i64,
    pub excerpts: String,
    pub cutoff: i64,
}

pub(crate) struct PreparedHistorySummary {
    pub previous: Option<i64>,
    pub through_rowid: i64,
    pub text: String,
}

pub(crate) struct ChatHistory {
    pub summary: Option<HistorySummary>,
    pub recent: Vec<HistoryMessage>,
    pub compaction: Option<CompactionBatch>,
}

impl Store {
    pub(crate) fn chat_history(
        &self,
        session_key: &str,
        limit: usize,
        force: bool,
    ) -> Result<ChatHistory> {
        let conn = self.lock();
        let summary = conn
            .query_row(
                "SELECT through_rowid, summary FROM chat_history_compactions WHERE session_key=?1",
                [session_key],
                |row| {
                    Ok(HistorySummary {
                        through_rowid: row.get(0)?,
                        text: row.get(1)?,
                    })
                },
            )
            .optional()?;
        let start = summary
            .as_ref()
            .map_or(i64::MIN, |summary| summary.through_rowid);
        let budget = limit.saturating_sub(usize::from(summary.is_some())).max(1);
        let mut newest = conn.prepare(
            "SELECT rowid, role, content_json, created_at_ms FROM chat_messages
             WHERE session_key=?1 AND rowid>?2 AND role IN ('user', 'assistant', 'background_summary')
             ORDER BY rowid DESC LIMIT ?3",
        )?;
        let mut recent = newest
            .query_map(
                params![
                    session_key,
                    start,
                    i64::try_from(budget).unwrap_or(i64::MAX)
                ],
                |row| {
                    Ok(HistoryMessage {
                        rowid: row.get(0)?,
                        role: row.get(1)?,
                        text: model_chat_message_text(row.get(2)?),
                        created_at_ms: row.get(3)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        recent.reverse();
        if recent.is_empty() || (!force && recent.len() < budget) {
            return Ok(ChatHistory {
                summary,
                recent,
                compaction: None,
            });
        }

        // Leave room for more conversation, keeping the newest part verbatim.
        let keep = if force { recent.len() } else { limit }
            .div_ceil(2)
            .min(recent.len() - 1);
        let mut split = recent.len() - keep;
        if let Some(next_user) = recent[split..]
            .iter()
            .position(|message| message.role == "user")
        {
            split += next_user;
        }
        let cutoff = recent[split - 1].rowid;
        recent.drain(..split);

        Ok(ChatHistory {
            summary,
            recent,
            compaction: Some(Self::compaction_batch_in(
                &conn,
                session_key,
                start,
                cutoff,
            )?),
        })
    }

    pub(crate) fn compaction_batch(
        &self,
        session_key: &str,
        start: i64,
        cutoff: i64,
    ) -> Result<CompactionBatch> {
        Self::compaction_batch_in(&self.lock(), session_key, start, cutoff)
    }

    fn compaction_batch_in(
        conn: &Connection,
        session_key: &str,
        start: i64,
        cutoff: i64,
    ) -> Result<CompactionBatch> {
        let mut stmt = conn.prepare(
            "SELECT rowid, role, content_json FROM chat_messages
             WHERE session_key=?1 AND rowid>?2 AND rowid<=?3
               AND role IN ('user', 'assistant', 'background_summary')
             ORDER BY rowid",
        )?;
        let rows = stmt.query_map(params![session_key, start, cutoff], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                model_chat_message_text(row.get(2)?),
            ))
        })?;
        let mut excerpts = String::new();
        let mut through_rowid = start;
        for row in rows {
            let (rowid, role, text) = row?;
            let preview =
                crate::reliability::utf8::truncate_grapheme_chars(text.trim(), 900, "");
            let line = format!("[{role}] {preview}\n");
            if excerpts.len() + line.len() > MAX_EXCERPTS_BYTES {
                break;
            }
            through_rowid = rowid;
            excerpts.push_str(&line);
        }
        Ok(CompactionBatch {
            through_rowid,
            excerpts,
            cutoff,
        })
    }

    pub(crate) fn history_usage(&self, session_key: &str) -> Result<(i64, i64, bool)> {
        Ok(self.lock().query_row(
            "SELECT COUNT(*), COUNT(*) FILTER(WHERE rowid > COALESCE((
                 SELECT through_rowid FROM chat_history_compactions WHERE session_key=?1
             ), 0)), EXISTS(SELECT 1 FROM chat_history_compactions WHERE session_key=?1)
             FROM chat_messages WHERE session_key=?1 AND role IN ('user', 'assistant', 'background_summary')",
            [session_key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?)
    }

    pub(crate) fn save_history_summary(
        &self,
        session_key: &str,
        previous: Option<i64>,
        through_rowid: i64,
        summary: &str,
    ) -> Result<bool> {
        Self::save_history_summary_in(&self.lock(), session_key, previous, through_rowid, summary)
    }

    pub(super) fn save_history_summary_in(
        conn: &Connection,
        session_key: &str,
        previous: Option<i64>,
        through_rowid: i64,
        summary: &str,
    ) -> Result<bool> {
        // Compare-and-swap so concurrent turns cannot replace a newer summary or skip a batch.
        let changed = if let Some(previous) = previous {
            conn.execute(
                "UPDATE chat_history_compactions SET through_rowid=?3, summary=?4
                 WHERE session_key=?1 AND through_rowid=?2",
                params![session_key, previous, through_rowid, summary],
            )?
        } else {
            conn.execute(
                "INSERT INTO chat_history_compactions (session_key, through_rowid, summary)
                 VALUES (?1, ?2, ?3) ON CONFLICT (session_key) DO NOTHING",
                params![session_key, through_rowid, summary],
            )?
        };
        Ok(changed == 1)
    }
}
