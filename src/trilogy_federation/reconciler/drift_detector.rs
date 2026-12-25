//! 3-Way Cross-Repo State Drift Detector (`TrilogyDriftDetector`)
//! comparing `agent.db` (`CompilerLedgerStore` + `FederationCursorStore` + `FederationOutboxStore`),
//! `aumn-cal` (`/v1/events`, `/v1/todos`, `/v1/sync`), and `aumn-hub` (`/v1/consumers`, `/v1/conversations`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::cal_client::{CalTodo, CalTrackedItem, CalendarEvent};
use crate::inbox_client::{ConsumerCursor, ConversationRecord};
use crate::trilogy_federation::inbox_to_cal::{
    ClusterLifecycleState, DraftProposalCluster, WaitingOnTrackerDraft,
};
use crate::trilogy_federation::transport::{OutboxQueueSummary, PersistedStreamCursor};

/// Severity of a detected cross-repository state divergence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriftSeverity {
    Low,
    Medium,
    High,
    Critical,
}

impl DriftSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

/// Authoritative Conflict-Resolution Policy governing how a 3-way divergence is healed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorityDomainPolicy {
    /// `aumn-agent` is the authoritative writer for Goal/Tracking & local cluster mirrors.
    AgentAuthoritativeForTracking,
    /// `aumn-cal` is authoritative for user-edited calendar event confirm/cancel/time state.
    CalAuthoritativeForSchedule,
    /// `aumn-hub` is authoritative for conversation mute/priority policy and event stream head.
    HubAuthoritativeForInboxPolicy,
}

/// Typed anomaly describing a concrete inconsistency across `agent.db`, `aumn-cal`, and `aumn-hub`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "anomaly_kind", rename_all = "snake_case")]
pub enum DriftAnomaly {
    /// A tentative proposal exists in `aumn-cal`, but its originating conversation in `aumn-hub`
    /// was subsequently set to `"mute"` by the user.
    OrphanedProposalFromMutedConversation {
        cluster_id: String,
        cal_event_id: String,
        cal_version: i64,
        hub_source: String,
        hub_conversation_id: String,
    },
    /// Local `DraftProposalCluster` state or version in `agent.db` diverged from `aumn-cal`
    /// (e.g., user confirmed, dismissed, or rescheduled the event directly in `aumn-cal` Web UI).
    ClusterStateDivergedFromCal {
        cluster_id: String,
        cal_event_id: String,
        local_state: ClusterLifecycleState,
        remote_cal_status: String,
        local_version: Option<i64>,
        remote_version: i64,
        remote_start_ms: i64,
        remote_end_ms: i64,
    },
    /// Local `DraftProposalCluster` references a `cal_entity_id` that vanished from `aumn-cal`'s horizon.
    DanglingCalEntityReference {
        cluster_id: String,
        missing_cal_entity_id: String,
        entity_flavor: String,
    },
    /// An active `WaitingOnTrackerDraft` in `agent.db` is missing or stale on `aumn-cal`'s
    /// read-only `/v1/tracking` visual projection board.
    WaitingTrackerMissingOnCalBoard {
        item_id: String,
        title: String,
        counterparty: String,
    },
    /// An `aumn-cal` todo linked via `source_ref` was completed, while a matching waiting-on
    /// tracker or tentative cluster in `agent.db` remains open.
    CompletedCalTodoWithStaleAgentState {
        cal_todo_id: String,
        source_ref: Option<String>,
        stale_tracker_id: Option<String>,
        stale_cluster_id: Option<String>,
    },
    /// Local `FederationCursorStore` `committed_cursor` exceeds `aumn-hub`'s `latest_inbox_id`
    /// (caused by a hub database reset/restore) — would starve all future inbox polling unless rewound!
    HubCursorAheadOfRemoteHead {
        stream_key: String,
        local_committed_cursor: i64,
        remote_latest_id: i64,
    },
    /// Local `committed_cursor` has processed events that have not yet been acknowledged back to
    /// `aumn-hub` `/v1/consumers/{id}/ack` beyond `max_unacked_lag`.
    HubCursorAckLag {
        consumer_id: String,
        local_committed_cursor: i64,
        remote_acked_cursor: i64,
        lag_events: i64,
    },
    /// Dead-lettered mutations exist in `FederationOutboxStore` blocking eventual consistency.
    DeadLetterOutboxBacklog {
        dead_letter_count: usize,
    },
}

impl DriftAnomaly {
    pub const fn severity(&self) -> DriftSeverity {
        match self {
            Self::HubCursorAheadOfRemoteHead { .. } => DriftSeverity::Critical,
            Self::DeadLetterOutboxBacklog { .. } => DriftSeverity::High,
            Self::OrphanedProposalFromMutedConversation { .. } => DriftSeverity::High,
            Self::ClusterStateDivergedFromCal { .. } => DriftSeverity::Medium,
            Self::WaitingTrackerMissingOnCalBoard { .. } => DriftSeverity::Medium,
            Self::CompletedCalTodoWithStaleAgentState { .. } => DriftSeverity::Medium,
            Self::DanglingCalEntityReference { .. } => DriftSeverity::Low,
            Self::HubCursorAckLag { .. } => DriftSeverity::Low,
        }
    }

    pub const fn authority_policy(&self) -> AuthorityDomainPolicy {
        match self {
            Self::OrphanedProposalFromMutedConversation { .. }
            | Self::HubCursorAheadOfRemoteHead { .. }
            | Self::HubCursorAckLag { .. } => AuthorityDomainPolicy::HubAuthoritativeForInboxPolicy,
            Self::ClusterStateDivergedFromCal { .. }
            | Self::CompletedCalTodoWithStaleAgentState { .. }
            | Self::DanglingCalEntityReference { .. } => {
                AuthorityDomainPolicy::CalAuthoritativeForSchedule
            }
            Self::WaitingTrackerMissingOnCalBoard { .. }
            | Self::DeadLetterOutboxBacklog { .. } => {
                AuthorityDomainPolicy::AgentAuthoritativeForTracking
            }
        }
    }
}

/// Complete 3-service state snapshot fed into [`TrilogyDriftDetector::detect`].
#[derive(Debug, Clone, Default)]
pub struct ThreeWayWorldSnapshot {
    pub agent_clusters: Vec<DraftProposalCluster>,
    pub agent_waiting_trackers: Vec<WaitingOnTrackerDraft>,
    pub agent_cursors: Vec<PersistedStreamCursor>,
    pub agent_outbox: OutboxQueueSummary,
    pub cal_events: Vec<CalendarEvent>,
    pub cal_todos: Vec<CalTodo>,
    pub cal_tracked_items: Vec<CalTrackedItem>,
    pub hub_conversations: Vec<ConversationRecord>,
    pub hub_remote_cursor: Option<ConsumerCursor>,
    pub captured_at_ms: i64,
}

/// Diagnostic report returned by [`TrilogyDriftDetector::detect`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DriftAuditReport {
    pub inspected_clusters: usize,
    pub inspected_trackers: usize,
    pub inspected_cal_entities: usize,
    pub inspected_hub_conversations: usize,
    pub anomalies: Vec<DriftAnomaly>,
    pub counts_by_severity: BTreeMap<String, usize>,
    pub is_clean: bool,
    pub captured_at_ms: i64,
}

/// Pure, deterministic 3-way drift detector across `agent.db`, `aumn-cal`, and `aumn-hub`.
#[derive(Debug, Clone)]
pub struct TrilogyDriftDetector {
    pub max_tolerated_hub_ack_lag: i64,
}

impl Default for TrilogyDriftDetector {
    fn default() -> Self {
        Self {
            max_tolerated_hub_ack_lag: 10,
        }
    }
}

impl TrilogyDriftDetector {
    pub fn new(max_tolerated_hub_ack_lag: i64) -> Self {
        Self {
            max_tolerated_hub_ack_lag: max_tolerated_hub_ack_lag.max(1),
        }
    }

    pub fn detect(&self, snap: &ThreeWayWorldSnapshot) -> DriftAuditReport {
        let mut anomalies = Vec::new();

        let muted_convs: BTreeSet<(&str, &str)> = snap
            .hub_conversations
            .iter()
            .filter(|c| c.policy == "mute")
            .map(|c| (c.source.as_str(), c.conversation_id.as_str()))
            .collect();

        let cal_events_by_id: BTreeMap<&str, &CalendarEvent> = snap
            .cal_events
            .iter()
            .map(|e| (e.id.as_str(), e))
            .collect();

        let cal_todos_by_id: BTreeMap<&str, &CalTodo> = snap
            .cal_todos
            .iter()
            .map(|t| (t.id.as_str(), t))
            .collect();

        let cal_tracked_ids: BTreeSet<&str> = snap
            .cal_tracked_items
            .iter()
            .map(|t| t.id.as_str())
            .collect();

        // 1. Audit `DraftProposalCluster`s against `aumn-cal` and `aumn-hub` mute policies.
        for cluster in &snap.agent_clusters {
            if cluster.entity_flavor == "event"
                && let Some(cal_id) = cluster.cal_entity_id.as_deref()
            {
                match cal_events_by_id.get(cal_id) {
                    Some(remote_ev) => {
                        // Check if source hub conversation was muted while proposal is still tentative!
                        if remote_ev.status == "tentative"
                            && let Some(cid) = cluster.conversation_id.as_deref()
                            && muted_convs.contains(&(cluster.source.as_str(), cid))
                        {
                            anomalies.push(DriftAnomaly::OrphanedProposalFromMutedConversation {
                                cluster_id: cluster.cluster_id.clone(),
                                cal_event_id: remote_ev.id.clone(),
                                cal_version: remote_ev.version,
                                hub_source: cluster.source.clone(),
                                hub_conversation_id: cid.to_owned(),
                            });
                            continue;
                        }

                        // Check if user confirmed, cancelled, or rescheduled directly in `aumn-cal`!
                        let expected_local = map_cal_status_to_cluster_state(&remote_ev.status);
                        let time_diverged = remote_ev.start_at_ms != cluster.start_at_ms
                            || remote_ev.end_at_ms != cluster.end_at_ms;
                        let version_diverged = cluster.cal_entity_version != Some(remote_ev.version);

                        if expected_local != cluster.state || time_diverged || version_diverged {
                            anomalies.push(DriftAnomaly::ClusterStateDivergedFromCal {
                                cluster_id: cluster.cluster_id.clone(),
                                cal_event_id: remote_ev.id.clone(),
                                local_state: cluster.state,
                                remote_cal_status: remote_ev.status.clone(),
                                local_version: cluster.cal_entity_version,
                                remote_version: remote_ev.version,
                                remote_start_ms: remote_ev.start_at_ms,
                                remote_end_ms: remote_ev.end_at_ms,
                            });
                        }
                    }
                    None if cluster.state == ClusterLifecycleState::DraftTentative => {
                        anomalies.push(DriftAnomaly::DanglingCalEntityReference {
                            cluster_id: cluster.cluster_id.clone(),
                            missing_cal_entity_id: cal_id.to_owned(),
                            entity_flavor: "event".to_owned(),
                        });
                    }
                    None => {}
                }
            } else if cluster.entity_flavor == "todo"
                && let Some(todo_id) = cluster.cal_entity_id.as_deref()
                && let Some(remote_td) = cal_todos_by_id.get(todo_id)
                && remote_td.status == "done"
                && cluster.state == ClusterLifecycleState::DraftTentative
            {
                anomalies.push(DriftAnomaly::CompletedCalTodoWithStaleAgentState {
                    cal_todo_id: remote_td.id.clone(),
                    source_ref: extract_todo_hub_ref(remote_td),
                    stale_tracker_id: None,
                    stale_cluster_id: Some(cluster.cluster_id.clone()),
                });
            }
        }

        // 2. Audit active `WaitingOnTrackerDraft`s against `aumn-cal` `/v1/tracking` projection
        //    and completed `CalTodo`s linked via `tracked_item_id` or `[aumn-hub:<id>` provenance!
        let mut done_by_tracker_id: BTreeMap<&str, &str> = BTreeMap::new();
        let mut done_hub_refs: BTreeMap<String, &str> = BTreeMap::new();
        for td in snap.cal_todos.iter().filter(|t| t.status == "done") {
            if let Some(tid) = td.tracked_item_id.as_deref() {
                done_by_tracker_id.insert(tid, td.id.as_str());
            }
            if let Some(href) = extract_todo_hub_ref(td) {
                done_hub_refs.insert(href, td.id.as_str());
            }
        }

        for wt in snap.agent_waiting_trackers.iter().filter(|w| w.status == "active") {
            let hub_ref = format!("aumn-hub:{}", wt.source_hub_id);
            let done_todo = done_by_tracker_id
                .get(wt.item_id.as_str())
                .copied()
                .or_else(|| (wt.source_hub_id > 0).then(|| done_hub_refs.get(&hub_ref).copied()).flatten());
            if let Some(done_todo_id) = done_todo {
                anomalies.push(DriftAnomaly::CompletedCalTodoWithStaleAgentState {
                    cal_todo_id: done_todo_id.to_owned(),
                    source_ref: (wt.source_hub_id > 0).then_some(hub_ref),
                    stale_tracker_id: Some(wt.item_id.clone()),
                    stale_cluster_id: None,
                });
                continue;
            }
            if !cal_tracked_ids.contains(wt.item_id.as_str()) {
                anomalies.push(DriftAnomaly::WaitingTrackerMissingOnCalBoard {
                    item_id: wt.item_id.clone(),
                    title: wt.title.clone(),
                    counterparty: wt.counterparty.clone(),
                });
            }
        }

        // 3. Audit `aumn-hub` cursor skew & unacked lag.
        if let Some(ref remote_cur) = snap.hub_remote_cursor
            && let Some(local_hub) = snap
                .agent_cursors
                .iter()
                .find(|c| c.stream_key == crate::trilogy_federation::transport::STREAM_HUB_INBOX)
        {
            if remote_cur.latest_inbox_id > 0
                && local_hub.committed_cursor > remote_cur.latest_inbox_id
            {
                anomalies.push(DriftAnomaly::HubCursorAheadOfRemoteHead {
                    stream_key: local_hub.stream_key.clone(),
                    local_committed_cursor: local_hub.committed_cursor,
                    remote_latest_id: remote_cur.latest_inbox_id,
                });
            } else {
                let lag = local_hub.committed_cursor.saturating_sub(remote_cur.last_event_id);
                if lag >= self.max_tolerated_hub_ack_lag {
                    anomalies.push(DriftAnomaly::HubCursorAckLag {
                        consumer_id: local_hub.consumer_id.clone(),
                        local_committed_cursor: local_hub.committed_cursor,
                        remote_acked_cursor: remote_cur.last_event_id,
                        lag_events: lag,
                    });
                }
            }
        }

        // 4. Audit dead-lettered offline outbox mutations.
        if snap.agent_outbox.dead_letter_count > 0 {
            anomalies.push(DriftAnomaly::DeadLetterOutboxBacklog {
                dead_letter_count: snap.agent_outbox.dead_letter_count,
            });
        }

        anomalies.sort_by_key(|a| std::cmp::Reverse(a.severity()));
        let mut counts = BTreeMap::new();
        for a in &anomalies {
            *counts.entry(a.severity().as_str().to_owned()).or_insert(0) += 1;
        }

        DriftAuditReport {
            inspected_clusters: snap.agent_clusters.len(),
            inspected_trackers: snap.agent_waiting_trackers.len(),
            inspected_cal_entities: snap.cal_events.len() + snap.cal_todos.len(),
            inspected_hub_conversations: snap.hub_conversations.len(),
            is_clean: anomalies.is_empty(),
            anomalies,
            counts_by_severity: counts,
            captured_at_ms: snap.captured_at_ms,
        }
    }
}

fn map_cal_status_to_cluster_state(cal_status: &str) -> ClusterLifecycleState {
    match cal_status {
        "confirmed" => ClusterLifecycleState::Confirmed,
        "cancelled" => ClusterLifecycleState::Cancelled,
        "dismissed" => ClusterLifecycleState::DismissedTombstone,
        _ => ClusterLifecycleState::DraftTentative,
    }
}

fn extract_todo_hub_ref(td: &CalTodo) -> Option<String> {
    let idx = td.notes.find("aumn-hub:")?;
    let digits: String = td.notes[idx + "aumn-hub:".len()..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    (!digits.is_empty()).then(|| format!("aumn-hub:{digits}"))
}
