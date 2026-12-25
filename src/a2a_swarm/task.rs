//! A2A `Task` lifecycle state machine (`submitted`, `working`, `input-required`, `completed`,
//! `canceled`, `failed`, `rejected`, `auth-required`), transition audit history, and pluggable
//! in-memory + SQLite persistence stores.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::a2a_swarm::error::{A2aError, A2aResult, epoch_ms_now, iso8601_now};
use crate::a2a_swarm::message::{Artifact, ArtifactAssembler, Message};

/// Lifecycle state of an A2A task per the Google Agent2Agent specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TaskState {
    /// Task received and queued, awaiting execution (`"submitted"`).
    #[serde(rename = "submitted")]
    Submitted,
    /// Agent is actively processing the task (`"working"`).
    #[serde(rename = "working")]
    Working,
    /// Agent paused and requires additional user/caller input (`"input-required"`).
    #[serde(rename = "input-required")]
    InputRequired,
    /// Agent paused awaiting upgraded credentials or OAuth step-up (`"auth-required"`).
    #[serde(rename = "auth-required")]
    AuthRequired,
    /// Task finished successfully (`"completed"`).
    #[serde(rename = "completed")]
    Completed,
    /// Task was canceled before completion (`"canceled"`).
    #[serde(rename = "canceled")]
    Canceled,
    /// Task execution terminated with an unrecoverable error (`"failed"`).
    #[serde(rename = "failed")]
    Failed,
    /// Agent declined to execute the task at admission (`"rejected"`).
    #[serde(rename = "rejected")]
    Rejected,
}

impl TaskState {
    /// Wire kebab-case identifier defined by the Google A2A specification.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Submitted => "submitted",
            Self::Working => "working",
            Self::InputRequired => "input-required",
            Self::AuthRequired => "auth-required",
            Self::Completed => "completed",
            Self::Canceled => "canceled",
            Self::Failed => "failed",
            Self::Rejected => "rejected",
        }
    }

    /// Parses a wire state string into a [`TaskState`].
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "submitted" => Some(Self::Submitted),
            "working" => Some(Self::Working),
            "input-required" => Some(Self::InputRequired),
            "auth-required" => Some(Self::AuthRequired),
            "completed" => Some(Self::Completed),
            "canceled" => Some(Self::Canceled),
            "failed" => Some(Self::Failed),
            "rejected" => Some(Self::Rejected),
            _ => None,
        }
    }

    /// Returns `true` if no further state transitions are permitted (`completed`, `canceled`,
    /// `failed`, `rejected`).
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Canceled | Self::Failed | Self::Rejected
        )
    }

    /// Returns `true` if the task is paused awaiting caller follow-up (`input-required`, `auth-required`).
    pub const fn is_interrupted(self) -> bool {
        matches!(self, Self::InputRequired | Self::AuthRequired)
    }

    /// Returns `true` if `tasks/cancel` may legally transition this state to `Canceled`.
    pub const fn is_cancelable(self) -> bool {
        !self.is_terminal()
    }

    /// Checks whether transitioning from `self` to `next` obeys the A2A finite state machine.
    pub const fn can_transition_to(self, next: Self) -> bool {
        match self {
            Self::Submitted => matches!(
                next,
                Self::Working
                    | Self::InputRequired
                    | Self::AuthRequired
                    | Self::Completed
                    | Self::Canceled
                    | Self::Failed
                    | Self::Rejected
            ),
            Self::Working => matches!(
                next,
                Self::Working
                    | Self::InputRequired
                    | Self::AuthRequired
                    | Self::Completed
                    | Self::Canceled
                    | Self::Failed
            ),
            Self::InputRequired | Self::AuthRequired => matches!(
                next,
                Self::Working | Self::Canceled | Self::Failed | Self::Completed
            ),
            Self::Completed | Self::Canceled | Self::Failed | Self::Rejected => false,
        }
    }
}

impl fmt::Display for TaskState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Snapshot of a task's current state, optional status message, and ISO-8601 timestamp.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatus {
    /// Current lifecycle state.
    pub state: TaskState,
    /// Optional explanatory agent message (e.g., clarification prompt on `input-required`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    /// RFC 3339 / ISO-8601 timestamp when this status took effect.
    pub timestamp: String,
}

impl TaskStatus {
    /// Creates a new [`TaskStatus`] stamped with the current UTC time.
    pub fn new(state: TaskState, message: Option<Message>) -> Self {
        Self {
            state,
            message,
            timestamp: iso8601_now(),
        }
    }
}

/// Immutable audit log entry recorded whenever a task changes state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateTransitionRecord {
    /// Prior state (`None` for initial creation in `Submitted`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<TaskState>,
    /// New state entered.
    pub to: TaskState,
    /// ISO-8601 timestamp of the transition.
    pub timestamp: String,
    /// Monotonic epoch milliseconds for ordering.
    pub timestamp_ms: i64,
    /// Optional reason or status summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Core Google A2A `Task` resource representing a stateful unit of delegated work.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    /// Unique task identifier.
    pub id: String,
    /// Session / conversation context grouping related tasks across turns.
    pub context_id: String,
    /// Current task status.
    pub status: TaskStatus,
    /// Chronological transcript of messages exchanged within this task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<Message>,
    /// Deliverable artifacts materialized by the task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<Artifact>,
    /// Full audit trail of state transitions (included when `stateTransitionHistory` is enabled).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub state_transition_history: Vec<StateTransitionRecord>,
    /// Optional task-scoped metadata bag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

impl Task {
    /// Creates a newly `Submitted` task seeded with an initial caller [`Message`].
    pub fn new_submitted(
        id: Option<String>,
        context_id: Option<String>,
        mut initial_message: Message,
        metadata: Option<Map<String, Value>>,
    ) -> Self {
        let task_id = id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let ctx_id = context_id
            .or_else(|| initial_message.context_id.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| Uuid::new_v4().to_string());

        initial_message.task_id = Some(task_id.clone());
        initial_message.context_id = Some(ctx_id.clone());

        let status = TaskStatus::new(TaskState::Submitted, None);
        let initial_transition = StateTransitionRecord {
            from: None,
            to: TaskState::Submitted,
            timestamp: status.timestamp.clone(),
            timestamp_ms: epoch_ms_now(),
            reason: Some("task submitted".to_owned()),
        };

        Self {
            id: task_id,
            context_id: ctx_id,
            status,
            history: vec![initial_message],
            artifacts: Vec::new(),
            state_transition_history: vec![initial_transition],
            metadata,
        }
    }

    /// Projects a view of this task respecting the client's requested `history_length` cap
    /// and the agent's `include_transition_history` capability flag.
    pub fn projected_view(
        &self,
        history_length: Option<usize>,
        include_transition_history: bool,
    ) -> Self {
        let mut cloned = self.clone();
        if let Some(limit) = history_length {
            if limit == 0 {
                cloned.history.clear();
            } else if cloned.history.len() > limit {
                let start = cloned.history.len() - limit;
                cloned.history = cloned.history.split_off(start);
            }
        }
        if !include_transition_history {
            cloned.state_transition_history.clear();
        }
        cloned
    }
}

/// Enforces legal state transitions, message history appending, and incremental artifact assembly
/// on a single [`Task`].
#[derive(Debug, Clone)]
pub struct TaskStateMachine {
    task: Task,
    assembler: ArtifactAssembler,
}

impl TaskStateMachine {
    /// Wraps an existing [`Task`] in a state machine, seeding the [`ArtifactAssembler`] with any
    /// artifacts already present on the task.
    pub fn from_task(task: Task) -> A2aResult<Self> {
        let mut assembler = ArtifactAssembler::new();
        for mut existing in task.artifacts.clone() {
            existing.append = Some(false);
            existing.last_chunk = Some(existing.last_chunk.unwrap_or(true));
            assembler.apply_chunk(existing)?;
        }
        Ok(Self { task, assembler })
    }

    /// Immutable reference to the underlying [`Task`].
    pub fn task(&self) -> &Task {
        &self.task
    }

    /// Consumes the state machine and returns the current [`Task`].
    pub fn into_task(self) -> Task {
        self.task
    }

    /// Appends a follow-up user or agent [`Message`] to the conversation transcript.
    ///
    /// If the task is currently paused in `InputRequired` or `AuthRequired` and a user turn
    /// arrives, callers typically transition to `Working` right after appending.
    pub fn append_message(&mut self, mut message: Message) -> A2aResult<()> {
        message.validate()?;
        if self.task.status.state.is_terminal() {
            return Err(A2aError::InvalidStateTransition {
                task_id: self.task.id.clone(),
                from: self.task.status.state.to_string(),
                to: "message-append".to_owned(),
            });
        }
        message.task_id = Some(self.task.id.clone());
        message.context_id = Some(self.task.context_id.clone());
        self.task.history.push(message);
        Ok(())
    }

    /// Transitions the task to `next_state`, recording an audit record and optional status message.
    pub fn transition(
        &mut self,
        next_state: TaskState,
        status_message: Option<Message>,
        reason: Option<String>,
    ) -> A2aResult<TaskStatus> {
        let current = self.task.status.state;
        if !current.can_transition_to(next_state) {
            return Err(A2aError::InvalidStateTransition {
                task_id: self.task.id.clone(),
                from: current.to_string(),
                to: next_state.to_string(),
            });
        }

        let bound_msg = match status_message {
            Some(mut msg) => {
                msg.validate()?;
                msg.task_id = Some(self.task.id.clone());
                msg.context_id = Some(self.task.context_id.clone());
                self.task.history.push(msg.clone());
                Some(msg)
            }
            None => None,
        };

        let derived_reason = reason.or_else(|| {
            bound_msg
                .as_ref()
                .map(Message::combined_text)
                .filter(|s| !s.is_empty())
        });

        let new_status = TaskStatus::new(next_state, bound_msg);
        if current != next_state || derived_reason.is_some() {
            self.task
                .state_transition_history
                .push(StateTransitionRecord {
                    from: Some(current),
                    to: next_state,
                    timestamp: new_status.timestamp.clone(),
                    timestamp_ms: epoch_ms_now(),
                    reason: derived_reason,
                });
        }
        self.task.status = new_status.clone();
        Ok(new_status)
    }

    /// Cancels the task if it has not yet reached a terminal state.
    pub fn cancel(&mut self, reason: Option<String>) -> A2aResult<TaskStatus> {
        let current = self.task.status.state;
        if !current.is_cancelable() {
            return Err(A2aError::TaskNotCancelable {
                task_id: self.task.id.clone(),
                state: current.to_string(),
            });
        }
        let msg = reason.as_deref().map(Message::agent_text);
        self.transition(TaskState::Canceled, msg, reason)
    }

    /// Applies a full or streamed chunk [`Artifact`] update and refreshes `task.artifacts`.
    pub fn apply_artifact_chunk(&mut self, chunk: Artifact) -> A2aResult<Artifact> {
        if self.task.status.state.is_terminal() {
            return Err(A2aError::InvalidStateTransition {
                task_id: self.task.id.clone(),
                from: self.task.status.state.to_string(),
                to: "artifact-update".to_owned(),
            });
        }
        let updated = self.assembler.apply_chunk(chunk)?.clone();
        self.task.artifacts = self.assembler.snapshot();
        Ok(updated)
    }
}

/// Abstract persistence store for A2A tasks supporting concurrent multi-turn access.
pub trait TaskStore: Send + Sync {
    /// Inserts or overwrites a [`Task`] snapshot.
    fn save_task(&self, task: &Task) -> A2aResult<()>;

    /// Loads a [`Task`] by ID if present.
    fn load_task(&self, task_id: &str) -> A2aResult<Option<Task>>;

    /// Lists all tasks sharing a `context_id` ordered by insertion/update sequence.
    fn list_by_context(&self, context_id: &str) -> A2aResult<Vec<Task>>;

    /// Atomically loads, mutates via [`TaskStateMachine`] using a dyn callback, saves, and returns the updated [`Task`].
    fn mutate_task_dyn(
        &self,
        task_id: &str,
        f: &mut dyn FnMut(&mut TaskStateMachine) -> A2aResult<()>,
    ) -> A2aResult<Task>;
}

/// Blanket extension trait providing ergonomic generic closure mutation over any `TaskStore` (including `dyn TaskStore`).
pub trait TaskStoreExt: TaskStore {
    /// Atomically loads, mutates via [`TaskStateMachine`], and saves a task.
    fn mutate_task<F, R>(&self, task_id: &str, f: F) -> A2aResult<R>
    where
        F: FnOnce(&mut TaskStateMachine) -> A2aResult<R>,
    {
        let mut slot = Some(f);
        let mut out: Option<R> = None;
        self.mutate_task_dyn(task_id, &mut |sm| {
            let cb = slot
                .take()
                .ok_or_else(|| A2aError::Internal("mutate_task callback invoked twice".to_owned()))?;
            out = Some(cb(sm)?);
            Ok(())
        })?;
        out.ok_or_else(|| A2aError::Internal("mutate_task callback did not run".to_owned()))
    }
}

impl<T: TaskStore + ?Sized> TaskStoreExt for T {}

/// Thread-safe in-memory [`TaskStore`] backed by `RwLock`.
#[derive(Debug, Default, Clone)]
pub struct InMemoryTaskStore {
    tasks: Arc<RwLock<HashMap<String, Task>>>,
}

impl InMemoryTaskStore {
    /// Creates a new empty in-memory task store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Total number of stored tasks.
    pub fn len(&self) -> usize {
        self.tasks.read().map_or(0, |g| g.len())
    }

    /// Returns `true` if no tasks are stored.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl TaskStore for InMemoryTaskStore {
    fn save_task(&self, task: &Task) -> A2aResult<()> {
        let mut guard = self
            .tasks
            .write()
            .map_err(|_| A2aError::Storage("in-memory task store lock poisoned".to_owned()))?;
        guard.insert(task.id.clone(), task.clone());
        Ok(())
    }

    fn load_task(&self, task_id: &str) -> A2aResult<Option<Task>> {
        let guard = self
            .tasks
            .read()
            .map_err(|_| A2aError::Storage("in-memory task store lock poisoned".to_owned()))?;
        Ok(guard.get(task_id).cloned())
    }

    fn list_by_context(&self, context_id: &str) -> A2aResult<Vec<Task>> {
        let guard = self
            .tasks
            .read()
            .map_err(|_| A2aError::Storage("in-memory task store lock poisoned".to_owned()))?;
        Ok(guard
            .values()
            .filter(|t| t.context_id == context_id)
            .cloned()
            .collect())
    }

    fn mutate_task_dyn(
        &self,
        task_id: &str,
        f: &mut dyn FnMut(&mut TaskStateMachine) -> A2aResult<()>,
    ) -> A2aResult<Task> {
        let mut guard = self
            .tasks
            .write()
            .map_err(|_| A2aError::Storage("in-memory task store lock poisoned".to_owned()))?;
        let existing = guard
            .get(task_id)
            .cloned()
            .ok_or_else(|| A2aError::TaskNotFound {
                task_id: task_id.to_owned(),
            })?;
        let mut sm = TaskStateMachine::from_task(existing)?;
        f(&mut sm)?;
        let updated = sm.into_task();
        guard.insert(task_id.to_owned(), updated.clone());
        Ok(updated)
    }
}

/// Durable SQLite-backed [`TaskStore`] persisting full task JSON snapshots and indexed columns.
#[derive(Debug, Clone)]
pub struct SqliteTaskStore {
    conn: Arc<Mutex<Connection>>,
}

impl SqliteTaskStore {
    /// Opens (or creates) a SQLite task database at `path` and initializes schema tables.
    pub fn open(path: impl AsRef<Path>) -> A2aResult<Self> {
        let conn = Connection::open(path)?;
        Self::init_conn(conn)
    }

    /// Creates an ephemeral in-memory SQLite task database (ideal for isolated tests).
    pub fn open_in_memory() -> A2aResult<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init_conn(conn)
    }

    fn init_conn(conn: Connection) -> A2aResult<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS a2a_tasks (
                 id TEXT PRIMARY KEY,
                 context_id TEXT NOT NULL,
                 state TEXT NOT NULL,
                 updated_at_ms INTEGER NOT NULL,
                 payload_json TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_a2a_tasks_context
                 ON a2a_tasks(context_id, updated_at_ms);",
        )?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }
}

impl TaskStore for SqliteTaskStore {
    fn save_task(&self, task: &Task) -> A2aResult<()> {
        let payload = serde_json::to_string(task)?;
        let now = epoch_ms_now();
        let guard = self
            .conn
            .lock()
            .map_err(|_| A2aError::Storage("sqlite connection mutex poisoned".to_owned()))?;
        guard.execute(
            "INSERT INTO a2a_tasks (id, context_id, state, updated_at_ms, payload_json)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
                 context_id = excluded.context_id,
                 state = excluded.state,
                 updated_at_ms = excluded.updated_at_ms,
                 payload_json = excluded.payload_json",
            params![
                task.id,
                task.context_id,
                task.status.state.as_str(),
                now,
                payload
            ],
        )?;
        Ok(())
    }

    fn load_task(&self, task_id: &str) -> A2aResult<Option<Task>> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| A2aError::Storage("sqlite connection mutex poisoned".to_owned()))?;
        let raw: Option<String> = guard
            .query_row(
                "SELECT payload_json FROM a2a_tasks WHERE id = ?1",
                params![task_id],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(json) => Ok(Some(serde_json::from_str(&json)?)),
            None => Ok(None),
        }
    }

    fn list_by_context(&self, context_id: &str) -> A2aResult<Vec<Task>> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| A2aError::Storage("sqlite connection mutex poisoned".to_owned()))?;
        let mut stmt = guard.prepare(
            "SELECT payload_json FROM a2a_tasks
             WHERE context_id = ?1
             ORDER BY updated_at_ms ASC",
        )?;
        let rows = stmt.query_map(params![context_id], |row| row.get::<_, String>(0))?;
        let mut tasks = Vec::new();
        for row in rows {
            let json = row?;
            tasks.push(serde_json::from_str(&json)?);
        }
        Ok(tasks)
    }

    fn mutate_task_dyn(
        &self,
        task_id: &str,
        f: &mut dyn FnMut(&mut TaskStateMachine) -> A2aResult<()>,
    ) -> A2aResult<Task> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| A2aError::Storage("sqlite connection mutex poisoned".to_owned()))?;
        let tx = guard.transaction()?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT payload_json FROM a2a_tasks WHERE id = ?1",
                params![task_id],
                |row| row.get(0),
            )
            .optional()?;
        let json = raw.ok_or_else(|| A2aError::TaskNotFound {
            task_id: task_id.to_owned(),
        })?;
        let existing: Task = serde_json::from_str(&json)?;
        let mut sm = TaskStateMachine::from_task(existing)?;
        f(&mut sm)?;
        let updated = sm.into_task();
        let updated_json = serde_json::to_string(&updated)?;
        tx.execute(
            "UPDATE a2a_tasks
             SET context_id = ?2, state = ?3, updated_at_ms = ?4, payload_json = ?5
             WHERE id = ?1",
            params![
                updated.id,
                updated.context_id,
                updated.status.state.as_str(),
                epoch_ms_now(),
                updated_json
            ],
        )?;
        tx.commit()?;
        Ok(updated)
    }
}
