use std::sync::Arc;

use tokio::sync::oneshot;

use super::OmniGatewayBus;
use super::account_pairing::{AccountPairingController, PairingRedeemOutcome};
use super::approval_state_machine::{
    ApprovalCardDeliveryRef, ApprovalStatus, ToolApprovalRecord, ToolApprovalStateMachine,
};
use super::card_ast::SignedActionCodec;
use super::dnd_escalation::{
    DndEscalationRouter, NotificationRouteDecision, NotificationUrgency,
};
use super::envelope::{DeliveryReceipt, InboundEvent, InboundPayload, OutboundAction, OutboundTarget};
use super::error::{OmniError, OmniResult, PlatformId};
use super::identity_graph::{IdentityGraphStore, OmniPrincipal, PrincipalRole, ToolRiskTier};
use super::media_staging::{MediaStagingRegistry, OutboundMediaAdaptation};
use super::presence_tracker::PresenceTracker;
use super::session_handoff::{CrossChannelTaskSession, SessionHandoffManager};
use super::sqlite_schema::OmniPersistenceStore;

/// High-level outcome produced after `OmniNotificationOrchestrator` processes an `InboundEvent`.
#[derive(Debug)]
pub enum OrchestratedInboundOutcome {
    /// Duplicate webhook retry suppressed cleanly by `OmniGatewayBus`.
    DuplicateSuppressed,
    /// Handled internally by the orchestrator (e.g. `/pair`, `/redeem`, `/handoff`, `/dnd`, or tool-approval click).
    HandledControlFlow {
        principal: OmniPrincipal,
        summary: String,
    },
    /// Ready for execution by the main LLM agent loop under a unified cross-channel `CrossChannelTaskSession`.
    ForwardToAgent {
        principal: OmniPrincipal,
        session: CrossChannelTaskSession,
        event: Box<InboundEvent>,
    },
}

/// Result of requesting human-in-the-loop tool approval across a principal's active channels.
#[derive(Debug)]
pub enum ApprovalDispatchOutcome {
    /// Pre-approved by an active `"Allow in Session"` grant — tool can run immediately!
    PreapprovedInSession,
    /// Interactive approval cards fanned out across `delivered_count` channel(s); await `decision_rx`.
    AwaitingHumanDecision {
        record: ToolApprovalRecord,
        delivered_count: usize,
        decision_rx: oneshot::Receiver<ApprovalStatus>,
    },
}

/// Top-level Cross-Channel Identity, Presence, Session Handoff, DND Escalation & Tool-Approval Orchestrator.
pub struct OmniNotificationOrchestrator {
    pub bus: Arc<OmniGatewayBus>,
    pub store: Arc<OmniPersistenceStore>,
    pub identity: Arc<IdentityGraphStore>,
    pub pairing: Arc<AccountPairingController>,
    pub presence: Arc<PresenceTracker>,
    pub handoff: Arc<SessionHandoffManager>,
    pub dnd_router: Arc<DndEscalationRouter>,
    pub approvals: Arc<ToolApprovalStateMachine>,
    pub media: Arc<MediaStagingRegistry>,
    pub default_new_user_role: PrincipalRole,
}

impl OmniNotificationOrchestrator {
    pub fn new(
        bus: Arc<OmniGatewayBus>,
        store: Arc<OmniPersistenceStore>,
        hmac_secret: &[u8],
    ) -> OmniResult<Self> {
        let identity = Arc::new(IdentityGraphStore::new(Arc::clone(&store)));
        let pairing = Arc::new(AccountPairingController::new(
            Arc::clone(&identity),
            hmac_secret,
            10 * 60 * 1_000,
        ));
        let presence = Arc::new(PresenceTracker::new(Arc::clone(&identity), 15 * 60 * 1_000));
        let handoff = Arc::new(SessionHandoffManager::new(Arc::clone(&store))?);
        let dnd_router = Arc::new(DndEscalationRouter::new(
            Arc::clone(&store),
            Arc::clone(&presence),
            60_000,
        ));
        let codec = Arc::new(SignedActionCodec::new(hmac_secret));
        let approvals = Arc::new(ToolApprovalStateMachine::new(
            Arc::clone(&store),
            Some(codec),
            10 * 60 * 1_000,
        ));
        let media = Arc::new(MediaStagingRegistry::new(
            Arc::clone(&store),
            None,
            50 * 1024 * 1024,
            64 * 1024 * 1024,
            24 * 3_600 * 1_000,
        ));

        Ok(Self {
            bus,
            store,
            identity,
            pairing,
            presence,
            handoff,
            dnd_router,
            approvals,
            media,
            default_new_user_role: PrincipalRole::Operator,
        })
    }

    /// Process an inbound event end-to-end: deduplicate, resolve cross-channel `OmniPrincipal`,
    /// update `PresenceTracker`, flush pending post-DND digests, intercept pairing/handoff/approval
    /// callbacks, or bind to a unified `CrossChannelTaskSession`.
    pub async fn process_inbound(
        &self,
        event: InboundEvent,
        now_ms: i64,
    ) -> OmniResult<OrchestratedInboundOutcome> {
        let Some((event, _raw_thread_key)) = self.bus.ingest_inbound(event, now_ms)? else {
            return Ok(OrchestratedInboundOutcome::DuplicateSuppressed);
        };

        let dm_cid = event
            .scope
            .is_direct()
            .then_some(event.scope.container_id.as_str());
        let principal = self.identity.resolve_or_provision_sender(
            &event.sender,
            dm_cid,
            self.default_new_user_role,
            now_ms,
        )?;
        self.presence.observe_inbound(&principal.principal_id, &event);

        // Opportunistically deliver any post-quiet-hours digest now that the principal is active!
        if let Ok(Some(digest_action)) =
            self.dnd_router
                .flush_digest_if_awake(&principal.principal_id, false, now_ms)
        {
            let _ = self.bus.dispatch_outbound(digest_action).await;
        }

        let reply_target = event.reply_target();

        // 1. Intercept interactive card button callbacks (Tool Approvals & Mutual Pairing Confirmations).
        if let InboundPayload::CardAction(ref cb) = event.payload {
            if ToolApprovalStateMachine::extract_approval_id(cb).is_some() {
                let effects = self
                    .approvals
                    .handle_callback(&principal, event.platform, cb, now_ms)?;
                let _ = self
                    .bus
                    .dispatch_outbound(OutboundAction::AcknowledgeCallback {
                        target: reply_target,
                        ack: effects.callback_ack,
                    })
                    .await;
                for sibling_op in effects.sibling_card_updates {
                    let _ = self.bus.dispatch_outbound(sibling_op).await;
                }
                return Ok(OrchestratedInboundOutcome::HandledControlFlow {
                    principal,
                    summary: format!(
                        "resolved approval '{}' -> {:?}",
                        effects.record.approval_id, effects.record.status
                    ),
                });
            }

            if matches!(cb.action_id.as_str(), "confirm_pair" | "reject_pair")
                && let Some(nonce) = cb.state_payload.get("nonce")
            {
                let approved = cb.action_id == "confirm_pair";
                let linked = self.pairing.resolve_origin_confirmation(
                    &principal.principal_id,
                    nonce,
                    approved,
                    now_ms,
                )?;
                let msg = match linked {
                    Some(b) => format!("✓ Linked {} account `{}`.", b.platform, b.platform_user_id),
                    None => "✖ Pairing request rejected.".into(),
                };
                let _ = self
                    .bus
                    .dispatch_outbound(OutboundAction::SendText {
                        target: reply_target,
                        text: msg.clone(),
                        disable_link_preview: true,
                        silent_notification: false,
                    })
                    .await;
                return Ok(OrchestratedInboundOutcome::HandledControlFlow {
                    principal,
                    summary: msg,
                });
            }
        }

        // 2. Intercept cross-channel control commands (`/pair`, `/redeem`, `/handoff`, `/dnd`).
        if let Some(control_reply) = self
            .try_handle_control_command(&principal, &event, &reply_target, now_ms)
            .await?
        {
            return Ok(OrchestratedInboundOutcome::HandledControlFlow {
                principal,
                summary: control_reply,
            });
        }

        // 3. Resolve or create unified CrossChannelTaskSession for the agent loop.
        let initial_title = event.plain_text().unwrap_or("Interactive Turn");
        let session = self.handoff.resolve_or_start_session(
            &principal.principal_id,
            &reply_target,
            initial_title,
            now_ms,
        )?;

        Ok(OrchestratedInboundOutcome::ForwardToAgent {
            principal,
            session,
            event: Box::new(event),
        })
    }

    /// Request human-in-the-loop tool approval, fanning out interactive cards across BOTH the active
    /// task channel (e.g. desktop Slack) AND the principal's top-ranked secondary channel (e.g. mobile Telegram).
    #[allow(clippy::too_many_arguments)]
    pub async fn request_tool_approval_fanout(
        &self,
        omni_session_id: &str,
        principal_id: &str,
        tool_name: &str,
        risk_tier: ToolRiskTier,
        risk_summary: &str,
        arguments_preview: &str,
        now_ms: i64,
    ) -> OmniResult<ApprovalDispatchOutcome> {
        if self
            .approvals
            .is_session_preapproved(omni_session_id, tool_name, risk_tier, now_ms)
        {
            return Ok(ApprovalDispatchOutcome::PreapprovedInSession);
        }

        let (record, card, decision_rx) = self.approvals.create_request(
            omni_session_id,
            principal_id,
            tool_name,
            risk_tier,
            risk_summary,
            arguments_preview,
            now_ms,
        )?;

        let mut fanout_targets: Vec<OutboundTarget> = Vec::new();
        if let Some(sess) = self.handoff.get_session(omni_session_id)? {
            fanout_targets.push(sess.active_target);
        }

        // Add highest-ranked mobile/alternate channel from PresenceTracker so user can approve on the go!
        let ranked = self.presence.rank_delivery_targets(principal_id, true, now_ms)?;
        for candidate in ranked {
            if !fanout_targets.iter().any(|t| {
                t.platform == candidate.target.platform
                    && t.container_id == candidate.target.container_id
            }) {
                fanout_targets.push(candidate.target);
            }
            if fanout_targets.len() >= 2 {
                break;
            }
        }

        let mut delivered_count = 0usize;
        for target in fanout_targets {
            if let Ok(receipt) = self
                .bus
                .dispatch_outbound(OutboundAction::SendCard {
                    target: target.clone(),
                    card: card.clone(),
                })
                .await
            {
                delivered_count += 1;
                if let Some(msg_id) = receipt.delivered_message_id {
                    let _ = self.approvals.register_delivered_card(
                        &record.approval_id,
                        ApprovalCardDeliveryRef {
                            platform: target.platform,
                            container_id: target.container_id,
                            message_id: msg_id,
                            interaction_token: target.interaction_token,
                        },
                        now_ms,
                    );
                }
            }
        }

        let updated_rec = self
            .approvals
            .get_record(&record.approval_id)?
            .unwrap_or(record);

        Ok(ApprovalDispatchOutcome::AwaitingHumanDecision {
            record: updated_rec,
            delivered_count,
            decision_rx,
        })
    }

    /// Deliver an urgency-classified notification to `principal_id`, respecting quiet hours and DND.
    pub async fn notify_principal(
        &self,
        principal_id: &str,
        title: &str,
        body: &str,
        urgency: NotificationUrgency,
        track_escalation: bool,
        now_ms: i64,
    ) -> OmniResult<NotificationRouteDecision> {
        let decision = self.dnd_router.plan_notification(
            principal_id,
            title,
            body,
            urgency,
            track_escalation,
            now_ms,
        )?;
        if let NotificationRouteDecision::DispatchNow { ref actions, .. } = decision {
            for op in actions {
                let _ = self.bus.dispatch_outbound(op.clone()).await;
            }
        }
        Ok(decision)
    }

    /// Deliver a staged media artifact to `target`, automatically applying transcoding or card degradation.
    pub async fn send_staged_media(
        &self,
        artifact_id: &str,
        target: OutboundTarget,
        caption: Option<String>,
    ) -> OmniResult<DeliveryReceipt> {
        match self
            .media
            .plan_outbound_delivery(artifact_id, target.platform, caption)?
        {
            OutboundMediaAdaptation::NativeUpload(attachment)
            | OutboundMediaAdaptation::TranscodedUpload { attachment, .. } => {
                self.bus
                    .dispatch_outbound(OutboundAction::SendAttachment { target, attachment })
                    .await
            }
            OutboundMediaAdaptation::OversizedDownloadCard { card, .. } => {
                self.bus
                    .dispatch_outbound(OutboundAction::SendCard { target, card })
                    .await
            }
        }
    }

    /// Periodic maintenance tick advancing unacknowledged alert escalations, expiring stale approvals,
    /// and evicting expired staged media blobs.
    pub async fn run_maintenance_tick(&self, now_ms: i64) -> OmniResult<usize> {
        let mut dispatched = 0usize;
        for op in self.dnd_router.poll_due_escalations(now_ms) {
            if self.bus.dispatch_outbound(op).await.is_ok() {
                dispatched += 1;
            }
        }
        for op in self.approvals.expire_overdue_requests(now_ms)? {
            if self.bus.dispatch_outbound(op).await.is_ok() {
                dispatched += 1;
            }
        }
        let _ = self.media.evict_expired(now_ms)?;
        Ok(dispatched)
    }

    async fn try_handle_control_command(
        &self,
        principal: &OmniPrincipal,
        event: &InboundEvent,
        reply_target: &OutboundTarget,
        now_ms: i64,
    ) -> OmniResult<Option<String>> {
        let (cmd, args_str) = match &event.payload {
            InboundPayload::Command(c) => (c.command_name.as_str(), c.raw_args.trim()),
            InboundPayload::Message { text, .. } if text.trim_start().starts_with('/') => {
                let trimmed = text.trim_start().trim_start_matches('/');
                match trimmed.split_once(char::is_whitespace) {
                    Some((c, rest)) => (c, rest.trim()),
                    None => (trimmed, ""),
                }
            }
            _ => return Ok(None),
        };

        match cmd.to_ascii_lowercase().as_str() {
            "pair" => {
                let target_plat = (!args_str.is_empty()).then(|| PlatformId::from_slug(args_str)).flatten();
                let ticket = self.pairing.issue_challenge(
                    &principal.principal_id,
                    event.platform,
                    target_plat,
                    false,
                    now_ms,
                )?;
                let reply = format!(
                    "🔗 Cross-Channel Pairing Code: `{}` (valid for 10 minutes). Send `/redeem {}` from your target channel.",
                    ticket.formatted_code, ticket.formatted_code
                );
                let _ = self
                    .bus
                    .dispatch_outbound(OutboundAction::SendText {
                        target: reply_target.clone(),
                        text: reply.clone(),
                        disable_link_preview: true,
                        silent_notification: false,
                    })
                    .await;
                Ok(Some(reply))
            }
            "redeem" => {
                let dm_cid = event.scope.is_direct().then_some(event.scope.container_id.as_str());
                let outcome =
                    self.pairing
                        .redeem_challenge(args_str, &event.sender, dm_cid, now_ms)?;
                let reply = match outcome {
                    PairingRedeemOutcome::Linked { principal: canon, merged_bindings, .. } => {
                        format!(
                            "✓ Account linked to principal **{}** (`{}`), merged_bindings={merged_bindings}.",
                            canon.display_name, canon.principal_id
                        )
                    }
                    PairingRedeemOutcome::AwaitingOriginConfirmation {
                        approval_nonce,
                        confirmation_card,
                    } => {
                        // Deliver mutual confirmation card to highest-ranked verified channel!
                        if let Ok(ranked) =
                            self.presence.rank_delivery_targets(&principal.principal_id, true, now_ms)
                            && let Some(primary) = ranked.first()
                        {
                            let _ = self
                                .bus
                                .dispatch_outbound(OutboundAction::SendCard {
                                    target: primary.target.clone(),
                                    card: confirmation_card,
                                })
                                .await;
                        }
                        format!("⏳ Awaiting confirmation on primary channel (`{approval_nonce}`).")
                    }
                };
                let _ = self
                    .bus
                    .dispatch_outbound(OutboundAction::SendText {
                        target: reply_target.clone(),
                        text: reply.clone(),
                        disable_link_preview: true,
                        silent_notification: false,
                    })
                    .await;
                Ok(Some(reply))
            }
            "handoff" => {
                let mut parts = args_str.splitn(2, char::is_whitespace);
                let dest_slug = parts.next().unwrap_or("");
                let reason = parts.next().unwrap_or("User requested mobile handoff");
                let dest_plat = PlatformId::from_slug(dest_slug).ok_or_else(|| {
                    OmniError::SessionState {
                        key: "handoff".into(),
                        reason: format!("unknown target platform '{dest_slug}'"),
                    }
                })?;

                let ranked =
                    self.presence
                        .rank_delivery_targets(&principal.principal_id, true, now_ms)?;
                let dest_target = ranked
                    .into_iter()
                    .find(|r| r.target.platform == dest_plat)
                    .map(|r| r.target)
                    .ok_or_else(|| OmniError::IdentityPairing {
                        reason: format!("no paired reachable channel found for '{dest_plat}'"),
                    })?;

                let active_sess = self
                    .handoff
                    .latest_session_for_principal(&principal.principal_id)?
                    .unwrap_or(self.handoff.resolve_or_start_session(
                        &principal.principal_id,
                        reply_target,
                        "Active Task",
                        now_ms,
                    )?);

                let plan = self.handoff.handoff_session(
                    &principal.principal_id,
                    &active_sess.omni_session_id,
                    dest_target,
                    reason,
                    now_ms,
                )?;
                let _ = self.bus.dispatch_outbound(plan.origin_breadcrumb_action).await;
                let _ = self.bus.dispatch_outbound(plan.destination_hydration_action).await;
                Ok(Some(format!(
                    "handed off session {} to {dest_plat}",
                    plan.session.omni_session_id
                )))
            }
            "dnd" => {
                let mut pol = self.dnd_router.policy_for(&principal.principal_id);
                if args_str.eq_ignore_ascii_case("off") {
                    pol.manual_dnd_until_ms = None;
                } else {
                    let mins = args_str.parse::<i64>().unwrap_or(60).clamp(1, 1_440);
                    pol.manual_dnd_until_ms = Some(now_ms.saturating_add(mins * 60_000));
                }
                self.dnd_router.set_policy(&principal.principal_id, pol.clone());
                let msg = match pol.manual_dnd_until_ms {
                    Some(until) => format!("🔕 Do-Not-Disturb active until `{until}` ms."),
                    None => "🔔 Do-Not-Disturb cleared.".into(),
                };
                let _ = self
                    .bus
                    .dispatch_outbound(OutboundAction::SendText {
                        target: reply_target.clone(),
                        text: msg.clone(),
                        disable_link_preview: true,
                        silent_notification: true,
                    })
                    .await;
                Ok(Some(msg))
            }
            _ => Ok(None),
        }
    }
}
