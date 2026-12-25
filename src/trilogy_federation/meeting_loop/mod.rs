//! Layer 3 (`meeting_loop`): Cal-to-Agent-to-Hub Meeting Lifecycle & Negotiation Loop.
//!
//! Provides T-30m pre-meeting executive dossiers, attendee open-thread harvesting from `aumn-hub`,
//! readiness & prep-block planning, interactive Telegram/Slack/Feishu/plain-text approval cards,
//! multi-round counter-proposal negotiation FSM, and post-meeting action-item writeback across
//! `aumn-cal`, `agent.db`, and `aumn-hub`.

pub mod action_distributor;
pub mod agenda_prep_planner;
pub mod approval_cards;
pub mod dossier_synthesizer;
pub mod lifecycle_engine;
pub mod negotiation_fsm;
pub mod participant_graph;
pub mod post_meeting_notes;

pub use action_distributor::{ActionDistributionReport, PostMeetingActionDistributor};
pub use agenda_prep_planner::{
    MeetingReadinessAudit, MeetingReadinessPlanner, ReadinessGap, ReadinessPlannerConfig,
    SuggestedPrepBlock,
};
pub use approval_cards::{
    ApprovalCardBundle, ApprovalCardDecision, IssuedApprovalCard, OmniApprovalCardEngine,
    TELEGRAM_MAX_CALLBACK_BYTES, VerifiedApprovalCallback,
};
pub use dossier_synthesizer::{
    DossierGoalContext, DossierRelatedAction, DossierSynthesizerConfig, MeetingExecutiveDossier,
    PreMeetingDossierSynthesizer,
};
pub use lifecycle_engine::{
    ApprovalExecutionOutcome, MeetingLifecycleConfig, MeetingLifecycleEngine,
    PreMeetingSweepOutcome,
};
pub use negotiation_fsm::{
    NegotiationSession, NegotiationStage, NegotiationStateMachine, PeerNegotiationReply,
    compose_counter_proposal_message,
};
pub use participant_graph::{
    OpenThreadLoop, ParticipantContextSummary, ParticipantHistoryResolver, ParticipantIdentity,
};
pub use post_meeting_notes::{
    ActionOwnerKind, ExtractedMeetingActionItem, KeyMeetingDecision, ParsedPostMeetingNotes,
    PostMeetingNotesParser,
};

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{
        Json, Router,
        extract::{Path, State},
        http::StatusCode,
        routing::{get, post},
    };
    use serde_json::{Value, json};
    use tokio::net::TcpListener;

    use super::*;
    use crate::inbox_client::InboxEvent;
    use crate::trilogy_federation::inbox_to_cal::{
        CompilerLedgerStore, ConflictSeverity, RecommendedSlot, ScheduleConflictReport,
    };
    use crate::trilogy_federation::transport::{
        CausalLineageLedger, FederationCircuitMatrix, FederationCursorStore, FederationOutboxStore,
        TrilogyDualClient, TrilogyTransportConfig,
    };

    #[test]
    fn telegram_hmac_approval_card_fits_64_bytes_and_blocks_replays() {
        let engine = OmniApprovalCardEngine::new("unit-test-secret", 600_000);
        let conflict = ScheduleConflictReport {
            requested_start_ms: 1_798_095_600_000,
            requested_end_ms: 1_798_099_200_000,
            timezone: "Asia/Shanghai".to_owned(),
            severity: ConflictSeverity::HardConfirmedConflict,
            colliding_events: Vec::new(),
            total_confirmed_overlap_mins: 45,
            holiday_warning: None,
            off_hours_warning: None,
            recommended_alternatives: vec![RecommendedSlot {
                start_at_ms: 1_798_102_800_000,
                end_at_ms: 1_798_106_400_000,
                local_label: "2026-12-24 17:00–18:00".to_owned(),
                score: 0.94,
                shift_from_requested_mins: 120,
                rationale: "conflict-free".to_owned(),
            }],
        };

        let bundle = engine
            .issue_conflict_or_proposal_card(
                "neg_sess_1",
                Some("tg:chat_42"),
                "evt_conflict_9",
                3,
                "Partner API Negotiation",
                &conflict,
                10_000,
            )
            .expect("issue approval card");

        let rows = bundle.telegram_reply_markup["inline_keyboard"]
            .as_array()
            .expect("keyboard rows");
        let mut slot_cb = String::new();
        for row in rows {
            for btn in row.as_array().unwrap() {
                let cb = btn["callback_data"].as_str().unwrap();
                assert!(cb.len() <= TELEGRAM_MAX_CALLBACK_BYTES, "cb too long: {cb}");
                if cb.contains(":s0:") {
                    slot_cb = cb.to_owned();
                }
            }
        }
        assert!(!slot_cb.is_empty());

        let verified = engine
            .verify_and_consume_callback(&slot_cb, Some(3), 20_000)
            .expect("valid callback");
        assert_eq!(
            verified.decision,
            ApprovalCardDecision::PickAlternativeSlot { slot_index: 0 }
        );
        assert!(verified.chosen_slot.is_some());

        // Single-use replay rejection!
        assert!(engine.verify_and_consume_callback(&slot_cb, Some(3), 21_000).is_err());
    }

    #[tokio::test]
    async fn full_t30_dossier_negotiation_and_post_meeting_closed_loop() {
        #[derive(Clone, Default)]
        struct LoopMock {
            confirmed_events: Arc<Mutex<Vec<String>>>,
            created_todos: Arc<Mutex<Vec<Value>>>,
            synced_trackers: Arc<Mutex<Vec<Value>>>,
            hub_markers: Arc<Mutex<Vec<Value>>>,
        }

        let mock = LoopMock::default();
        let now_anchor: i64 = "2026-12-24T13:35:00+08:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();
        let mtg_start = now_anchor + 25 * 60_000; // T-25m (inside T-30m dossier window!)
        let mtg_end = mtg_start + 45 * 60_000;

        let hub_router = Router::new()
            .route(
                "/v1/inbox",
                get(move || async move {
                    Json(json!({
                        "events": [{
                            "id": 501,
                            "source": "slack",
                            "conversation_id": "chan_partner",
                            "chat_type": "group",
                            "sender_id": "alice@partner.io",
                            "sender_name": "Alice Chen",
                            "body": "Could you confirm the rate-limit quota numbers before our call?",
                            "occurred_at_ms": now_anchor - 3_600_000,
                            "received_at_ms": now_anchor - 3_600_000,
                            "policy": "priority"
                        }],
                        "next_cursor": 501,
                        "latest_event_id": 501,
                        "has_more": false
                    }))
                }),
            )
            .route(
                "/webhooks/custom",
                post(|State(st): State<LoopMock>, Json(body): Json<Value>| async move {
                    st.hub_markers.lock().unwrap().push(body);
                    Json(json!({"ok": true, "id": 999, "duplicate": false}))
                }),
            )
            .with_state(mock.clone());

        let cal_router = Router::new()
            .route(
                "/v1/events",
                get(move || async move {
                    Json(json!({
                        "events": [{
                            "id": "evt_partner_sync",
                            "source": "agent",
                            "source_ref": "aumn-hub:501",
                            "title": "Sync with Alice Chen - Partner API",
                            "description": "- Quota alignment\n- Rollout timeline",
                            "location": Value::Null,
                            "category": "meeting",
                            "start_at_ms": mtg_start,
                            "end_at_ms": mtg_end,
                            "timezone": "Asia/Shanghai",
                            "status": "tentative",
                            "version": 2
                        }]
                    }))
                }),
            )
            .route(
                "/v1/events/{id}",
                get(move |Path(id): Path<String>| async move {
                    Json(json!({
                        "id": id,
                        "source": "agent",
                        "source_ref": "aumn-hub:501",
                        "title": "Sync with Alice Chen - Partner API",
                        "description": "- Quota alignment",
                        "start_at_ms": mtg_start,
                        "end_at_ms": mtg_end,
                        "timezone": "Asia/Shanghai",
                        "status": "tentative",
                        "version": 2
                    }))
                })
                .patch(move |Path(id): Path<String>, Json(body): Json<Value>| async move {
                    Json(json!({
                        "id": id,
                        "source": "agent",
                        "title": "Sync with Alice Chen - Partner API",
                        "start_at_ms": body.get("start_at_ms").cloned().unwrap_or(json!(mtg_start)),
                        "end_at_ms": body.get("end_at_ms").cloned().unwrap_or(json!(mtg_end)),
                        "timezone": "Asia/Shanghai",
                        "status": "tentative",
                        "version": 3
                    }))
                }),
            )
            .route(
                "/v1/events/{id}/confirm",
                post(move |State(st): State<LoopMock>, Path(id): Path<String>| async move {
                    st.confirmed_events.lock().unwrap().push(id.clone());
                    Json(json!({
                        "id": id,
                        "source": "agent",
                        "title": "Sync with Alice Chen - Partner API",
                        "start_at_ms": mtg_start,
                        "end_at_ms": mtg_end,
                        "timezone": "Asia/Shanghai",
                        "status": "confirmed",
                        "version": 3
                    }))
                }),
            )
            .route("/v1/todos", get(|| async { Json(json!({"todos": []})) }).post(
                |State(st): State<LoopMock>, Json(body): Json<Value>| async move {
                    st.created_todos.lock().unwrap().push(body.clone());
                    (
                        StatusCode::CREATED,
                        Json(json!({
                            "id": "td_post_1",
                            "title": body["title"],
                            "scheduled_event_id": body["scheduled_event_id"],
                            "status": "todo",
                            "version": 1
                        })),
                    )
                },
            ))
            .route(
                "/v1/goals",
                get(|| async {
                    Json(json!({
                        "goals": [{
                            "id": "goal_partner_api",
                            "title": "Partner API v2 Launch",
                            "summary": "Quota and gateway readiness",
                            "progress_pct": 65,
                            "status": "active",
                            "version": 1
                        }]
                    }))
                }),
            )
            .route(
                "/v1/tracking/sync",
                post(|State(st): State<LoopMock>, Json(body): Json<Value>| async move {
                    st.synced_trackers.lock().unwrap().push(body);
                    Json(json!({"ok": true}))
                }),
            )
            .with_state(mock.clone());

        let hub_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub_addr = hub_l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(hub_l, hub_router).await.unwrap() });

        let cal_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cal_addr = cal_l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(cal_l, cal_router).await.unwrap() });

        let mut tcfg = TrilogyTransportConfig::default();
        tcfg.hub.http_base_url = format!("http://{hub_addr}");
        tcfg.cal.http_base_url = format!("http://{cal_addr}");

        let client = TrilogyDualClient::new(
            tcfg,
            FederationCursorStore::open_in_memory().unwrap(),
            FederationOutboxStore::open_in_memory().unwrap(),
            Arc::new(FederationCircuitMatrix::default()),
            Arc::new(CausalLineageLedger::new(256)),
        )
        .unwrap();

        let engine = MeetingLifecycleEngine::new(
            MeetingLifecycleConfig::default(),
            client.clone(),
            CompilerLedgerStore::open_in_memory().unwrap(),
            NegotiationStateMachine::open_in_memory().unwrap(),
        )
        .unwrap();

        let trace = client.new_trace("lifecycle_e2e", None);

        // 1. T-30m sweep synthesizes dossier with Alice's unanswered question & missing-join-link readiness gap!
        let sweep = engine.run_pre_meeting_sweep(now_anchor, &trace).await.unwrap();
        assert_eq!(sweep.dossiers.len(), 1);
        assert!(sweep.dossiers[0].markdown_brief.contains("Alice Chen"));
        assert!(sweep.dossiers[0].markdown_brief.contains("rate-limit quota"));
        assert!(!sweep.readiness_audits[0].gaps.is_empty());

        // Idempotent second sweep emits 0 duplicate dossiers!
        let sweep_again = engine.run_pre_meeting_sweep(now_anchor + 1_000, &trace).await.unwrap();
        assert_eq!(sweep_again.dossiers.len(), 0);

        // 2. Counter-proposal negotiation roundtrip -> peer replies "Option 1 works!" -> auto-confirms Cal event!
        let alt_slot = RecommendedSlot {
            start_at_ms: mtg_start + 3_600_000,
            end_at_ms: mtg_end + 3_600_000,
            local_label: "2026-12-24 15:00–15:45".to_owned(),
            score: 0.91,
            shift_from_requested_mins: 60,
            rationale: "free".to_owned(),
        };
        let conflict = ScheduleConflictReport {
            requested_start_ms: mtg_start,
            requested_end_ms: mtg_end,
            timezone: "Asia/Shanghai".to_owned(),
            severity: ConflictSeverity::SoftTentativeOverlap,
            colliding_events: Vec::new(),
            total_confirmed_overlap_mins: 0,
            holiday_warning: None,
            off_hours_warning: None,
            recommended_alternatives: vec![alt_slot],
        };
        let ev_obj = client.get_cal_event("evt_partner_sync", &trace).await.unwrap();
        let (_sess, _card) = engine
            .create_approval_card_for_event(
                &ev_obj,
                &conflict,
                Some("slack"),
                Some("chan_partner"),
                Some("tg:100"),
                now_anchor,
            )
            .unwrap();
        // User replies plain-text "2" (Reschedule to Option 1) -> posts counter-proposal to Hub!
        let user_out = engine
            .handle_text_approval_reply("tg:100", "2", now_anchor + 2_000, &trace)
            .await
            .unwrap();
        assert!(matches!(
            user_out,
            ApprovalExecutionOutcome::CounterProposedReschedule { hub_message_posted: true, .. }
        ));

        // Peer replies in `chan_partner` accepting Option 1 -> engine auto-confirms `evt_partner_sync`!
        let peer_msg = InboxEvent {
            id: 502,
            source: "slack".to_owned(),
            external_id: None,
            conversation_id: Some("chan_partner".to_owned()),
            chat_type: "group".to_owned(),
            conversation_title: None,
            conversation_alias: None,
            display_title: None,
            sender_id: Some("alice@partner.io".to_owned()),
            sender_name: Some("Alice Chen".to_owned()),
            title: None,
            body: "Option 1 works great for us, thanks!".to_owned(),
            occurred_at_ms: Some(now_anchor + 5_000),
            received_at_ms: now_anchor + 5_000,
            policy: None,
            meta_json: json!({}),
        };
        let peer_res = engine
            .process_inbound_negotiation_reply(&peer_msg, now_anchor + 5_000, &trace)
            .await
            .unwrap();
        assert!(matches!(peer_res, PeerNegotiationReply::AcceptedOfferedSlot { .. }));
        assert_eq!(mock.confirmed_events.lock().unwrap().len(), 1);

        // 3. Post-meeting notes distribution -> 1 self CalTodo, 1 peer WaitingOnTracker, 1 Hub recap marker!
        let notes = "\
# Decisions
- Agreed: Set Partner API burst quota to 5,000 req/s

# Action Items
- [ ] Publish updated OpenAPI quota headers by 2026-12-26 18:00
- [ ] @alice to share staging webhook TLS certificate tomorrow at 3pm
";
        let dist = engine
            .process_post_meeting_notes("evt_partner_sync", notes, Some("chan_partner"), &trace)
            .await
            .unwrap();
        assert_eq!(dist.decisions_count, 1);
        assert_eq!(dist.created_todo_ids.len(), 1);
        assert_eq!(dist.created_waiting_tracker_ids.len(), 1);
        assert!(dist.hub_followup_posted);
        assert_eq!(mock.created_todos.lock().unwrap().len(), 1);
        assert_eq!(mock.synced_trackers.lock().unwrap().len(), 1);
        assert_eq!(mock.hub_markers.lock().unwrap().len(), 2); // counter-proposal + post-meeting recap!
    }
}
