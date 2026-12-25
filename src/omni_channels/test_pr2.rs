use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::json;
use tokio::sync::mpsc;

use super::card_ast::SignedCallbackClaims;
use super::discord_ratelimit::DiscordRateLimitScheduler;
use super::discord_wire::{DiscordInboundOutcome, DiscordWireParser, snowflake_to_timestamp_ms};
use super::envelope::InboundPayload;
use super::error::PlatformId;
use super::matrix_adapter::{MatrixAdapter, MatrixAdapterConfig};
use super::matrix_crypto_bridge::{AuthenticatedMatrixEnvelopeBridge, MatrixCryptoBridge};
use super::matrix_wire::{MatrixRoomEvent, MatrixSyncResponse, resolve_mxc_download_url};
use super::slack_adapter::{SlackAdapter, SlackAdapterConfig};
use super::slack_crypto_wire::{SlackInboundOutcome, SlackSignatureVerifier, SlackWireParser};
use super::webhook_http::{
    RawWebhookRequest, WebhookIngressServer, percent_encode_component,
};

#[test]
fn slack_v0_hmac_verifier_and_events_slash_interactive_wire_parsers() {
    let verifier = SlackSignatureVerifier::new(b"8f742231b10e8888abcd99yyyzzz85a5", 300);
    let body = br#"{"type":"url_verification","challenge":"3eZbrw1aBm2rZgRNFdxV2595E9CY3gmdALWMmHkvFXO7tYXAYM8P"}"#;
    let ts = 1_735_120_000i64;
    let sig = verifier.compute_signature(ts, body);

    let mut headers = BTreeMap::new();
    headers.insert("x-slack-request-timestamp".into(), ts.to_string());
    headers.insert("x-slack-signature".into(), sig);
    headers.insert("content-type".into(), "application/json".into());

    let req = RawWebhookRequest {
        method: "POST".into(),
        path: "/webhooks/slack".into(),
        query_params: BTreeMap::new(),
        headers: headers.clone(),
        body: body.to_vec(),
        remote_addr: None,
    };
    assert!(verifier.verify_request(&req, ts * 1_000 + 5_000).is_ok());
    // Stale replay rejected (>300s skew)
    assert!(verifier.verify_request(&req, (ts + 450) * 1_000).is_err());

    let parser = SlackWireParser::new(Some("UBOT99".into()));
    assert_eq!(
        parser.parse_webhook(&req, ts * 1_000).unwrap(),
        SlackInboundOutcome::UrlVerificationChallenge {
            challenge: "3eZbrw1aBm2rZgRNFdxV2595E9CY3gmdALWMmHkvFXO7tYXAYM8P".into()
        }
    );

    // Block Kit interactive action callback via form-urlencoded `payload=`
    let interactive_json = json!({
        "type": "block_actions",
        "team": { "id": "T123" },
        "user": { "id": "U777", "username": "alice" },
        "channel": { "id": "C888" },
        "message": { "ts": "1735120010.000200", "thread_ts": "1735120001.000100" },
        "trigger_id": "trig-1",
        "response_url": "https://hooks.slack.com/actions/T123/456/xyz",
        "actions": [{
            "action_id": "approve_once",
            "action_ts": "1735120012.000300",
            "value": "{\"card_id\":\"approval:req-1\",\"params\":{\"approval_id\":\"req-1\"}}"
        }]
    });
    let form_body = format!(
        "payload={}",
        percent_encode_component(&interactive_json.to_string())
    );
    let mut form_headers = BTreeMap::new();
    form_headers.insert("content-type".into(), "application/x-www-form-urlencoded".into());
    let form_req = RawWebhookRequest {
        method: "POST".into(),
        path: "/webhooks/slack".into(),
        query_params: BTreeMap::new(),
        headers: form_headers,
        body: form_body.into_bytes(),
        remote_addr: None,
    };
    if let SlackInboundOutcome::Event(ev) = parser.parse_webhook(&form_req, ts * 1_000).unwrap() {
        assert_eq!(ev.platform, PlatformId::Slack);
        assert_eq!(ev.thread.root_thread_id.as_deref(), Some("1735120001.000100"));
        if let InboundPayload::CardAction(cb) = ev.payload {
            assert_eq!(cb.action_id, "approve_once");
            assert_eq!(cb.card_id.as_deref(), Some("approval:req-1"));
            assert_eq!(cb.state_payload.get("approval_id").map(String::as_str), Some("req-1"));
        } else {
            panic!("expected CardAction payload");
        }
    } else {
        panic!("expected SlackInboundOutcome::Event");
    }
}

#[test]
fn discord_per_route_ratelimit_scheduler_and_interactions_wire_parser() {
    let r1 = DiscordRateLimitScheduler::normalize_route("PATCH", "/api/v10/channels/111222/messages/999888");
    let r2 = DiscordRateLimitScheduler::normalize_route("PATCH", "/channels/111222/messages/777666");
    let r_del = DiscordRateLimitScheduler::normalize_route("DELETE", "/channels/111222/messages/777666");
    let r_other_chan = DiscordRateLimitScheduler::normalize_route("PATCH", "/channels/333444/messages/777666");
    assert_eq!(r1, r2);
    assert_ne!(r1, r_del);
    assert_ne!(r1, r_other_chan);

    let scheduler = DiscordRateLimitScheduler::new();
    let p0 = scheduler.acquire_permit("POST", "/channels/111222/messages", 10_000);
    assert_eq!(p0.wait_ms, 0);

    let mut hdrs = BTreeMap::new();
    hdrs.insert("x-ratelimit-bucket".into(), "bkt-abc-123".into());
    hdrs.insert("x-ratelimit-limit".into(), "5".into());
    hdrs.insert("x-ratelimit-remaining".into(), "0".into());
    hdrs.insert("x-ratelimit-reset-after".into(), "2.5".into());
    scheduler.observe_response_headers(&p0.route_key, 200, &hdrs, None, 10_000);

    // Exhausted bucket forces pre-flight sleep of 2,500ms at t=10_000!
    let p1 = scheduler.acquire_permit("POST", "/channels/111222/messages", 10_500);
    assert_eq!(p1.bucket_id, "bkt-abc-123");
    assert_eq!(p1.wait_ms, 2_000);

    // Snowflake timestamp & Component Interaction parsing
    let ts = snowflake_to_timestamp_ms("175928847299117063").unwrap();
    assert!(ts > 1_460_000_000_000);

    let mut lookup = BTreeMap::new();
    lookup.insert(
        "oc:short99".into(),
        SignedCallbackClaims {
            card_id: "approval:42".into(),
            action_id: "approve_session".into(),
            params: BTreeMap::from([("scope".into(), "session".into())]),
            expires_at_ms: 0,
        },
    );
    let interaction = json!({
        "id": "175928847299117063",
        "application_id": "app-1",
        "type": 3,
        "token": "tok-xyz",
        "guild_id": "G1",
        "channel_id": "C1",
        "member": { "user": { "id": "U42", "username": "bob" } },
        "message": { "id": "M900" },
        "data": { "component_type": 2, "custom_id": "oc:short99" }
    });
    let parser = DiscordWireParser::new(Some("UBOT".into()));
    if let DiscordInboundOutcome::Interaction { event, immediate_ack_json } =
        parser.parse_interaction(&interaction, &lookup, 1_700_000_000_000).unwrap()
    {
        assert_eq!(immediate_ack_json["type"], 6);
        if let InboundPayload::CardAction(cb) = event.payload {
            assert_eq!(cb.action_id, "approve_session");
            assert_eq!(cb.state_payload.get("scope").map(String::as_str), Some("session"));
        } else {
            panic!("expected CardAction");
        }
    } else {
        panic!("expected Interaction outcome");
    }
}

#[tokio::test]
async fn matrix_encrypted_envelope_bridge_and_sync_ingestion() {
    assert_eq!(
        resolve_mxc_download_url("https://matrix.example.org", "mxc://example.org/AbCdEf123").as_deref(),
        Some("https://matrix.example.org/_matrix/client/v1/media/download/example.org/AbCdEf123")
    );

    let bridge = Arc::new(AuthenticatedMatrixEnvelopeBridge::new(
        "DEV01",
        "curve25519:botkey",
        b"matrix-sidecar-master-key",
    ));
    bridge.import_room_session_key("!ops:example.org", "sess-1", b"room-secret-seed", None);
    assert!(bridge.is_room_encrypted("!ops:example.org"));

    let inner_msg = json!({
        "msgtype": "m.text",
        "body": "> <@bot:example.org> Approve?\n\nSecret reply inside E2EE thread",
        "m.relates_to": {
            "rel_type": "m.thread",
            "event_id": "$root_1",
            "m.in_reply_to": { "event_id": "$bot_prompt" }
        }
    });
    let encrypted_content = bridge
        .encrypt_outbound("!ops:example.org", "m.room.message", &inner_msg)
        .unwrap();

    let raw_encrypted_event = MatrixRoomEvent {
        event_type: "m.room.encrypted".into(),
        event_id: Some("$enc_ev_1".into()),
        sender: Some("@alice:example.org".into()),
        origin_server_ts: Some(1_735_120_500_000),
        state_key: None,
        content: encrypted_content.clone(),
        unsigned: json!({}),
    };

    // Replay protection: decrypting via `ingest_sync_response` succeeds once, and direct replay fails!
    let (tx, mut rx) = mpsc::channel(8);
    let adapter = MatrixAdapter::new(
        MatrixAdapterConfig::new("https://matrix.example.org", "syt_tok", "@aumn:example.org"),
        Some(bridge.clone()),
        Some(tx),
    )
    .unwrap();
    adapter.mark_direct_room("!ops:example.org");

    let sync_batch: MatrixSyncResponse = serde_json::from_value(json!({
        "next_batch": "s72595_4483",
        "rooms": {
            "join": {
                "!ops:example.org": {
                    "timeline": { "events": [raw_encrypted_event.clone()] }
                }
            }
        }
    }))
    .unwrap();

    let ingested = adapter.ingest_sync_response(sync_batch, 1_735_120_500_000).await.unwrap();
    assert_eq!(ingested.len(), 1);
    assert_eq!(adapter.sync_cursor().as_deref(), Some("s72595_4483"));
    assert_eq!(ingested[0].plain_text(), Some("Secret reply inside E2EE thread"));
    assert_eq!(ingested[0].thread.root_thread_id.as_deref(), Some("$root_1"));
    assert!(rx.try_recv().is_ok());

    // Exact replay of same Megolm message_index is rejected!
    assert!(bridge.decrypt_event("!ops:example.org", &raw_encrypted_event).is_err());
}

#[tokio::test]
async fn live_tokio_http1_webhook_server_verifies_slack_over_tcp() {
    let cfg = SlackAdapterConfig::new("xoxb-test-token", "slack-test-secret");
    let slack = Arc::new(SlackAdapter::new(cfg, None).unwrap());
    let mut server = WebhookIngressServer::new(65_536);
    server.register_route("/hooks/slack", slack.clone());

    let cancel = tokio_util::sync::CancellationToken::new();
    let addr = Arc::new(server)
        .bind_and_serve("127.0.0.1:0".parse().unwrap(), cancel.clone())
        .await
        .unwrap();

    let now_sec = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let body = br#"{"type":"url_verification","challenge":"live_tcp_challenge_ok"}"#;
    let sig = slack.verifier().compute_signature(now_sec, body);

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/hooks/slack"))
        .header("x-slack-request-timestamp", now_sec.to_string())
        .header("x-slack-signature", sig)
        .header("content-type", "application/json")
        .body(body.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let val: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(val["challenge"], "live_tcp_challenge_ok");
    cancel.cancel();
}
