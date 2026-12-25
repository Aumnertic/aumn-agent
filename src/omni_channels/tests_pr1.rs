use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::card_ast::{
    ButtonStyle, CardAccentColor, CardButton, CardSelectMenu, CardSelectOption, KeyValueItem,
    SignedActionCodec, SignedCallbackClaims, UniversalCard,
};
use super::card_discord::{DISCORD_FLAG_IS_COMPONENTS_V2, DiscordCardCompiler, DiscordRenderMode};
use super::card_plaintext::{CompiledPlatformCard, PlainTextCardCompiler, UniversalCardCompiler};
use super::chunker::{ChunkerConfig, MarkdownChunker};
use super::envelope::{
    ConversationScope, DeliveryReceipt, InboundEvent, OutboundAction, SenderProfile,
};
use super::error::{OmniError, OmniResult, PlatformId};
use super::stream_coalescer::{CoalescedStreamOp, StreamCoalescePolicy, StreamEditCoalescer, heal_streaming_markdown};
use super::thread_context::{ThreadContextIr, ThreadLineageTracker};
use super::{OmniChannelAdapter, OmniGatewayBus};

#[test]
fn inbound_dedup_and_thread_wire_projection_across_platforms() {
    let sender = SenderProfile::new(PlatformId::Slack, "U998877");
    let scope = ConversationScope::direct(PlatformId::Slack, "D112233");
    let thread = ThreadContextIr::slack_thread("1735120000.001200", Some("1735120005.001900".into()));
    let ev = InboundEvent::text_message(
        PlatformId::Slack,
        "Ev0123456",
        Some("1735120009.002100".into()),
        1_735_120_009_000,
        sender,
        scope,
        thread,
        "Deploy production service",
    );
    assert!(ev.validate().is_ok());

    let reply = ev.reply_target();
    let slack_wire = reply.thread.encode_platform_wire_fields(PlatformId::Slack);
    assert_eq!(slack_wire["thread_ts"], "1735120000.001200");

    let mx = ThreadContextIr::matrix_thread("$root_ev", Some("$reply_ev".into()));
    let mx_wire = mx.encode_platform_wire_fields(PlatformId::Matrix);
    assert_eq!(mx_wire["m.relates_to"]["rel_type"], "m.thread");
    assert_eq!(mx_wire["m.relates_to"]["event_id"], "$root_ev");
    assert_eq!(mx_wire["m.relates_to"]["m.in_reply_to"]["event_id"], "$reply_ev");

    let mut lineage = ThreadLineageTracker::new(128, 300_000);
    let s1 = lineage.observe_message(PlatformId::Telegram, "-1001", "10", None, None, false, 1_000);
    let s2 = lineage.observe_message(PlatformId::Telegram, "-1001", "11", Some("10"), None, true, 2_000);
    let s3 = lineage.observe_message(PlatformId::Telegram, "-1001", "12", Some("11"), None, false, 3_000);
    assert_eq!(s1, s2);
    assert_eq!(s2, s3);
    let (root_id, _, is_bot) = lineage.resolve_parent(PlatformId::Telegram, "-1001", "11", 3_500).unwrap();
    assert_eq!(root_id, "10");
    assert!(is_bot);
}

#[test]
fn markdown_chunker_preserves_code_fences_tables_and_utf16_limits() {
    let rust_snippet = format!(
        "Intro paragraph before code.\n\n```rust\n{}\n```\n\nFinal summary sentence.",
        (0..18).map(|i| format!("let value_{i} = compute_step({i});")).collect::<Vec<_>>().join("\n")
    );
    let chunker = MarkdownChunker::new(ChunkerConfig::for_platform(PlatformId::Discord).with_limit(220));
    let chunks = chunker.chunk(&rust_snippet);
    assert!(chunks.len() >= 3);
    for chunk in &chunks {
        assert!(chunk.measured_len <= 220, "chunk exceeded limit: {}", chunk.measured_len);
        // Every chunk with a code block must have balanced triple-backtick fences!
        let fence_count = chunk.content.lines().filter(|l| l.trim_start().starts_with("```")).count();
        assert_eq!(fence_count % 2, 0, "unbalanced code fence in chunk:\n{}", chunk.content);
    }
    assert!(chunks.iter().any(|c| c.closed_fence_at_end));
    assert!(chunks.iter().any(|c| c.reopened_fence_at_start));

    // UTF-16 surrogate pair measurement for Telegram (each 🚀 is 2 UTF-16 code units, 4 UTF-8 bytes)
    let emoji_stream = "🚀".repeat(60);
    let tg_chunker = MarkdownChunker::new(ChunkerConfig::for_platform(PlatformId::Telegram).with_limit(80));
    let tg_chunks = tg_chunker.chunk(&emoji_stream);
    assert_eq!(tg_chunks.len(), 2);
    assert!(tg_chunks[0].measured_len <= 80);
    assert!(tg_chunks[1].measured_len <= 80);
}

#[test]
fn stream_edit_coalescer_heals_markdown_handles_429_and_rolls_over() {
    assert_eq!(
        heal_streaming_markdown("Here is code:\n```python\ndef run():", " ▍"),
        "Here is code:\n```python\ndef run(): ▍\n```"
    );
    assert_eq!(heal_streaming_markdown("Checking `config.toml", ""), "Checking `config.toml`");

    let mut policy = StreamCoalescePolicy::for_platform(PlatformId::Telegram);
    policy.min_edit_interval_ms = 1_000;
    policy.initial_send_min_chars = 10;
    policy.min_delta_chars = 12;
    policy.max_message_len = 120;

    let mut coalescer = StreamEditCoalescer::new(policy);
    assert_eq!(coalescer.push_delta("Hi", 100), Some(CoalescedStreamOp::EmitTypingIndicator));

    let op1 = coalescer.push_delta(" there! Streaming initial response.", 200).unwrap();
    assert!(matches!(op1, CoalescedStreamOp::SendInitialSegment { segment_index: 0, is_final: false, .. }));
    coalescer.bind_active_message_id(0, "msg-101");

    // Within 1000ms interval -> coalesced (suppressed)
    assert!(coalescer.push_delta(" Adding more streamed words", 600).is_none());
    // After interval -> emits in-place edit
    let op2 = coalescer.poll(1_300).unwrap();
    assert!(matches!(op2, CoalescedStreamOp::EditActiveSegment { segment_index: 0, ref message_id, .. } if message_id == "msg-101"));

    // Simulate HTTP 429 backoff
    coalescer.notify_rate_limited(1_400, 3_000);
    assert!(coalescer.current_adaptive_interval_ms() >= 3_000);
    assert!(coalescer.push_delta(" Blocked during 429 cooldown window!", 2_500).is_none());

    // Push past max_message_len after cooldown -> triggers clean segment rollover!
    let overflow = " This extra long sentence pushes the active buffer cleanly over the 120-character rollover cap.";
    let op3 = coalescer.push_delta(overflow, 5_000).unwrap();
    assert!(matches!(
        op3,
        CoalescedStreamOp::RolloverSegment {
            finished_segment_index: 0,
            next_segment_index: 1,
            ..
        }
    ));
}

#[test]
fn universal_card_compiles_to_telegram_slack_discord_v2_feishu_and_plaintext() {
    let mut card = UniversalCard::tool_approval(
        "req-7749",
        "bash_exec",
        "Command modifies firewall rules on production interface eth0",
        "{\"cmd\": \"ufw reload\"}",
        "sess-prod-42",
    );
    card.nodes.push(super::card_ast::CardNode::ProgressBar {
        label: "Safety Check".into(),
        current: 4,
        total: 5,
        status_note: Some("4/5 passed".into()),
    });
    card.nodes.push(super::card_ast::CardNode::ActionGroup {
        group_id: Some("mode_picker".into()),
        widgets: vec![super::card_ast::CardWidget::SelectMenu(CardSelectMenu {
            action_id: "audit_level".into(),
            placeholder: "Select audit verbosity".into(),
            options: vec![
                CardSelectOption::new("Full Trace", "trace").with_description("Record stdout & syscalls"),
                CardSelectOption::new("Summary Only", "summary"),
            ],
            min_values: 1,
            max_values: 1,
            disabled: false,
        })],
    });
    assert!(card.validate().is_ok());

    let compiler = UniversalCardCompiler::new();

    // 1. Telegram InlineKeyboard
    let tg = compiler.compile_for_platform(&card, PlatformId::Telegram).unwrap();
    let tg_wire = tg.to_wire_json();
    assert_eq!(tg_wire["parse_mode"], "HTML");
    let rows = tg_wire["reply_markup"]["inline_keyboard"].as_array().unwrap();
    assert!(!rows.is_empty());
    for row in rows {
        for btn in row.as_array().unwrap() {
            let cb = btn["callback_data"].as_str().unwrap();
            assert!(cb.len() <= 64, "Telegram callback_data exceeded 64 bytes: {cb}");
        }
    }

    // 2. Slack Block Kit
    let slack = compiler.compile_for_platform(&card, PlatformId::Slack).unwrap();
    let slack_wire = slack.to_wire_json();
    let blocks = slack_wire["blocks"].as_array().unwrap();
    assert!(blocks.iter().any(|b| b["type"] == "header"));
    assert!(blocks.iter().any(|b| b["type"] == "actions"));

    // 3. Discord Components v2 & Legacy Embed
    let dc = compiler.compile_for_platform(&card, PlatformId::Discord).unwrap();
    if let CompiledPlatformCard::Discord(ref compiled_dc) = dc {
        assert_eq!(compiled_dc.flags, DISCORD_FLAG_IS_COMPONENTS_V2);
        assert_eq!(compiled_dc.components[0]["type"], 17); // Container
    } else {
        panic!("expected Discord compiled variant");
    }
    let legacy_dc = DiscordCardCompiler::new(DiscordRenderMode::LegacyEmbed).compile(&card).unwrap();
    assert_eq!(legacy_dc.flags, 0);
    assert_eq!(legacy_dc.embeds.len(), 1);

    // 4. Feishu Interactive Card Schema 2.0
    let feishu = compiler.compile_for_platform(&card, PlatformId::Feishu).unwrap();
    let fs_wire = feishu.to_wire_json();
    assert_eq!(fs_wire["msg_type"], "interactive");
    assert_eq!(fs_wire["card"]["schema"], "2.0");
    assert_eq!(fs_wire["card"]["header"]["template"], "orange");

    // 5. Plain-Text fallback + numeric reply callback resolution
    let plain = compiler.compile_for_platform(&card, PlatformId::PlainText).unwrap();
    assert!(!plain.numeric_bindings().is_empty());
    let resolved = PlainTextCardCompiler::resolve_text_reply(
        "1",
        plain.numeric_bindings(),
        Some("msg-plain-9".into()),
    )
    .unwrap();
    assert_eq!(resolved.action_id, "approve_once");
    assert_eq!(resolved.state_payload.get("approval_id").map(String::as_str), Some("req-7749"));
}

#[test]
fn signed_action_codec_verifies_and_rejects_tampering_or_expiry() {
    let codec = SignedActionCodec::new(b"super-secret-omni-hmac-key");
    let mut params = BTreeMap::new();
    params.insert("approval_id".into(), "req-99".into());
    let claims = SignedCallbackClaims {
        card_id: "approval:req-99".into(),
        action_id: "approve_once".into(),
        params,
        expires_at_ms: 50_000,
    };
    let token = codec.encode_signed(&claims).unwrap();
    let verified = codec.decode_and_verify(&token, 40_000).unwrap();
    assert_eq!(verified, claims);

    // Expired
    assert!(codec.decode_and_verify(&token, 60_000).is_err());
    // Tampered
    let tampered = format!("{}a", &token[..token.len() - 1]);
    assert!(codec.decode_and_verify(&tampered, 40_000).is_err());
}

struct MockDegradingAdapter {
    sent_texts: Mutex<Vec<String>>,
}

#[async_trait]
impl OmniChannelAdapter for MockDegradingAdapter {
    fn platform(&self) -> PlatformId {
        PlatformId::OneBot
    }

    async fn dispatch(&self, action: OutboundAction) -> OmniResult<DeliveryReceipt> {
        match action {
            OutboundAction::SendCard { .. } => Err(OmniError::UnsupportedCapability {
                platform: PlatformId::OneBot,
                capability: "interactive_cards".into(),
                detail: "OneBot text group requires plain-text fallback".into(),
            }),
            OutboundAction::SendText { target, text, .. } => {
                self.sent_texts.lock().unwrap().push(text);
                Ok(DeliveryReceipt::single(PlatformId::OneBot, target.container_id, Some("ob-1".into()), 1_000))
            }
            _ => Ok(DeliveryReceipt::single(PlatformId::OneBot, "c", None, 1_000)),
        }
    }
}

#[tokio::test]
async fn gateway_bus_degrades_unsupported_cards_and_deduplicates_inbound() {
    let adapter = Arc::new(MockDegradingAdapter { sent_texts: Mutex::new(Vec::new()) });
    let mut bus = OmniGatewayBus::new();
    bus.register_adapter(adapter.clone());

    let card = UniversalCard::builder("c1")
        .header("Deploy Check", None, CardAccentColor::InfoBlue)
        .key_values(vec![KeyValueItem::new("Env", "staging")], true)
        .buttons(vec![CardButton::callback("go", "Proceed", ButtonStyle::Primary)])
        .build();

    let receipt = bus
        .dispatch_outbound(OutboundAction::SendCard {
            target: super::envelope::OutboundTarget::direct_channel(PlatformId::OneBot, "group-88"),
            card,
        })
        .await
        .unwrap();
    assert!(receipt.degraded_to_fallback);
    assert!(adapter.sent_texts.lock().unwrap()[0].contains("[1] Proceed"));

    let ev = InboundEvent::text_message(
        PlatformId::OneBot,
        "evt-dup-1",
        Some("m1".into()),
        10_000,
        SenderProfile::new(PlatformId::OneBot, "u1"),
        ConversationScope::direct(PlatformId::OneBot, "group-88"),
        ThreadContextIr::unthreaded(),
        "1",
    );
    assert!(bus.ingest_inbound(ev.clone(), 10_000).unwrap().is_some());
    assert!(bus.ingest_inbound(ev, 10_050).unwrap().is_none());
}
