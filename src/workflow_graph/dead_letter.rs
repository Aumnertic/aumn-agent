use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::workflow_graph::error::{ErrorClass, WorkflowError, WorkflowResult};
use crate::workflow_graph::graph::CompiledGraph;
use crate::workflow_graph::registry::{NodeExecutionOutput, NodeExecutionRequest};
use crate::workflow_graph::state_store::GraphStateView;
use crate::workflow_graph::types::{
    ChannelKey, NodeId, RunId, StateFingerprint, StatePatch, StateVersion, SuperstepIndex,
    TypedState, WorkflowId, current_epoch_ms,
};

/// Operational status of a quarantined failure ticket inside the Dead-Letter Queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DlqItemStatus {
    Quarantined,
    RedriveSucceeded,
    ResolvedManually,
    Discarded,
}

/// Persisted Dead-Letter Queue entry capturing exact state channels, node coordinates,
/// attempt count, and structured error details at the moment of terminal node failure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeadLetterEntry {
    pub dlq_id: String,
    pub workflow_id: WorkflowId,
    pub run_id: RunId,
    pub node_id: NodeId,
    pub superstep: SuperstepIndex,
    pub attempts_made: u32,
    pub error_class: ErrorClass,
    pub error_message: String,
    pub state_fingerprint: StateFingerprint,
    pub input_channels: BTreeMap<ChannelKey, Value>,
    pub status: DlqItemStatus,
    pub redrive_count: u32,
    pub operator_note: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl DeadLetterEntry {
    pub fn from_failed_request(
        request: &NodeExecutionRequest,
        attempts_made: u32,
        error: &WorkflowError,
    ) -> Self {
        let now = current_epoch_ms();
        Self {
            dlq_id: format!("dlq_{}", Uuid::now_v7().simple()),
            workflow_id: request.workflow_id.clone(),
            run_id: request.run_id.clone(),
            node_id: request.node_id.clone(),
            superstep: request.superstep,
            attempts_made,
            error_class: error.class(),
            error_message: error.to_string(),
            state_fingerprint: request.state_view.fingerprint().clone(),
            input_channels: request.state_view.raw_channels().clone(),
            status: DlqItemStatus::Quarantined,
            redrive_count: 0,
            operator_note: None,
            created_at_ms: now,
            updated_at_ms: now,
        }
    }
}

/// Filter predicates for querying and inspecting Dead-Letter Queue entries.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DlqFilter {
    pub workflow_id: Option<WorkflowId>,
    pub run_id: Option<RunId>,
    pub node_id: Option<NodeId>,
    pub error_class: Option<ErrorClass>,
    pub status: Option<DlqItemStatus>,
    pub created_after_ms: Option<u64>,
    pub limit: Option<usize>,
}

/// Aggregated failure hotspot cluster produced by `DeadLetterInspector::cluster_hotspots`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DlqFailureCluster {
    pub workflow_id: WorkflowId,
    pub node_id: NodeId,
    pub error_class: ErrorClass,
    pub occurrence_count: usize,
    pub quarantined_count: usize,
    pub first_seen_ms: u64,
    pub last_seen_ms: u64,
    pub sample_dlq_id: String,
    pub sample_error_message: String,
}

/// Diagnostic summary across the entire Dead-Letter Queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DlqInspectionReport {
    pub total_entries: usize,
    pub quarantined_entries: usize,
    pub redriven_entries: usize,
    pub by_error_class: BTreeMap<String, usize>,
    pub hotspots: Vec<DlqFailureCluster>,
}

/// Storage backend interface for Dead-Letter Queue persistence.
pub trait DeadLetterQueueStore: Send + Sync {
    fn enqueue(&self, entry: &DeadLetterEntry) -> WorkflowResult<()>;
    fn get(&self, dlq_id: &str) -> WorkflowResult<Option<DeadLetterEntry>>;
    fn update(&self, entry: &DeadLetterEntry) -> WorkflowResult<()>;
    fn query(&self, filter: &DlqFilter) -> WorkflowResult<Vec<DeadLetterEntry>>;
    fn purge_resolved_before(&self, cutoff_ms: u64) -> WorkflowResult<usize>;

    fn count_quarantined(&self) -> WorkflowResult<usize> {
        let items = self.query(&DlqFilter {
            status: Some(DlqItemStatus::Quarantined),
            ..Default::default()
        })?;
        Ok(items.len())
    }
}

const DLQ_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS wf_dead_letters (
    dlq_id        TEXT PRIMARY KEY,
    workflow_id   TEXT NOT NULL,
    run_id        TEXT NOT NULL,
    node_id       TEXT NOT NULL,
    status        TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    entry_json    TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_wf_dlq_status_time
    ON wf_dead_letters (status, created_at_ms DESC);

CREATE INDEX IF NOT EXISTS idx_wf_dlq_wf_node
    ON wf_dead_letters (workflow_id, node_id);
"#;

/// Durable WAL-mode SQLite Dead-Letter Queue store.
#[derive(Clone)]
pub struct SqliteDeadLetterStore {
    conn: Arc<Mutex<Connection>>,
}

impl SqliteDeadLetterStore {
    pub fn open_path(path: impl AsRef<Path>) -> WorkflowResult<Self> {
        let conn = Connection::open(path.as_ref())
            .map_err(|e| WorkflowError::persistence(format!("dlq sqlite open failed: {e}")))?;
        Self::from_connection(conn)
    }

    pub fn open_in_memory() -> WorkflowResult<Self> {
        let conn = Connection::open_in_memory()
            .map_err(|e| WorkflowError::persistence(format!("dlq in-memory open failed: {e}")))?;
        Self::from_connection(conn)
    }

    pub fn from_connection(conn: Connection) -> WorkflowResult<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;",
        )
        .map_err(|e| WorkflowError::persistence(format!("dlq pragma failed: {e}")))?;
        conn.execute_batch(DLQ_SCHEMA_SQL)
            .map_err(|e| WorkflowError::persistence(format!("dlq schema failed: {e}")))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn lock_conn(&self) -> WorkflowResult<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| WorkflowError::persistence("sqlite dlq mutex poisoned"))
    }
}

impl DeadLetterQueueStore for SqliteDeadLetterStore {
    fn enqueue(&self, entry: &DeadLetterEntry) -> WorkflowResult<()> {
        let status_json = serde_json::to_string(&entry.status)?;
        let entry_json = serde_json::to_string(entry)?;
        let conn = self.lock_conn()?;
        conn.execute(
            r#"
            INSERT OR REPLACE INTO wf_dead_letters (
                dlq_id, workflow_id, run_id, node_id, status,
                created_at_ms, updated_at_ms, entry_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            "#,
            params![
                entry.dlq_id,
                entry.workflow_id.as_str(),
                entry.run_id.as_str(),
                entry.node_id.as_str(),
                status_json,
                i64::try_from(entry.created_at_ms).unwrap_or(i64::MAX),
                i64::try_from(entry.updated_at_ms).unwrap_or(i64::MAX),
                entry_json,
            ],
        )
        .map_err(|e| WorkflowError::persistence(format!("dlq enqueue failed: {e}")))?;
        Ok(())
    }

    fn get(&self, dlq_id: &str) -> WorkflowResult<Option<DeadLetterEntry>> {
        let conn = self.lock_conn()?;
        let opt: Option<String> = conn
            .query_row(
                "SELECT entry_json FROM wf_dead_letters WHERE dlq_id = ?1",
                params![dlq_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| WorkflowError::persistence(format!("dlq get failed: {e}")))?;
        match opt {
            Some(raw) => Ok(Some(serde_json::from_str(&raw)?)),
            None => Ok(None),
        }
    }

    fn update(&self, entry: &DeadLetterEntry) -> WorkflowResult<()> {
        self.enqueue(entry)
    }

    fn query(&self, filter: &DlqFilter) -> WorkflowResult<Vec<DeadLetterEntry>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare("SELECT entry_json FROM wf_dead_letters ORDER BY created_at_ms DESC, rowid DESC")
            .map_err(|e| WorkflowError::persistence(format!("dlq query prepare failed: {e}")))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| WorkflowError::persistence(format!("dlq query failed: {e}")))?;

        let mut matched = Vec::new();
        for item in rows {
            let raw =
                item.map_err(|e| WorkflowError::persistence(format!("dlq row failed: {e}")))?;
            let entry: DeadLetterEntry = serde_json::from_str(&raw)?;
            if !matches_dlq_filter(&entry, filter) {
                continue;
            }
            matched.push(entry);
            if let Some(lim) = filter.limit
                && matched.len() >= lim
            {
                break;
            }
        }
        Ok(matched)
    }

    fn purge_resolved_before(&self, cutoff_ms: u64) -> WorkflowResult<usize> {
        let all = self.query(&DlqFilter::default())?;
        let conn = self.lock_conn()?;
        let mut purged = 0usize;
        for item in all {
            if item.status != DlqItemStatus::Quarantined && item.updated_at_ms < cutoff_ms {
                purged += conn
                    .execute(
                        "DELETE FROM wf_dead_letters WHERE dlq_id = ?1",
                        params![item.dlq_id],
                    )
                    .map_err(|e| WorkflowError::persistence(format!("dlq purge failed: {e}")))?;
            }
        }
        Ok(purged)
    }
}

/// Thread-safe in-memory `DeadLetterQueueStore`.
#[derive(Debug, Clone, Default)]
pub struct InMemoryDeadLetterStore {
    entries: Arc<Mutex<BTreeMap<String, DeadLetterEntry>>>,
}

impl InMemoryDeadLetterStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl DeadLetterQueueStore for InMemoryDeadLetterStore {
    fn enqueue(&self, entry: &DeadLetterEntry) -> WorkflowResult<()> {
        let mut guard = self
            .entries
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory dlq poisoned"))?;
        guard.insert(entry.dlq_id.clone(), entry.clone());
        Ok(())
    }

    fn get(&self, dlq_id: &str) -> WorkflowResult<Option<DeadLetterEntry>> {
        let guard = self
            .entries
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory dlq poisoned"))?;
        Ok(guard.get(dlq_id).cloned())
    }

    fn update(&self, entry: &DeadLetterEntry) -> WorkflowResult<()> {
        self.enqueue(entry)
    }

    fn query(&self, filter: &DlqFilter) -> WorkflowResult<Vec<DeadLetterEntry>> {
        let guard = self
            .entries
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory dlq poisoned"))?;
        let mut list: Vec<DeadLetterEntry> = guard
            .values()
            .filter(|e| matches_dlq_filter(e, filter))
            .cloned()
            .collect();
        list.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms));
        if let Some(lim) = filter.limit {
            list.truncate(lim);
        }
        Ok(list)
    }

    fn purge_resolved_before(&self, cutoff_ms: u64) -> WorkflowResult<usize> {
        let mut guard = self
            .entries
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory dlq poisoned"))?;
        let before = guard.len();
        guard.retain(|_, item| {
            item.status == DlqItemStatus::Quarantined || item.updated_at_ms >= cutoff_ms
        });
        Ok(before.saturating_sub(guard.len()))
    }
}

fn matches_dlq_filter(entry: &DeadLetterEntry, filter: &DlqFilter) -> bool {
    filter
        .workflow_id
        .as_ref()
        .is_none_or(|w| &entry.workflow_id == w)
        && filter.run_id.as_ref().is_none_or(|r| &entry.run_id == r)
        && filter.node_id.as_ref().is_none_or(|n| &entry.node_id == n)
        && filter
            .error_class
            .is_none_or(|cls| entry.error_class == cls)
        && filter.status.is_none_or(|st| entry.status == st)
        && filter
            .created_after_ms
            .is_none_or(|ts| entry.created_at_ms >= ts)
}

/// Analytical inspector & isolated node redrive engine for Dead-Letter Queues.
pub struct DeadLetterInspector {
    store: Arc<dyn DeadLetterQueueStore>,
}

impl DeadLetterInspector {
    pub fn new(store: Arc<dyn DeadLetterQueueStore>) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &Arc<dyn DeadLetterQueueStore> {
        &self.store
    }

    /// Aggregates all DLQ entries matching `filter` into ranked failure hotspot clusters.
    pub fn inspect(&self, filter: &DlqFilter) -> WorkflowResult<DlqInspectionReport> {
        let entries = self.store.query(filter)?;
        let mut quarantined_entries = 0usize;
        let mut redriven_entries = 0usize;
        let mut by_error_class: BTreeMap<String, usize> = BTreeMap::new();
        let mut clusters: BTreeMap<(WorkflowId, NodeId, String), DlqFailureCluster> =
            BTreeMap::new();

        for entry in &entries {
            if entry.status == DlqItemStatus::Quarantined {
                quarantined_entries += 1;
            }
            if entry.status == DlqItemStatus::RedriveSucceeded {
                redriven_entries += 1;
            }
            let cls_label = entry.error_class.to_string();
            *by_error_class.entry(cls_label.clone()).or_insert(0) += 1;

            let cluster_key = (
                entry.workflow_id.clone(),
                entry.node_id.clone(),
                cls_label,
            );
            clusters
                .entry(cluster_key)
                .and_modify(|c| {
                    c.occurrence_count += 1;
                    if entry.status == DlqItemStatus::Quarantined {
                        c.quarantined_count += 1;
                    }
                    c.first_seen_ms = c.first_seen_ms.min(entry.created_at_ms);
                    c.last_seen_ms = c.last_seen_ms.max(entry.created_at_ms);
                })
                .or_insert_with(|| DlqFailureCluster {
                    workflow_id: entry.workflow_id.clone(),
                    node_id: entry.node_id.clone(),
                    error_class: entry.error_class,
                    occurrence_count: 1,
                    quarantined_count: usize::from(entry.status == DlqItemStatus::Quarantined),
                    first_seen_ms: entry.created_at_ms,
                    last_seen_ms: entry.created_at_ms,
                    sample_dlq_id: entry.dlq_id.clone(),
                    sample_error_message: entry.error_message.clone(),
                });
        }

        let mut hotspots: Vec<DlqFailureCluster> = clusters.into_values().collect();
        hotspots.sort_by(|a, b| {
            b.quarantined_count
                .cmp(&a.quarantined_count)
                .then_with(|| b.occurrence_count.cmp(&a.occurrence_count))
        });

        Ok(DlqInspectionReport {
            total_entries: entries.len(),
            quarantined_entries,
            redriven_entries,
            by_error_class,
            hotspots,
        })
    }

    /// Re-executes the failed node of `dlq_id` in isolation against its captured input channels
    /// overlaid with an optional operator repair `StatePatch`. On success, transitions the DLQ
    /// entry to `DlqItemStatus::RedriveSucceeded`.
    pub async fn redrive_isolated_node<S: TypedState>(
        &self,
        dlq_id: &str,
        graph: &CompiledGraph<S>,
        repair_patch: StatePatch,
        operator_note: Option<String>,
    ) -> WorkflowResult<NodeExecutionOutput> {
        let mut entry = self.store.get(dlq_id)?.ok_or_else(|| {
            WorkflowError::persistence(format!("dead-letter entry `{dlq_id}` not found"))
        })?;

        let reg_node = graph.plan().nodes.get(&entry.node_id).ok_or_else(|| {
            WorkflowError::persistence(format!(
                "node `{}` from DLQ entry `{dlq_id}` no longer exists in graph `{}`",
                entry.node_id,
                graph.workflow_id()
            ))
        })?;

        let mut repaired_channels = entry.input_channels.clone();
        for (k, v) in repair_patch.updates {
            repaired_channels.insert(k, v);
        }

        let view = GraphStateView::new(
            StateVersion(1),
            entry.superstep,
            repaired_channels,
            std::collections::BTreeSet::new(),
        );
        let req = NodeExecutionRequest {
            workflow_id: entry.workflow_id.clone(),
            run_id: entry.run_id.clone(),
            node_id: entry.node_id.clone(),
            superstep: entry.superstep,
            attempt: entry.attempts_made.saturating_add(1),
            state_view: view,
            cancel_token: CancellationToken::new(),
            effective_timeout: None,
            metadata: Arc::new(BTreeMap::new()),
        };

        entry.redrive_count = entry.redrive_count.saturating_add(1);
        entry.updated_at_ms = current_epoch_ms();
        if let Some(note) = operator_note {
            entry.operator_note = Some(note);
        }

        match reg_node.handler.execute(req).await {
            Ok(output) => {
                entry.status = DlqItemStatus::RedriveSucceeded;
                self.store.update(&entry)?;
                Ok(output)
            }
            Err(err) => {
                entry.error_message = err.to_string();
                self.store.update(&entry)?;
                Err(err)
            }
        }
    }

    pub fn discard_entry(&self, dlq_id: &str, reason: impl Into<String>) -> WorkflowResult<()> {
        let mut entry = self.store.get(dlq_id)?.ok_or_else(|| {
            WorkflowError::persistence(format!("dead-letter entry `{dlq_id}` not found"))
        })?;
        entry.status = DlqItemStatus::Discarded;
        entry.operator_note = Some(reason.into());
        entry.updated_at_ms = current_epoch_ms();
        self.store.update(&entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::graph::StateGraph;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
    struct ParsePayloadState {
        raw_number: String,
        parsed: i64,
    }

    #[tokio::test]
    async fn sqlite_dlq_inspector_clusters_hotspots_and_redrives_repaired_payload() {
        let store = Arc::new(SqliteDeadLetterStore::open_in_memory().unwrap());
        let inspector = DeadLetterInspector::new(store.clone());

        let mut g = StateGraph::<ParsePayloadState>::new("parser_wf").unwrap();
        g.add_node("parse_int", |mut st, req| async move {
            st.parsed = st.raw_number.parse::<i64>().map_err(|e| {
                WorkflowError::node_failed(
                    req.node_id.as_str(),
                    req.superstep.as_u64(),
                    false,
                    format!("parse error: {e}"),
                )
            })?;
            Ok(st)
        })
        .unwrap()
        .add_entry_edge("parse_int")
        .unwrap()
        .add_finish_edge("parse_int")
        .unwrap();
        let compiled = g.compile().unwrap();

        let bad_channels = ParsePayloadState {
            raw_number: "not_an_int".to_owned(),
            parsed: 0,
        }
        .to_channel_map()
        .unwrap();
        let fake_req = NodeExecutionRequest {
            workflow_id: compiled.workflow_id().clone(),
            run_id: RunId::generate(),
            node_id: NodeId::user("parse_int").unwrap(),
            superstep: SuperstepIndex(0),
            attempt: 1,
            state_view: GraphStateView::new(
                StateVersion(0),
                SuperstepIndex(0),
                bad_channels,
                std::collections::BTreeSet::new(),
            ),
            cancel_token: CancellationToken::new(),
            effective_timeout: None,
            metadata: Arc::new(BTreeMap::new()),
        };
        let entry = DeadLetterEntry::from_failed_request(
            &fake_req,
            1,
            &WorkflowError::node_failed("parse_int", 0, false, "invalid digit"),
        );
        let dlq_id = entry.dlq_id.clone();
        store.enqueue(&entry).unwrap();

        let report = inspector.inspect(&DlqFilter::default()).unwrap();
        assert_eq!(report.quarantined_entries, 1);
        assert_eq!(report.hotspots.len(), 1);
        assert_eq!(report.hotspots[0].node_id.as_str(), "parse_int");

        // Operator repairs `raw_number` -> `"42"` and redrives isolated node!
        let repair = StatePatch::new().set("raw_number", "42").unwrap();
        let out = inspector
            .redrive_isolated_node(&dlq_id, &compiled, repair, Some("fixed typo".to_owned()))
            .await
            .unwrap();
        assert_eq!(
            out.patch.updates.get(&ChannelKey::new("parsed").unwrap()),
            Some(&serde_json::json!(42))
        );
        assert_eq!(store.count_quarantined().unwrap(), 0);
    }
}
