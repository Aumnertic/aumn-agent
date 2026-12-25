//! Closed-Loop Post-Meeting Action-Item Distributor (`PostMeetingActionDistributor`).
//!
//! Completes the Trilogy feedback loop after a meeting concludes:
//! 1. Writes `SelfOwned` action items as `CalTodo`s in `aumn-cal` (`POST /v1/todos` with
//!    `scheduled_event_id` & matched `goal_id`)
//! 2. Registers `PeerOwned` deliverables as `WaitingOnTrackerDraft`s in `CompilerLedgerStore`
//!    and mirrors them to `aumn-cal` (`POST /v1/tracking/sync`)
//! 3. Writes a structured recap + provenance follow-up marker back to `aumn-hub` so the
//!    originating chat/email conversation reflects closed-loop completion!

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::post_meeting_notes::{
    ActionOwnerKind, ExtractedMeetingActionItem, ParsedPostMeetingNotes,
};
use crate::cal_client::{CalGoal, CalendarEvent};
use crate::store::now_ms;
use crate::trilogy_federation::inbox_to_cal::{
    CompilerLedgerStore, WaitingOnTrackerDraft, bilingual_jaccard_similarity,
};
use crate::trilogy_federation::transport::{
    CausalTraceContext, ProvenanceLink, ResilientWriteOutcome, TrilogyDualClient, TrilogyEntityUri,
    TrilogyServiceId, build_trilogy_provenance_marker,
};

const HOUR_MS: i64 = 3_600_000;

/// Summary report returned after distributing post-meeting notes across `aumn-cal` and `aumn-hub`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ActionDistributionReport {
    pub event_id: String,
    pub decisions_count: usize,
    pub created_todo_ids: Vec<String>,
    pub queued_offline_todos: usize,
    pub skipped_duplicate_todos: usize,
    pub created_waiting_tracker_ids: Vec<String>,
    pub hub_followup_posted: bool,
    pub hub_followup_queued_offline: bool,
    pub recap_markdown: String,
}

/// Distributes parsed post-meeting decisions & action items across `aumn-cal`, `agent.db`, and `aumn-hub`.
#[derive(Clone)]
pub struct PostMeetingActionDistributor {
    client: TrilogyDualClient,
    ledger: CompilerLedgerStore,
    default_todo_list_slug: String,
    default_peer_sla_hours: i64,
}

impl PostMeetingActionDistributor {
    pub fn new(client: TrilogyDualClient, ledger: CompilerLedgerStore) -> Self {
        Self {
            client,
            ledger,
            default_todo_list_slug: "inbox".to_owned(),
            default_peer_sla_hours: 48,
        }
    }

    pub fn with_todo_list_slug(mut self, slug: impl Into<String>) -> Self {
        self.default_todo_list_slug = slug.into();
        self
    }

    /// Materialize all extracted post-meeting artifacts across `aumn-cal`, `CompilerLedgerStore`,
    /// and `aumn-hub` with deterministic idempotency keys and causal lineage links.
    pub async fn distribute(
        &self,
        event: &CalendarEvent,
        parsed: &ParsedPostMeetingNotes,
        target_hub_conversation_id: Option<&str>,
        active_goals: &[CalGoal],
        trace: &CausalTraceContext,
    ) -> Result<ActionDistributionReport> {
        let now = now_ms();
        let matched_goal_id = match_event_goal(event, active_goals);

        let mut report = ActionDistributionReport {
            event_id: event.id.clone(),
            decisions_count: parsed.decisions.len(),
            recap_markdown: parsed.followup_summary_markdown.clone(),
            ..Default::default()
        };

        let mut last_outbox_dep: Option<String> = None;

        for (ordinal, item) in parsed.action_items.iter().enumerate() {
            match &item.owner {
                ActionOwnerKind::SelfOwned => {
                    if item.deduplicated_existing_todo_id.is_some() {
                        report.skipped_duplicate_todos += 1;
                        continue;
                    }
                    self.distribute_self_todo(
                        event,
                        ordinal,
                        item,
                        matched_goal_id.as_deref(),
                        &mut last_outbox_dep,
                        &mut report,
                        trace,
                    )
                    .await?;
                }
                ActionOwnerKind::PeerOwned { owner_handle } => {
                    self.distribute_peer_tracker(
                        event,
                        ordinal,
                        owner_handle,
                        item,
                        target_hub_conversation_id,
                        matched_goal_id.as_deref(),
                        now,
                        &mut report,
                        trace,
                    )
                    .await?;
                }
            }
        }

        // Write closed-loop recap & follow-up marker back to `aumn-hub`!
        let resolved_conv = target_hub_conversation_id
            .map(str::to_owned)
            .or_else(|| {
                self.ledger
                    .get_cluster_by_cal_id(&event.id)
                    .ok()
                    .flatten()
                    .and_then(|c| c.conversation_id)
            });

        if self.client.config().hub.enabled
            && let Some(conv_id) = resolved_conv
            && (!parsed.decisions.is_empty() || !parsed.action_items.is_empty())
        {
            let marker_ext_id = format!("trilogy_recap:{}:v{}", event.id, event.version);
            let mut provenance = build_trilogy_provenance_marker(
                trace,
                event.source_inbox_id,
                Some(&event.id),
                report.created_waiting_tracker_ids.first().map(String::as_str),
            );
            provenance["created_todos"] = json!(report.created_todo_ids);
            provenance["created_waiting_trackers"] = json!(report.created_waiting_tracker_ids);

            let outcome = self
                .client
                .post_hub_followup_marker_resilient(
                    &conv_id,
                    &marker_ext_id,
                    &format!("Post-Meeting Recap: {}", event.title),
                    &parsed.followup_summary_markdown,
                    provenance,
                    last_outbox_dep,
                    trace,
                )
                .await?;
            match outcome {
                ResilientWriteOutcome::Live { .. } => report.hub_followup_posted = true,
                ResilientWriteOutcome::QueuedOffline { .. } => {
                    report.hub_followup_queued_offline = true;
                }
            }
        }

        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    async fn distribute_self_todo(
        &self,
        event: &CalendarEvent,
        ordinal: usize,
        item: &ExtractedMeetingActionItem,
        goal_id: Option<&str>,
        last_outbox_dep: &mut Option<String>,
        report: &mut ActionDistributionReport,
        trace: &CausalTraceContext,
    ) -> Result<()> {
        let mut payload = json!({
            "title": item.title,
            "notes": format!("From meeting `{}` (event:{})", event.title, event.id),
            "list_slug": if item.priority <= 1 { "today" } else { &self.default_todo_list_slug },
            "priority": item.priority.clamp(1, 4),
            "scheduled_event_id": event.id,
            "source_ref": format!("aumn-cal:event:{}", event.id),
        });
        if let Some(at) = item.due_at_ms {
            payload["due_at_ms"] = json!(at);
        }
        if let Some(ref d) = item.due_date {
            payload["due_date"] = json!(d);
        }
        if let Some(gid) = goal_id {
            payload["goal_id"] = json!(gid);
        }

        let idem = format!("post_mtg_todo:{}:{ordinal}:{}", event.id, short_hash(&item.title));
        if !self.client.config().cal.enabled {
            return Ok(());
        }

        let outcome = self
            .client
            .add_cal_todo_resilient(payload, None, Some(idem), trace)
            .await?;
        match outcome {
            ResilientWriteOutcome::Live { value, .. } => {
                self.client.lineage().record_link(ProvenanceLink {
                    trace_id: trace.trace_id.clone(),
                    from_entity: TrilogyEntityUri::cal_event(&event.id),
                    to_entity: TrilogyEntityUri::cal_todo(&value.id),
                    relation: "post_meeting_todo".to_owned(),
                    actor_service: TrilogyServiceId::AumnAgent,
                    hlc: self.client.hlc().current(),
                });
                report.created_todo_ids.push(value.id);
            }
            ResilientWriteOutcome::QueuedOffline { outbox_id, .. } => {
                *last_outbox_dep = Some(outbox_id);
                report.queued_offline_todos += 1;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn distribute_peer_tracker(
        &self,
        event: &CalendarEvent,
        ordinal: usize,
        owner_handle: &str,
        item: &ExtractedMeetingActionItem,
        hub_conv_id: Option<&str>,
        goal_id: Option<&str>,
        now_ms: i64,
        report: &mut ActionDistributionReport,
        trace: &CausalTraceContext,
    ) -> Result<()> {
        let item_id = format!(
            "trk_mtg_{}_{ordinal}_{}",
            short_hash(&event.id),
            short_hash(owner_handle)
        );
        let sla_at = item
            .due_at_ms
            .filter(|&d| d > now_ms)
            .unwrap_or_else(|| now_ms.saturating_add(self.default_peer_sla_hours * HOUR_MS));

        let mut refs = vec![format!("event:{}", event.id)];
        if let Some(hid) = event.source_inbox_id {
            refs.push(format!("aumn-hub:{hid}"));
        }
        if let Some(gid) = goal_id {
            refs.push(format!("goal:{gid}"));
        }

        let draft = WaitingOnTrackerDraft {
            item_id: item_id.clone(),
            title: format!("[Waiting on {owner_handle}] {}", item.title),
            counterparty: owner_handle.to_owned(),
            background: format!("Action agreed during meeting `{}`", event.title),
            current_state: format!("Awaiting post-meeting deliverable from {owner_handle}"),
            status: "active".to_owned(),
            goal_id: goal_id.map(str::to_owned),
            source_hub_id: event.source_inbox_id.unwrap_or(0),
            source_channel: "meeting_recap".to_owned(),
            conversation_id: hub_conv_id.map(str::to_owned),
            promised_due_at_ms: item.due_at_ms,
            sla_followup_at_ms: sla_at,
            priority: item.priority.clamp(1, 4),
            refs,
            created_at_ms: now_ms,
        };

        self.ledger.upsert_waiting_tracker(&draft, now_ms)?;
        if self.client.config().cal.enabled {
            let _ = self
                .client
                .sync_cal_tracking_resilient(
                    draft.to_cal_tracking_sync_json(),
                    &item_id,
                    Some(format!("post_mtg_trk:{item_id}")),
                    trace,
                )
                .await?;
        }
        self.client.lineage().record_link(ProvenanceLink {
            trace_id: trace.trace_id.clone(),
            from_entity: TrilogyEntityUri::cal_event(&event.id),
            to_entity: TrilogyEntityUri::agent_tracking(&item_id),
            relation: "post_meeting_waiting_on".to_owned(),
            actor_service: TrilogyServiceId::AumnAgent,
            hlc: self.client.hlc().current(),
        });
        report.created_waiting_tracker_ids.push(item_id);
        Ok(())
    }
}

fn match_event_goal(event: &CalendarEvent, goals: &[CalGoal]) -> Option<String> {
    let corpus = format!("{} {}", event.title, event.description);
    goals
        .iter()
        .filter(|g| g.status == "active" || g.status == "in_progress")
        .map(|g| (g, bilingual_jaccard_similarity(&corpus, &format!("{} {}", g.title, g.summary))))
        .filter(|(_, s)| *s >= 0.18)
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(g, _)| g.id.clone())
}

fn short_hash(s: &str) -> String {
    let hex = format!("{:x}", Sha256::digest(s.as_bytes()));
    hex[..8].to_owned()
}
