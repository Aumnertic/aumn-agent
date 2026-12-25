//! Layer 2 (`inbox_to_cal`): Hub-to-Cal Autonomous Intent & Schedule Compiler.
//!
//! Turns inbound `aumn-hub` messages, emails, and IM threads into structured `aumn-cal` event
//! proposals, in-place reschedule patches, cancellations, deadline todos, waiting-on trackers,
//! and conflict-checked free-slot recommendations.

pub mod compiler_store;
pub mod conflict_analyzer;
pub mod dedup_correlator;
pub mod intent_extractor;
pub mod pipeline;
pub mod temporal_parser;
pub mod thread_digest;
pub mod todo_tracker_compiler;

pub use compiler_store::CompilerLedgerStore;
pub use conflict_analyzer::{
    CollidingEventSummary, ConflictAnalyzerConfig, ConflictSeverity, RecommendedSlot,
    ScheduleConflictAnalyzer, ScheduleConflictReport, synthesize_free_slots_from_events,
};
pub use dedup_correlator::{
    ClusterLifecycleState, CorrelationDecision, DedupCorrelatorConfig, DraftProposalCluster,
    ProposalDraftCorrelator, bilingual_jaccard_similarity, compute_bilingual_simhash,
    hamming_distance_u64, tokenize_bilingual_topic,
};
pub use intent_extractor::{CompiledIntentKind, ExtractedHubIntent, HubIntentExtractor};
pub use pipeline::{
    CompilationBatchReport, HubToCalCompiler, HubToCalCompilerConfig, MessageCompilationAction,
};
pub use temporal_parser::{
    BilingualTemporalParser, DEFAULT_MEETING_DURATION_MS, InlineIcsInvite, ParsedTemporalAnchor,
};
pub use thread_digest::{
    ParticipantConsensusEntry, ParticipantSlotStance, RelativeShiftDelta, ThreadContextSynthesizer,
    ThreadConversationDigest, parse_relative_shift_delta,
};
pub use todo_tracker_compiler::{
    CompiledTodoProposal, TodoTrackerCompiler, TodoTrackerCompilerConfig, WaitingOnTrackerDraft,
};

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{
        Json, Router,
        extract::{Path, State},
        http::StatusCode,
        routing::{get, patch, post},
    };
    use serde_json::{Value, json};
    use tokio::net::TcpListener;

    use super::*;
    use crate::inbox_client::InboxEvent;
    use crate::trilogy_federation::transport::{
        CausalLineageLedger, FederationCircuitMatrix, FederationCursorStore, FederationOutboxStore,
        TrilogyDualClient, TrilogyTransportConfig,
    };

    fn make_inbox_event(
        id: i64,
        source: &str,
        conv_id: &str,
        sender: &str,
        title: Option<&str>,
        body: &str,
        at_ms: i64,
    ) -> InboxEvent {
        InboxEvent {
            id,
            source: source.to_owned(),
            external_id: Some(format!("ext_{id}")),
            conversation_id: Some(conv_id.to_owned()),
            chat_type: "group".to_owned(),
            conversation_title: Some("Platform Architecture".to_owned()),
            conversation_alias: None,
            display_title: Some("Platform Architecture".to_owned()),
            sender_id: Some(sender.to_owned()),
            sender_name: Some(sender.to_owned()),
            title: title.map(str::to_owned),
            body: body.to_owned(),
            occurred_at_ms: Some(at_ms),
            received_at_ms: at_ms,
            policy: Some("normal".to_owned()),
            meta_json: json!({}),
        }
    }

    #[test]
    fn bilingual_temporal_and_inline_ics_parsing() {
        // Anchor: 2026-12-23 10:00:00+08:00 (Wednesday)
        let ref_ms = jiff::Timestamp::from_second(1_798_000_800).unwrap().as_millisecond();
        let parser = BilingualTemporalParser::new("Asia/Shanghai");

        let cjk = parser
            .parse_natural("我们明天下午3点半开个评审会，预计1小时", ref_ms)
            .expect("parse CJK tomorrow 15:30 1h");
        assert!(!cjk.all_day);
        assert_eq!(cjk.duration_mins(), 60);

        let en = parser
            .parse_natural("Please submit the security audit report by next Tuesday at 5pm", ref_ms)
            .expect("parse EN deadline");
        assert!(en.is_deadline_only);

        let ics_body = "Hi team,\r\nBEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:trilogy-uid-99@aumn\r\nSUMMARY:Trilogy Design Review\r\nLOCATION:https://zoom.us/j/123456789\r\nDTSTART;TZID=Asia/Shanghai:20261228T140000\r\nDTEND;TZID=Asia/Shanghai:20261228T150000\r\nATTENDEE:mailto:alice@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR";
        let ics = parser.parse_inline_ics(ics_body).unwrap().expect("parse inline VEVENT");
        assert_eq!(ics.uid.as_deref(), Some("trilogy-uid-99@aumn"));
        assert_eq!(ics.summary, "Trilogy Design Review");
        assert_eq!(ics.temporal.duration_mins(), 60);
    }

    #[tokio::test]
    async fn multi_message_chat_negotiation_updates_single_draft_and_detects_conflicts() {
        #[derive(Clone, Default)]
        struct MockCal {
            proposals_created: Arc<Mutex<Vec<Value>>>,
            patches_applied: Arc<Mutex<Vec<(String, Value)>>>,
            todos_created: Arc<Mutex<Vec<Value>>>,
            trackers_synced: Arc<Mutex<Vec<Value>>>,
        }

        let mock = MockCal::default();
        // Existing confirmed meeting 2026-12-24 15:00..16:00+08:00 (`1798095600000..1798099200000`)
        let existing_start: i64 = "2026-12-24T15:00:00+08:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();
        let existing_end = existing_start + 3_600_000;

        let cal_router = Router::new()
            .route(
                "/v1/events",
                get(move || async move {
                    Json(json!({
                        "events": [{
                            "id": "evt_existing_board",
                            "source": "local",
                            "title": "Executive Board Sync",
                            "start_at_ms": existing_start,
                            "end_at_ms": existing_end,
                            "timezone": "Asia/Shanghai",
                            "status": "confirmed",
                            "version": 1
                        }]
                    }))
                }),
            )
            .route("/v1/workdays", get(|| async { Json(json!({"days": []})) }))
            .route(
                "/v1/goals",
                get(|| async {
                    Json(json!({
                        "goals": [{
                            "id": "goal_trilogy_q4",
                            "title": "Launch Trilogy Federation Architecture",
                            "summary": "Ship closed-loop calendar and hub sync",
                            "status": "active",
                            "version": 1
                        }]
                    }))
                }),
            )
            .route(
                "/v1/events/proposals",
                post(|State(st): State<MockCal>, Json(body): Json<Value>| async move {
                    st.proposals_created.lock().unwrap().push(body.clone());
                    (
                        StatusCode::CREATED,
                        Json(json!({
                            "id": "evt_draft_1",
                            "source": "agent",
                            "source_ref": body.get("source_ref").cloned().unwrap_or(json!("aumn-hub:10")),
                            "title": body["title"],
                            "description": body.get("description").cloned().unwrap_or(json!("")),
                            "location": body.get("location").cloned().unwrap_or(Value::Null),
                            "start_at_ms": body["start_at_ms"],
                            "end_at_ms": body["end_at_ms"],
                            "timezone": "Asia/Shanghai",
                            "status": "tentative",
                            "version": 1
                        })),
                    )
                }),
            )
            .route(
                "/v1/events/{id}",
                patch(|State(st): State<MockCal>, Path(id): Path<String>, Json(body): Json<Value>| async move {
                    let next_ver = body["version"].as_i64().unwrap_or(1) + 1;
                    st.patches_applied.lock().unwrap().push((id.clone(), body.clone()));
                    Json(json!({
                        "id": id,
                        "source": "agent",
                        "title": body.get("title").cloned().unwrap_or(json!("Patched")),
                        "location": body.get("location").cloned().unwrap_or(Value::Null),
                        "start_at_ms": body["start_at_ms"],
                        "end_at_ms": body["end_at_ms"],
                        "timezone": "Asia/Shanghai",
                        "status": "tentative",
                        "version": next_ver
                    }))
                }),
            )
            .route(
                "/v1/todos/proposals",
                post(|State(st): State<MockCal>, Json(body): Json<Value>| async move {
                    st.todos_created.lock().unwrap().push(body.clone());
                    (
                        StatusCode::CREATED,
                        Json(json!({
                            "id": "td_901",
                            "title": body["title"],
                            "goal_id": body.get("goal_id").cloned().unwrap_or(Value::Null),
                            "status": "tentative",
                            "version": 1
                        })),
                    )
                }),
            )
            .route(
                "/v1/tracking/sync",
                post(|State(st): State<MockCal>, Json(body): Json<Value>| async move {
                    st.trackers_synced.lock().unwrap().push(body);
                    Json(json!({"ok": true}))
                }),
            )
            .with_state(mock.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, cal_router).await.unwrap() });

        let mut tcfg = TrilogyTransportConfig::default();
        tcfg.hub.enabled = false;
        tcfg.cal.http_base_url = format!("http://{addr}");

        let client = TrilogyDualClient::new(
            tcfg,
            FederationCursorStore::open_in_memory().unwrap(),
            FederationOutboxStore::open_in_memory().unwrap(),
            Arc::new(FederationCircuitMatrix::default()),
            Arc::new(CausalLineageLedger::new(256)),
        )
        .unwrap();

        let compiler = HubToCalCompiler::new(
            HubToCalCompilerConfig::default(),
            client.clone(),
            CompilerLedgerStore::open_in_memory().unwrap(),
        );

        let base_ts = "2026-12-23T11:00:00+08:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();

        // 3 chat turns negotiating ONE meeting + 1 deadline todo + 1 waiting-on commitment:
        let batch = vec![
            // Turn 1: Proposes tomorrow 15:15 (collides with Executive Board Sync 15:00..16:00!)
            make_inbox_event(
                10,
                "slack",
                "chan_arch",
                "alice",
                None,
                "Let's sync on Trilogy Federation tomorrow at 3:15pm for 45 mins",
                base_ts,
            ),
            // Turn 2: Anaphoric reschedule + Zoom link in same thread -> should PATCH evt_draft_1 to 16:15!
            make_inbox_event(
                11,
                "slack",
                "chan_arch",
                "bob",
                None,
                "3:15pm conflicts, let's push back 1 hour! https://zoom.us/j/888999000",
                base_ts + 60_000,
            ),
            // Turn 3: Peer confirmation "+1 works for me" -> deduplicated onto same cluster, 0 extra proposals!
            make_inbox_event(
                12,
                "slack",
                "chan_arch",
                "carol",
                None,
                "Sounds good, +1 works for me!",
                base_ts + 120_000,
            ),
            // Message 4: Action deadline todo matching active goal "Launch Trilogy Federation Architecture"
            make_inbox_event(
                13,
                "email",
                "thread_spec",
                "dave",
                Some("Trilogy Federation Architecture Spec"),
                "Please review the Trilogy Federation spec before 2026-12-25 17:00",
                base_ts + 180_000,
            ),
            // Message 5: Waiting-on third-party promise
            make_inbox_event(
                14,
                "feishu",
                "chat_legal",
                "eve",
                None,
                "等待 @Frank 回复合规审批结果，明天下午6点前",
                base_ts + 240_000,
            ),
        ];

        let trace = client.new_trace("compile_test_batch", None);
        let outcome = compiler.compile_batch(batch, &trace).await.unwrap();

        // Only ONE calendar proposal was created; turns 2 & 3 updated the existing draft!
        assert_eq!(outcome.events_proposed, 1);
        assert_eq!(outcome.events_patched_deduped, 2);
        assert_eq!(mock.proposals_created.lock().unwrap().len(), 1);
        assert_eq!(mock.patches_applied.lock().unwrap().len(), 1);
        assert_eq!(outcome.conflicts_detected, 1, "Turn 1 conflict caught + Turn 2 resolved it");
        assert!(!outcome.generated_wakeups.is_empty());

        // Verify Todo auto-linked to `goal_trilogy_q4` and Waiting-On tracker synced to `aumn-cal`!
        assert_eq!(outcome.todos_proposed, 1);
        assert_eq!(
            mock.todos_created.lock().unwrap()[0]["goal_id"],
            json!("goal_trilogy_q4")
        );
        assert_eq!(outcome.waiting_trackers_created, 1);
        assert_eq!(mock.trackers_synced.lock().unwrap().len(), 1);
    }
}
