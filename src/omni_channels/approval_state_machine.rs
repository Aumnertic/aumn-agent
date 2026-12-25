use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::card_ast::{CardAccentColor, KeyValueItem, SignedActionCodec, UniversalCard};
use super::envelope::{
    CallbackAck, CardActionCallback, OutboundAction, OutboundEditTarget, OutboundTarget,
};
use super::error::{OmniError, OmniResult, PlatformId};
use super::identity_graph::{OmniPrincipal, ToolRiskTier};
use super::sqlite_schema::OmniPersistenceStore;

const APPROVAL_NAMESPACE: &str = "omni_tool_approvals";

/// Lifecycle state of an interactive human-in-the-loop tool execution request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    ApprovedOnce,
    ApprovedForSession,
    Denied,
    Expired,
    Cancelled,
}

impl ApprovalStatus {
    pub fn is_terminal(self) -> bool {
        self != Self::Pending
    }

    pub fn is_approved(self) -> bool {
        matches!(self, Self::ApprovedOnce | Self::ApprovedForSession)
    }
}

/// Audit metadata recorded when an approval request transitions out of `Pending`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalResolution {
    pub resolved_by_principal_id: String,
    pub resolved_by_name: String,
    pub resolved_via_platform: PlatformId,
    pub resolved_at_ms: i64,
    pub note: Option<String>,
}

/// Coordinates of a rendered approval card delivered to a specific channel, enabling
/// cross-channel sibling card updates ("approve on Telegram -> Slack card updates to Approved").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalCardDeliveryRef {
    pub platform: PlatformId,
    pub container_id: String,
    pub message_id: String,
    pub interaction_token: Option<String>,
}

/// Durable record of a tool-approval request fanned out across one or more channels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolApprovalRecord {
    pub approval_id: String,
    pub omni_session_id: String,
    pub owner_principal_id: String,
    pub tool_name: String,
    pub risk_tier: ToolRiskTier,
    pub risk_summary: String,
    pub arguments_preview: String,
    pub status: ApprovalStatus,
    pub resolution: Option<ApprovalResolution>,
    pub delivered_cards: Vec<ApprovalCardDeliveryRef>,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Side-effects emitted when an interactive callback resolves (or hits an already-resolved) approval.
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalCallbackEffects {
    pub record: ToolApprovalRecord,
    pub was_newly_resolved: bool,
    pub callback_ack: CallbackAck,
    /// `OutboundAction::UpdateCard` ops for every sibling channel card so all surfaces stay in sync.
    pub sibling_card_updates: Vec<OutboundAction>,
}

#[derive(Debug, Clone)]
struct SessionPreapprovalGrant {
    granted_by_principal_id: String,
    max_risk_tier: ToolRiskTier,
    expires_at_ms: i64,
}

/// Interactive Tool-Approval Callback State Machine coordinating RBAC validation, single-winner
/// atomic transitions, session-scoped allowlists, waiter wakeups, and cross-channel sibling card sync.
pub struct ToolApprovalStateMachine {
    store: Arc<OmniPersistenceStore>,
    codec: Option<Arc<SignedActionCodec>>,
    default_ttl_ms: i64,
    session_allowlist_ttl_ms: i64,
    session_grants: Mutex<HashMap<(String, String), SessionPreapprovalGrant>>,
    waiters: Mutex<HashMap<String, oneshot::Sender<ApprovalStatus>>>,
}

impl ToolApprovalStateMachine {
    pub fn new(
        store: Arc<OmniPersistenceStore>,
        codec: Option<Arc<SignedActionCodec>>,
        default_ttl_ms: i64,
    ) -> Self {
        Self {
            store,
            codec,
            default_ttl_ms: default_ttl_ms.max(30_000),
            session_allowlist_ttl_ms: 2 * 3_600 * 1_000,
            session_grants: Mutex::new(HashMap::new()),
            waiters: Mutex::new(HashMap::new()),
        }
    }

    /// Check whether `(omni_session_id, tool_name)` was previously pre-approved via `"Allow in Session"`.
    pub fn is_session_preapproved(
        &self,
        omni_session_id: &str,
        tool_name: &str,
        risk_tier: ToolRiskTier,
        now_ms: i64,
    ) -> bool {
        // PrivilegedSystem operations never bypass explicit per-invocation human review.
        if risk_tier == ToolRiskTier::PrivilegedSystem {
            return false;
        }
        let mut guard = self.session_grants.lock().unwrap_or_else(|e| e.into_inner());
        let key = (omni_session_id.to_string(), tool_name.to_string());
        if let Some(grant) = guard.get(&key) {
            if now_ms <= grant.expires_at_ms && risk_tier <= grant.max_risk_tier {
                return true;
            }
            if now_ms > grant.expires_at_ms {
                guard.remove(&key);
            }
        }
        false
    }

    /// Create a new `Pending` tool approval request and return `(record, interactive_card, decision_rx)`.
    #[allow(clippy::too_many_arguments)]
    pub fn create_request(
        &self,
        omni_session_id: &str,
        owner_principal_id: &str,
        tool_name: &str,
        risk_tier: ToolRiskTier,
        risk_summary: &str,
        arguments_preview: &str,
        now_ms: i64,
    ) -> OmniResult<(ToolApprovalRecord, UniversalCard, oneshot::Receiver<ApprovalStatus>)> {
        let approval_id = format!("apr_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let expires_at_ms = now_ms.saturating_add(self.default_ttl_ms);

        let record = ToolApprovalRecord {
            approval_id: approval_id.clone(),
            omni_session_id: omni_session_id.to_string(),
            owner_principal_id: owner_principal_id.to_string(),
            tool_name: tool_name.to_string(),
            risk_tier,
            risk_summary: risk_summary.to_string(),
            arguments_preview: arguments_preview.to_string(),
            status: ApprovalStatus::Pending,
            resolution: None,
            delivered_cards: Vec::new(),
            created_at_ms: now_ms,
            expires_at_ms,
        };
        self.store
            .put_json_doc(APPROVAL_NAMESPACE, &approval_id, &record, now_ms)?;

        let card = UniversalCard::tool_approval(
            &approval_id,
            tool_name,
            risk_summary,
            arguments_preview,
            omni_session_id,
        );

        let (tx, rx) = oneshot::channel();
        self.waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(approval_id, tx);

        Ok((record, card, rx))
    }

    /// Attach a delivered card message coordinate (`platform`, `container_id`, `message_id`)
    /// so sibling channels can be updated automatically upon resolution.
    pub fn register_delivered_card(
        &self,
        approval_id: &str,
        delivery_ref: ApprovalCardDeliveryRef,
        now_ms: i64,
    ) -> OmniResult<()> {
        let Some(mut rec) = self.get_record(approval_id)? else {
            return Err(OmniError::SessionState {
                key: approval_id.to_string(),
                reason: "approval_id not found when registering delivered card".into(),
            });
        };
        if !rec.delivered_cards.iter().any(|d| {
            d.platform == delivery_ref.platform
                && d.container_id == delivery_ref.container_id
                && d.message_id == delivery_ref.message_id
        }) {
            rec.delivered_cards.push(delivery_ref);
            self.store
                .put_json_doc(APPROVAL_NAMESPACE, approval_id, &rec, now_ms)?;
        }
        Ok(())
    }

    pub fn get_record(&self, approval_id: &str) -> OmniResult<Option<ToolApprovalRecord>> {
        self.store.get_json_doc(APPROVAL_NAMESPACE, approval_id)
    }

    /// Determine whether an incoming `CardActionCallback` targets a `ToolApprovalStateMachine` card.
    pub fn extract_approval_id(cb: &CardActionCallback) -> Option<String> {
        if let Some(id) = cb.state_payload.get("approval_id")
            && !id.trim().is_empty()
        {
            return Some(id.trim().to_string());
        }
        if let Some(cid) = cb.card_id.as_deref()
            && let Some(stripped) = cid.strip_prefix("approval:")
            && !stripped.is_empty()
        {
            return Some(stripped.to_string());
        }
        None
    }

    /// Process a user's button click (`approve_once`, `approve_session`, `deny_tool`) from ANY channel.
    pub fn handle_callback(
        &self,
        caller: &OmniPrincipal,
        via_platform: PlatformId,
        callback: &CardActionCallback,
        now_ms: i64,
    ) -> OmniResult<ApprovalCallbackEffects> {
        // Verify cryptographic signed callback token if attached and codec is configured.
        if let (Some(codec), Some(signed_tok)) = (&self.codec, callback.signed_token.as_deref()) {
            let _ = codec.decode_and_verify(signed_tok, now_ms)?;
        }

        let approval_id = Self::extract_approval_id(callback).ok_or_else(|| {
            OmniError::SessionState {
                key: callback.action_id.clone(),
                reason: "callback does not contain an approval_id".into(),
            }
        })?;

        let mut rec = self.get_record(&approval_id)?.ok_or_else(|| OmniError::SessionState {
            key: approval_id.clone(),
            reason: "unknown tool approval_id".into(),
        })?;

        // Idempotent handling when already resolved on another channel (e.g. clicked on Slack after approving on Telegram).
        if rec.status.is_terminal() {
            let resolved_card = Self::build_terminal_card(&rec);
            let status_desc = format!("{:?}", rec.status);
            return Ok(ApprovalCallbackEffects {
                record: rec,
                was_newly_resolved: false,
                callback_ack: CallbackAck {
                    toast_notice: Some(format!("Already resolved ({status_desc}).")),
                    is_error: false,
                    replacement_card: Some(resolved_card),
                    defer_update: false,
                },
                sibling_card_updates: Vec::new(),
            });
        }

        // Check expiration window before accepting approval.
        if now_ms > rec.expires_at_ms {
            rec.status = ApprovalStatus::Expired;
            self.store
                .put_json_doc(APPROVAL_NAMESPACE, &approval_id, &rec, now_ms)?;
            self.notify_waiter(&approval_id, ApprovalStatus::Expired);
            let expired_card = Self::build_terminal_card(&rec);
            let sibling_updates = Self::build_sibling_updates(&rec, &expired_card, None);
            return Ok(ApprovalCallbackEffects {
                record: rec,
                was_newly_resolved: true,
                callback_ack: CallbackAck {
                    toast_notice: Some("Approval request has expired.".into()),
                    is_error: true,
                    replacement_card: Some(expired_card),
                    defer_update: false,
                },
                sibling_card_updates: sibling_updates,
            });
        }

        // Enforce principal ownership (only session owner or global `Owner` role may decide).
        if caller.principal_id != rec.owner_principal_id
            && caller.role != super::identity_graph::PrincipalRole::Owner
        {
            return Err(OmniError::AuthFailure {
                platform: via_platform,
                reason: format!(
                    "principal '{}' is not authorized to decide approval '{}'",
                    caller.principal_id, approval_id
                ),
                token_expired: false,
            });
        }

        // Enforce RBAC risk-tier capability check.
        if !caller.role.can_approve_risk(rec.risk_tier) {
            return Err(OmniError::AuthFailure {
                platform: via_platform,
                reason: format!(
                    "role '{}' insufficient for tool risk tier '{:?}'",
                    caller.role.as_str(),
                    rec.risk_tier
                ),
                token_expired: false,
            });
        }

        let next_status = match callback.action_id.as_str() {
            "approve_once" => ApprovalStatus::ApprovedOnce,
            "approve_session" => ApprovalStatus::ApprovedForSession,
            "deny_tool" => ApprovalStatus::Denied,
            other => {
                return Err(OmniError::SessionState {
                    key: approval_id,
                    reason: format!("unrecognized approval action_id '{other}'"),
                });
            }
        };

        if next_status == ApprovalStatus::ApprovedForSession {
            let mut grants = self.session_grants.lock().unwrap_or_else(|e| e.into_inner());
            grants.insert(
                (rec.omni_session_id.clone(), rec.tool_name.clone()),
                SessionPreapprovalGrant {
                    granted_by_principal_id: caller.principal_id.clone(),
                    max_risk_tier: rec.risk_tier,
                    expires_at_ms: now_ms.saturating_add(self.session_allowlist_ttl_ms),
                },
            );
        }

        rec.status = next_status;
        rec.resolution = Some(ApprovalResolution {
            resolved_by_principal_id: caller.principal_id.clone(),
            resolved_by_name: caller.display_name.clone(),
            resolved_via_platform: via_platform,
            resolved_at_ms: now_ms,
            note: Some(format!("Grant {}: {}", caller.principal_id, callback.action_id)),
        });

        self.store
            .put_json_doc(APPROVAL_NAMESPACE, &approval_id, &rec, now_ms)?;
        self.notify_waiter(&approval_id, next_status);

        let terminal_card = Self::build_terminal_card(&rec);
        let sibling_updates = Self::build_sibling_updates(
            &rec,
            &terminal_card,
            callback.source_message_id.as_deref(),
        );

        let toast = match next_status {
            ApprovalStatus::ApprovedOnce => format!("Approved '{}' once.", rec.tool_name),
            ApprovalStatus::ApprovedForSession => {
                format!("Allowed '{}' for active session.", rec.tool_name)
            }
            ApprovalStatus::Denied => format!("Denied '{}'.", rec.tool_name),
            _ => "Updated.".into(),
        };

        Ok(ApprovalCallbackEffects {
            record: rec,
            was_newly_resolved: true,
            callback_ack: CallbackAck {
                toast_notice: Some(toast),
                is_error: false,
                replacement_card: Some(terminal_card),
                defer_update: false,
            },
            sibling_card_updates: sibling_updates,
        })
    }

    /// Sweep all pending approvals past `expires_at_ms`, marking them `Expired` and emitting `UpdateCard`s.
    pub fn expire_overdue_requests(&self, now_ms: i64) -> OmniResult<Vec<OutboundAction>> {
        let all: Vec<ToolApprovalRecord> = self.store.list_json_docs(APPROVAL_NAMESPACE)?;
        let mut updates = Vec::new();
        for mut rec in all {
            if rec.status == ApprovalStatus::Pending && now_ms > rec.expires_at_ms {
                rec.status = ApprovalStatus::Expired;
                self.store
                    .put_json_doc(APPROVAL_NAMESPACE, &rec.approval_id, &rec, now_ms)?;
                self.notify_waiter(&rec.approval_id, ApprovalStatus::Expired);
                let card = Self::build_terminal_card(&rec);
                updates.extend(Self::build_sibling_updates(&rec, &card, None));
            }
        }
        Ok(updates)
    }

    /// Read the principal ID recorded on a session grant for audit inspection.
    pub fn session_grant_author(&self, omni_session_id: &str, tool_name: &str) -> Option<String> {
        self.session_grants
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(omni_session_id.to_string(), tool_name.to_string()))
            .map(|g| g.granted_by_principal_id.clone())
    }

    fn notify_waiter(&self, approval_id: &str, status: ApprovalStatus) {
        if let Some(tx) = self
            .waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(approval_id)
        {
            let _ = tx.send(status);
        }
    }

    fn build_sibling_updates(
        rec: &ToolApprovalRecord,
        terminal_card: &UniversalCard,
        already_acked_msg_id: Option<&str>,
    ) -> Vec<OutboundAction> {
        let mut ops = Vec::new();
        for d in &rec.delivered_cards {
            // Skip duplicate edit on the exact message already replaced synchronously by CallbackAck
            // unless it's a platform where CallbackAck only sends a toast.
            if already_acked_msg_id.is_some_and(|mid| {
                mid == d.message_id
                    && matches!(d.platform, PlatformId::Discord | PlatformId::Feishu)
            }) {
                continue;
            }
            ops.push(OutboundAction::UpdateCard {
                edit_target: OutboundEditTarget {
                    platform: d.platform,
                    container_id: d.container_id.clone(),
                    message_id: d.message_id.clone(),
                    interaction_token: d.interaction_token.clone(),
                },
                card: terminal_card.clone(),
            });
        }
        ops
    }

    fn build_terminal_card(rec: &ToolApprovalRecord) -> UniversalCard {
        let (badge, accent, headline) = match rec.status {
            ApprovalStatus::ApprovedOnce => (
                "APPROVED ONCE",
                CardAccentColor::SuccessGreen,
                format!("Tool Approved: {}", rec.tool_name),
            ),
            ApprovalStatus::ApprovedForSession => (
                "ALLOWED IN SESSION",
                CardAccentColor::SuccessGreen,
                format!("Tool Pre-Approved for Session: {}", rec.tool_name),
            ),
            ApprovalStatus::Denied => (
                "DENIED",
                CardAccentColor::DangerRed,
                format!("Tool Execution Denied: {}", rec.tool_name),
            ),
            ApprovalStatus::Expired => (
                "EXPIRED",
                CardAccentColor::Neutral,
                format!("Tool Approval Expired: {}", rec.tool_name),
            ),
            ApprovalStatus::Cancelled => (
                "CANCELLED",
                CardAccentColor::Neutral,
                format!("Tool Approval Cancelled: {}", rec.tool_name),
            ),
            ApprovalStatus::Pending => (
                "PENDING",
                CardAccentColor::WarningAmber,
                format!("Tool Approval Pending: {}", rec.tool_name),
            ),
        };

        let resolution_line = match &rec.resolution {
            Some(res) => format!(
                "Decided by **{}** via **{}**",
                res.resolved_by_name, res.resolved_via_platform
            ),
            None => "No interactive decision recorded within TTL window.".into(),
        };

        UniversalCard::builder(format!("approval:{}", rec.approval_id))
            .header_with_badge(
                headline,
                Some(format!("Session {}", rec.omni_session_id)),
                accent,
                badge,
                accent,
            )
            .key_values(
                vec![
                    KeyValueItem::new("Tool", format!("`{}`", rec.tool_name)),
                    KeyValueItem::new("Request ID", format!("`{}`", rec.approval_id)),
                ],
                true,
            )
            .markdown(resolution_line)
            .code_block(
                Some("json".into()),
                rec.arguments_preview.clone(),
                Some("Arguments".into()),
            )
            .footer(vec![format!("Resolved • {}", rec.approval_id)])
            .build()
    }

    /// Helper creating a direct `SendCard` action targeting `destination`.
    pub fn build_outbound_card_action(
        destination: OutboundTarget,
        card: UniversalCard,
    ) -> OutboundAction {
        OutboundAction::SendCard {
            target: destination,
            card,
        }
    }
}
