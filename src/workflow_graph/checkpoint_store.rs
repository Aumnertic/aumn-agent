use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::workflow_graph::budget::BudgetUsageSnapshot;
use crate::workflow_graph::error::{WorkflowError, WorkflowResult};
use crate::workflow_graph::observer::SuperstepObserver;
use crate::workflow_graph::pregel::WorkflowRunCheckpoint;
use crate::workflow_graph::state_store::{GraphStateView, StateDiff};
use crate::workflow_graph::types::{
    NodeId, RunId, RunStatus, StateFingerprint, StateVersion, SuperstepIndex, SuperstepMetrics,
    WorkflowId, current_epoch_ms,
};

/// Unique identifier for an immutable persisted checkpoint record.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CheckpointId(String);

impl CheckpointId {
    pub fn generate() -> Self {
        Self(format!("ckpt_{}", Uuid::now_v7().simple()))
    }

    pub fn from_raw(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for CheckpointId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Durable persisted checkpoint record linking lineage, thread scoping, and full channel state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckpointRecord {
    pub checkpoint_id: CheckpointId,
    pub parent_checkpoint_id: Option<CheckpointId>,
    pub thread_id: String,
    pub workflow_id: WorkflowId,
    pub run_id: RunId,
    pub superstep: SuperstepIndex,
    pub state_version: StateVersion,
    pub state_fingerprint: StateFingerprint,
    pub status: RunStatus,
    pub run_checkpoint: WorkflowRunCheckpoint,
    pub tags: BTreeSet<String>,
    pub created_at_ms: u64,
}

impl CheckpointRecord {
    pub fn new(
        thread_id: impl Into<String>,
        parent_checkpoint_id: Option<CheckpointId>,
        run_checkpoint: WorkflowRunCheckpoint,
    ) -> Self {
        let superstep = run_checkpoint.next_superstep;
        let state_version = run_checkpoint.registry_checkpoint.version;
        let state_fingerprint = run_checkpoint.registry_checkpoint.fingerprint.clone();
        let workflow_id = run_checkpoint.workflow_id.clone();
        let run_id = run_checkpoint.run_id.clone();
        let status = run_checkpoint.status;
        Self {
            checkpoint_id: CheckpointId::generate(),
            parent_checkpoint_id,
            thread_id: thread_id.into(),
            workflow_id,
            run_id,
            superstep,
            state_version,
            state_fingerprint,
            status,
            run_checkpoint,
            tags: BTreeSet::new(),
            created_at_ms: current_epoch_ms(),
        }
    }

    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.insert(tag.into());
        self
    }

    /// Recomputes and validates the SHA-256 fingerprint over restored channel values
    /// to detect any on-disk JSON corruption.
    pub fn verify_integrity(&self) -> WorkflowResult<()> {
        let mut map = BTreeMap::new();
        for (key, env) in &self.run_checkpoint.registry_checkpoint.envelopes {
            if let Some(val) = &env.value {
                map.insert(key.clone(), val.clone());
            }
        }
        let computed = StateFingerprint::compute(&map);
        if computed != self.state_fingerprint {
            return Err(WorkflowError::persistence(format!(
                "checkpoint `{}` failed SHA-256 integrity check: stored={} vs computed={}",
                self.checkpoint_id, self.state_fingerprint, computed
            )));
        }
        Ok(())
    }
}

/// Query filter for listing historical checkpoints across runs and threads.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CheckpointFilter {
    pub thread_id: Option<String>,
    pub run_id: Option<RunId>,
    pub workflow_id: Option<WorkflowId>,
    pub status: Option<RunStatus>,
    pub min_superstep: Option<u64>,
    pub max_superstep: Option<u64>,
    pub required_tag: Option<String>,
    pub limit: Option<usize>,
}

/// Retention pruning policy preventing unbounded checkpoint growth on long-lived cyclic runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointRetentionPolicy {
    pub keep_last_n: usize,
    pub preserve_tagged: bool,
    pub preserve_interrupted: bool,
}

impl Default for CheckpointRetentionPolicy {
    fn default() -> Self {
        Self {
            keep_last_n: 32,
            preserve_tagged: true,
            preserve_interrupted: true,
        }
    }
}

/// Storage backend abstraction for workflow checkpoints.
pub trait CheckpointStore: Send + Sync {
    fn save(&self, record: &CheckpointRecord) -> WorkflowResult<()>;
    fn get(&self, id: &CheckpointId) -> WorkflowResult<Option<CheckpointRecord>>;
    fn latest_for_run(&self, run_id: &RunId) -> WorkflowResult<Option<CheckpointRecord>>;
    fn latest_for_thread(&self, thread_id: &str) -> WorkflowResult<Option<CheckpointRecord>>;
    fn get_at_superstep(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
    ) -> WorkflowResult<Option<CheckpointRecord>>;
    fn list(&self, filter: &CheckpointFilter) -> WorkflowResult<Vec<CheckpointRecord>>;
    fn lineage(&self, tip_id: &CheckpointId) -> WorkflowResult<Vec<CheckpointRecord>>;
    fn prune_run(
        &self,
        run_id: &RunId,
        policy: CheckpointRetentionPolicy,
    ) -> WorkflowResult<usize>;
    fn delete_run(&self, run_id: &RunId) -> WorkflowResult<usize>;
}

const CHECKPOINT_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS wf_checkpoints (
    checkpoint_id        TEXT PRIMARY KEY,
    parent_checkpoint_id TEXT,
    thread_id            TEXT NOT NULL,
    workflow_id          TEXT NOT NULL,
    run_id               TEXT NOT NULL,
    superstep            INTEGER NOT NULL,
    state_version        INTEGER NOT NULL,
    state_fingerprint    TEXT NOT NULL,
    status               TEXT NOT NULL,
    checkpoint_json      TEXT NOT NULL,
    tags_json            TEXT NOT NULL,
    created_at_ms        INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_wf_ckpt_run_step
    ON wf_checkpoints (run_id, superstep DESC, created_at_ms DESC);

CREATE INDEX IF NOT EXISTS idx_wf_ckpt_thread_time
    ON wf_checkpoints (thread_id, created_at_ms DESC);

CREATE INDEX IF NOT EXISTS idx_wf_ckpt_fingerprint
    ON wf_checkpoints (state_fingerprint);
"#;

/// Durable SQLite-backed checkpoint store using WAL mode and SHA-256 read verification.
#[derive(Clone)]
pub struct SqliteCheckpointStore {
    conn: Arc<Mutex<Connection>>,
    verify_on_read: bool,
}

impl std::fmt::Debug for SqliteCheckpointStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteCheckpointStore")
            .field("verify_on_read", &self.verify_on_read)
            .finish_non_exhaustive()
    }
}

impl SqliteCheckpointStore {
    pub fn open_path(path: impl AsRef<Path>) -> WorkflowResult<Self> {
        let conn = Connection::open(path.as_ref())
            .map_err(|e| WorkflowError::persistence(format!("sqlite open failed: {e}")))?;
        Self::from_connection(conn)
    }

    pub fn open_in_memory() -> WorkflowResult<Self> {
        let conn = Connection::open_in_memory()
            .map_err(|e| WorkflowError::persistence(format!("sqlite in-memory open failed: {e}")))?;
        Self::from_connection(conn)
    }

    pub fn from_connection(conn: Connection) -> WorkflowResult<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;",
        )
        .map_err(|e| WorkflowError::persistence(format!("sqlite pragma setup failed: {e}")))?;
        conn.execute_batch(CHECKPOINT_SCHEMA_SQL)
            .map_err(|e| WorkflowError::persistence(format!("checkpoint schema init failed: {e}")))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            verify_on_read: true,
        })
    }

    pub fn with_verify_on_read(mut self, verify: bool) -> Self {
        self.verify_on_read = verify;
        self
    }

    fn lock_conn(&self) -> WorkflowResult<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| WorkflowError::persistence("sqlite checkpoint mutex poisoned"))
    }

    fn decode_row(&self, row: &rusqlite::Row<'_>) -> rusqlite::Result<CheckpointRecord> {
        let ckpt_id: String = row.get(0)?;
        let parent_id: Option<String> = row.get(1)?;
        let thread_id: String = row.get(2)?;
        let wf_raw: String = row.get(3)?;
        let run_raw: String = row.get(4)?;
        let step_i64: i64 = row.get(5)?;
        let ver_i64: i64 = row.get(6)?;
        let fp_raw: String = row.get(7)?;
        let status_raw: String = row.get(8)?;
        let ckpt_json: String = row.get(9)?;
        let tags_json: String = row.get(10)?;
        let created_i64: i64 = row.get(11)?;

        let workflow_id = WorkflowId::new(wf_raw).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
        })?;
        let run_id = RunId::new(run_raw).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(e))
        })?;
        let status: RunStatus = serde_json::from_str(&status_raw).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(e))
        })?;
        let run_checkpoint: WorkflowRunCheckpoint =
            serde_json::from_str(&ckpt_json).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    9,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
        let tags: BTreeSet<String> = serde_json::from_str(&tags_json).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(10, rusqlite::types::Type::Text, Box::new(e))
        })?;

        Ok(CheckpointRecord {
            checkpoint_id: CheckpointId::from_raw(ckpt_id),
            parent_checkpoint_id: parent_id.map(CheckpointId::from_raw),
            thread_id,
            workflow_id,
            run_id,
            superstep: SuperstepIndex(u64::try_from(step_i64).unwrap_or(0)),
            state_version: StateVersion(u64::try_from(ver_i64).unwrap_or(0)),
            state_fingerprint: StateFingerprint::from_hex_unchecked(fp_raw),
            status,
            run_checkpoint,
            tags,
            created_at_ms: u64::try_from(created_i64).unwrap_or(0),
        })
    }

    fn post_check(&self, record: CheckpointRecord) -> WorkflowResult<CheckpointRecord> {
        if self.verify_on_read {
            record.verify_integrity()?;
        }
        Ok(record)
    }
}

impl CheckpointStore for SqliteCheckpointStore {
    fn save(&self, record: &CheckpointRecord) -> WorkflowResult<()> {
        let status_json = serde_json::to_string(&record.status)?;
        let ckpt_json = serde_json::to_string(&record.run_checkpoint)?;
        let tags_json = serde_json::to_string(&record.tags)?;
        let step_i64 = i64::try_from(record.superstep.as_u64()).unwrap_or(i64::MAX);
        let ver_i64 = i64::try_from(record.state_version.as_u64()).unwrap_or(i64::MAX);
        let created_i64 = i64::try_from(record.created_at_ms).unwrap_or(i64::MAX);

        let conn = self.lock_conn()?;
        conn.execute(
            r#"
            INSERT OR REPLACE INTO wf_checkpoints (
                checkpoint_id, parent_checkpoint_id, thread_id, workflow_id, run_id,
                superstep, state_version, state_fingerprint, status,
                checkpoint_json, tags_json, created_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
            "#,
            params![
                record.checkpoint_id.as_str(),
                record.parent_checkpoint_id.as_ref().map(CheckpointId::as_str),
                record.thread_id,
                record.workflow_id.as_str(),
                record.run_id.as_str(),
                step_i64,
                ver_i64,
                record.state_fingerprint.as_str(),
                status_json,
                ckpt_json,
                tags_json,
                created_i64,
            ],
        )
        .map_err(|e| WorkflowError::persistence(format!("checkpoint insert failed: {e}")))?;
        Ok(())
    }

    fn get(&self, id: &CheckpointId) -> WorkflowResult<Option<CheckpointRecord>> {
        let conn = self.lock_conn()?;
        let opt = conn
            .query_row(
                r#"
                SELECT checkpoint_id, parent_checkpoint_id, thread_id, workflow_id, run_id,
                       superstep, state_version, state_fingerprint, status,
                       checkpoint_json, tags_json, created_at_ms
                FROM wf_checkpoints
                WHERE checkpoint_id = ?1
                "#,
                params![id.as_str()],
                |row| self.decode_row(row),
            )
            .optional()
            .map_err(|e| WorkflowError::persistence(format!("checkpoint query failed: {e}")))?;

        match opt {
            Some(rec) => Ok(Some(self.post_check(rec)?)),
            None => Ok(None),
        }
    }

    fn latest_for_run(&self, run_id: &RunId) -> WorkflowResult<Option<CheckpointRecord>> {
        let conn = self.lock_conn()?;
        let opt = conn
            .query_row(
                r#"
                SELECT checkpoint_id, parent_checkpoint_id, thread_id, workflow_id, run_id,
                       superstep, state_version, state_fingerprint, status,
                       checkpoint_json, tags_json, created_at_ms
                FROM wf_checkpoints
                WHERE run_id = ?1
                ORDER BY superstep DESC, created_at_ms DESC, rowid DESC
                LIMIT 1
                "#,
                params![run_id.as_str()],
                |row| self.decode_row(row),
            )
            .optional()
            .map_err(|e| WorkflowError::persistence(format!("latest_for_run failed: {e}")))?;

        match opt {
            Some(rec) => Ok(Some(self.post_check(rec)?)),
            None => Ok(None),
        }
    }

    fn latest_for_thread(&self, thread_id: &str) -> WorkflowResult<Option<CheckpointRecord>> {
        let conn = self.lock_conn()?;
        let opt = conn
            .query_row(
                r#"
                SELECT checkpoint_id, parent_checkpoint_id, thread_id, workflow_id, run_id,
                       superstep, state_version, state_fingerprint, status,
                       checkpoint_json, tags_json, created_at_ms
                FROM wf_checkpoints
                WHERE thread_id = ?1
                ORDER BY created_at_ms DESC, superstep DESC, rowid DESC
                LIMIT 1
                "#,
                params![thread_id],
                |row| self.decode_row(row),
            )
            .optional()
            .map_err(|e| WorkflowError::persistence(format!("latest_for_thread failed: {e}")))?;

        match opt {
            Some(rec) => Ok(Some(self.post_check(rec)?)),
            None => Ok(None),
        }
    }

    fn get_at_superstep(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
    ) -> WorkflowResult<Option<CheckpointRecord>> {
        let step_i64 = i64::try_from(superstep.as_u64()).unwrap_or(i64::MAX);
        let conn = self.lock_conn()?;
        let opt = conn
            .query_row(
                r#"
                SELECT checkpoint_id, parent_checkpoint_id, thread_id, workflow_id, run_id,
                       superstep, state_version, state_fingerprint, status,
                       checkpoint_json, tags_json, created_at_ms
                FROM wf_checkpoints
                WHERE run_id = ?1 AND superstep = ?2
                ORDER BY created_at_ms DESC, rowid DESC
                LIMIT 1
                "#,
                params![run_id.as_str(), step_i64],
                |row| self.decode_row(row),
            )
            .optional()
            .map_err(|e| WorkflowError::persistence(format!("get_at_superstep failed: {e}")))?;

        match opt {
            Some(rec) => Ok(Some(self.post_check(rec)?)),
            None => Ok(None),
        }
    }

    fn list(&self, filter: &CheckpointFilter) -> WorkflowResult<Vec<CheckpointRecord>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                r#"
                SELECT checkpoint_id, parent_checkpoint_id, thread_id, workflow_id, run_id,
                       superstep, state_version, state_fingerprint, status,
                       checkpoint_json, tags_json, created_at_ms
                FROM wf_checkpoints
                ORDER BY superstep ASC, created_at_ms ASC, rowid ASC
                "#,
            )
            .map_err(|e| WorkflowError::persistence(format!("list prepare failed: {e}")))?;

        let rows = stmt
            .query_map([], |row| self.decode_row(row))
            .map_err(|e| WorkflowError::persistence(format!("list query failed: {e}")))?;

        let mut matched = Vec::new();
        for item in rows {
            let rec = item
                .map_err(|e| WorkflowError::persistence(format!("checkpoint decode failed: {e}")))?;
            if let Some(tid) = &filter.thread_id
                && &rec.thread_id != tid
            {
                continue;
            }
            if let Some(rid) = &filter.run_id
                && &rec.run_id != rid
            {
                continue;
            }
            if let Some(wf) = &filter.workflow_id
                && &rec.workflow_id != wf
            {
                continue;
            }
            if let Some(st) = filter.status
                && rec.status != st
            {
                continue;
            }
            if let Some(min_s) = filter.min_superstep
                && rec.superstep.as_u64() < min_s
            {
                continue;
            }
            if let Some(max_s) = filter.max_superstep
                && rec.superstep.as_u64() > max_s
            {
                continue;
            }
            if let Some(tag) = &filter.required_tag
                && !rec.tags.contains(tag)
            {
                continue;
            }
            matched.push(self.post_check(rec)?);
            if let Some(limit) = filter.limit
                && matched.len() >= limit
            {
                break;
            }
        }
        Ok(matched)
    }

    fn lineage(&self, tip_id: &CheckpointId) -> WorkflowResult<Vec<CheckpointRecord>> {
        let mut chain = Vec::new();
        let mut visited = BTreeSet::new();
        let mut cursor = Some(tip_id.clone());

        while let Some(curr_id) = cursor {
            if !visited.insert(curr_id.clone()) {
                break;
            }
            let Some(rec) = self.get(&curr_id)? else {
                break;
            };
            cursor = rec.parent_checkpoint_id.clone();
            chain.push(rec);
        }
        chain.reverse();
        Ok(chain)
    }

    fn prune_run(
        &self,
        run_id: &RunId,
        policy: CheckpointRetentionPolicy,
    ) -> WorkflowResult<usize> {
        let mut all = self.list(&CheckpointFilter {
            run_id: Some(run_id.clone()),
            ..Default::default()
        })?;
        if all.len() <= policy.keep_last_n {
            return Ok(0);
        }
        // Sort newest first so indices `0..keep_last_n` are protected.
        all.sort_by(|a, b| {
            b.superstep
                .cmp(&a.superstep)
                .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
        });

        let candidates = &all[policy.keep_last_n..];
        let conn = self.lock_conn()?;
        let mut deleted = 0usize;
        for rec in candidates {
            if policy.preserve_tagged && !rec.tags.is_empty() {
                continue;
            }
            if policy.preserve_interrupted && rec.status == RunStatus::Interrupted {
                continue;
            }
            let count = conn
                .execute(
                    "DELETE FROM wf_checkpoints WHERE checkpoint_id = ?1",
                    params![rec.checkpoint_id.as_str()],
                )
                .map_err(|e| WorkflowError::persistence(format!("prune delete failed: {e}")))?;
            deleted += count;
        }
        Ok(deleted)
    }

    fn delete_run(&self, run_id: &RunId) -> WorkflowResult<usize> {
        let conn = self.lock_conn()?;
        let removed = conn
            .execute(
                "DELETE FROM wf_checkpoints WHERE run_id = ?1",
                params![run_id.as_str()],
            )
            .map_err(|e| WorkflowError::persistence(format!("delete_run failed: {e}")))?;
        Ok(removed)
    }
}

/// Thread-safe in-memory `CheckpointStore` useful for lightweight tests and ephemeral runs.
#[derive(Debug, Clone, Default)]
pub struct InMemoryCheckpointStore {
    records: Arc<Mutex<BTreeMap<CheckpointId, CheckpointRecord>>>,
}

impl InMemoryCheckpointStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl CheckpointStore for InMemoryCheckpointStore {
    fn save(&self, record: &CheckpointRecord) -> WorkflowResult<()> {
        let mut guard = self
            .records
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory checkpoint store poisoned"))?;
        guard.insert(record.checkpoint_id.clone(), record.clone());
        Ok(())
    }

    fn get(&self, id: &CheckpointId) -> WorkflowResult<Option<CheckpointRecord>> {
        let guard = self
            .records
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory checkpoint store poisoned"))?;
        Ok(guard.get(id).cloned())
    }

    fn latest_for_run(&self, run_id: &RunId) -> WorkflowResult<Option<CheckpointRecord>> {
        let guard = self
            .records
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory checkpoint store poisoned"))?;
        Ok(guard
            .values()
            .filter(|r| &r.run_id == run_id)
            .max_by(|a, b| {
                a.superstep
                    .cmp(&b.superstep)
                    .then_with(|| a.created_at_ms.cmp(&b.created_at_ms))
            })
            .cloned())
    }

    fn latest_for_thread(&self, thread_id: &str) -> WorkflowResult<Option<CheckpointRecord>> {
        let guard = self
            .records
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory checkpoint store poisoned"))?;
        Ok(guard
            .values()
            .filter(|r| r.thread_id == thread_id)
            .max_by(|a, b| {
                a.created_at_ms
                    .cmp(&b.created_at_ms)
                    .then_with(|| a.superstep.cmp(&b.superstep))
            })
            .cloned())
    }

    fn get_at_superstep(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
    ) -> WorkflowResult<Option<CheckpointRecord>> {
        let guard = self
            .records
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory checkpoint store poisoned"))?;
        Ok(guard
            .values()
            .filter(|r| &r.run_id == run_id && r.superstep == superstep)
            .max_by_key(|r| r.created_at_ms)
            .cloned())
    }

    fn list(&self, filter: &CheckpointFilter) -> WorkflowResult<Vec<CheckpointRecord>> {
        let guard = self
            .records
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory checkpoint store poisoned"))?;
        let mut out: Vec<CheckpointRecord> = guard
            .values()
            .filter(|rec| {
                filter
                    .thread_id
                    .as_ref()
                    .is_none_or(|t| &rec.thread_id == t)
                    && filter.run_id.as_ref().is_none_or(|r| &rec.run_id == r)
                    && filter
                        .workflow_id
                        .as_ref()
                        .is_none_or(|w| &rec.workflow_id == w)
                    && filter.status.is_none_or(|s| rec.status == s)
                    && filter
                        .min_superstep
                        .is_none_or(|min_s| rec.superstep.as_u64() >= min_s)
                    && filter
                        .max_superstep
                        .is_none_or(|max_s| rec.superstep.as_u64() <= max_s)
                    && filter
                        .required_tag
                        .as_ref()
                        .is_none_or(|tag| rec.tags.contains(tag))
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| a.superstep.cmp(&b.superstep));
        if let Some(lim) = filter.limit {
            out.truncate(lim);
        }
        Ok(out)
    }

    fn lineage(&self, tip_id: &CheckpointId) -> WorkflowResult<Vec<CheckpointRecord>> {
        let mut chain = Vec::new();
        let mut cursor = Some(tip_id.clone());
        let mut visited = BTreeSet::new();
        while let Some(id) = cursor {
            if !visited.insert(id.clone()) {
                break;
            }
            let Some(rec) = self.get(&id)? else {
                break;
            };
            cursor = rec.parent_checkpoint_id.clone();
            chain.push(rec);
        }
        chain.reverse();
        Ok(chain)
    }

    fn prune_run(
        &self,
        run_id: &RunId,
        policy: CheckpointRetentionPolicy,
    ) -> WorkflowResult<usize> {
        let mut list = self.list(&CheckpointFilter {
            run_id: Some(run_id.clone()),
            ..Default::default()
        })?;
        if list.len() <= policy.keep_last_n {
            return Ok(0);
        }
        list.sort_by(|a, b| b.superstep.cmp(&a.superstep));
        let mut guard = self
            .records
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory checkpoint store poisoned"))?;
        let mut deleted = 0usize;
        for rec in &list[policy.keep_last_n..] {
            if policy.preserve_tagged && !rec.tags.is_empty() {
                continue;
            }
            if policy.preserve_interrupted && rec.status == RunStatus::Interrupted {
                continue;
            }
            if guard.remove(&rec.checkpoint_id).is_some() {
                deleted += 1;
            }
        }
        Ok(deleted)
    }

    fn delete_run(&self, run_id: &RunId) -> WorkflowResult<usize> {
        let mut guard = self
            .records
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory checkpoint store poisoned"))?;
        let before = guard.len();
        guard.retain(|_, r| &r.run_id != run_id);
        Ok(before.saturating_sub(guard.len()))
    }
}

/// `SuperstepObserver` that automatically writes durable superstep checkpoints into a `CheckpointStore`,
/// maintaining parent-pointer lineage across the entire workflow run.
pub struct AutoCheckpointObserver {
    store: Arc<dyn CheckpointStore>,
    thread_id: String,
    workflow_id: WorkflowId,
    retention: Option<CheckpointRetentionPolicy>,
    last_checkpoint_id: Mutex<Option<CheckpointId>>,
}

impl AutoCheckpointObserver {
    pub fn new(
        store: Arc<dyn CheckpointStore>,
        thread_id: impl Into<String>,
        workflow_id: WorkflowId,
    ) -> Self {
        Self {
            store,
            thread_id: thread_id.into(),
            workflow_id,
            retention: None,
            last_checkpoint_id: Mutex::new(None),
        }
    }

    pub fn with_initial_parent(self, parent_id: Option<CheckpointId>) -> Self {
        if let Ok(mut guard) = self.last_checkpoint_id.lock() {
            *guard = parent_id;
        }
        self
    }

    pub fn with_retention(mut self, policy: CheckpointRetentionPolicy) -> Self {
        self.retention = Some(policy);
        self
    }

    pub fn last_saved_id(&self) -> Option<CheckpointId> {
        self.last_checkpoint_id
            .lock()
            .ok()
            .and_then(|g| g.clone())
    }
}

#[async_trait]
impl SuperstepObserver for AutoCheckpointObserver {
    async fn on_superstep_committed(
        &self,
        run_id: &RunId,
        metrics: &SuperstepMetrics,
        _diff: &StateDiff,
        post_commit_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        let mut envelopes = BTreeMap::new();
        for (k, v) in post_commit_view.raw_channels() {
            envelopes.insert(
                k.clone(),
                crate::workflow_graph::channels::ChannelCheckpointEnvelope {
                    key: k.clone(),
                    kind: crate::workflow_graph::channels::ChannelKind::LastValue,
                    value: Some(v.clone()),
                    updated_at_superstep: Some(metrics.superstep),
                    last_writer: None,
                    internal_meta: serde_json::Value::Null,
                },
            );
        }

        let frontier: BTreeSet<NodeId> = metrics.next_frontier.iter().cloned().collect();
        let status = if frontier.is_empty() {
            RunStatus::Completed
        } else {
            RunStatus::Running
        };

        let run_ckpt = WorkflowRunCheckpoint {
            workflow_id: self.workflow_id.clone(),
            run_id: run_id.clone(),
            next_superstep: metrics.superstep.next(),
            frontier,
            barrier_progress: BTreeMap::new(),
            registry_checkpoint: crate::workflow_graph::state_store::RegistryCheckpoint {
                version: post_commit_view.version(),
                superstep: metrics.superstep,
                fingerprint: post_commit_view.fingerprint().clone(),
                envelopes,
            },
            status,
            pending_interrupt: None,
        };

        let parent = self.last_saved_id();
        let record = CheckpointRecord::new(&self.thread_id, parent, run_ckpt);
        self.store.save(&record)?;
        if let Ok(mut guard) = self.last_checkpoint_id.lock() {
            *guard = Some(record.checkpoint_id);
        }

        if let Some(policy) = self.retention {
            let _ = self.store.prune_run(run_id, policy)?;
        }
        Ok(())
    }

    async fn on_run_finished(
        &self,
        _workflow_id: &WorkflowId,
        run_id: &RunId,
        _status: RunStatus,
        _final_view: &GraphStateView,
        _budget: &BudgetUsageSnapshot,
    ) -> WorkflowResult<()> {
        if let Some(policy) = self.retention {
            let _ = self.store.prune_run(run_id, policy)?;
        }
        Ok(())
    }
}
