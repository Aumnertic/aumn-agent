use std::collections::BTreeMap;

use serde_json::json;

use super::OmniChannelAdapter;
use super::card_ast::UniversalCard;
use super::dingtalk_adapter::{DingTalkAdapter, DingTalkAdapterConfig};
use super::dingtalk_wire::{DingTalkSignatureCodec, DingTalkStreamFrame};
use super::enterprise_router::EnterpriseGatewayProfile;
use super::envelope::{InboundPayload, OutboundAction, OutboundTarget};
use super::error::PlatformId;
use super::feishu_adapter::{FeishuAdapter, FeishuAdapterConfig};
use super::feishu_auth_crypto::{FeishuRegion, FeishuWebhookSecurity};
use super::feishu_wire::{FeishuInboundOutcome, FeishuWireParser};
use super::generic_webhook_adapter::{
    GenericWebhookAdapter, GenericWebhookConfig, WebhookSignatureScheme,
};
use super::protocol_supervisor::ProtocolAdapterSupervisor;
use super::webhook_http::{RawWebhookRequest, WebhookEndpointHandler};
use super::wecom_adapter::{WeComAdapter, WeComAdapterConfig};
use super::wecom_xml_crypto::{
    WeComCallbackVerifier, WeComWireParser, encode_wecom_xml, parse_wecom_xml,
};

#[tokio::test]
async fn feishu_signature_dedup_post_flattening_and_card_callback() {
    let mut cfg = FeishuAdapterConfig::new("cli_a1b2c3d4", "feishu_secret_9988", FeishuRegion::FeishuCn);
    cfg.encrypt_key = Some("enc_key_feishu_v2".into());
    cfg.verification_token = Some("ver_tok_123".into());
    cfg.bot_open_id = Some("ou_bot_self".into());

    let adapter = FeishuAdapter::new(cfg, None).unwrap();
    adapter
        .token_manager()
        .seed_token("t-seeded-tenant-tok", 2_000_000_000_000)
        .await;

    let event_body = json!({
        "schema": "2.0",
        "header": {
            "event_id": "fs-evt-001",
            "event_type": "im.message.receive_v1",
            "create_time": "1735120000000",
            "token": "ver_tok_123",
            "tenant_key": "tenant_abc"
        },
        "event": {
            "sender": {
                "sender_type": "user",
                "sender_id": { "open_id": "ou_alice_99" }
            },
            "message": {
                "message_id": "om_msg_55",
                "root_id": "om_root_10",
                "parent_id": "om_parent_20",
                "chat_id": "oc_chat_77",
                "chat_type": "group",
                "message_type": "post",
                "mentions": [{
                    "key": "@_user_1",
                    "id": { "open_id": "ou_bot_self" },
                    "name": "AumnBot"
                }],
                "content": serde_json::to_string(&json!({
                    "zh_cn": {
                        "title": "Prod Alert",
                        "content": [[
                            { "tag": "text", "text": "@_user_1 Check " },
                            { "tag": "a", "text": "Grafana", "href": "https://grafana.internal" }
                        ]]
                    }
                })).unwrap()
            }
        }
    });
    let raw_bytes = serde_json::to_vec(&event_body).unwrap();
    let ts_str = "1735120000";
    let nonce = "nonce-8877";
    let sig = FeishuWebhookSecurity::compute_lark_signature(ts_str, nonce, "enc_key_feishu_v2", &raw_bytes);

    let mut headers = BTreeMap::new();
    headers.insert("x-lark-request-timestamp".into(), ts_str.into());
    headers.insert("x-lark-request-nonce".into(), nonce.into());
    headers.insert("x-lark-signature".into(), sig);

    let req = RawWebhookRequest {
        method: "POST".into(),
        path: "/webhooks/feishu".into(),
        query_params: BTreeMap::new(),
        headers,
        body: raw_bytes,
        remote_addr: None,
    };

    let resp1 = adapter.handle_request(req.clone(), 1_735_120_010_000).await;
    assert_eq!(resp1.status, 200);
    // Second delivery with identical `header.event_id` is deduplicated!
    let resp2 = adapter.handle_request(req, 1_735_120_011_000).await;
    let resp2_json: serde_json::Value = serde_json::from_slice(&resp2.body).unwrap();
    assert_eq!(resp2_json["msg"], "duplicate_ignored");

    let parser = FeishuWireParser::new(Some("ou_bot_self".into()));
    if let FeishuInboundOutcome::Event { event, .. } =
        parser.parse_payload(&event_body, 1_735_120_010_000).unwrap()
    {
        assert!(event.scope.bot_mentioned);
        assert_eq!(event.thread.root_thread_id.as_deref(), Some("om_root_10"));
        assert!(event.plain_text().unwrap().contains("[Grafana](https://grafana.internal)"));
    } else {
        panic!("expected Feishu Event");
    }
}

#[test]
fn dingtalk_hmac_base64_signature_and_stream_mode_frames() {
    let codec = DingTalkSignatureCodec::new("SEC_dingtalk_secret_xyz", 3_600);
    let now_ms = 1_735_120_000_000i64;
    let sign = codec.compute_sign(now_ms);

    let signed_url = codec.sign_custom_webhook_url(
        "https://oapi.dingtalk.com/robot/send?access_token=tok1",
        now_ms,
    );
    assert!(signed_url.contains("timestamp=1735120000000&sign="));

    let mut headers = BTreeMap::new();
    headers.insert("timestamp".into(), now_ms.to_string());
    headers.insert("sign".into(), sign);
    let req = RawWebhookRequest {
        method: "POST".into(),
        path: "/webhooks/dingtalk".into(),
        query_params: BTreeMap::new(),
        headers,
        body: b"{}".to_vec(),
        remote_addr: None,
    };
    assert!(codec.verify_inbound_request(&req, now_ms + 5_000).is_ok());

    let adapter = DingTalkAdapter::new(
        DingTalkAdapterConfig::new("ding_app", "SEC_dingtalk_secret_xyz", "robot_01"),
        None,
    )
    .unwrap();

    let stream_cb = DingTalkStreamFrame {
        spec_version: "1.0".into(),
        frame_type: "CALLBACK".into(),
        headers: BTreeMap::from([
            ("messageId".into(), "stm-msg-1".into()),
            ("topic".into(), "/v1.0/im/bot/messages/get".into()),
        ]),
        data: json!({
            "msgId": "dt-m-99",
            "createAt": now_ms,
            "senderStaffId": "staff_42",
            "senderNick": "Chen",
            "conversationId": "cidGroup88",
            "conversationType": "2",
            "isInAtList": true,
            "msgtype": "text",
            "text": { "content": "Run health diagnosis" },
            "sessionWebhook": "https://oapi.dingtalk.com/robot/sendBySession?session=abc"
        })
        .to_string(),
    };
    let ack = adapter.handle_stream_frame(&stream_cb, now_ms).unwrap().unwrap();
    assert_eq!(ack.frame_type, "RESPONSE");
    assert_eq!(ack.message_id(), Some("stm-msg-1"));
}

#[test]
fn wecom_xxe_safe_xml_parser_sha1_sha256_signatures_and_template_card() {
    // Reject XXE DOCTYPE / ENTITY payloads immediately
    let malicious_xml = "<!DOCTYPE foo [<!ENTITY xxe SYSTEM \"file:///etc/passwd\">]><xml><Content>&xxe;</Content></xml>";
    assert!(parse_wecom_xml(malicious_xml).is_err());

    let valid_xml = encode_wecom_xml(&[
        ("ToUserName", "ww_corp_01"),
        ("FromUserName", "zhangsan"),
        ("CreateTime", "1735120000"),
        ("MsgType", "event"),
        ("Event", "template_card_event"),
        ("EventKey", "approve_once"),
        ("TaskId", "approval:req-55"),
        ("ResponseCode", "resp_code_xyz"),
        ("AgentID", "1000002"),
    ]);
    let fields = parse_wecom_xml(&valid_xml).unwrap();
    let ev = WeComWireParser::parse_xml_fields(&fields, 1_735_120_000_000)
        .unwrap()
        .unwrap();
    assert_eq!(ev.platform, PlatformId::WeCom);
    if let InboundPayload::CardAction(cb) = ev.payload {
        assert_eq!(cb.action_id, "approve_once");
        assert_eq!(cb.card_id.as_deref(), Some("approval:req-55"));
        assert_eq!(cb.interaction_token.as_deref(), Some("resp_code_xyz"));
    } else {
        panic!("expected WeCom CardAction");
    }

    let verifier = WeComCallbackVerifier::new("wecom_cb_tok", 600);
    let sha1_sig = verifier.compute_sha1_signature("1735120000", "nonce7", "echo_hello");
    assert_eq!(sha1_sig.len(), 40);
    assert!(verifier
        .verify_signature(&sha1_sig, "1735120000", "nonce7", "echo_hello", 1_735_120_010_000)
        .is_ok());

    let card = UniversalCard::tool_approval("req-55", "deploy", "Prod rollout", "{}", "s1");
    let tpl = WeComAdapter::compile_wecom_template_card(&card).unwrap();
    assert_eq!(tpl["card_type"], "button_interaction");
    assert_eq!(tpl["button_list"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn generic_webhook_signatures_dotpath_mapper_outbox_and_enterprise_router() {
    let cfg = GenericWebhookConfig::new("gw_shared_secret_12345", WebhookSignatureScheme::StripeV1Header);
    let adapter = GenericWebhookAdapter::new(cfg.clone(), None).unwrap();

    let payload = json!({
        "event_id": "ext-901",
        "sender": { "id": "web_user_7", "name": "Dana" },
        "conversation": { "id": "web_room_3", "thread_id": "thr_9" },
        "message": { "text": "Hello from custom web portal" }
    });
    let raw = serde_json::to_vec(&payload).unwrap();
    let ts_sec = 1_735_120_000i64;
    let (hdr_name, hdr_val) = adapter.sign_payload(ts_sec, &raw);

    let req = RawWebhookRequest {
        method: "POST".into(),
        path: "/webhooks/generic".into(),
        query_params: BTreeMap::new(),
        headers: BTreeMap::from([(hdr_name, hdr_val)]),
        body: raw,
        remote_addr: None,
    };
    let resp = adapter.handle_request(req, ts_sec * 1_000 + 2_000).await;
    assert_eq!(resp.status, 202);

    // Outbound card buffering & GET polling
    let card = UniversalCard::tool_approval("r1", "sql_query", "Read analytics", "{}", "s2");
    adapter
        .dispatch(OutboundAction::SendCard {
            target: OutboundTarget::direct_channel(PlatformId::GenericWebhook, "web_room_3"),
            card,
        })
        .await
        .unwrap();
    let outbox = adapter.drain_conversation_outbox("web_room_3");
    assert_eq!(outbox.len(), 1);
    assert_eq!(outbox[0].operation, "send_card");
    assert!(outbox[0].universal_card.is_some());

    // EnterpriseGatewayProfile route validation & secret masking
    let mut profile = EnterpriseGatewayProfile::default();
    profile.generic_webhook = Some(cfg);
    profile.wecom = Some(WeComAdapterConfig::new("ww1", "super_secret_corp_key", 1002, "tok1"));
    assert!(profile.validate_routes().is_ok());
    let redacted = profile.redacted_diagnostics();
    assert_eq!(redacted.len(), 2);
    assert!(!redacted[1].secret_fingerprint.contains("super_secret"));

    let mut supervisor = ProtocolAdapterSupervisor::new(65_536);
    let bundle = profile.build_and_mount(&mut supervisor, None).unwrap();
    assert!(bundle.wecom.is_some());
    assert!(bundle.generic_webhook.is_some());
}
