use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::{Store, now_ms};

#[derive(Clone, Copy)]
pub(crate) enum SessionEnd {
    Archive,
    Clear,
}

impl SessionEnd {
    fn disposition(self) -> &'static str {
        match self {
            Self::Archive => "archived",
            Self::Clear => "cleared",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnlockedSkillTool {
    pub skill_name: String,
    pub tool_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatSessionState {
    pub logical_key: String,
    pub active_session_key: String,
    pub generation: i64,
    pub unlocked_tools: Vec<UnlockedSkillTool>,
    pub carryover_summary: Option<String>,
    pub rotated: bool,
    pub last_active_at_ms: i64,
}

fn build_carryover_summary(tx: &Transaction<'_>, old_session_key: &str) -> Result<Option<String>> {
    let mut stmt = tx.prepare(
        "SELECT role, content_json FROM (
            SELECT role, content_json, created_at_ms, rowid
            FROM chat_messages
            WHERE session_key = ?1 AND role IN ('user', 'assistant', 'background_summary')
            ORDER BY created_at_ms DESC, rowid DESC
            LIMIT 6
         ) ORDER BY created_at_ms ASC, rowid ASC",
    )?;
    let rows = stmt
        .query_map([old_session_key], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut lines = Vec::new();
    for (role, raw) in rows {
        let text = serde_json::from_str::<serde_json::Value>(&raw)
            .ok()
            .and_then(|v| v.get("text").and_then(|t| t.as_str()).map(str::to_owned))
            .unwrap_or(raw);
        let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if compact.is_empty() {
            continue;
        }
        let preview = crate::reliability::utf8::truncate_grapheme_chars(&compact, 120, "");
        let speaker = match role.as_str() {
            "user" => "用户",
            "assistant" => "助理",
            _ => "后台摘要",
        };
        lines.push(format!("- {speaker}: {preview}"));
    }
    if lines.is_empty() {
        return Ok(None);
    }
    let summary = crate::reliability::utf8::truncate_grapheme_chars(
        &format!("上一段会话要点衔接：\n{}", lines.join("\n")),
        600,
        "",
    );
    Ok(Some(summary))
}

impl Store {
    pub(super) fn end_telegram_session(
        tx: &Transaction<'_>,
        chat_id: &str,
        end: SessionEnd,
    ) -> Result<()> {
        let logical_key = format!("telegram:{chat_id}");
        let (active_key, generation, has_carryover) = tx
            .query_row(
                "SELECT active_session_key, generation, carryover_summary IS NOT NULL
                 FROM chat_sessions WHERE logical_key = ?1",
                [&logical_key],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, bool>(2)?,
                    ))
                },
            )
            .optional()?
            .unwrap_or_else(|| (logical_key.clone(), 0, false));
        let next = generation
            .checked_add(1)
            .context("chat session generation exhausted")?;
        let next_key = format!("{logical_key}#s{next}");
        let now = now_ms();
        Self::close_session(tx, &active_key, end, now)?;
        if matches!(end, SessionEnd::Clear) && has_carryover && generation > 0 {
            // Idle rotation copies excerpts from the immediately preceding generation.
            let source = if generation == 1 {
                logical_key.clone()
            } else {
                format!("{logical_key}#s{}", generation - 1)
            };
            Self::close_session(tx, &source, end, now)?;
        }
        tx.execute(
            "INSERT INTO chat_sessions (logical_key, active_session_key, generation, unlocked_tools_json,
                 carryover_summary, last_active_at_ms, rotated_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, '[]', NULL, ?4, ?4, ?4)
             ON CONFLICT(logical_key) DO UPDATE SET active_session_key=excluded.active_session_key,
                 generation=excluded.generation, unlocked_tools_json='[]', carryover_summary=NULL,
                 last_active_at_ms=excluded.last_active_at_ms, rotated_at_ms=excluded.rotated_at_ms,
                 updated_at_ms=excluded.updated_at_ms",
            params![logical_key, next_key, next, now],
        )?;
        tx.execute(
            "DELETE FROM pending_reschedules WHERE channel='telegram' AND chat_id=?1",
            [chat_id],
        )?;
        Ok(())
    }

    fn close_session(tx: &Transaction<'_>, key: &str, end: SessionEnd, now: i64) -> Result<()> {
        let inserted = tx.execute(
            "INSERT INTO chat_session_closures (session_key, disposition, closed_at_ms)
             VALUES (?1, ?2, ?3) ON CONFLICT(session_key) DO NOTHING",
            params![key, end.disposition(), now],
        )?;
        if inserted == 1 && matches!(end, SessionEnd::Clear) {
            tx.execute(
                "DELETE FROM chat_history_compactions WHERE session_key=?1",
                [key],
            )?;
        }
        Ok(())
    }

    pub fn resolve_or_rotate_session(
        &self,
        logical_key: &str,
        now: i64,
        idle_rotation_ms: i64,
    ) -> Result<ChatSessionState> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, i64, String, Option<String>, i64)> = tx
            .query_row(
                "SELECT active_session_key, generation, unlocked_tools_json, carryover_summary, last_active_at_ms
                 FROM chat_sessions WHERE logical_key = ?1",
                [logical_key],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;

        let (active_session_key, generation, unlocked_tools, carryover_summary, last_active_at_ms) =
            match existing {
                Some((key, generation_num, unlocked_raw, carryover, last_active)) => {
                    let unlocked = serde_json::from_str::<Vec<UnlockedSkillTool>>(&unlocked_raw)
                        .unwrap_or_default();
                    (key, generation_num, unlocked, carryover, last_active)
                }
                None => {
                    let legacy_last: Option<i64> = tx.query_row(
                        "SELECT MAX(created_at_ms) FROM chat_messages WHERE session_key = ?1",
                        [logical_key],
                        |row| row.get(0),
                    )?;
                    let last = legacy_last.unwrap_or(now);
                    tx.execute(
                        "INSERT INTO chat_sessions (
                            logical_key, active_session_key, generation, unlocked_tools_json,
                            carryover_summary, last_active_at_ms, rotated_at_ms, updated_at_ms
                         ) VALUES (?1, ?1, 0, '[]', NULL, ?2, NULL, ?3)",
                        params![logical_key, last, now],
                    )?;
                    (logical_key.to_string(), 0, Vec::new(), None, last)
                }
            };

        let should_rotate =
            idle_rotation_ms > 0 && now.saturating_sub(last_active_at_ms) >= idle_rotation_ms;
        if should_rotate {
            let has_history: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM chat_messages WHERE session_key = ?1)",
                [&active_session_key],
                |row| row.get(0),
            )?;
            if has_history || !unlocked_tools.is_empty() {
                let next_gen = generation.saturating_add(1);
                let next_key = format!("{logical_key}#s{next_gen}");
                let carryover = if has_history {
                    build_carryover_summary(&tx, &active_session_key)?
                } else {
                    None
                };
                tx.execute(
                    "UPDATE chat_sessions
                     SET active_session_key = ?2,
                         generation = ?3,
                         unlocked_tools_json = '[]',
                         carryover_summary = ?4,
                         last_active_at_ms = ?5,
                         rotated_at_ms = ?5,
                         updated_at_ms = ?5
                     WHERE logical_key = ?1",
                    params![logical_key, next_key, next_gen, carryover, now],
                )?;
                tx.commit()?;
                return Ok(ChatSessionState {
                    logical_key: logical_key.to_string(),
                    active_session_key: next_key,
                    generation: next_gen,
                    unlocked_tools: Vec::new(),
                    carryover_summary: carryover,
                    rotated: true,
                    last_active_at_ms: now,
                });
            }
        }

        tx.commit()?;
        Ok(ChatSessionState {
            logical_key: logical_key.to_string(),
            active_session_key,
            generation,
            unlocked_tools,
            carryover_summary,
            rotated: false,
            last_active_at_ms,
        })
    }

    pub fn touch_session_activity(
        &self,
        logical_key: &str,
        active_session_key: &str,
        now: i64,
    ) -> Result<()> {
        let updated_at = now_ms().max(now);
        let conn = self.lock();
        let updated = conn.execute(
            "UPDATE chat_sessions
             SET last_active_at_ms = MAX(last_active_at_ms, ?3), updated_at_ms = ?4
             WHERE logical_key = ?1 AND active_session_key = ?2",
            params![logical_key, active_session_key, now, updated_at],
        )?;
        if updated == 0 {
            conn.execute(
                "INSERT INTO chat_sessions (
                    logical_key, active_session_key, generation, unlocked_tools_json,
                    carryover_summary, last_active_at_ms, rotated_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, 0, '[]', NULL, ?3, NULL, ?4)
                 ON CONFLICT(logical_key) DO UPDATE SET
                    last_active_at_ms = MAX(chat_sessions.last_active_at_ms, excluded.last_active_at_ms),
                    updated_at_ms = excluded.updated_at_ms",
                params![logical_key, active_session_key, now, updated_at],
            )?;
        }
        Ok(())
    }

    pub fn append_session_unlocked_tools(
        &self,
        logical_key: &str,
        active_session_key: &str,
        new_tools: &[UnlockedSkillTool],
    ) -> Result<Vec<UnlockedSkillTool>> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();
        let current_raw: Option<(String, String)> = tx
            .query_row(
                "SELECT active_session_key, unlocked_tools_json
                 FROM chat_sessions WHERE logical_key = ?1",
                [logical_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let mut unlocked = match current_raw {
            Some((key, raw)) if key == active_session_key => {
                serde_json::from_str::<Vec<UnlockedSkillTool>>(&raw).unwrap_or_default()
            }
            Some(_) => return Ok(Vec::new()),
            None => {
                tx.execute(
                    "INSERT INTO chat_sessions (
                        logical_key, active_session_key, generation, unlocked_tools_json,
                        carryover_summary, last_active_at_ms, rotated_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, 0, '[]', NULL, ?3, NULL, ?3)",
                    params![logical_key, active_session_key, now],
                )?;
                Vec::new()
            }
        };
        let mut added = false;
        for tool in new_tools {
            let is_mcp_ns = tool.skill_name == crate::mcp::MCP_NAMESPACE_SENTINEL;
            let already_present = if is_mcp_ns {
                let target_ns = crate::mcp::normalize_mcp_namespace_unlock_key(&tool.tool_name);
                unlocked.iter().any(|item| {
                    item.skill_name == crate::mcp::MCP_NAMESPACE_SENTINEL
                        && crate::mcp::normalize_mcp_namespace_unlock_key(&item.tool_name)
                            == target_ns
                })
            } else {
                unlocked.iter().any(|item| {
                    item.skill_name != crate::mcp::MCP_NAMESPACE_SENTINEL
                        && item.tool_name == tool.tool_name
                })
            };
            if !already_present {
                let normalized_tool = if is_mcp_ns {
                    UnlockedSkillTool {
                        skill_name: crate::mcp::MCP_NAMESPACE_SENTINEL.into(),
                        tool_name: crate::mcp::encode_mcp_namespace_unlock_key(
                            crate::mcp::normalize_mcp_namespace_unlock_key(&tool.tool_name),
                        ),
                    }
                } else {
                    tool.clone()
                };
                unlocked.push(normalized_tool);
                added = true;
            }
        }
        if added {
            let encoded = serde_json::to_string(&unlocked)?;
            tx.execute(
                "UPDATE chat_sessions SET unlocked_tools_json = ?2, updated_at_ms = ?3
                 WHERE logical_key = ?1 AND active_session_key = ?4",
                params![logical_key, encoded, now, active_session_key],
            )?;
        }
        tx.commit()?;
        Ok(unlocked)
    }

    pub fn current_active_session_key(&self, logical_key: &str) -> Result<String> {
        Self::current_active_session_key_in(&self.lock(), logical_key)
    }

    pub(super) fn current_active_session_key_in(
        conn: &Connection,
        logical_key: &str,
    ) -> Result<String> {
        let key: Option<String> = conn
            .query_row(
                "SELECT active_session_key FROM chat_sessions WHERE logical_key = ?1",
                [logical_key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(key.unwrap_or_else(|| logical_key.to_string()))
    }

    pub fn get_chat_session(&self, logical_key: &str) -> Result<Option<ChatSessionState>> {
        let row: Option<(String, i64, String, Option<String>, i64)> = self
            .lock()
            .query_row(
                "SELECT active_session_key, generation, unlocked_tools_json, carryover_summary, last_active_at_ms
                 FROM chat_sessions WHERE logical_key = ?1",
                [logical_key],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        Ok(row.map(
            |(
                active_session_key,
                generation,
                unlocked_raw,
                carryover_summary,
                last_active_at_ms,
            )| {
                ChatSessionState {
                    logical_key: logical_key.to_string(),
                    active_session_key,
                    generation,
                    unlocked_tools: serde_json::from_str(&unlocked_raw).unwrap_or_default(),
                    carryover_summary,
                    rotated: false,
                    last_active_at_ms,
                }
            },
        ))
    }
}
