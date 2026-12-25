//! Layer 4 (`reconciler`): Unified Trilogy Briefing, SLA Escalation, Smart Focus/DND Sync,
//! 3-Way Cross-Repo State Reconciler, Supervised Daemon, and 12 Rich `rig_core::tool::Tool`s.

pub mod agent_tools;
pub mod daemon;
pub mod drift_detector;
pub mod focus_dnd_sync;
pub mod sla_escalator;
pub mod state_healer;
pub mod unified_briefing;

pub use agent_tools::{
    TRILOGY_AGENT_TOOL_NAMES, TrilogyApprovalActionArgs, TrilogyApprovalActionTool,
    TrilogyCompileInboxArgs, TrilogyCompileInboxTool, TrilogyDistributeNotesArgs,
    TrilogyDistributeNotesTool, TrilogyFocusGateArgs, TrilogyFocusGateTool,
    TrilogyMeetingDossierArgs, TrilogyMeetingDossierTool, TrilogyOutboxControlArgs,
    TrilogyOutboxControlTool, TrilogyReconcileDriftArgs, TrilogyReconcileDriftTool,
    TrilogyResolveConflictArgs, TrilogyResolveConflictTool, TrilogySlaAuditArgs,
    TrilogySlaAuditTool, TrilogyStatusArgs, TrilogyStatusTool, TrilogyTraceLineageArgs,
    TrilogyTraceLineageTool, TrilogyUnifiedBriefingArgs, TrilogyUnifiedBriefingTool,
    register_trilogy_tools,
};
pub use daemon::{DaemonMaintenanceReport, TrilogyDaemonConfig, TrilogyFederationDaemon};
pub use drift_detector::{
    AuthorityDomainPolicy, DriftAnomaly, DriftAuditReport, DriftSeverity, ThreeWayWorldSnapshot,
    TrilogyDriftDetector,
};
pub use focus_dnd_sync::{
    ActiveGateStatus, FocusDndConfig, FocusDndSynchronizer, GateRoutingDecision,
    NotificationGateMode,
};
pub use sla_escalator::{
    SlaAuditSweepReport, SlaBreachTier, SlaDomain, SlaEscalationEngine, SlaFinding, SlaPolicyConfig,
};
pub use state_healer::{
    ReconciliationExecutionReport, ReconciliationPlan, ReconciliationRepairStep,
    StepExecutionDetail, TrilogyStateHealer,
};
pub use unified_briefing::{
    BriefingAgendaItem, BriefingConflictPair, BriefingGoalProgress, BriefingSynthesisInputs,
    BriefingVipThreadItem, TrilogyBriefingEdition, UnifiedBriefingCompiler, UnifiedTrilogyBriefing,
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    use axum::{
        Json, Router,
        extract::{Path, State},
        routing::{get, patch, post},
    };
    use rig_core::tool::{Tool, ToolContext};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;

    use super::*;
    use crate::trilogy_federation::inbox_to_cal::{
        ClusterLifecycleState, DraftProposalCluster, WaitingOnTrackerDraft,
    };
    use crate::trilogy_federation::transport::{
        ProvenanceLink, STREAM_HUB_INBOX, TrilogyEntityUri, TrilogyServiceId,
    };

    #[tokio::test]
    async fn three_way_reconciler_focus_dnd_leases_sla_briefing_and_all_12_tools() {
        #[derive(Clone, Default)]
        struct ReconcileMock {
            dismissed_events: Arc<Mutex<Vec<String>>>,
            synced_trackers: Arc<Mutex<Vec<Value>>>,
            patched_hub_policies: Arc<Mutex<Vec<(String, String)>>>,
            acked_cursors: Arc<Mutex<Vec<i64>>>,
        }

        let mock = ReconcileMock::default();
        let now_anchor = crate::store::now_ms();

        let hub_app = Router::new()
            .route(
                "/healthz",
                get(|| async { Json(json!({"ok": true, "protocol_version": "1.2.0", "latest_event_id": 50})) }),
            )
            .route(
                "/v1/consumers/{id}",
                get(|| async {
                    Json(json!({
                        "consumer_id": "aumn-agent-trilogy",
                        "last_event_id": 40,
                        "latest_inbox_id": 50
                    }))
                }),
            )
            .route(
                "/v1/consumers/{id}/backlog",
                get(|| async {
                    Json(json!({
                        "consumer_id": "aumn-agent-trilogy",
                        "last_event_id": 40,
                        "latest_event_id": 50,
                        "unread_count": 10,
                        "by_source": [{"source": "slack", "unread_count": 7, "oldest_event_id": 41, "oldest_received_at_ms": 1000}]
                    }))
                }),
            )
            .route(
                "/v1/consumers/{id}/ack",
                post(|State(st): State<ReconcileMock>, Json(body): Json<Value>| async move {
                    if let Some(id) = body.get("id").and_then(Value::as_i64) {
                        st.acked_cursors.lock().unwrap().push(id);
                    }
                    Json(json!({"consumer_id": "aumn-agent-trilogy", "last_event_id": body["id"]}))
                }),
            )
            .route(
                "/v1/conversations",
                get(|| async {
                    Json(json!({
                        "conversations": [
                            {"source": "slack", "conversation_id": "muted_spam", "chat_type": "group", "policy": "mute", "updated_at_ms": 1000},
                            {"source": "slack", "conversation_id": "eng_general", "chat_type": "group", "policy": "normal", "updated_at_ms": 1000}
                        ]
                    }))
                }),
            )
            .route(
                "/v1/conversations/{source}/{cid}",
                patch(|State(st): State<ReconcileMock>, Path((src, cid)): Path<(String, String)>, Json(body): Json<Value>| async move {
                    let pol = body["policy"].as_str().unwrap_or("normal").to_owned();
                    st.patched_hub_policies.lock().unwrap().push((format!("{src}:{cid}"), pol.clone()));
                    Json(json!({
                        "source": src,
                        "conversation_id": cid,
                        "chat_type": "group",
                        "policy": pol,
                        "updated_at_ms": 2000
                    }))
                }),
            )
            .route(
                "/v1/inbox",
                get(move || async move {
                    Json(json!({
                        "events": [{
                            "id": 49,
                            "source": "slack",
                            "conversation_id": "vip_exec",
                            "chat_type": "single",
                            "sender_id": "cto",
                            "sender_name": "CTO",
                            "body": "Urgent: need latency numbers for board deck",
                            "occurred_at_ms": now_anchor - 120 * 60_000,
                            "received_at_ms": now_anchor - 120 * 60_000,
                            "policy": "priority"
                        }],
                        "next_cursor": 49,
                        "latest_event_id": 50,
                        "has_more": false
                    }))
                }),
            )
            .with_state(mock.clone());

        let cal_app = Router::new()
            .route("/healthz", get(|| async { Json(json!({"status": "ok"})) }))
            .route("/v1/workdays", get(|| async { Json(json!({"days": []})) }))
            .route(
                "/v1/events",
                get(move || async move {
                    Json(json!({
                        "events": [
                            {
                                "id": "evt_orphan_muted",
                                "source": "agent",
                                "title": "Spam Vendor Demo",
                                "start_at_ms": now_anchor + 7_200_000,
                                "end_at_ms": now_anchor + 9_000_000,
                                "timezone": "Asia/Shanghai",
                                "status": "tentative",
                                "version": 1
                            },
                            {
                                "id": "evt_focus_now",
                                "source": "local",
                                "title": "Deep Work Focus Block",
                                "category": "focus",
                                "start_at_ms": now_anchor - 15 * 60_000,
                                "end_at_ms": now_anchor + 45 * 60_000,
                                "timezone": "Asia/Shanghai",
                                "status": "confirmed",
                                "version": 1
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/v1/events/{id}",
                get(move |Path(id): Path<String>| async move {
                    Json(json!({
                        "id": id,
                        "source": "local",
                        "title": "Deep Work Focus Block",
                        "category": "focus",
                        "start_at_ms": now_anchor - 15 * 60_000,
                        "end_at_ms": now_anchor + 45 * 60_000,
                        "timezone": "Asia/Shanghai",
                        "status": "confirmed",
                        "version": 1
                    }))
                }),
            )
            .route(
                "/v1/events/{id}/dismiss",
                post(|State(st): State<ReconcileMock>, Path(id): Path<String>| async move {
                    st.dismissed_events.lock().unwrap().push(id.clone());
                    Json(json!({
                        "id": id,
                        "source": "agent",
                        "title": "Spam Vendor Demo",
                        "start_at_ms": 1000,
                        "end_at_ms": 2000,
                        "status": "dismissed",
                        "version": 2
                    }))
                }),
            )
            .route(
                "/v1/todos",
                get(move || async move {
                    Json(json!({
                        "todos": [{
                            "id": "td_p0_overdue",
                            "title": "Finalize Q4 Security Signoff",
                            "priority": 1,
                            "due_at_ms": now_anchor - 30 * 60_000,
                            "status": "todo",
                            "version": 1
                        }]
                    }))
                }),
            )
            .route("/v1/goals", get(|| async { Json(json!({"goals": []})) }))
            .route(
                "/v1/sync",
                get(|| async {
                    Json(json!({
                        "cursor_ms": 1000,
                        "events": [],
                        "todos": [],
                        "goals": [],
                        "tracked_items": [],
                        "tracked_updates": []
                    }))
                }),
            )
            .route(
                "/v1/tracking/sync",
                post(|State(st): State<ReconcileMock>, Json(body): Json<Value>| async move {
                    st.synced_trackers.lock().unwrap().push(body);
                    Json(json!({"ok": true}))
                }),
            )
            .with_state(mock.clone());

        let hub_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub_addr = hub_l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(hub_l, hub_app).await.unwrap() });

        let cal_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cal_addr = cal_l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(cal_l, cal_app).await.unwrap() });

        let mut cfg = TrilogyDaemonConfig::default();
        cfg.transport.hub.http_base_url = format!("http://{hub_addr}");
        cfg.transport.cal.http_base_url = format!("http://{cal_addr}");
        cfg.sla.vip_senders = BTreeSet::from(["cto".to_owned()]);

        let daemon = Arc::new(TrilogyFederationDaemon::new_in_memory(cfg).unwrap());

        // Seed 3 deliberate cross-repo drift conditions:
        // (a) Proposal cluster from `muted_spam` conversation
        daemon
            .compiler()
            .store()
            .upsert_cluster(&DraftProposalCluster {
                cluster_id: "clst_muted_1".to_owned(),
                entity_flavor: "event".to_owned(),
                source: "slack".to_owned(),
                conversation_id: Some("muted_spam".to_owned()),
                ics_uid: None,
                title: "Spam Vendor Demo".to_owned(),
                title_simhash: 42,
                description: String::new(),
                location: None,
                conference_url: None,
                start_at_ms: now_anchor + 7_200_000,
                end_at_ms: now_anchor + 9_000_000,
                all_day: false,
                timezone: "Asia/Shanghai".to_owned(),
                priority: 3,
                confidence: 0.8,
                peer_confirmations: 0,
                participants: Vec::new(),
                source_hub_ids: vec![20],
                cal_entity_id: Some("evt_orphan_muted".to_owned()),
                cal_entity_version: Some(1),
                agent_tracking_id: None,
                state: ClusterLifecycleState::DraftTentative,
                first_message_at_ms: now_anchor - 60_000,
                last_message_at_ms: now_anchor - 60_000,
            })
            .unwrap();

        // (b) Active waiting-on tracker missing from `aumn-cal` `/v1/tracking` board
        daemon
            .compiler()
            .store()
            .upsert_waiting_tracker(
                &WaitingOnTrackerDraft {
                    item_id: "trk_missing_on_cal".to_owned(),
                    title: "Legal NDA redlines".to_owned(),
                    counterparty: "legal_team".to_owned(),
                    background: "Promised yesterday".to_owned(),
                    current_state: "overdue".to_owned(),
                    status: "active".to_owned(),
                    goal_id: None,
                    source_hub_id: 33,
                    source_channel: "email".to_owned(),
                    conversation_id: None,
                    promised_due_at_ms: Some(now_anchor - 3_600_000),
                    sla_followup_at_ms: now_anchor - 3_600_000,
                    priority: 1,
                    refs: vec!["aumn-hub:33".to_owned()],
                    created_at_ms: now_anchor - 86_400_000,
                },
                now_anchor,
            )
            .unwrap();

        // (c) Local hub cursor skewed AHEAD of remote head (999 > 50)!
        daemon
            .client()
            .cursors()
            .ensure_stream(STREAM_HUB_INBOX, TrilogyServiceId::AumnHub, "aumn-agent-trilogy", 999, now_anchor)
            .unwrap();

        // Seed lineage link for Tool 11 (`trilogy_trace_lineage`)
        daemon.client().lineage().record_link(ProvenanceLink {
            trace_id: "b".repeat(32),
            from_entity: TrilogyEntityUri::hub_message(49),
            to_entity: TrilogyEntityUri::cal_event("evt_focus_now"),
            relation: "scheduled_focus".to_owned(),
            actor_service: TrilogyServiceId::AumnAgent,
            hlc: daemon.client().hlc().tick(now_anchor),
        });

        assert_eq!(TRILOGY_AGENT_TOOL_NAMES.len(), 12);
        let mut tctx = ToolContext::new();

        // Exercise Focus Gate sync (`trilogy_focus_gate`): leases `eng_general` -> `digest_only` during active focus block!
        let gate_tool = TrilogyFocusGateTool::new(daemon.clone());
        let gate_res = gate_tool
            .call(&mut tctx, TrilogyFocusGateArgs { op: "sync".into(), duration_mins: None, reason: None })
            .await
            .unwrap();
        assert_eq!(gate_res["mode"], json!("focus_deep_work_batch"));
        assert_eq!(mock.patched_hub_policies.lock().unwrap().len(), 1);
        assert_eq!(mock.patched_hub_policies.lock().unwrap()[0].1, "digest_only");

        // Exercise 3-way Drift Reconciler (`trilogy_reconcile_drift`): dry_run first, then live heal!
        let rec_tool = TrilogyReconcileDriftTool::new(daemon.clone());
        let preview = rec_tool
            .call(&mut tctx, TrilogyReconcileDriftArgs { dry_run: true })
            .await
            .unwrap();
        assert_eq!(preview["drift_audit"]["anomalies"].as_array().unwrap().len(), 3);
        assert_eq!(preview["reconciliation"]["succeeded"], json!(0));

        let healed = rec_tool
            .call(&mut tctx, TrilogyReconcileDriftArgs { dry_run: false })
            .await
            .unwrap();
        assert_eq!(healed["reconciliation"]["succeeded"], json!(3));
        assert_eq!(mock.dismissed_events.lock().unwrap().as_slice(), &["evt_orphan_muted"]);
        assert_eq!(mock.synced_trackers.lock().unwrap().len(), 1);
        assert_eq!(
            daemon.client().cursors().get_cursor(STREAM_HUB_INBOX).unwrap().unwrap().committed_cursor,
            50
        );

        // Exercise Unified Briefing (`trilogy_unified_briefing`), SLA Audit (`trilogy_sla_audit`),
        // Status (`trilogy_federation_status`), Lineage (`trilogy_trace_lineage`), Dossier, and Outbox tools!
        let brf = TrilogyUnifiedBriefingTool::new(daemon.clone())
            .call(&mut tctx, TrilogyUnifiedBriefingArgs { edition: Some("morning".into()), date: None })
            .await
            .unwrap();
        assert!(brf["markdown"].as_str().unwrap().contains("Deep Work Focus Block"));
        assert_eq!(brf["hub_unread_total"], json!(10));

        let sla = TrilogySlaAuditTool::new(daemon.clone())
            .call(&mut tctx, TrilogySlaAuditArgs { domain: None })
            .await
            .unwrap();
        assert!(sla["findings"].as_array().unwrap().len() >= 2);

        let lin = TrilogyTraceLineageTool::new(daemon.clone())
            .call(&mut tctx, TrilogyTraceLineageArgs { entity_uri: "aumn-hub:49".into(), max_depth: Some(3) })
            .await
            .unwrap();
        assert_eq!(lin["downstream_entities"].as_array().unwrap().len(), 1);

        let st = TrilogyStatusTool::new(daemon.clone())
            .call(&mut tctx, TrilogyStatusArgs { refresh_handshakes: true })
            .await
            .unwrap();
        assert_eq!(st["registered_tools"].as_array().unwrap().len(), 12);

        let obx = TrilogyOutboxControlTool::new(daemon.clone())
            .call(&mut tctx, TrilogyOutboxControlArgs { op: "summary".into(), outbox_id: None, limit: None })
            .await
            .unwrap();
        assert_eq!(obx["dead_letter_count"], json!(0));
    }
}
