use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::plan_coordinator::PlannerSnapshot;
use crate::autonomy_loop::{AutonomyError, AutonomyResult};

/// Lease ownership and fencing token persisted in SQLite for crash-safe `/goal` worker coordination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHeartbeatLease {
    pub session_id: String,
    pub owner_worker_id: String,
    pub lease_epoch: u64,
    pub heartbeat_at_ms: u64,
    pub lease_expires_at_ms: u64,
}

impl SessionHeartbeatLease {
    pub fn is_expired_at(&self, now_ms: u64) -> bool {
        now_ms >= self.lease_expires_at_ms
    }
}

/// Receipt recorded in SQLite before/after executing a side-effectful step so crash recovery
/// never double-executes an already committed operator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdempotencyReceipt {
    pub session_id: String,
    pub idempotency_key: String,
    pub dag_node_id: String,
    pub status_label: String,
    pub output_payload_json: String,
    pub committed_at_ms: u64,
}

/// Persisted `/goal` checkpoint row linking a `PlannerSnapshot` to a supervisor phase and fencing epoch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckpointRecord {
    pub checkpoint_id: i64,
    pub session_id: String,
    pub lease_epoch: u64,
    pub phase_label: String,
    pub planner_snapshot: PlannerSnapshot,
    pub saved_at_ms: u64,
}

/// High-level metadata row summarizing a durable overnight `/goal` session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableSessionHeader {
    pub session_id: String,
    pub goal_id: String,
    pub phase_label: String,
    pub lease_epoch: u64,
    pub total_heartbeats: u64,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// WAL-mode SQLite persistence harness for multi-hour overnight `/goal` execution,
/// providing fenced lease heartbeats, crash takeover, idempotent step journaling, and state checkpoints.
#[derive(Debug, Clone)]
pub struct DurableCheckpointStore {
    conn: Arc<Mutex<Connection>>,
    pub default_lease_ttl_ms: u64,
    pub max_retained_checkpoints_per_session: usize,
}

impl DurableCheckpointStore {
    /// Opens or creates a file-backed WAL SQLite database at `db_path`.
    pub fn open_path(db_path: &Path, default_lease_ttl_ms: u64) -> AutonomyResult<Self> {
        let conn = Connection::open(db_path)
            .map_err(|e| AutonomyError::Persistence(format!("open sqlite {}: {e}", db_path.display())))?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            default_lease_ttl_ms: default_lease_ttl_ms.max(1_000),
            max_retained_checkpoints_per_session: 16,
        };
        store.init_schema()?;
        Ok(store)
    }

    /// Creates an isolated in-memory SQLite database (ideal for unit tests and ephemeral dry-runs).
    pub fn open_in_memory(default_lease_ttl_ms: u64) -> AutonomyResult<Self> {
        let conn = Connection::open_in_memory()
            .map_err(|e| AutonomyError::Persistence(format!("open in-memory sqlite: {e}")))?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            default_lease_ttl_ms: default_lease_ttl_ms.max(1_000),
            max_retained_checkpoints_per_session: 16,
        };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> AutonomyResult<()> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| AutonomyError::Persistence("sqlite mutex poisoned".to_string()))?;
        guard
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA foreign_keys = ON;

                 CREATE TABLE IF NOT EXISTS goal_sessions (
                     session_id TEXT PRIMARY KEY,
                     goal_id TEXT NOT NULL,
                     phase_label TEXT NOT NULL,
                     lease_epoch INTEGER NOT NULL DEFAULT 0,
                     total_heartbeats INTEGER NOT NULL DEFAULT 0,
                     created_at_ms INTEGER NOT NULL,
                     updated_at_ms INTEGER NOT NULL
                 );

                 CREATE TABLE IF NOT EXISTS session_leases (
                     session_id TEXT PRIMARY KEY,
                     owner_worker_id TEXT NOT NULL,
                     lease_epoch INTEGER NOT NULL,
                     heartbeat_at_ms INTEGER NOT NULL,
                     lease_expires_at_ms INTEGER NOT NULL,
                     FOREIGN KEY(session_id) REFERENCES goal_sessions(session_id) ON DELETE CASCADE
                 );

                 CREATE TABLE IF NOT EXISTS step_idempotency_journal (
                     session_id TEXT NOT NULL,
                     idempotency_key TEXT NOT NULL,
                     dag_node_id TEXT NOT NULL,
                     status_label TEXT NOT NULL,
                     output_payload_json TEXT NOT NULL,
                     committed_at_ms INTEGER NOT NULL,
                     PRIMARY KEY(session_id, idempotency_key)
                 );

                 CREATE TABLE IF NOT EXISTS state_checkpoints (
                     checkpoint_id INTEGER PRIMARY KEY AUTOINCREMENT,
                     session_id TEXT NOT NULL,
                     lease_epoch INTEGER NOT NULL,
                     phase_label TEXT NOT NULL,
                     snapshot_json TEXT NOT NULL,
                     saved_at_ms INTEGER NOT NULL
                 );

                 CREATE INDEX IF NOT EXISTS idx_checkpoints_session
                     ON state_checkpoints(session_id, checkpoint_id DESC);",
            )
            .map_err(|e| AutonomyError::Persistence(format!("init sqlite schema: {e}")))?;
        Ok(())
    }

    /// Registers or updates the header row for `session_id` and acquires (or takes over if expired)
    /// an exclusive fenced heartbeat lease for `worker_id`.
    pub fn acquire_or_takeover_lease(
        &self,
        session_id: &str,
        goal_id: &str,
        worker_id: &str,
        phase_label: &str,
        now_ms: u64,
    ) -> AutonomyResult<SessionHeartbeatLease> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| AutonomyError::Persistence("sqlite mutex poisoned".to_string()))?;
        let tx = guard
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| AutonomyError::Persistence(format!("begin immediate tx: {e}")))?;

        tx.execute(
            "INSERT INTO goal_sessions (
                 session_id, goal_id, phase_label, lease_epoch, total_heartbeats, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, 0, 0, ?4, ?4)
             ON CONFLICT(session_id) DO UPDATE SET
                 updated_at_ms = excluded.updated_at_ms",
            params![session_id, goal_id, phase_label, now_ms as i64],
        )
        .map_err(|e| AutonomyError::Persistence(format!("upsert goal_session: {e}")))?;

        let existing: Option<(String, i64, i64)> = tx
            .query_row(
                "SELECT owner_worker_id, lease_epoch, lease_expires_at_ms
                 FROM session_leases WHERE session_id = ?1",
                params![session_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|e| AutonomyError::Persistence(format!("query session_lease: {e}")))?;

        let next_epoch = match existing {
            Some((cur_owner, cur_epoch, expires_ms)) => {
                if cur_owner != worker_id && (now_ms as i64) < expires_ms {
                    return Err(AutonomyError::ContractFailed {
                        target: session_id.to_string(),
                        details: format!(
                            "session lease actively held by `{cur_owner}` until {expires_ms} (now {now_ms})"
                        ),
                    });
                }
                if cur_owner == worker_id {
                    cur_epoch.max(1) as u64
                } else {
                    (cur_epoch + 1) as u64
                }
            }
            None => 1,
        };

        let expires_at = now_ms.saturating_add(self.default_lease_ttl_ms);
        tx.execute(
            "INSERT INTO session_leases (
                 session_id, owner_worker_id, lease_epoch, heartbeat_at_ms, lease_expires_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(session_id) DO UPDATE SET
                 owner_worker_id = excluded.owner_worker_id,
                 lease_epoch = excluded.lease_epoch,
                 heartbeat_at_ms = excluded.heartbeat_at_ms,
                 lease_expires_at_ms = excluded.lease_expires_at_ms",
            params![
                session_id,
                worker_id,
                next_epoch as i64,
                now_ms as i64,
                expires_at as i64
            ],
        )
        .map_err(|e| AutonomyError::Persistence(format!("upsert lease: {e}")))?;

        tx.execute(
            "UPDATE goal_sessions
             SET lease_epoch = ?2, phase_label = ?3, total_heartbeats = total_heartbeats + 1, updated_at_ms = ?4
             WHERE session_id = ?1",
            params![session_id, next_epoch as i64, phase_label, now_ms as i64],
        )
        .map_err(|e| AutonomyError::Persistence(format!("update session epoch: {e}")))?;

        tx.commit()
            .map_err(|e| AutonomyError::Persistence(format!("commit lease tx: {e}")))?;

        Ok(SessionHeartbeatLease {
            session_id: session_id.to_string(),
            owner_worker_id: worker_id.to_string(),
            lease_epoch: next_epoch,
            heartbeat_at_ms: now_ms,
            lease_expires_at_ms: expires_at,
        })
    }

    /// Renews an active fenced heartbeat lease, rejecting stale workers whose `lease_epoch` was superseded.
    pub fn renew_heartbeat(
        &self,
        lease: &SessionHeartbeatLease,
        phase_label: &str,
        now_ms: u64,
    ) -> AutonomyResult<SessionHeartbeatLease> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| AutonomyError::Persistence("sqlite mutex poisoned".to_string()))?;
        let tx = guard
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| AutonomyError::Persistence(format!("begin heartbeat tx: {e}")))?;

        let expires_at = now_ms.saturating_add(self.default_lease_ttl_ms);
        let updated = tx
            .execute(
                "UPDATE session_leases
                 SET heartbeat_at_ms = ?4, lease_expires_at_ms = ?5
                 WHERE session_id = ?1 AND owner_worker_id = ?2 AND lease_epoch = ?3",
                params![
                    lease.session_id,
                    lease.owner_worker_id,
                    lease.lease_epoch as i64,
                    now_ms as i64,
                    expires_at as i64
                ],
            )
            .map_err(|e| AutonomyError::Persistence(format!("renew lease row: {e}")))?;

        if updated == 0 {
            return Err(AutonomyError::ContractFailed {
                target: lease.session_id.clone(),
                details: format!(
                    "fencing failure: worker `{}` epoch {} lost lease ownership",
                    lease.owner_worker_id, lease.lease_epoch
                ),
            });
        }

        tx.execute(
            "UPDATE goal_sessions
             SET phase_label = ?2, total_heartbeats = total_heartbeats + 1, updated_at_ms = ?3
             WHERE session_id = ?1",
            params![lease.session_id, phase_label, now_ms as i64],
        )
        .map_err(|e| AutonomyError::Persistence(format!("bump heartbeat counter: {e}")))?;

        tx.commit()
            .map_err(|e| AutonomyError::Persistence(format!("commit heartbeat: {e}")))?;

        Ok(SessionHeartbeatLease {
            session_id: lease.session_id.clone(),
            owner_worker_id: lease.owner_worker_id.clone(),
            lease_epoch: lease.lease_epoch,
            heartbeat_at_ms: now_ms,
            lease_expires_at_ms: expires_at,
        })
    }

    /// Checks whether a side-effectful step with `idempotency_key` already committed before a crash.
    pub fn lookup_idempotency_receipt(
        &self,
        session_id: &str,
        idempotency_key: &str,
    ) -> AutonomyResult<Option<IdempotencyReceipt>> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| AutonomyError::Persistence("sqlite mutex poisoned".to_string()))?;
        let row = guard
            .query_row(
                "SELECT dag_node_id, status_label, output_payload_json, committed_at_ms
                 FROM step_idempotency_journal
                 WHERE session_id = ?1 AND idempotency_key = ?2",
                params![session_id, idempotency_key],
                |r| {
                    Ok(IdempotencyReceipt {
                        session_id: session_id.to_string(),
                        idempotency_key: idempotency_key.to_string(),
                        dag_node_id: r.get(0)?,
                        status_label: r.get(1)?,
                        output_payload_json: r.get(2)?,
                        committed_at_ms: r.get::<_, i64>(3)? as u64,
                    })
                },
            )
            .optional()
            .map_err(|e| AutonomyError::Persistence(format!("query idempotency receipt: {e}")))?;
        Ok(row)
    }

    /// Commits an idempotent step execution receipt into SQLite.
    pub fn record_idempotent_step(&self, receipt: &IdempotencyReceipt) -> AutonomyResult<()> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| AutonomyError::Persistence("sqlite mutex poisoned".to_string()))?;
        guard
            .execute(
                "INSERT INTO step_idempotency_journal (
                     session_id, idempotency_key, dag_node_id, status_label, output_payload_json, committed_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(session_id, idempotency_key) DO UPDATE SET
                     status_label = excluded.status_label,
                     output_payload_json = excluded.output_payload_json,
                     committed_at_ms = excluded.committed_at_ms",
                params![
                    receipt.session_id,
                    receipt.idempotency_key,
                    receipt.dag_node_id,
                    receipt.status_label,
                    receipt.output_payload_json,
                    receipt.committed_at_ms as i64
                ],
            )
            .map_err(|e| AutonomyError::Persistence(format!("record idempotent step: {e}")))?;
        Ok(())
    }

    /// Saves a serialized `PlannerSnapshot` checkpoint under the active fenced `lease`, pruning old rows.
    pub fn save_checkpoint(
        &self,
        lease: &SessionHeartbeatLease,
        phase_label: &str,
        snapshot: &PlannerSnapshot,
        now_ms: u64,
    ) -> AutonomyResult<i64> {
        let payload = serde_json::to_string(snapshot)
            .map_err(|e| AutonomyError::Persistence(format!("encode PlannerSnapshot JSON: {e}")))?;

        let mut guard = self
            .conn
            .lock()
            .map_err(|_| AutonomyError::Persistence("sqlite mutex poisoned".to_string()))?;
        let tx = guard
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| AutonomyError::Persistence(format!("begin checkpoint tx: {e}")))?;

        // Verify fencing epoch before writing checkpoint.
        let active_epoch: Option<i64> = tx
            .query_row(
                "SELECT lease_epoch FROM session_leases WHERE session_id = ?1 AND owner_worker_id = ?2",
                params![lease.session_id, lease.owner_worker_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| AutonomyError::Persistence(format!("verify lease for checkpoint: {e}")))?;

        if active_epoch != Some(lease.lease_epoch as i64) {
            return Err(AutonomyError::ContractFailed {
                target: lease.session_id.clone(),
                details: "fencing epoch mismatch while saving checkpoint".to_string(),
            });
        }

        tx.execute(
            "INSERT INTO state_checkpoints (session_id, lease_epoch, phase_label, snapshot_json, saved_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                lease.session_id,
                lease.lease_epoch as i64,
                phase_label,
                payload,
                now_ms as i64
            ],
        )
        .map_err(|e| AutonomyError::Persistence(format!("insert state_checkpoint: {e}")))?;

        let cp_id = tx.last_insert_rowid();

        tx.execute(
            "DELETE FROM state_checkpoints
             WHERE session_id = ?1
               AND checkpoint_id NOT IN (
                   SELECT checkpoint_id FROM state_checkpoints
                   WHERE session_id = ?1
                   ORDER BY checkpoint_id DESC
                   LIMIT ?2
               )",
            params![
                lease.session_id,
                self.max_retained_checkpoints_per_session.max(1) as i64
            ],
        )
        .map_err(|e| AutonomyError::Persistence(format!("prune old checkpoints: {e}")))?;

        tx.execute(
            "UPDATE goal_sessions SET phase_label = ?2, updated_at_ms = ?3 WHERE session_id = ?1",
            params![lease.session_id, phase_label, now_ms as i64],
        )
        .map_err(|e| AutonomyError::Persistence(format!("sync session phase on checkpoint: {e}")))?;

        tx.commit()
            .map_err(|e| AutonomyError::Persistence(format!("commit checkpoint tx: {e}")))?;
        Ok(cp_id)
    }

    /// Loads the most recent durable `CheckpointRecord` for `session_id`, if any exists.
    pub fn load_latest_checkpoint(
        &self,
        session_id: &str,
    ) -> AutonomyResult<Option<CheckpointRecord>> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| AutonomyError::Persistence("sqlite mutex poisoned".to_string()))?;

        let raw: Option<(i64, i64, String, String, i64)> = guard
            .query_row(
                "SELECT checkpoint_id, lease_epoch, phase_label, snapshot_json, saved_at_ms
                 FROM state_checkpoints
                 WHERE session_id = ?1
                 ORDER BY checkpoint_id DESC
                 LIMIT 1",
                params![session_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(|e| AutonomyError::Persistence(format!("load latest checkpoint: {e}")))?;

        let Some((cp_id, epoch, phase, json_str, saved_ms)) = raw else {
            return Ok(None);
        };
        let snap: PlannerSnapshot = serde_json::from_str(&json_str).map_err(|e| {
            AutonomyError::Persistence(format!("decode PlannerSnapshot JSON: {e}"))
        })?;

        Ok(Some(CheckpointRecord {
            checkpoint_id: cp_id,
            session_id: session_id.to_string(),
            lease_epoch: epoch as u64,
            phase_label: phase,
            planner_snapshot: snap,
            saved_at_ms: saved_ms as u64,
        }))
    }

    /// Queries durable session header metadata.
    pub fn load_session_header(
        &self,
        session_id: &str,
    ) -> AutonomyResult<Option<DurableSessionHeader>> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| AutonomyError::Persistence("sqlite mutex poisoned".to_string()))?;
        guard
            .query_row(
                "SELECT goal_id, phase_label, lease_epoch, total_heartbeats, created_at_ms, updated_at_ms
                 FROM goal_sessions WHERE session_id = ?1",
                params![session_id],
                |r| {
                    Ok(DurableSessionHeader {
                        session_id: session_id.to_string(),
                        goal_id: r.get(0)?,
                        phase_label: r.get(1)?,
                        lease_epoch: r.get::<_, i64>(2)? as u64,
                        total_heartbeats: r.get::<_, i64>(3)? as u64,
                        created_at_ms: r.get::<_, i64>(4)? as u64,
                        updated_at_ms: r.get::<_, i64>(5)? as u64,
                    })
                },
            )
            .optional()
            .map_err(|e| AutonomyError::Persistence(format!("load session header: {e}")))
    }
}
