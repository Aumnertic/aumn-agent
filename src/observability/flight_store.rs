//! Persistent SQLite VCR Cassette & Regression Suite Store (`SqliteFlightStore`).
//!
//! Stores tamper-evident `VcrCassette` bundles indexed by `cassette_id`, `trace_id`,
//! `workflow_id`, `git_revision`, and optional `FailureRootCauseCategory` tag so
//! failed production runs can be queried and replayed deterministically in CI.

use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::observability::failure_classifier::FailureRootCauseCategory;
use crate::observability::ids::TraceId;
use crate::observability::vcr_cassette::{CassettePayload, VcrCassette};

const FLIGHT_STORE_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS flight_cassettes (
    cassette_id         TEXT PRIMARY KEY,
    trace_id            TEXT NOT NULL,
    workflow_id         TEXT,
    git_revision        TEXT,
    root_cause          TEXT,
    entry_count         INTEGER NOT NULL,
    llm_call_count      INTEGER NOT NULL,
    tool_call_count     INTEGER NOT NULL,
    error_entry_count   INTEGER NOT NULL,
    recorded_at_ns      INTEGER NOT NULL,
    terminal_hash       TEXT NOT NULL,
    cassette_json       TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_flight_cassettes_trace ON flight_cassettes(trace_id);
CREATE INDEX IF NOT EXISTS idx_flight_cassettes_wf ON flight_cassettes(workflow_id, recorded_at_ns DESC);
CREATE INDEX IF NOT EXISTS idx_flight_cassettes_cause ON flight_cassettes(root_cause, recorded_at_ns DESC);
"#;

/// Lightweight metadata listing row for a stored `VcrCassette`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CassetteMetadataRow {
    pub cassette_id: String,
    pub trace_id: TraceId,
    pub workflow_id: Option<String>,
    pub git_revision: Option<String>,
    pub root_cause: Option<String>,
    pub entry_count: usize,
    pub llm_call_count: usize,
    pub tool_call_count: usize,
    pub error_entry_count: usize,
    pub recorded_at_ns: u64,
    pub terminal_hash: String,
}

/// Thread-safe SQLite store persisting `VcrCassette` recordings for flight-recorder debugging.
#[derive(Clone)]
pub struct SqliteFlightStore {
    conn: Arc<Mutex<Connection>>,
}

impl fmt::Debug for SqliteFlightStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteFlightStore").finish_non_exhaustive()
    }
}

impl SqliteFlightStore {
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        Self::from_connection(conn)
    }

    pub fn open_in_memory() -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> anyhow::Result<Self> {
        conn.execute_batch(FLIGHT_STORE_SCHEMA)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Verify integrity and upsert a `VcrCassette` with an optional classified root-cause tag.
    pub fn save_cassette(
        &self,
        cassette: &VcrCassette,
        root_cause: Option<FailureRootCauseCategory>,
    ) -> anyhow::Result<()> {
        cassette
            .verify_integrity()
            .map_err(|e| anyhow::anyhow!("cannot store corrupted cassette: {e}"))?;

        let mut llm_calls = 0usize;
        let mut tool_calls = 0usize;
        let mut err_entries = 0usize;
        for e in &cassette.entries {
            match &e.payload {
                CassettePayload::LlmInteraction(llm) => {
                    llm_calls += 1;
                    if llm.error_message.is_some() {
                        err_entries += 1;
                    }
                }
                CassettePayload::ToolSideEffect(tool) => {
                    tool_calls += 1;
                    if tool.is_error {
                        err_entries += 1;
                    }
                }
                CassettePayload::StateCheckpoint(_) => {}
            }
        }

        let raw_json = serde_json::to_string(cassette)?;
        let rec_ns = i64::try_from(cassette.recorded_at_unix_nano).unwrap_or(i64::MAX);
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        guard.execute(
            "INSERT INTO flight_cassettes (
                cassette_id, trace_id, workflow_id, git_revision, root_cause,
                entry_count, llm_call_count, tool_call_count, error_entry_count,
                recorded_at_ns, terminal_hash, cassette_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(cassette_id) DO UPDATE SET
                root_cause = COALESCE(excluded.root_cause, flight_cassettes.root_cause),
                entry_count = excluded.entry_count,
                llm_call_count = excluded.llm_call_count,
                tool_call_count = excluded.tool_call_count,
                error_entry_count = excluded.error_entry_count,
                terminal_hash = excluded.terminal_hash,
                cassette_json = excluded.cassette_json",
            params![
                cassette.cassette_id,
                cassette.trace_id.to_hex(),
                cassette.workflow_id,
                cassette.git_revision,
                root_cause.map(|c| c.as_str().to_owned()),
                cassette.entries.len() as i64,
                llm_calls as i64,
                tool_calls as i64,
                err_entries as i64,
                rec_ns,
                cassette.terminal_chain_hash,
                raw_json,
            ],
        )?;
        Ok(())
    }

    pub fn load_cassette(&self, cassette_id: &str) -> anyhow::Result<Option<VcrCassette>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let raw: Option<String> = guard
            .query_row(
                "SELECT cassette_json FROM flight_cassettes WHERE cassette_id = ?1",
                params![cassette_id],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(VcrCassette::from_json(&s)?)),
            None => Ok(None),
        }
    }

    pub fn load_by_trace_id(&self, trace_id: TraceId) -> anyhow::Result<Option<VcrCassette>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let raw: Option<String> = guard
            .query_row(
                "SELECT cassette_json FROM flight_cassettes
                 WHERE trace_id = ?1 ORDER BY recorded_at_ns DESC LIMIT 1",
                params![trace_id.to_hex()],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(VcrCassette::from_json(&s)?)),
            None => Ok(None),
        }
    }

    pub fn list_cassettes(
        &self,
        workflow_id: Option<&str>,
        root_cause: Option<FailureRootCauseCategory>,
        limit: usize,
    ) -> anyhow::Result<Vec<CassetteMetadataRow>> {
        let cause_str = root_cause.map(|c| c.as_str());
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare(
            "SELECT cassette_id, trace_id, workflow_id, git_revision, root_cause,
                    entry_count, llm_call_count, tool_call_count, error_entry_count,
                    recorded_at_ns, terminal_hash
             FROM flight_cassettes
             WHERE (?1 IS NULL OR workflow_id = ?1)
               AND (?2 IS NULL OR root_cause = ?2)
             ORDER BY recorded_at_ns DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![workflow_id, cause_str, limit.max(1) as i64],
            |r| {
                let tid_hex: String = r.get(1)?;
                Ok(CassetteMetadataRow {
                    cassette_id: r.get(0)?,
                    trace_id: TraceId::parse_hex(&tid_hex, false).unwrap_or(TraceId::INVALID),
                    workflow_id: r.get(2)?,
                    git_revision: r.get(3)?,
                    root_cause: r.get(4)?,
                    entry_count: r.get::<_, i64>(5)?.max(0) as usize,
                    llm_call_count: r.get::<_, i64>(6)?.max(0) as usize,
                    tool_call_count: r.get::<_, i64>(7)?.max(0) as usize,
                    error_entry_count: r.get::<_, i64>(8)?.max(0) as usize,
                    recorded_at_ns: r.get::<_, i64>(9)?.max(0) as u64,
                    terminal_hash: r.get(10)?,
                })
            },
        )?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn delete_cassette(&self, cassette_id: &str) -> anyhow::Result<bool> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let n = guard.execute(
            "DELETE FROM flight_cassettes WHERE cassette_id = ?1",
            params![cassette_id],
        )?;
        Ok(n > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::vcr_cassette::RecordedToolSideEffect;
    use serde_json::json;

    #[test]
    fn sqlite_flight_store_persists_verifies_and_queries_cassettes_by_root_cause() {
        let store = SqliteFlightStore::open_in_memory().unwrap();
        let tid = TraceId::from_u128(909);
        let mut cas = VcrCassette::new("reg-429", tid, 42, 5_000_000);
        cas.workflow_id = Some("daily_brief".to_owned());
        cas.append_entry(
            5_100_000,
            None,
            CassettePayload::ToolSideEffect(RecordedToolSideEffect::new(
                "http_fetch",
                None,
                &json!({"url": "https://api.example.com"}),
                "429 Too Many Requests",
                1,
                true,
                800,
            )),
        );

        store
            .save_cassette(&cas, Some(FailureRootCauseCategory::ProviderRateLimit429))
            .unwrap();

        let loaded = store.load_by_trace_id(tid).unwrap().expect("found by trace");
        assert_eq!(loaded.cassette_id, "reg-429");

        let filtered = store
            .list_cassettes(
                Some("daily_brief"),
                Some(FailureRootCauseCategory::ProviderRateLimit429),
                10,
            )
            .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].error_entry_count, 1);
    }
}
