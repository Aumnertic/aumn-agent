use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::approval_state_machine::ApprovalStatus;
use super::dnd_escalation::{NotificationRouteDecision, NotificationUrgency, QuietHoursPolicy};
use super::envelope::{
    CardActionCallback, ConversationScope, DeliveryReceipt, InboundEvent, InboundPayload,
    OutboundAction, SenderProfile,
};
use super::error::{OmniResult, PlatformId};
use super::identity_graph::{PrincipalRole, ToolRiskTier};
use super::media_staging::{MediaSafetyVerdict, MediaStagingRegistry, OutboundMediaAdaptation};
use super::notification_orchestrator::{
    ApprovalDispatchOutcome, OmniNotificationOrchestrator, OrchestratedInboundOutcome,
};
use super::sqlite_schema::OmniPersistenceStore;
use super::thread_context::ThreadContextIr;
use super::{OmniChannelAdapter, OmniGatewayBus};

struct RecordingAdapter {
    platform: PlatformId,
    next_id: AtomicU64,
    actions: Mutex<Vec<OutboundAction>>,
}

impl RecordingAdapter {
    fn new(platform: PlatformId) -> Arc<Self> {
        Arc::new(Self {
            platform,
            next_id: AtomicU64::new(1),
            actions: Mutex::new(Vec::new()),
        })
    }

    fn take_actions(&self) -> Vec<OutboundAction> {
        std::mem::take(&mut *self.actions.lock().unwrap())
    }
}

#[async_trait]
impl OmniChannelAdapter for RecordingAdapter {
    fn platform(&self) -> PlatformId {
        self.platform
    }

    async fn dispatch(&self, action: OutboundAction) -> OmniResult<DeliveryReceipt> {
        let cid = action.container_id().to_string();
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.actions.lock().unwrap().push(action);
        Ok(DeliveryReceipt::single(
            self.platform,
            cid,
            Some(format!("{}-msg-{seq}", self.platform)),
            1_735_120_000_000,
        ))
    }
}

#[tokio::test]
async fn cross_channel_pairing_session_handoff_and_slack_to_telegram_tool_approval() {
    let slack_rec = RecordingAdapter::new(PlatformId::Slack);
    let tg_rec = RecordingAdapter::new(PlatformId::Telegram);

    let mut bus = OmniGatewayBus::new();
    bus.register_adapter(slack_rec.clone());
    bus.register_adapter(tg_rec.clone());

    let store = Arc::new(OmniPersistenceStore::open_in_memory().unwrap());
    let orch = OmniNotificationOrchestrator::new(Arc::new(bus), store, b"omni-pr4-secret-key").unwrap();

    // 1. User Alice starts a deployment task on Slack
    let mut alice_slack = SenderProfile::new(PlatformId::Slack, "U_ALICE_SLK");
    alice_slack.display_name = Some("Alice".into());
    let slack_start = InboundEvent::text_message(
        PlatformId::Slack,
        "ev-slk-1",
        Some("1735120001.0001".into()),
        1_735_120_001_000,
        alice_slack.clone(),
        ConversationScope::direct(PlatformId::Slack, "D_SLK_ALICE"),
        ThreadContextIr::unthreaded(),
        "Deploy database migration v42",
    );

    let (alice_principal, session) = match orch.process_inbound(slack_start, 1_735_120_001_000).await.unwrap() {
        OrchestratedInboundOutcome::ForwardToAgent { principal, session, .. } => (principal, session),
        other => panic!("expected ForwardToAgent, got {other:?}"),
    };
    assert_eq!(alice_principal.role, PrincipalRole::Operator);

    // 2. Alice runs `/pair telegram` on Slack and `/redeem <code>` on Telegram!
    let pair_cmd = InboundEvent::text_message(
        PlatformId::Slack,
        "ev-slk-2",
        Some("1735120002.0001".into()),
        1_735_120_002_000,
        alice_slack.clone(),
        ConversationScope::direct(PlatformId::Slack, "D_SLK_ALICE"),
        ThreadContextIr::unthreaded(),
        "/pair telegram",
    );
    let pair_summary = match orch.process_inbound(pair_cmd, 1_735_120_002_000).await.unwrap() {
        OrchestratedInboundOutcome::HandledControlFlow { summary, .. } => summary,
        other => panic!("expected pairing reply, got {other:?}"),
    };
    let code = pair_summary
        .split('`')
        .nth(1)
        .expect("pairing code inside backticks")
        .to_string();
    assert!(code.starts_with("OMNI-"));

    let mut alice_tg = SenderProfile::new(PlatformId::Telegram, "tg_998877");
    alice_tg.display_name = Some("Alice Mobile".into());
    let redeem_ev = InboundEvent::text_message(
        PlatformId::Telegram,
        "ev-tg-1",
        Some("501".into()),
        1_735_120_005_000,
        alice_tg.clone(),
        ConversationScope::direct(PlatformId::Telegram, "chat_tg_998877"),
        ThreadContextIr::unthreaded(),
        format!("/redeem {code}"),
    );
    orch.process_inbound(redeem_ev, 1_735_120_005_000).await.unwrap();

    // Verify both Slack and Telegram resolve to the EXACT same OmniPrincipal!
    let resolved_tg = orch.identity.resolve_sender(&alice_tg).unwrap().unwrap();
    assert_eq!(resolved_tg.principal_id, alice_principal.principal_id);

    let _ = slack_rec.take_actions();
    let _ = tg_rec.take_actions();

    // 3. Agent requests approval for `psql_migrate`: fanned out to BOTH Slack (origin) AND Telegram (mobile)!
    let (approval_rec, decision_rx) = match orch
        .request_tool_approval_fanout(
            &session.omni_session_id,
            &alice_principal.principal_id,
            "psql_migrate",
            ToolRiskTier::ExternalSideEffect,
            "Applies schema migration 042_indexes.sql",
            "{\"file\":\"042_indexes.sql\"}",
            1_735_120_010_000,
        )
        .await
        .unwrap()
    {
        ApprovalDispatchOutcome::AwaitingHumanDecision { record, delivered_count, decision_rx } => {
            assert_eq!(delivered_count, 2);
            (record, decision_rx)
        }
        ApprovalDispatchOutcome::PreapprovedInSession => panic!("should not be preapproved yet"),
    };

    assert_eq!(slack_rec.take_actions().len(), 1);
    assert_eq!(tg_rec.take_actions().len(), 1);

    // 4. Alice clicks "Allow in Session" (`approve_session`) from her mobile Telegram client!
    let tg_click = InboundEvent {
        event_uid: InboundEvent::compute_dedup_fingerprint(PlatformId::Telegram, "cb-tg-9", "tg_998877", 1_735_120_015_000),
        platform: PlatformId::Telegram,
        platform_event_id: "cb-tg-9".into(),
        platform_message_id: Some("telegram-msg-2".into()),
        timestamp_ms: 1_735_120_015_000,
        sender: alice_tg.clone(),
        scope: ConversationScope::direct(PlatformId::Telegram, "chat_tg_998877"),
        thread: ThreadContextIr::unthreaded(),
        payload: InboundPayload::CardAction(CardActionCallback {
            action_id: "approve_session".into(),
            card_id: Some(format!("approval:{}", approval_rec.approval_id)),
            selected_values: Vec::new(),
            state_payload: BTreeMap::from([("approval_id".into(), approval_rec.approval_id.clone())]),
            signed_token: None,
            source_message_id: Some("telegram-msg-2".into()),
            interaction_token: None,
            response_url: None,
        }),
        raw_attributes: BTreeMap::new(),
    };
    orch.process_inbound(tg_click, 1_735_120_015_000).await.unwrap();

    // Waiter resolves immediately to `ApprovedForSession`!
    assert_eq!(decision_rx.await.unwrap(), ApprovalStatus::ApprovedForSession);

    // Sibling Slack card was automatically updated in-place via `OutboundAction::UpdateCard`!
    let slack_updates = slack_rec.take_actions();
    assert!(slack_updates.iter().any(|op| matches!(op, OutboundAction::UpdateCard { .. })));

    // Subsequent call to `psql_migrate` in the same session is immediately pre-approved!
    let second = orch
        .request_tool_approval_fanout(
            &session.omni_session_id,
            &alice_principal.principal_id,
            "psql_migrate",
            ToolRiskTier::ExternalSideEffect,
            "Run step 2",
            "{}",
            1_735_120_020_000,
        )
        .await
        .unwrap();
    assert!(matches!(second, ApprovalDispatchOutcome::PreapprovedInSession));

    // 5. Alice hands off the session from Slack to Telegram (`/handoff telegram Commuting home`)
    let handoff_cmd = InboundEvent::text_message(
        PlatformId::Slack,
        "ev-slk-3",
        Some("1735120025.0001".into()),
        1_735_120_025_000,
        alice_slack,
        ConversationScope::direct(PlatformId::Slack, "D_SLK_ALICE"),
        ThreadContextIr::unthreaded(),
        "/handoff telegram Commuting home",
    );
    orch.process_inbound(handoff_cmd, 1_735_120_025_000).await.unwrap();

    // Slack received origin breadcrumb notice, and Telegram received hydration UniversalCard!
    assert!(!slack_rec.take_actions().is_empty());
    assert!(tg_rec.take_actions().iter().any(|op| matches!(op, OutboundAction::SendCard { .. })));
}

#[tokio::test]
async fn quiet_hours_digest_coalescing_break_glass_bypass_and_escalation_ladder() {
    let slack_rec = RecordingAdapter::new(PlatformId::Slack);
    let tg_rec = RecordingAdapter::new(PlatformId::Telegram);
    let mut bus = OmniGatewayBus::new();
    bus.register_adapter(slack_rec.clone());
    bus.register_adapter(tg_rec.clone());

    let store = Arc::new(OmniPersistenceStore::open_in_memory().unwrap());
    let orch = OmniNotificationOrchestrator::new(Arc::new(bus), store, b"dnd-key").unwrap();

    let prin = orch.identity.create_principal("Bob", PrincipalRole::Owner, "UTC", 1_000).unwrap();
    orch.identity.bind_account(&prin.principal_id, PlatformId::Slack, None, "U_BOB", Some("D_BOB_SLK"), 1_000).unwrap();
    orch.identity.bind_account(&prin.principal_id, PlatformId::Telegram, None, "TG_BOB", Some("C_BOB_TG"), 1_000).unwrap();

    // Make Slack higher-ranked primary and Telegram secondary fallback
    orch.presence.set_platform_preference(&prin.principal_id, PlatformId::Slack, 2.0);
    orch.presence.set_platform_preference(&prin.principal_id, PlatformId::Telegram, 1.0);

    // 2026-12-25T23:00:00Z -> 23:00 UTC (inside default 22:00 -> 07:30 UTC quiet hours!)
    let night_ts_ms = 1_798_239_600_000i64;
    orch.dnd_router.set_policy(&prin.principal_id, QuietHoursPolicy::default());
    assert!(orch.dnd_router.policy_for(&prin.principal_id).is_quiet_at(night_ts_ms));

    // Normal urgency during quiet hours is deferred to digest!
    let d1 = orch
        .notify_principal(&prin.principal_id, "PR Merged", "Docs updated", NotificationUrgency::Normal, false, night_ts_ms)
        .await
        .unwrap();
    assert!(matches!(d1, NotificationRouteDecision::DeferredToDigest { queued_count: 1, .. }));
    assert!(slack_rec.take_actions().is_empty());

    // HighPriority dispatches silently to primary channel (Slack) and registers an escalation ladder!
    let d2 = orch
        .notify_principal(&prin.principal_id, "Disk 88%", "Volume /data filling", NotificationUrgency::HighPriority, true, night_ts_ms)
        .await
        .unwrap();
    assert!(matches!(d2, NotificationRouteDecision::DispatchNow { escalation_id: Some(_), .. }));
    assert_eq!(slack_rec.take_actions().len(), 1);
    assert!(tg_rec.take_actions().is_empty());

    // After 65 seconds unacknowledged, maintenance tick escalates Rung #2 to Telegram!
    let escalated = orch.run_maintenance_tick(night_ts_ms + 65_000).await.unwrap();
    assert_eq!(escalated, 1);
    assert_eq!(tg_rec.take_actions().len(), 1);

    // Morning 10:00 UTC (outside quiet hours) -> flushes deferred digest card!
    let morning_ts_ms = night_ts_ms + 11 * 3_600 * 1_000;
    let digest_op = orch
        .dnd_router
        .flush_digest_if_awake(&prin.principal_id, false, morning_ts_ms)
        .unwrap();
    assert!(matches!(digest_op, Some(OutboundAction::SendCard { .. })));
}

#[test]
fn media_staging_magic_bytes_blocks_smuggling_deduplicates_and_adapts_platforms() {
    let store = Arc::new(OmniPersistenceStore::open_in_memory().unwrap());
    let media = MediaStagingRegistry::new(store, None, 12 * 1024 * 1024, 16 * 1024 * 1024, 600_000)
        .with_external_download_base("https://agent.example.com/media");

    assert_eq!(MediaStagingRegistry::sanitize_filename("../../etc/passwd\0.png"), "passwd_.png");

    // Block ELF binary disguised as PNG
    let elf_bytes = b"\x7FELF\x02\x01\x01\x00malicious";
    assert_eq!(
        MediaStagingRegistry::sniff_magic_mime(elf_bytes, "image/png").1,
        MediaSafetyVerdict::ExecutableBinaryBlocked
    );
    assert!(media.stage_bytes(PlatformId::Slack, "avatar.png", "image/png", elf_bytes, 1_000).is_err());

    // Block SVG/HTML `<script>` smuggled as `image/png`
    let xss_svg = b"<svg onload=\"alert(1)\"><script>fetch('evil')</script></svg>";
    assert_eq!(
        MediaStagingRegistry::sniff_magic_mime(xss_svg, "image/png").1,
        MediaSafetyVerdict::ActiveScriptSmuggling
    );
    assert!(media.stage_bytes(PlatformId::Slack, "chart.png", "image/png", xss_svg, 1_000).is_err());

    // Stage valid WebP image & verify content-addressed SHA-256 deduplication + WeCom transcoding plan
    let webp_bytes = b"RIFF\x24\x00\x00\x00WEBPVP8 \x18\x00\x00\x00validwebp";
    let a1 = media.stage_bytes(PlatformId::Telegram, "sticker.webp", "image/webp", webp_bytes, 2_000).unwrap();
    let a2 = media.stage_bytes(PlatformId::Discord, "copy.webp", "image/webp", webp_bytes, 2_500).unwrap();
    assert_eq!(a1.artifact_id, a2.artifact_id);

    let wecom_plan = media.plan_outbound_delivery(&a1.artifact_id, PlatformId::WeCom, None).unwrap();
    assert!(matches!(wecom_plan, OutboundMediaAdaptation::TranscodedUpload { .. }));

    // Stage 11 MiB PDF -> fits Slack (100 MiB) natively, degrades to download UniversalCard on Discord (10 MiB cap)!
    let mut large_pdf = Vec::with_capacity(11 * 1024 * 1024);
    large_pdf.extend_from_slice(b"%PDF-1.7\n");
    large_pdf.resize(11 * 1024 * 1024, b'A');
    let pdf_art = media
        .stage_bytes(PlatformId::Slack, "report.pdf", "application/pdf", &large_pdf, 3_000)
        .unwrap();
    assert!(matches!(
        media.plan_outbound_delivery(&pdf_art.artifact_id, PlatformId::Discord, Some("Q4 Report".into())).unwrap(),
        OutboundMediaAdaptation::OversizedDownloadCard { .. }
    ));
}
