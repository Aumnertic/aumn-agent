use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::{Store, now_ms};
use crate::hooks::{SERVICE_HOOK_NAMES, is_recognized_builtin_script};

pub(crate) struct ServiceHookStatus {
    pub(crate) name: String,
    pub(crate) recognized: bool,
    pub(crate) enabled: bool,
    pub(crate) circuit_open: bool,
    pub(crate) consecutive_failures: i64,
    pub(crate) max_consecutive_failures: i64,
    pub(crate) last_outcome: Option<String>,
}

pub(crate) fn read_service_hook_statuses(path: &Path) -> Result<Vec<ServiceHookStatus>> {
    match path.metadata() {
        Ok(metadata) => anyhow::ensure!(metadata.is_file(), "expected a database file"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(1))?;
    let has_hooks: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='hooks')",
        [],
        |row| row.get(0),
    )?;
    if !has_hooks {
        return Ok(Vec::new());
    }
    let mut stmt = db.prepare(
        "SELECT name, script, enabled, circuit_state, consecutive_failures,
                max_consecutive_failures, last_outcome
         FROM hooks WHERE name IN (?1, ?2, ?3)",
    )?;
    let rows = stmt.query_map(SERVICE_HOOK_NAMES, |row| {
        let name: String = row.get(0)?;
        let script: String = row.get(1)?;
        Ok(ServiceHookStatus {
            recognized: is_recognized_builtin_script(&name, &script),
            name,
            enabled: row.get(2)?,
            circuit_open: row.get::<_, String>(3)? == "open",
            consecutive_failures: row.get(4)?,
            max_consecutive_failures: row.get(5)?,
            last_outcome: row.get(6)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookRecord {
    pub name: String,
    pub description: String,
    pub script: String,
    pub poll_interval_secs: i64,
    pub wake_prompt: String,
    pub priority: String,
    pub debounce_ms: i64,
    pub worker_profile: String,
    pub expires_at_ms: Option<i64>,
    pub enabled: bool,
    pub consecutive_failures: i64,
    pub max_consecutive_failures: i64,
    pub circuit_state: String,
    pub last_run_at_ms: Option<i64>,
    pub last_outcome: Option<String>,
    pub last_error: Option<String>,
    pub builtin: bool,
    pub target_channel: Option<String>,
    pub target_chat_id: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl HookRecord {
    pub(crate) fn trusted_builtin(&self) -> bool {
        self.builtin && crate::hooks::builtin_script(&self.name) == Some(self.script.as_str())
    }

    pub(crate) fn review_config(&self) -> serde_json::Value {
        serde_json::json!({"name":self.name,"script":self.script,"poll_interval_secs":self.poll_interval_secs,
            "wake_prompt":self.wake_prompt,"worker_profile":self.worker_profile,"priority":self.priority,
            "debounce_ms":self.debounce_ms,"expires_at_ms":self.expires_at_ms,"builtin":self.builtin,
            "target_channel":self.target_channel,"target_chat_id":self.target_chat_id})
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HookUpsert {
    pub name: String,
    pub description: String,
    pub script: String,
    pub poll_interval_secs: i64,
    pub wake_prompt: String,
    pub priority: String,
    pub debounce_ms: i64,
    pub worker_profile: String,
    pub expires_at_ms: Option<i64>,
    pub max_consecutive_failures: i64,
    #[serde(default)]
    pub target_channel: Option<String>,
    #[serde(default)]
    pub target_chat_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookRunRecord {
    pub run_id: String,
    pub hook_name: String,
    pub outcome: String,
    pub summary: String,
    pub payload_json: String,
    pub stdout_tail: String,
    pub stderr_tail: String,
    pub error_msg: Option<String>,
    pub worker_outcome: Option<String>,
    pub duration_ms: i64,
    pub created_at_ms: i64,
}

const HOOK_COLS: &str = "name, description, script, poll_interval_secs, wake_prompt, priority,
    debounce_ms, worker_profile, expires_at_ms, enabled, consecutive_failures,
    max_consecutive_failures, circuit_state, last_run_at_ms, last_outcome, last_error,
    builtin, target_channel, target_chat_id, created_at_ms, updated_at_ms";

fn read_hook(row: &Row<'_>) -> rusqlite::Result<HookRecord> {
    Ok(HookRecord {
        name: row.get(0)?,
        description: row.get(1)?,
        script: row.get(2)?,
        poll_interval_secs: row.get(3)?,
        wake_prompt: row.get(4)?,
        priority: row.get(5)?,
        debounce_ms: row.get(6)?,
        worker_profile: row.get(7)?,
        expires_at_ms: row.get(8)?,
        enabled: row.get::<_, i64>(9)? != 0,
        consecutive_failures: row.get(10)?,
        max_consecutive_failures: row.get(11)?,
        circuit_state: row.get(12)?,
        last_run_at_ms: row.get(13)?,
        last_outcome: row.get(14)?,
        last_error: row.get(15)?,
        builtin: row.get::<_, i64>(16)? != 0,
        target_channel: row.get(17)?,
        target_chat_id: row.get(18)?,
        created_at_ms: row.get(19)?,
        updated_at_ms: row.get(20)?,
    })
}

fn read_hook_run(row: &Row<'_>) -> rusqlite::Result<HookRunRecord> {
    Ok(HookRunRecord {
        run_id: row.get(0)?,
        hook_name: row.get(1)?,
        outcome: row.get(2)?,
        summary: row.get(3)?,
        payload_json: row.get(4)?,
        stdout_tail: row.get(5)?,
        stderr_tail: row.get(6)?,
        error_msg: row.get(7)?,
        worker_outcome: row.get(8)?,
        duration_ms: row.get(9)?,
        created_at_ms: row.get(10)?,
    })
}

impl Store {
    pub fn upsert_hook_once(&self, key: Option<&str>, hook: &HookUpsert) -> Result<HookRecord> {
        self.upsert_reviewed_hook(key, hook, None)
    }

    pub(crate) fn upsert_reviewed_hook(
        &self,
        key: Option<&str>,
        hook: &HookUpsert,
        permit: Option<&crate::tools::approval::Permit>,
    ) -> Result<HookRecord> {
        self.local_tool_write_reviewed(key,permit, |tx| {
            let now = now_ms();
            let changed = tx.execute(
                "INSERT INTO hooks (
                    name, description, script, poll_interval_secs, wake_prompt, priority,
                    debounce_ms, worker_profile, expires_at_ms, enabled,
                    consecutive_failures, max_consecutive_failures, circuit_state,
                    builtin, target_channel, target_chat_id, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, 0, ?10, 'closed', 0, ?11, ?12, ?13, ?13)
                 ON CONFLICT(name) DO UPDATE SET
                    description = excluded.description,
                    script = excluded.script,
                    poll_interval_secs = excluded.poll_interval_secs,
                    wake_prompt = excluded.wake_prompt,
                    priority = excluded.priority,
                    debounce_ms = excluded.debounce_ms,
                    worker_profile = excluded.worker_profile,
                    expires_at_ms = excluded.expires_at_ms,
                    enabled = 1,
                    consecutive_failures = 0,
                    max_consecutive_failures = excluded.max_consecutive_failures,
                    circuit_state = 'closed',
                    last_error = NULL,
                    target_channel = COALESCE(excluded.target_channel, hooks.target_channel),
                    target_chat_id = COALESCE(excluded.target_chat_id, hooks.target_chat_id),
                    updated_at_ms = excluded.updated_at_ms WHERE hooks.builtin=0",
                params![
                    hook.name,
                    hook.description,
                    hook.script,
                    hook.poll_interval_secs.max(1),
                    hook.wake_prompt,
                    hook.priority,
                    hook.debounce_ms.max(0),
                    hook.worker_profile,
                    hook.expires_at_ms,
                    hook.max_consecutive_failures.max(1),
                    hook.target_channel,
                    hook.target_chat_id,
                    now,
                ],
            )?;
            anyhow::ensure!(changed == 1, "cannot overwrite builtin hook");
            Ok(tx.query_row(
                &format!("SELECT {HOOK_COLS} FROM hooks WHERE name = ?1"),
                [&hook.name],
                read_hook,
            )?)
        })
    }

    pub fn seed_builtin_hook(&self, hook: &HookUpsert) -> Result<bool> {
        anyhow::ensure!(
            crate::hooks::builtin_script(&hook.name) == Some(hook.script.as_str()),
            "builtin hook script must match the bundled probe"
        );
        let now = now_ms();
        let conn = self.lock();
        let rows = conn.execute(
            "INSERT INTO hooks (
                name, description, script, poll_interval_secs, wake_prompt, priority,
                debounce_ms, worker_profile, expires_at_ms, enabled,
                consecutive_failures, max_consecutive_failures, circuit_state,
                builtin, target_channel, target_chat_id, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, 0, ?10, 'closed', 1, NULL, NULL, ?11, ?11)
             ON CONFLICT(name) DO NOTHING",
            params![
                hook.name,
                hook.description,
                hook.script,
                hook.poll_interval_secs.max(1),
                hook.wake_prompt,
                hook.priority,
                hook.debounce_ms.max(0),
                hook.worker_profile,
                hook.expires_at_ms,
                hook.max_consecutive_failures.max(1),
                now,
            ],
        )?;
        if rows == 0
            && let Some(existing_script) = conn
                .query_row(
                    "SELECT script FROM hooks WHERE name=?1",
                    [&hook.name],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            && existing_script != hook.script
            && is_recognized_builtin_script(&hook.name, &existing_script)
        {
            conn.execute(
                "UPDATE hooks SET script=?2, builtin=1, updated_at_ms=?3 WHERE name=?1",
                params![hook.name, hook.script, now],
            )?;
            return Ok(true);
        }
        Ok(rows > 0)
    }

    pub(crate) fn refresh_migrated_builtin_hooks(tx: &rusqlite::Transaction<'_>) -> Result<()> {
        let mut stmt = tx.prepare(
            "SELECT name, script FROM hooks
             WHERE builtin=1 OR name IN ('hub-urgent', 'hub-digest', 'cal-reminders')",
        )?;
        let hooks = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        for (name, script) in hooks {
            match crate::hooks::builtin_script(&name) {
                Some(current) if crate::hooks::is_recognized_builtin_script(&name, &script) => {
                    tx.execute(
                        "UPDATE hooks SET script=?2, builtin=1 WHERE name=?1",
                        params![name, current],
                    )?;
                }
                _ => {
                    tx.execute(
                        "UPDATE hooks SET builtin=0 WHERE name=?1 AND builtin=1",
                        [&name],
                    )?;
                }
            }
        }
        Ok(())
    }

    pub fn set_hook_enabled_once(
        &self,
        key: Option<&str>,
        name: &str,
        enabled: bool,
    ) -> Result<Option<HookRecord>> {
        self.set_hook_enabled_after_review(key, name, enabled, None, None)
    }

    pub(crate) fn set_hook_enabled_after_review(
        &self,
        key: Option<&str>,
        name: &str,
        enabled: bool,
        expected: Option<&HookRecord>,
        permit: Option<&crate::tools::approval::Permit>,
    ) -> Result<Option<HookRecord>> {
        self.local_tool_write_reviewed(key, permit, |tx| {
            if let Some(expected) = expected {
                let current = tx.query_row(
                    &format!("SELECT {HOOK_COLS} FROM hooks WHERE name=?1"),
                    [name],
                    read_hook,
                )?;
                anyhow::ensure!(
                    current.review_config() == expected.review_config(),
                    "Hook 配置已变更，请重新审批"
                );
            }
            let now = now_ms();
            let updated = if enabled {
                tx.execute(
                    "UPDATE hooks
                     SET enabled = 1, consecutive_failures = 0, circuit_state = 'closed',
                         last_error = NULL, updated_at_ms = ?2
                     WHERE name = ?1",
                    params![name, now],
                )?
            } else {
                tx.execute(
                    "UPDATE hooks SET enabled = 0, updated_at_ms = ?2 WHERE name = ?1",
                    params![name, now],
                )?
            };
            if updated == 0 {
                return Ok(None);
            }
            Ok(tx
                .query_row(
                    &format!("SELECT {HOOK_COLS} FROM hooks WHERE name = ?1"),
                    [name],
                    read_hook,
                )
                .optional()?)
        })
    }

    pub fn remove_hook_once(&self, key: Option<&str>, name: &str) -> Result<bool> {
        self.local_tool_write(key, |tx| {
            Ok(tx.execute("DELETE FROM hooks WHERE name = ?1", [name])? != 0)
        })
    }

    pub fn get_hook(&self, name: &str) -> Result<Option<HookRecord>> {
        Ok(self
            .lock()
            .query_row(
                &format!("SELECT {HOOK_COLS} FROM hooks WHERE name = ?1"),
                [name],
                read_hook,
            )
            .optional()?)
    }

    pub fn list_hooks(&self, include_disabled: bool) -> Result<Vec<HookRecord>> {
        let conn = self.lock();
        let sql = if include_disabled {
            format!("SELECT {HOOK_COLS} FROM hooks ORDER BY name ASC")
        } else {
            format!("SELECT {HOOK_COLS} FROM hooks WHERE enabled = 1 ORDER BY name ASC")
        };
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], read_hook)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn list_due_hooks(&self, now: i64) -> Result<Vec<HookRecord>> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE hooks SET enabled = 0, updated_at_ms = ?1
             WHERE enabled = 1 AND expires_at_ms IS NOT NULL AND expires_at_ms <= ?1",
            [now],
        )?;
        let hooks = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {HOOK_COLS} FROM hooks
                 WHERE enabled = 1 AND circuit_state = 'closed'
                   AND (last_run_at_ms IS NULL OR last_run_at_ms + poll_interval_secs * 1000 <= ?1)
                 ORDER BY CASE WHEN priority = 'urgent' THEN 0 ELSE 1 END ASC,
                          COALESCE(last_run_at_ms, 0) ASC, name ASC"
            ))?;
            let rows = stmt.query_map([now], read_hook)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.commit()?;
        Ok(hooks)
    }

    pub fn record_hook_run_outcome(&self, run: &HookRunRecord) -> Result<(HookRecord, bool)> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();
        tx.execute(
            "INSERT INTO hook_runs (
                run_id, hook_name, outcome, summary, payload_json,
                stdout_tail, stderr_tail, error_msg, worker_outcome, duration_ms, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                run.run_id,
                run.hook_name,
                run.outcome,
                run.summary,
                run.payload_json,
                run.stdout_tail,
                run.stderr_tail,
                run.error_msg,
                run.worker_outcome,
                run.duration_ms,
                run.created_at_ms,
            ],
        )?;

        let existing: Option<(i64, i64, String)> = tx
            .query_row(
                "SELECT consecutive_failures, max_consecutive_failures, circuit_state
                 FROM hooks WHERE name = ?1",
                [&run.hook_name],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (prev_fail, max_fail, prev_circuit) = existing.unwrap_or((0, 3, "closed".to_string()));

        let (failures, tripped, next_circuit, next_enabled) = if run.outcome == "fault" {
            let next = prev_fail.saturating_add(1);
            let trip = next >= max_fail.max(1);
            let circuit = if trip { "open" } else { prev_circuit.as_str() };
            (next, trip && prev_circuit != "open", circuit, !trip)
        } else {
            (0, false, "closed", true)
        };

        tx.execute(
            "UPDATE hooks
             SET last_run_at_ms = ?2,
                 last_outcome = ?3,
                 last_error = ?4,
                 consecutive_failures = ?5,
                 circuit_state = ?6,
                 enabled = CASE WHEN ?7 = 0 THEN 0 ELSE enabled END,
                 updated_at_ms = ?2
             WHERE name = ?1",
            params![
                run.hook_name,
                now,
                run.outcome,
                run.error_msg,
                failures,
                next_circuit,
                i64::from(next_enabled),
            ],
        )?;
        let updated = tx.query_row(
            &format!("SELECT {HOOK_COLS} FROM hooks WHERE name = ?1"),
            [&run.hook_name],
            read_hook,
        )?;
        tx.execute(
            "DELETE FROM hook_runs
             WHERE hook_name = ?1
               AND run_id NOT IN (
                   SELECT run_id FROM hook_runs
                   WHERE hook_name = ?1
                   ORDER BY created_at_ms DESC, rowid DESC
                   LIMIT 200
               )",
            [&run.hook_name],
        )?;
        tx.commit()?;
        Ok((updated, tripped))
    }

    pub fn update_hook_run_worker_outcome(&self, run_id: &str, worker_outcome: &str) -> Result<()> {
        self.lock().execute(
            "UPDATE hook_runs SET worker_outcome = ?2 WHERE run_id = ?1",
            params![run_id, worker_outcome],
        )?;
        Ok(())
    }

    pub fn list_hook_runs(
        &self,
        hook_name: Option<&str>,
        limit: usize,
    ) -> Result<Vec<HookRunRecord>> {
        let conn = self.lock();
        let rows = if let Some(name) = hook_name {
            let mut stmt = conn.prepare(
                "SELECT run_id, hook_name, outcome, summary, payload_json,
                        stdout_tail, stderr_tail, error_msg, worker_outcome, duration_ms, created_at_ms
                 FROM hook_runs WHERE hook_name = ?1
                 ORDER BY created_at_ms DESC LIMIT ?2",
            )?;
            let iter = stmt.query_map(params![name, limit as i64], read_hook_run)?;
            iter.collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            let mut stmt = conn.prepare(
                "SELECT run_id, hook_name, outcome, summary, payload_json,
                        stdout_tail, stderr_tail, error_msg, worker_outcome, duration_ms, created_at_ms
                 FROM hook_runs ORDER BY created_at_ms DESC LIMIT ?1",
            )?;
            let iter = stmt.query_map(params![limit as i64], read_hook_run)?;
            iter.collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(rows)
    }
}
