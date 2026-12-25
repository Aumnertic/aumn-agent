use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::workflow_graph::budget::BudgetUsageSnapshot;
use crate::workflow_graph::error::{WorkflowError, WorkflowResult};
use crate::workflow_graph::observer::SuperstepObserver;
use crate::workflow_graph::state_store::{GraphStateView, StateDiff};
use crate::workflow_graph::types::{
    ChannelKey, NodeExecutionMetric, NodeId, RunId, RunStatus, StateFingerprint, SuperstepIndex,
    SuperstepMetrics, WorkflowId, canonicalize_json, current_epoch_ms,
};

/// Genesis hash anchor for sequence 1 in every workflow run's hash chain.
pub const GENESIS_PREV_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// Payload variants stored inside the deterministic event-sourced execution journal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JournalEventPayload {
    RunInitialized {
        workflow_id: WorkflowId,
        initial_channels: BTreeMap<ChannelKey, Value>,
        initial_fingerprint: StateFingerprint,
    },
    SuperstepPlanned {
        frontier: Vec<NodeId>,
        input_fingerprint: StateFingerprint,
    },
    NodeDispatched {
        node_id: NodeId,
        attempt: u32,
    },
    /// Temporal-style deterministic side-effect memoization entry so replays return
    /// recorded external tool/API outputs without re-invoking non-deterministic I/O.
    SideEffectMemoized {
        node_id: NodeId,
        effect_key: String,
        input_digest: String,
        output_value: Value,
    },
    NodeCompleted {
        metric: NodeExecutionMetric,
    },
    SuperstepCommitted {
        diff: StateDiff,
        next_frontier: Vec<NodeId>,
    },
    HumanInterruptRaised {
        interrupt_id: String,
        node_id: NodeId,
        prompt: String,
        payload: Value,
    },
    HumanInterruptResolved {
        interrupt_id: String,
        approved: bool,
        approver: Option<String>,
        injected_updates: BTreeMap<ChannelKey, Value>,
    },
    SagaActionCompleted {
        step_name: String,
        node_id: NodeId,
        compensation_key: String,
        compensation_context: Value,
    },
    SagaCompensationExecuted {
        step_name: String,
        compensation_key: String,
        succeeded: bool,
        detail: String,
    },
    RunTerminated {
        status: RunStatus,
        final_fingerprint: StateFingerprint,
        total_supersteps: u64,
    },
}

/// Immutable append-only journal entry chained via cryptographic SHA-256 links.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub run_id: RunId,
    pub sequence: u64,
    pub superstep: SuperstepIndex,
    pub prev_hash: String,
    pub entry_hash: String,
    pub recorded_at_ms: u64,
    pub payload: JournalEventPayload,
}

impl JournalEntry {
    /// Deterministically computes the SHA-256 link hash over `(run_id, sequence, superstep, prev_hash, canonical_payload)`.
    pub fn compute_entry_hash(
        run_id: &RunId,
        sequence: u64,
        superstep: SuperstepIndex,
        prev_hash: &str,
        payload: &JournalEventPayload,
    ) -> WorkflowResult<String> {
        let raw_val = serde_json::to_value(payload)?;
        let canonical = canonicalize_json(&raw_val);
        let payload_bytes = serde_json::to_vec(&canonical)?;

        let mut hasher = Sha256::new();
        hasher.update(b"aumn-wf-journal-v1\0");
        hasher.update(run_id.as_str().as_bytes());
        hasher.update(b":");
        hasher.update(sequence.to_be_bytes());
        hasher.update(b":");
        hasher.update(superstep.as_u64().to_be_bytes());
        hasher.update(b":");
        hasher.update(prev_hash.as_bytes());
        hasher.update(b":");
        hasher.update(&payload_bytes);

        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            let _ = write!(&mut hex, "{byte:02x}");
        }
        Ok(hex)
    }
}

/// Verification report produced by `EventJournal::verify_chain`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalVerificationReport {
    pub run_id: RunId,
    pub verified_entries: usize,
    pub tip_sequence: u64,
    pub tip_hash: String,
    pub intact: bool,
    pub failure_reason: Option<String>,
}

/// Append-only event-sourced execution journal interface.
pub trait EventJournal: Send + Sync {
    fn append(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
        payload: JournalEventPayload,
    ) -> WorkflowResult<JournalEntry>;

    fn read_events(
        &self,
        run_id: &RunId,
        from_sequence_inclusive: u64,
    ) -> WorkflowResult<Vec<JournalEntry>>;

    fn lookup_side_effect(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
        node_id: &NodeId,
        effect_key: &str,
    ) -> WorkflowResult<Option<Value>>;

    fn verify_chain(&self, run_id: &RunId) -> WorkflowResult<JournalVerificationReport>;

    fn delete_run_events(&self, run_id: &RunId) -> WorkflowResult<usize>;
}

const JOURNAL_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS wf_event_journal (
    run_id         TEXT NOT NULL,
    sequence       INTEGER NOT NULL,
    superstep      INTEGER NOT NULL,
    prev_hash      TEXT NOT NULL,
    entry_hash     TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL,
    payload_json   TEXT NOT NULL,
    PRIMARY KEY (run_id, sequence)
);

CREATE INDEX IF NOT EXISTS idx_wf_journal_run_step
    ON wf_event_journal (run_id, superstep ASC, sequence ASC);
"#;

/// Durable SQLite-backed event-sourced journal enforcing monotonic sequences and SHA-256 hash chaining.
#[derive(Clone)]
pub struct SqliteEventJournal {
    conn: Arc<Mutex<Connection>>,
}

impl std::fmt::Debug for SqliteEventJournal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteEventJournal").finish_non_exhaustive()
    }
}

impl SqliteEventJournal {
    pub fn open_path(path: impl AsRef<Path>) -> WorkflowResult<Self> {
        let conn = Connection::open(path.as_ref())
            .map_err(|e| WorkflowError::persistence(format!("journal sqlite open failed: {e}")))?;
        Self::from_connection(conn)
    }

    pub fn open_in_memory() -> WorkflowResult<Self> {
        let conn = Connection::open_in_memory().map_err(|e| {
            WorkflowError::persistence(format!("journal sqlite in-memory open failed: {e}"))
        })?;
        Self::from_connection(conn)
    }

    pub fn from_connection(conn: Connection) -> WorkflowResult<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;",
        )
        .map_err(|e| WorkflowError::persistence(format!("journal pragma failed: {e}")))?;
        conn.execute_batch(JOURNAL_SCHEMA_SQL)
            .map_err(|e| WorkflowError::persistence(format!("journal schema failed: {e}")))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn lock_conn(&self) -> WorkflowResult<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| WorkflowError::persistence("sqlite journal mutex poisoned"))
    }
}

impl EventJournal for SqliteEventJournal {
    fn append(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
        payload: JournalEventPayload,
    ) -> WorkflowResult<JournalEntry> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction()
            .map_err(|e| WorkflowError::persistence(format!("journal tx begin failed: {e}")))?;

        let tail: Option<(i64, String)> = tx
            .query_row(
                r#"
                SELECT sequence, entry_hash
                FROM wf_event_journal
                WHERE run_id = ?1
                ORDER BY sequence DESC
                LIMIT 1
                "#,
                params![run_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| WorkflowError::persistence(format!("journal tail query failed: {e}")))?;

        let (next_seq, prev_hash) = match tail {
            Some((seq_i64, last_hash)) => (
                u64::try_from(seq_i64).unwrap_or(0).saturating_add(1),
                last_hash,
            ),
            None => (1, GENESIS_PREV_HASH.to_owned()),
        };

        let entry_hash =
            JournalEntry::compute_entry_hash(run_id, next_seq, superstep, &prev_hash, &payload)?;
        let recorded_at_ms = current_epoch_ms();
        let payload_json = serde_json::to_string(&payload)?;

        tx.execute(
            r#"
            INSERT INTO wf_event_journal (
                run_id, sequence, superstep, prev_hash, entry_hash, recorded_at_ms, payload_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            "#,
            params![
                run_id.as_str(),
                i64::try_from(next_seq).unwrap_or(i64::MAX),
                i64::try_from(superstep.as_u64()).unwrap_or(i64::MAX),
                prev_hash,
                entry_hash,
                i64::try_from(recorded_at_ms).unwrap_or(i64::MAX),
                payload_json,
            ],
        )
        .map_err(|e| WorkflowError::persistence(format!("journal insert failed: {e}")))?;

        tx.commit()
            .map_err(|e| WorkflowError::persistence(format!("journal tx commit failed: {e}")))?;

        Ok(JournalEntry {
            run_id: run_id.clone(),
            sequence: next_seq,
            superstep,
            prev_hash,
            entry_hash,
            recorded_at_ms,
            payload,
        })
    }

    fn read_events(
        &self,
        run_id: &RunId,
        from_sequence_inclusive: u64,
    ) -> WorkflowResult<Vec<JournalEntry>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                r#"
                SELECT sequence, superstep, prev_hash, entry_hash, recorded_at_ms, payload_json
                FROM wf_event_journal
                WHERE run_id = ?1 AND sequence >= ?2
                ORDER BY sequence ASC
                "#,
            )
            .map_err(|e| WorkflowError::persistence(format!("journal read prepare failed: {e}")))?;

        let from_i64 = i64::try_from(from_sequence_inclusive).unwrap_or(0);
        let rows = stmt
            .query_map(params![run_id.as_str(), from_i64], |row| {
                let seq_i64: i64 = row.get(0)?;
                let step_i64: i64 = row.get(1)?;
                let prev_hash: String = row.get(2)?;
                let entry_hash: String = row.get(3)?;
                let ts_i64: i64 = row.get(4)?;
                let payload_json: String = row.get(5)?;
                Ok((seq_i64, step_i64, prev_hash, entry_hash, ts_i64, payload_json))
            })
            .map_err(|e| WorkflowError::persistence(format!("journal read query failed: {e}")))?;

        let mut entries = Vec::new();
        for item in rows {
            let (seq_i64, step_i64, prev_hash, entry_hash, ts_i64, payload_json) = item
                .map_err(|e| WorkflowError::persistence(format!("journal row failed: {e}")))?;
            let payload: JournalEventPayload = serde_json::from_str(&payload_json)?;
            entries.push(JournalEntry {
                run_id: run_id.clone(),
                sequence: u64::try_from(seq_i64).unwrap_or(0),
                superstep: SuperstepIndex(u64::try_from(step_i64).unwrap_or(0)),
                prev_hash,
                entry_hash,
                recorded_at_ms: u64::try_from(ts_i64).unwrap_or(0),
                payload,
            });
        }
        Ok(entries)
    }

    fn lookup_side_effect(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
        node_id: &NodeId,
        effect_key: &str,
    ) -> WorkflowResult<Option<Value>> {
        let events = self.read_events(run_id, 1)?;
        for entry in events {
            if entry.superstep == superstep
                && let JournalEventPayload::SideEffectMemoized {
                    node_id: ref n,
                    effect_key: ref k,
                    ref output_value,
                    ..
                } = entry.payload
                && n == node_id
                && k == effect_key
            {
                return Ok(Some(output_value.clone()));
            }
        }
        Ok(None)
    }

    fn verify_chain(&self, run_id: &RunId) -> WorkflowResult<JournalVerificationReport> {
        let entries = self.read_events(run_id, 1)?;
        verify_entries_hash_chain(run_id, &entries)
    }

    fn delete_run_events(&self, run_id: &RunId) -> WorkflowResult<usize> {
        let conn = self.lock_conn()?;
        let count = conn
            .execute(
                "DELETE FROM wf_event_journal WHERE run_id = ?1",
                params![run_id.as_str()],
            )
            .map_err(|e| WorkflowError::persistence(format!("journal delete failed: {e}")))?;
        Ok(count)
    }
}

/// Pure-Rust cryptographic chain verifier shared by SQLite and in-memory journals.
pub fn verify_entries_hash_chain(
    run_id: &RunId,
    entries: &[JournalEntry],
) -> WorkflowResult<JournalVerificationReport> {
    let mut expected_seq = 1u64;
    let mut expected_prev = GENESIS_PREV_HASH.to_owned();

    for entry in entries {
        if entry.sequence != expected_seq {
            return Ok(JournalVerificationReport {
                run_id: run_id.clone(),
                verified_entries: usize::try_from(expected_seq.saturating_sub(1)).unwrap_or(0),
                tip_sequence: entry.sequence,
                tip_hash: entry.entry_hash.clone(),
                intact: false,
                failure_reason: Some(format!(
                    "sequence gap: expected {expected_seq}, got {}",
                    entry.sequence
                )),
            });
        }
        if entry.prev_hash != expected_prev {
            return Ok(JournalVerificationReport {
                run_id: run_id.clone(),
                verified_entries: usize::try_from(expected_seq.saturating_sub(1)).unwrap_or(0),
                tip_sequence: entry.sequence,
                tip_hash: entry.entry_hash.clone(),
                intact: false,
                failure_reason: Some(format!(
                    "broken prev_hash link at sequence {}: expected {}, got {}",
                    entry.sequence, expected_prev, entry.prev_hash
                )),
            });
        }
        let recomputed = JournalEntry::compute_entry_hash(
            run_id,
            entry.sequence,
            entry.superstep,
            &entry.prev_hash,
            &entry.payload,
        )?;
        if recomputed != entry.entry_hash {
            return Ok(JournalVerificationReport {
                run_id: run_id.clone(),
                verified_entries: usize::try_from(expected_seq.saturating_sub(1)).unwrap_or(0),
                tip_sequence: entry.sequence,
                tip_hash: entry.entry_hash.clone(),
                intact: false,
                failure_reason: Some(format!(
                    "tampered payload hash mismatch at sequence {}",
                    entry.sequence
                )),
            });
        }
        expected_prev.clone_from(&entry.entry_hash);
        expected_seq += 1;
    }

    Ok(JournalVerificationReport {
        run_id: run_id.clone(),
        verified_entries: entries.len(),
        tip_sequence: entries.last().map_or(0, |e| e.sequence),
        tip_hash: expected_prev,
        intact: true,
        failure_reason: None,
    })
}

/// Thread-safe in-memory `EventJournal` enforcing identical hash-chain invariants.
#[derive(Debug, Clone, Default)]
pub struct InMemoryEventJournal {
    logs: Arc<Mutex<BTreeMap<RunId, Vec<JournalEntry>>>>,
}

impl InMemoryEventJournal {
    pub fn new() -> Self {
        Self::default()
    }
}

impl EventJournal for InMemoryEventJournal {
    fn append(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
        payload: JournalEventPayload,
    ) -> WorkflowResult<JournalEntry> {
        let mut guard = self
            .logs
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory journal mutex poisoned"))?;
        let vec = guard.entry(run_id.clone()).or_default();
        let (next_seq, prev_hash) = match vec.last() {
            Some(last) => (last.sequence + 1, last.entry_hash.clone()),
            None => (1, GENESIS_PREV_HASH.to_owned()),
        };
        let entry_hash =
            JournalEntry::compute_entry_hash(run_id, next_seq, superstep, &prev_hash, &payload)?;
        let entry = JournalEntry {
            run_id: run_id.clone(),
            sequence: next_seq,
            superstep,
            prev_hash,
            entry_hash,
            recorded_at_ms: current_epoch_ms(),
            payload,
        };
        vec.push(entry.clone());
        Ok(entry)
    }

    fn read_events(
        &self,
        run_id: &RunId,
        from_sequence_inclusive: u64,
    ) -> WorkflowResult<Vec<JournalEntry>> {
        let guard = self
            .logs
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory journal mutex poisoned"))?;
        Ok(guard
            .get(run_id)
            .map(|v| {
                v.iter()
                    .filter(|e| e.sequence >= from_sequence_inclusive)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    fn lookup_side_effect(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
        node_id: &NodeId,
        effect_key: &str,
    ) -> WorkflowResult<Option<Value>> {
        let events = self.read_events(run_id, 1)?;
        for entry in events {
            if entry.superstep == superstep
                && let JournalEventPayload::SideEffectMemoized {
                    node_id: ref n,
                    effect_key: ref k,
                    ref output_value,
                    ..
                } = entry.payload
                && n == node_id
                && k == effect_key
            {
                return Ok(Some(output_value.clone()));
            }
        }
        Ok(None)
    }

    fn verify_chain(&self, run_id: &RunId) -> WorkflowResult<JournalVerificationReport> {
        let events = self.read_events(run_id, 1)?;
        verify_entries_hash_chain(run_id, &events)
    }

    fn delete_run_events(&self, run_id: &RunId) -> WorkflowResult<usize> {
        let mut guard = self
            .logs
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory journal mutex poisoned"))?;
        Ok(guard.remove(run_id).map_or(0, |v| v.len()))
    }
}

/// `SuperstepObserver` bridging Pregel BSP superstep events directly into an `EventJournal`.
pub struct JournalSuperstepObserver {
    journal: Arc<dyn EventJournal>,
}

impl JournalSuperstepObserver {
    pub fn new(journal: Arc<dyn EventJournal>) -> Self {
        Self { journal }
    }
}

#[async_trait]
impl SuperstepObserver for JournalSuperstepObserver {
    async fn on_run_started(
        &self,
        workflow_id: &WorkflowId,
        run_id: &RunId,
        initial_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        let existing = self.journal.read_events(run_id, 1)?;
        if existing.is_empty() {
            self.journal.append(
                run_id,
                initial_view.superstep(),
                JournalEventPayload::RunInitialized {
                    workflow_id: workflow_id.clone(),
                    initial_channels: initial_view.raw_channels().clone(),
                    initial_fingerprint: initial_view.fingerprint().clone(),
                },
            )?;
        }
        Ok(())
    }

    async fn on_superstep_started(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
        frontier: &[NodeId],
        state_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        self.journal.append(
            run_id,
            superstep,
            JournalEventPayload::SuperstepPlanned {
                frontier: frontier.to_vec(),
                input_fingerprint: state_view.fingerprint().clone(),
            },
        )?;
        Ok(())
    }

    async fn on_node_started(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
        node_id: &NodeId,
        attempt: u32,
    ) -> WorkflowResult<()> {
        self.journal.append(
            run_id,
            superstep,
            JournalEventPayload::NodeDispatched {
                node_id: node_id.clone(),
                attempt,
            },
        )?;
        Ok(())
    }

    async fn on_node_completed(
        &self,
        run_id: &RunId,
        metric: &NodeExecutionMetric,
    ) -> WorkflowResult<()> {
        self.journal.append(
            run_id,
            metric.superstep,
            JournalEventPayload::NodeCompleted {
                metric: metric.clone(),
            },
        )?;
        Ok(())
    }

    async fn on_superstep_committed(
        &self,
        run_id: &RunId,
        metrics: &SuperstepMetrics,
        diff: &StateDiff,
        _post_commit_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        self.journal.append(
            run_id,
            metrics.superstep,
            JournalEventPayload::SuperstepCommitted {
                diff: diff.clone(),
                next_frontier: metrics.next_frontier.clone(),
            },
        )?;
        Ok(())
    }

    async fn on_run_finished(
        &self,
        _workflow_id: &WorkflowId,
        run_id: &RunId,
        status: RunStatus,
        final_view: &GraphStateView,
        budget: &BudgetUsageSnapshot,
    ) -> WorkflowResult<()> {
        self.journal.append(
            run_id,
            final_view.superstep(),
            JournalEventPayload::RunTerminated {
                status,
                final_fingerprint: final_view.fingerprint().clone(),
                total_supersteps: budget.supersteps_executed,
            },
        )?;
        Ok(())
    }
}
