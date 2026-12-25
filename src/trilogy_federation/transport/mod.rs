//! Layer 1 (`transport`): Trilogy Wire Protocol, Multiplexed SSE Event Consumer,
//! Causal Trace-ID Correlation, Circuit Breakers, Durable Cursor Store, and Offline Outbox Client.

pub mod circuit_breaker;
pub mod cursor_store;
pub mod dual_client;
pub mod multiplexer;
pub mod outbox_queue;
pub mod protocol;
pub mod sse_codec;
pub mod trace;

pub use circuit_breaker::{
    CallOutcomeKind, CircuitAdmission, CircuitBreakerConfig, CircuitState, FederationCircuitMatrix,
    LaneHealthSnapshot, TransportLane,
};
pub use cursor_store::{
    CursorCheckpointEntry, CursorFencingLease, FederationCursorStore, PersistedStreamCursor,
    STREAM_CAL_REMINDERS, STREAM_CAL_SYNC, STREAM_HUB_INBOX, SlidingWatermarkWindow,
};
pub use dual_client::{
    OutboxDrainReport, PeerEndpointConfig, ResilientWriteOutcome, TransportHealthOverview,
    TrilogyDualClient, TrilogyTransportConfig,
};
pub use multiplexer::{MultiplexerConfig, MultiplexerCycleStats, TrilogyStreamMultiplexer};
pub use outbox_queue::{
    EnqueueReceipt, FederationOutboxStore, NewOutboxMutation, OutboxEntryStatus,
    OutboxMutationRecord, OutboxQueueSummary,
};
pub use protocol::{
    AgentWakeupEnvelope, CURRENT_TRILOGY_VERSION, CalBridgeCommand, CalCommandBatchRequest,
    CalCommandBatchResponse, CalCommandReceipt, CalFreeSlot, CalFreeSlotsResponse,
    CalRecurrenceOverride, CalSyncDelta, CalWorkdayEntry, CalWorkdaysResponse,
    HEADER_CAPABILITIES, HEADER_IDEMPOTENCY_KEY, HEADER_PROTOCOL_VERSION, HEADER_SIGNATURE_256,
    HEADER_TIMESTAMP_MS, HubConsumerBacklog, HubEventPage, HubSourceBacklog,
    MIN_COMPATIBLE_VERSION, NegotiatedPeerProfile, PeerHandshakeManifest, SchemaNegotiator,
    TrilogyCapability, TrilogyProtocolVersion, UnifiedTrilogyEvent, WakeupSeverity,
    WakeupTriggerKind, WebhookReplayVerifier, build_trilogy_provenance_marker,
    compute_trilogy_hmac_signature, verify_trilogy_hmac_signature,
};
pub use sse_codec::{
    DEFAULT_MAX_SSE_FRAME_BYTES, DEFAULT_SSE_RETRY_MS, SplitMix64Rng, SseEventFrame,
    SseFrameDecoder, SseReconnectController, SseStreamItem, encode_sse_event_frame,
};
pub use trace::{
    CausalHop, CausalLineageLedger, CausalTraceContext, EntityLineageGraph, HEADER_CAUSAL_HOPS,
    HEADER_ENTITY_REF, HEADER_HLC, HEADER_ORIGIN_SERVICE, HEADER_PARENT_SPAN_ID, HEADER_SPAN_ID,
    HEADER_TRACE_ID, HEADER_TRACEPARENT, HEADER_TRACESTATE, HlcTimestamp, HybridLogicalClock,
    MAX_CAUSAL_HOPS, ProvenanceLink, TrilogyEntityKind, TrilogyEntityUri, TrilogyServiceId,
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::{
        Json, Router,
        extract::State,
        http::StatusCode,
        response::IntoResponse,
        routing::{get, post},
    };
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    use super::*;
    use crate::cal_client::ProposalCalendarRequest;

    #[test]
    fn causal_trace_hlc_roundtrip_and_loop_guard() {
        let clock_hub = HybridLogicalClock::new(TrilogyServiceId::AumnHub, 1_700_000_000_000);
        let clock_agent = HybridLogicalClock::new(TrilogyServiceId::AumnAgent, 1_699_999_995_000);

        let t0 = clock_hub.tick(1_700_000_000_100);
        let root = CausalTraceContext::deterministic_root(
            TrilogyServiceId::AumnHub,
            "webhook_ingest",
            "msg:1024",
            t0,
            Some(TrilogyEntityUri::hub_message(1024)),
        )
        .with_baggage("tenant", "primary");

        let headers = root.to_wire_headers();
        let borrowed: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let parsed = CausalTraceContext::from_wire_headers(borrowed, TrilogyServiceId::AumnHub, 0)
            .expect("parse wire headers");
        assert_eq!(parsed.trace_id, root.trace_id);
        assert_eq!(parsed.subject_entity, Some(TrilogyEntityUri::hub_message(1024)));
        assert_eq!(parsed.baggage.get("tenant").map(String::as_str), Some("primary"));

        // Agent clock is 5s behind Hub wall clock, so witnessing advances Agent HLC past t0!
        let witnessed = clock_agent.witness(parsed.hlc, 1_699_999_995_500).expect("witness hlc");
        assert!(witnessed > t0);

        let child1 = parsed.child_span(TrilogyServiceId::AumnAgent, "compile_proposal", witnessed).unwrap();
        let child2 = child1.child_span(TrilogyServiceId::AumnCal, "persist_tentative", clock_hub.tick(1_700_000_000_200)).unwrap();
        let child3 = child2.child_span(TrilogyServiceId::AumnAgent, "compile_proposal", clock_agent.tick(1_700_000_000_300)).unwrap();
        // Repeating the exact same (AumnAgent, compile_proposal) hop a 3rd time trips echo loop guard!
        assert!(child3.child_span(TrilogyServiceId::AumnAgent, "compile_proposal", clock_agent.tick(1_700_000_000_400)).is_err());
    }

    #[test]
    fn provenance_lineage_and_self_echo_suppression() {
        let ledger = CausalLineageLedger::new(128);
        let hlc = HlcTimestamp::new(1_700_000_000_000, 1, 1);
        let hub_uri: TrilogyEntityUri = "aumn-hub:512".parse().unwrap();
        let cal_uri = TrilogyEntityUri::cal_event("evt_alpha");
        let trk_uri = TrilogyEntityUri::agent_tracking("trk_beta");

        ledger.record_link(ProvenanceLink {
            trace_id: "a".repeat(32),
            from_entity: hub_uri.clone(),
            to_entity: cal_uri.clone(),
            relation: "proposed_meeting".to_owned(),
            actor_service: TrilogyServiceId::AumnAgent,
            hlc,
        });
        ledger.record_link(ProvenanceLink {
            trace_id: "a".repeat(32),
            from_entity: cal_uri.clone(),
            to_entity: trk_uri.clone(),
            relation: "followup_tracker".to_owned(),
            actor_service: TrilogyServiceId::AumnAgent,
            hlc,
        });

        let graph = ledger.inspect_lineage(&cal_uri, 3);
        assert_eq!(graph.upstream_entities, vec![hub_uri]);
        assert_eq!(graph.downstream_entities, vec![trk_uri]);

        ledger.register_self_mutation(cal_uri.clone(), "v1", 10_000, 5_000);
        assert!(ledger.is_self_echo(&cal_uri, "v1", 14_000));
        assert!(!ledger.is_self_echo(&cal_uri, "v2", 14_000)); // human edit v2 is NOT suppressed!
        assert!(!ledger.is_self_echo(&cal_uri, "v1", 16_000)); // expired TTL
    }

    #[test]
    fn hmac_signature_compatibility_and_replay_guard() {
        let verifier = WebhookReplayVerifier::new("trilogy-shared-secret", 30_000, 128);
        let body = br#"{"wakeup_id":"wk_1","trigger_kind":"morning_briefing"}"#;
        let headers = verifier.sign_payload(1_700_000_010_000, body);
        let ts = &headers[0].1;
        let sig = &headers[1].1;
        assert!(sig.starts_with("sha256=") && sig.len() == 71);

        verifier.verify_and_record(ts, sig, body, 1_700_000_015_000).expect("first delivery valid");
        assert!(verifier.verify_and_record(ts, sig, body, 1_700_000_016_000).is_err(), "replay must fail");
        assert!(verifier.verify_and_record(ts, sig, body, 1_700_000_100_000).is_err(), "skew must fail");
    }

    #[test]
    fn sse_decoder_handles_bom_split_crlf_multiline_and_null_ids() {
        let mut dec = SseFrameDecoder::default();
        let stream = b"\xEF\xBB\xBF: keep-alive\r\nretry: 2500\nid: 99\r\nevent: change\rdata: {\"cursor_ms\":\r\ndata: 99}\n\nid: bad\0id\ndata: second\n\n";
        for single_byte in stream.chunks(3) {
            dec.push_chunk(single_byte).unwrap();
        }
        let items = dec.drain_items();
        assert_eq!(dec.heartbeat_count(), 1);
        assert_eq!(dec.server_retry_ms(), Some(2500));
        let events: Vec<SseEventFrame> = items
            .into_iter()
            .filter_map(|i| match i { SseStreamItem::Event(e) => Some(e), _ => None })
            .collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event_type, "change");
        assert_eq!(events[0].last_event_id.as_deref(), Some("99"));
        let parsed: Value = events[0].decode_json().unwrap();
        assert_eq!(parsed["cursor_ms"], 99);
        // Second event had null byte in `id:`, so sticky Last-Event-ID stayed "99" per WHATWG spec!
        assert_eq!(events[1].last_event_id.as_deref(), Some("99"));
        assert_eq!(events[1].event_type, "message");
    }

    #[test]
    fn cursor_sliding_window_and_fencing_leases() {
        let store = FederationCursorStore::open_in_memory().unwrap();
        store.ensure_stream(STREAM_HUB_INBOX, TrilogyServiceId::AumnHub, "agent", 100, 1_000).unwrap();
        let lease1 = store.acquire_lease(STREAM_HUB_INBOX, "worker-a", 10_000, 1_000).unwrap();
        assert!(store.acquire_lease(STREAM_HUB_INBOX, "worker-b", 10_000, 5_000).is_err());
        let lease2 = store.acquire_lease(STREAM_HUB_INBOX, "worker-b", 10_000, 12_000).unwrap();
        assert!(lease2.fencing_epoch > lease1.fencing_epoch);

        store.register_in_flight_batch(STREAM_HUB_INBOX, &[101, 102, 105]).unwrap();
        assert_eq!(store.complete_event_in_window(STREAM_HUB_INBOX, 105, Some(lease2.fencing_epoch), 12_100).unwrap(), None);
        assert_eq!(store.complete_event_in_window(STREAM_HUB_INBOX, 101, Some(lease2.fencing_epoch), 12_200).unwrap(), Some(101));
        assert_eq!(store.complete_event_in_window(STREAM_HUB_INBOX, 102, Some(lease2.fencing_epoch), 12_300).unwrap(), Some(105));
    }

    #[tokio::test]
    async fn dual_client_multiplexer_and_offline_outbox_end_to_end() {
        #[derive(Clone)]
        struct MockState {
            cal_fail_mode: Arc<AtomicUsize>,
            proposals_received: Arc<AtomicUsize>,
        }

        let state = MockState {
            cal_fail_mode: Arc::new(AtomicUsize::new(1)), // start failing with 503 to test offline outbox!
            proposals_received: Arc::new(AtomicUsize::new(0)),
        };

        let hub_app = Router::new()
            .route("/healthz", get(|| async { Json(json!({"ok": true, "protocol_version": "1.2.0", "latest_event_id": 2})) }))
            .route("/v1/consumers/{id}", get(|| async { Json(json!({"consumer_id": "agent", "last_event_id": 0, "latest_inbox_id": 2})) }))
            .route("/v1/inbox", get(|| async {
                Json(json!({
                    "events": [
                        {"id": 1, "source": "slack", "chat_type": "group", "sender_id": "ceo", "body": "Quarterly planning sync", "received_at_ms": 1000},
                        {"id": 2, "source": "email", "chat_type": "single", "sender_id": "alice", "body": "Routine status update", "received_at_ms": 1100}
                    ],
                    "next_cursor": 2,
                    "latest_event_id": 2,
                    "has_more": false
                }))
            }));

        let cal_app = Router::new()
            .route("/healthz", get(|| async { Json(json!({"status": "ok"})) }))
            .route("/v1/events/proposals", post(|State(st): State<MockState>, Json(body): Json<Value>| async move {
                if st.cal_fail_mode.load(Ordering::SeqCst) == 1 {
                    return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "maintenance"}))).into_response();
                }
                st.proposals_received.fetch_add(1, Ordering::SeqCst);
                (StatusCode::CREATED, Json(json!({
                    "id": "evt_777",
                    "source": "agent",
                    "source_ref": body.get("source_ref").cloned().unwrap_or(json!("aumn-hub:1")),
                    "title": body["title"],
                    "start_at_ms": body["start_at_ms"],
                    "end_at_ms": body["end_at_ms"],
                    "status": "tentative",
                    "version": 1
                }))).into_response()
            }))
            .route("/v1/sync", get(|| async {
                Json(json!({
                    "cursor_ms": 5000,
                    "events": [
                        {"id": "evt_777", "source": "agent", "title": "Self Echo", "start_at_ms": 2000, "end_at_ms": 3000, "status": "tentative", "version": 1},
                        {"id": "evt_human", "source": "local", "title": "External Dentist", "start_at_ms": 4000, "end_at_ms": 5000, "status": "confirmed", "version": 1}
                    ],
                    "todos": [],
                    "goals": [],
                    "tracked_items": [],
                    "tracked_updates": []
                }))
            }))
            .route("/v1/reminders/due", get(|| async { Json(json!({"reminders": []})) }))
            .with_state(state.clone());

        let hub_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub_addr = hub_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(hub_listener, hub_app).await.unwrap() });

        let cal_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cal_addr = cal_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(cal_listener, cal_app).await.unwrap() });

        let mut cfg = TrilogyTransportConfig::default();
        cfg.hub.http_base_url = format!("http://{hub_addr}");
        cfg.cal.http_base_url = format!("http://{cal_addr}");

        let client = TrilogyDualClient::new(
            cfg,
            FederationCursorStore::open_in_memory().unwrap(),
            FederationOutboxStore::open_in_memory().unwrap(),
            Arc::new(FederationCircuitMatrix::default()),
            Arc::new(CausalLineageLedger::new(256)),
        )
        .unwrap();

        let trace = client.new_trace("test_proposal", Some(TrilogyEntityUri::hub_message(1)));
        let proposal = ProposalCalendarRequest {
            title: "Q3 Sync".to_owned(),
            description: None,
            location: None,
            category: "meeting".to_owned(),
            event_kind: "span".to_owned(),
            all_day: false,
            start_at_ms: 1_700_000_000_000,
            end_at_ms: 1_700_003_600_000,
            timezone: "UTC".to_owned(),
            confidence: Some(0.92),
            source_inbox_id: Some(1),
            external_id: None,
        };

        // 1. Cal returns 503 -> proposal is queued durably into offline outbox!
        let queued = client.propose_cal_event_resilient(&proposal, None, &trace).await.unwrap();
        assert!(!queued.is_live());
        assert_eq!(client.outbox().summary().unwrap().pending_cal, 1);

        // 2. Cal recovers -> multiplexer poll_once drains outbox, ingests VIP + routine Hub events, and hydrates Cal sync!
        state.cal_fail_mode.store(0, Ordering::SeqCst);
        client.lineage().register_self_mutation(TrilogyEntityUri::cal_event("evt_777"), "v1", crate::store::now_ms(), 30_000);

        let mut mux_cfg = MultiplexerConfig::default();
        mux_cfg.vip_senders = BTreeSet::from(["ceo".to_owned()]);
        let mux = TrilogyStreamMultiplexer::new(client.clone(), mux_cfg);
        mux.bootstrap().await.unwrap();

        let (tx, mut rx) = mpsc::channel(32);
        let cycle = mux.poll_once(&tx).await.unwrap();
        assert_eq!(cycle.outbox_delivered, 1);
        assert_eq!(state.proposals_received.load(Ordering::SeqCst), 1);
        assert_eq!(cycle.hub_break_glass_emitted, 1);
        assert_eq!(cycle.hub_routine_events_emitted, 1);
        assert_eq!(cycle.cal_echoes_suppressed, 1);
        assert_eq!(cycle.cal_entities_emitted, 1);
        assert!(rx.try_recv().is_ok());
    }
}
