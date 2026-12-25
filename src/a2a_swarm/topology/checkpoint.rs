//! Durable Swarm Topology Checkpointer (`SwarmCheckpointStore`) — SQLite & In-Memory Snapshot
//! Persistence, Parent-Linked Time-Travel State Forking, and Step-Level Execution Replay Journals
//! for `HandoffRouter`, `GroupChatManager`, and `BlackboardWorkspace`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::a2a_swarm::error::{A2aError, A2aResult, epoch_ms_now};
use crate::a2a_swarm::message::Message;
use crate::a2a_swarm::topology::blackboard::{
    BlackboardEntry, BlackboardWorkspace, BlackboardWrite, FactPattern,
};
use crate::a2a_swarm::topology::group_chat::GroupChatUtterance;
use crate::a2a_swarm::topology::handoff::ContextVariables;
use crate::a2a_swarm::topology::{AgentId, ExecutionStepTrace};

/// Domain payload captured inside a [`TopologyCheckpoint`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "topology_kind", rename_all = "snake_case")]
pub enum TopologyStatePayload {
    /// Resumable state of a [`HandoffRouter`](crate::a2a_swarm::topology::handoff::HandoffRouter) chain.
    Handoff {
        /// Active agent scheduled to execute next.
        active_agent_id: AgentId,
        /// Full conversation transcript up to this checkpoint.
        transcript: Vec<Message>,
        /// Hops completed so far.
        completed_hops: usize,
    },
    /// Resumable state of a [`GroupChatManager`](crate::a2a_swarm::topology::group_chat::GroupChatManager) session.
    GroupChat {
        /// Attributed utterances emitted up to this checkpoint.
        utterances: Vec<GroupChatUtterance>,
        /// Round-robin cursor position.
        round_cursor: usize,
        /// Cumulative per-speaker turn counts.
        speaker_turn_counts: BTreeMap<AgentId, usize>,
    },
    /// Full state dump of a [`BlackboardWorkspace`].
    Blackboard {
        /// Materialized entries across all knowledge spaces.
        entries: Vec<BlackboardEntry>,
    },
}

/// Immutable, parent-linked checkpoint snapshot supporting time-travel branching and replay.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopologyCheckpoint {
    /// Unique checkpoint UUID.
    pub checkpoint_id: String,
    /// Logical session / thread identifier grouping sequential checkpoints.
    pub session_id: String,
    /// Optional parent `checkpoint_id` from which this state evolved or forked.
    pub parent_checkpoint_id: Option<String>,
    /// Monotonic zero-based step number along this branch.
    pub step_number: u64,
    /// Human-readable label or milestone tag (e.g., `"after-triage"`, `"round-3"`).
    pub label: String,
    /// Shared [`ContextVariables`] at the checkpoint boundary.
    pub context: ContextVariables,
    /// Topology-specific state payload.
    pub payload: TopologyStatePayload,
    /// Execution trace entries accumulated up to this step.
    pub traces: Vec<ExecutionStepTrace>,
    /// Creation timestamp in UNIX epoch milliseconds.
    pub created_at_ms: i64,
}

impl TopologyCheckpoint {
    /// Captures the entire state of a [`BlackboardWorkspace`] into a new [`TopologyCheckpoint`].
    pub fn from_blackboard(
        session_id: impl Into<String>,
        parent_checkpoint_id: Option<String>,
        step_number: u64,
        label: impl Into<String>,
        board: &BlackboardWorkspace,
        context: ContextVariables,
    ) -> A2aResult<Self> {
        let entries = board.query(&FactPattern::default())?;
        Ok(Self {
            checkpoint_id: Uuid::new_v4().to_string(),
            session_id: session_id.into(),
            parent_checkpoint_id,
            step_number,
            label: label.into(),
            context,
            payload: TopologyStatePayload::Blackboard { entries },
            traces: Vec::new(),
            created_at_ms: epoch_ms_now(),
        })
    }

    /// Rehydrates a fresh [`BlackboardWorkspace`] from a `TopologyStatePayload::Blackboard` checkpoint.
    pub fn restore_blackboard(&self) -> A2aResult<BlackboardWorkspace> {
        let TopologyStatePayload::Blackboard { entries } = &self.payload else {
            return Err(A2aError::Orchestration(format!(
                "checkpoint `{}` does not hold a Blackboard payload",
                self.checkpoint_id
            )));
        };
        let board = BlackboardWorkspace::new();
        for entry in entries {
            board.write(
                BlackboardWrite::upsert(
                    entry.space.clone(),
                    entry.key.clone(),
                    entry.value.clone(),
                    entry.author.clone(),
                    entry.confidence,
                )
                .with_provenance(entry.derived_from.clone())
                .with_tags(entry.tags.iter().cloned()),
            )?;
        }
        Ok(board)
    }

    /// Creates a time-travel forked checkpoint under `new_session_id` with `self.checkpoint_id`
    /// recorded as `parent_checkpoint_id` and `context_patch` merged into `context`.
    pub fn fork_session(
        &self,
        new_session_id: impl Into<String>,
        fork_label: impl Into<String>,
        context_patch: &ContextVariables,
    ) -> Self {
        let mut forked_ctx = self.context.clone();
        forked_ctx.merge_from(context_patch);
        Self {
            checkpoint_id: Uuid::new_v4().to_string(),
            session_id: new_session_id.into(),
            parent_checkpoint_id: Some(self.checkpoint_id.clone()),
            step_number: self.step_number + 1,
            label: fork_label.into(),
            context: forked_ctx,
            payload: self.payload.clone(),
            traces: self.traces.clone(),
            created_at_ms: epoch_ms_now(),
        }
    }
}

/// Summary header returned when listing checkpoints along a session timeline without deserializing
/// large payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointHeader {
    /// Checkpoint UUID.
    pub checkpoint_id: String,
    /// Session / branch ID.
    pub session_id: String,
    /// Parent checkpoint UUID if derived/forked.
    pub parent_checkpoint_id: Option<String>,
    /// Monotonic step number.
    pub step_number: u64,
    /// Milestone label.
    pub label: String,
    /// Creation timestamp (epoch ms).
    pub created_at_ms: i64,
}

/// SQLite-backed durable checkpoint store supporting linear resume, timeline inspection,
/// ancestor lineage traversal, and time-travel branch forking.
#[derive(Debug, Clone)]
pub struct SwarmCheckpointStore {
    conn: Arc<Mutex<Connection>>,
}

impl SwarmCheckpointStore {
    /// Opens (or creates) a persistent SQLite checkpoint store on disk.
    pub fn open(path: impl AsRef<Path>) -> A2aResult<Self> {
        let conn = Connection::open(path)?;
        Self::init_conn(conn)
    }

    /// Opens an isolated in-memory SQLite checkpoint store.
    pub fn open_in_memory() -> A2aResult<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init_conn(conn)
    }

    fn init_conn(conn: Connection) -> A2aResult<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS swarm_topology_checkpoints (
                 checkpoint_id TEXT PRIMARY KEY,
                 session_id TEXT NOT NULL,
                 parent_checkpoint_id TEXT,
                 step_number INTEGER NOT NULL,
                 label TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 snapshot_json TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_swarm_ckpt_session
                 ON swarm_topology_checkpoints(session_id, step_number DESC, created_at_ms DESC);",
        )?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Persists a [`TopologyCheckpoint`] snapshot.
    pub fn save(&self, checkpoint: &TopologyCheckpoint) -> A2aResult<()> {
        if checkpoint.checkpoint_id.trim().is_empty() || checkpoint.session_id.trim().is_empty() {
            return Err(A2aError::Storage(
                "checkpoint_id and session_id must not be empty".to_owned(),
            ));
        }
        let json = serde_json::to_string(checkpoint)?;
        let step_i64 = i64::try_from(checkpoint.step_number).unwrap_or(i64::MAX);
        let guard = self
            .conn
            .lock()
            .map_err(|_| A2aError::Storage("checkpoint sqlite mutex poisoned".to_owned()))?;
        guard.execute(
            "INSERT INTO swarm_topology_checkpoints
                (checkpoint_id, session_id, parent_checkpoint_id, step_number, label, created_at_ms, snapshot_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(checkpoint_id) DO UPDATE SET
                 label = excluded.label,
                 snapshot_json = excluded.snapshot_json",
            params![
                checkpoint.checkpoint_id,
                checkpoint.session_id,
                checkpoint.parent_checkpoint_id,
                step_i64,
                checkpoint.label,
                checkpoint.created_at_ms,
                json
            ],
        )?;
        Ok(())
    }

    /// Loads a specific [`TopologyCheckpoint`] by `checkpoint_id`.
    pub fn load(&self, checkpoint_id: &str) -> A2aResult<Option<TopologyCheckpoint>> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| A2aError::Storage("checkpoint sqlite mutex poisoned".to_owned()))?;
        let raw: Option<String> = guard
            .query_row(
                "SELECT snapshot_json FROM swarm_topology_checkpoints WHERE checkpoint_id = ?1",
                params![checkpoint_id],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    /// Loads the latest (highest `step_number`) checkpoint saved for `session_id`.
    pub fn latest_for_session(&self, session_id: &str) -> A2aResult<Option<TopologyCheckpoint>> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| A2aError::Storage("checkpoint sqlite mutex poisoned".to_owned()))?;
        let raw: Option<String> = guard
            .query_row(
                "SELECT snapshot_json FROM swarm_topology_checkpoints
                 WHERE session_id = ?1
                 ORDER BY step_number DESC, created_at_ms DESC
                 LIMIT 1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    /// Lists lightweight [`CheckpointHeader`]s for `session_id` ordered chronologically (`step_number ASC`).
    pub fn list_session_timeline(&self, session_id: &str) -> A2aResult<Vec<CheckpointHeader>> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| A2aError::Storage("checkpoint sqlite mutex poisoned".to_owned()))?;
        let mut stmt = guard.prepare(
            "SELECT checkpoint_id, session_id, parent_checkpoint_id, step_number, label, created_at_ms
             FROM swarm_topology_checkpoints
             WHERE session_id = ?1
             ORDER BY step_number ASC, created_at_ms ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            let step_raw: i64 = row.get(3)?;
            Ok(CheckpointHeader {
                checkpoint_id: row.get(0)?,
                session_id: row.get(1)?,
                parent_checkpoint_id: row.get(2)?,
                step_number: u64::try_from(step_raw.max(0)).unwrap_or(0),
                label: row.get(4)?,
                created_at_ms: row.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Forks an existing checkpoint `source_checkpoint_id` into `new_session_id` with
    /// `context_patch`, saves the newly created branch checkpoint, and returns it.
    pub fn fork_from(
        &self,
        source_checkpoint_id: &str,
        new_session_id: impl Into<String>,
        fork_label: impl Into<String>,
        context_patch: &ContextVariables,
    ) -> A2aResult<TopologyCheckpoint> {
        let base = self.load(source_checkpoint_id)?.ok_or_else(|| {
            A2aError::Orchestration(format!(
                "cannot fork unknown checkpoint `{source_checkpoint_id}`"
            ))
        })?;
        let forked = base.fork_session(new_session_id, fork_label, context_patch);
        self.save(&forked)?;
        Ok(forked)
    }

    /// Walks `parent_checkpoint_id` pointers backward from `leaf_checkpoint_id` to reconstruct
    /// the full causal ancestor chain (ordered root -> leaf), even across forked `session_id`s.
    pub fn lineage_chain(&self, leaf_checkpoint_id: &str) -> A2aResult<Vec<CheckpointHeader>> {
        let mut chain = Vec::new();
        let mut cursor = Some(leaf_checkpoint_id.to_owned());
        let mut guard_hops = 0_usize;

        while let Some(cid) = cursor {
            if guard_hops > 1_024 {
                return Err(A2aError::Storage(
                    "checkpoint parent lineage exceeded 1024 hops (cycle suspected)".to_owned(),
                ));
            }
            guard_hops += 1;
            let Some(ckpt) = self.load(&cid)? else {
                break;
            };
            cursor = ckpt.parent_checkpoint_id.clone();
            chain.push(CheckpointHeader {
                checkpoint_id: ckpt.checkpoint_id,
                session_id: ckpt.session_id,
                parent_checkpoint_id: ckpt.parent_checkpoint_id,
                step_number: ckpt.step_number,
                label: ckpt.label,
                created_at_ms: ckpt.created_at_ms,
            });
        }

        chain.reverse();
        Ok(chain)
    }
}
