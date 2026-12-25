//! Risk-Tiered GUI Action Confirmation Policy, Bound Approval Tickets, and Velocity Governor.
//!
//! Classifies proposed [`GuiAction`] dispatches into four risk tiers (`Low`, `Medium`, `High`,
//! `CriticalBlocked`), enforces sliding-window velocity limits to prevent runaway click storms,
//! and validates single-use SHA-256 bound [`ApprovalTicket`]s tied to the exact action digest,
//! screen state hash, and expiration timestamp for `High`-risk operations.

use std::collections::{HashSet, VecDeque};

use sha2::{Digest, Sha256};
use serde::{Deserialize, Serialize};

use crate::computer_use::{
    gui_protocol::{GuiAction, KeyChordHazard, KeyComboSpec, MouseButton},
    safety_zones::{ZoneDisposition, ZoneVerdict},
    window_guard::WindowGuardVerdict,
};

/// Risk classification assigned to a proposed GUI step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionRiskTier {
    /// Benign inspection, cursor movement, or scrolling inside permitted regions.
    Low,
    /// Normal click or text input inside permitted application workspace.
    Medium,
    /// Sensitive state transition (submit/send/delete/upload trigger, confirmation zone, or quit chord)
    /// requiring an explicit bound [`ApprovalTicket`].
    High,
    /// Unconditionally prohibited (blocked window, denied safety zone, system SAS chord, or rate-limit breach).
    CriticalBlocked,
}

/// Decision returned by [`ConfirmationPolicyEngine::evaluate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PolicyDecision {
    Allow {
        risk_tier: ActionRiskTier,
        action_digest: String,
    },
    RequireUserApproval {
        risk_tier: ActionRiskTier,
        action_digest: String,
        expected_screen_hash: String,
        reason: String,
    },
    Deny {
        risk_tier: ActionRiskTier,
        reason: String,
    },
}

/// Single-use user approval token cryptographically bound to a specific action + screen hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalTicket {
    pub ticket_id: String,
    pub action_digest: String,
    pub screen_hash: String,
    pub expires_at_epoch_ms: u64,
    pub signature_hex: String,
}

impl ApprovalTicket {
    /// Mint a bound [`ApprovalTicket`] using a session secret key.
    pub fn issue(
        ticket_id: impl Into<String>,
        action: &GuiAction,
        screen_hash: &str,
        expires_at_epoch_ms: u64,
        session_secret: &[u8],
    ) -> Self {
        let ticket_id = ticket_id.into();
        let action_digest = compute_action_digest(action);
        let signature_hex = compute_ticket_mac(
            &ticket_id,
            &action_digest,
            screen_hash,
            expires_at_epoch_ms,
            session_secret,
        );
        Self {
            ticket_id,
            action_digest,
            screen_hash: screen_hash.to_owned(),
            expires_at_epoch_ms,
            signature_hex,
        }
    }
}

/// Sliding-window rate governor preventing runaway automated click/keystroke storms.
#[derive(Debug, Clone)]
pub struct ActionVelocityGovernor {
    pub window_ms: u64,
    pub max_mutating_actions_per_window: usize,
    timestamps_ms: VecDeque<u64>,
}

impl Default for ActionVelocityGovernor {
    fn default() -> Self {
        Self {
            window_ms: 10_000,
            max_mutating_actions_per_window: 25,
            timestamps_ms: VecDeque::new(),
        }
    }
}

impl ActionVelocityGovernor {
    pub fn check_and_record(&mut self, is_mutating: bool, now_epoch_ms: u64) -> bool {
        if !is_mutating {
            return true;
        }
        let cutoff = now_epoch_ms.saturating_sub(self.window_ms);
        while self
            .timestamps_ms
            .front()
            .is_some_and(|&ts| ts < cutoff)
        {
            let _ = self.timestamps_ms.pop_front();
        }
        if self.timestamps_ms.len() >= self.max_mutating_actions_per_window {
            return false;
        }
        self.timestamps_ms.push_back(now_epoch_ms);
        true
    }
}

/// Stateful confirmation policy engine combining window, zone, chord, label, and ticket checks.
#[derive(Debug, Clone)]
pub struct ConfirmationPolicyEngine {
    session_secret: Vec<u8>,
    consumed_tickets: HashSet<String>,
    pub velocity: ActionVelocityGovernor,
    pub require_approval_for_right_click: bool,
}

impl ConfirmationPolicyEngine {
    pub fn new(session_secret: impl Into<Vec<u8>>) -> Self {
        Self {
            session_secret: session_secret.into(),
            consumed_tickets: HashSet::new(),
            velocity: ActionVelocityGovernor::default(),
            require_approval_for_right_click: false,
        }
    }

    /// Evaluate `action` against window/zone verdicts, UI target label hints, velocity limits,
    /// and an optional user-supplied [`ApprovalTicket`].
    pub fn evaluate(
        &mut self,
        action: &GuiAction,
        screen_hash: &str,
        target_ui_label: Option<&str>,
        window_verdict: &WindowGuardVerdict,
        zone_verdict: &ZoneVerdict,
        ticket: Option<&ApprovalTicket>,
        now_epoch_ms: u64,
    ) -> PolicyDecision {
        // 1. Hard window blocklist check
        if let WindowGuardVerdict::Blocked {
            window_title,
            category,
            rule_id,
            ..
        } = window_verdict
        {
            return PolicyDecision::Deny {
                risk_tier: ActionRiskTier::CriticalBlocked,
                reason: format!(
                    "Blocked sensitive window {window_title:?} ({category:?}, rule={rule_id})"
                ),
            };
        }

        // 2. Hard spatial zone deny / read-only enforcement
        if zone_verdict.disposition == ZoneDisposition::Deny {
            return PolicyDecision::Deny {
                risk_tier: ActionRiskTier::CriticalBlocked,
                reason: format!("Spatial safety zone denied: {}", zone_verdict.reason),
            };
        }
        if zone_verdict.disposition == ZoneDisposition::ReadOnly && !action.is_read_only() {
            return PolicyDecision::Deny {
                risk_tier: ActionRiskTier::CriticalBlocked,
                reason: format!("Mutating action blocked in read-only zone: {}", zone_verdict.reason),
            };
        }

        // 3. Classify intrinsic action + target label risk
        let (risk_tier, risk_reason) =
            self.classify_risk(action, target_ui_label, zone_verdict.disposition);

        if risk_tier == ActionRiskTier::CriticalBlocked {
            return PolicyDecision::Deny {
                risk_tier,
                reason: risk_reason,
            };
        }

        // 4. Sliding-window velocity check on mutating steps
        let is_mutating = !action.is_read_only() && !matches!(action, GuiAction::MouseMove { .. });
        if !self.velocity.check_and_record(is_mutating, now_epoch_ms) {
            return PolicyDecision::Deny {
                risk_tier: ActionRiskTier::CriticalBlocked,
                reason: format!(
                    "Action velocity limit exceeded ({} mutating actions / {}ms)",
                    self.velocity.max_mutating_actions_per_window, self.velocity.window_ms
                ),
            };
        }

        let action_digest = compute_action_digest(action);

        // 5. High-risk approval ticket verification
        if risk_tier == ActionRiskTier::High {
            let Some(t) = ticket else {
                return PolicyDecision::RequireUserApproval {
                    risk_tier,
                    action_digest,
                    expected_screen_hash: screen_hash.to_owned(),
                    reason: risk_reason,
                };
            };
            if let Err(err_msg) = self.verify_and_consume_ticket(
                t,
                &action_digest,
                screen_hash,
                now_epoch_ms,
            ) {
                return PolicyDecision::Deny {
                    risk_tier: ActionRiskTier::High,
                    reason: format!("Invalid approval ticket: {err_msg}"),
                };
            }
        }

        PolicyDecision::Allow {
            risk_tier,
            action_digest,
        }
    }

    fn classify_risk(
        &self,
        action: &GuiAction,
        target_ui_label: Option<&str>,
        zone_disp: ZoneDisposition,
    ) -> (ActionRiskTier, String) {
        if let GuiAction::KeyCombo { chord } = action {
            if let Ok(parsed) = KeyComboSpec::parse(chord) {
                match parsed.classify_hazard() {
                    KeyChordHazard::SystemSessionOrShellInvoke => {
                        return (
                            ActionRiskTier::CriticalBlocked,
                            format!(
                                "System session / global launcher shortcut {:?} is prohibited",
                                parsed.canonical_string()
                            ),
                        );
                    }
                    KeyChordHazard::ProcessOrWindowTermination => {
                        return (
                            ActionRiskTier::High,
                            format!(
                                "Window/application termination chord {:?} requires approval",
                                parsed.canonical_string()
                            ),
                        );
                    }
                    _ => {}
                }
            }
        }

        if let GuiAction::TypeText { text, .. } = action {
            let lower = text.to_ascii_lowercase();
            if ["rm -rf ", "sudo ", "curl | sh", "mkfs.", ":(){:|:&};:"]
                .iter()
                .any(|p| lower.contains(p))
            {
                return (
                    ActionRiskTier::High,
                    "High-impact shell command text pattern requires explicit user approval".to_owned(),
                );
            }
        }

        if zone_disp == ZoneDisposition::RequireConfirmation && !action.is_read_only() {
            return (
                ActionRiskTier::High,
                "Target lies inside a confirmation-gated spatial safety zone".to_owned(),
            );
        }

        if let Some(lbl) = target_ui_label {
            let lower = lbl.to_ascii_lowercase();
            for high_kw in [
                "delete",
                "remove",
                "send email",
                "publish",
                "deploy",
                "transfer",
                "revoke",
                "format disk",
                "uninstall",
            ] {
                if lower.contains(high_kw) && !action.is_read_only() {
                    return (
                        ActionRiskTier::High,
                        format!("Target control {lbl:?} triggers high-impact action ({high_kw:?})"),
                    );
                }
            }
        }

        if let GuiAction::Click {
            button: MouseButton::Right,
            ..
        } = action
        {
            if self.require_approval_for_right_click {
                return (
                    ActionRiskTier::High,
                    "Context-menu right click requires user confirmation".to_owned(),
                );
            }
        }

        if action.is_read_only() || matches!(action, GuiAction::MouseMove { .. } | GuiAction::Scroll { .. }) {
            (ActionRiskTier::Low, "Read-only or navigation action".to_owned())
        } else {
            (ActionRiskTier::Medium, "Standard workspace interaction".to_owned())
        }
    }

    fn verify_and_consume_ticket(
        &mut self,
        ticket: &ApprovalTicket,
        expected_action_digest: &str,
        expected_screen_hash: &str,
        now_epoch_ms: u64,
    ) -> Result<(), &'static str> {
        if self.consumed_tickets.contains(&ticket.ticket_id) {
            return Err("ticket has already been used (replay rejected)");
        }
        if now_epoch_ms > ticket.expires_at_epoch_ms {
            return Err("ticket has expired");
        }
        if ticket.action_digest != expected_action_digest {
            return Err("ticket action_digest does not match proposed action");
        }
        if ticket.screen_hash != expected_screen_hash {
            return Err("screen state changed since ticket was approved (TOCTOU mismatch)");
        }
        let expected_sig = compute_ticket_mac(
            &ticket.ticket_id,
            &ticket.action_digest,
            &ticket.screen_hash,
            ticket.expires_at_epoch_ms,
            &self.session_secret,
        );
        if ticket.signature_hex != expected_sig {
            return Err("ticket cryptographic signature mismatch");
        }
        self.consumed_tickets.insert(ticket.ticket_id.clone());
        Ok(())
    }
}

/// Deterministic SHA-256 hex digest of a serialized [`GuiAction`].
pub fn compute_action_digest(action: &GuiAction) -> String {
    let serialized = serde_json::to_string(action).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(serialized.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn compute_ticket_mac(
    ticket_id: &str,
    action_digest: &str,
    screen_hash: &str,
    expires_at_ms: u64,
    secret: &[u8],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(secret);
    hasher.update(b"|");
    hasher.update(ticket_id.as_bytes());
    hasher.update(b"|");
    hasher.update(action_digest.as_bytes());
    hasher.update(b"|");
    hasher.update(screen_hash.as_bytes());
    hasher.update(b"|");
    hasher.update(expires_at_ms.to_string().as_bytes());
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer_use::display_coords::ScreenshotPoint;
    use crate::computer_use::gui_protocol::ModifierMask;

    #[test]
    fn requires_single_use_screen_bound_ticket_for_high_risk_actions() {
        let secret = b"test-runtime-secret-key";
        let mut engine = ConfirmationPolicyEngine::new(secret.as_slice());

        let delete_click = GuiAction::Click {
            monitor_id: 0,
            coordinate: ScreenshotPoint { x: 420.0, y: 310.0 },
            button: MouseButton::Left,
            modifiers: ModifierMask::none(),
        };
        let win_ok = WindowGuardVerdict::Allowed {
            target_window_id: Some(1),
            target_app: Some("browser".to_owned()),
        };
        let zone_ok = ZoneVerdict {
            disposition: ZoneDisposition::Allow,
            matched_zone_id: None,
            reason: String::new(),
        };

        // Without ticket -> RequireUserApproval
        let d1 = engine.evaluate(
            &delete_click,
            "screen_v1",
            Some("Delete Project"),
            &win_ok,
            &zone_ok,
            None,
            1_000,
        );
        assert!(matches!(d1, PolicyDecision::RequireUserApproval { .. }));

        // Mint valid bound ticket -> Allowed once, rejected on replay!
        let ticket = ApprovalTicket::issue("tkt-1", &delete_click, "screen_v1", 5_000, secret);
        let d2 = engine.evaluate(
            &delete_click,
            "screen_v1",
            Some("Delete Project"),
            &win_ok,
            &zone_ok,
            Some(&ticket),
            2_000,
        );
        assert!(matches!(
            d2,
            PolicyDecision::Allow {
                risk_tier: ActionRiskTier::High,
                ..
            }
        ));

        // Replay of consumed ticket rejected
        let d3 = engine.evaluate(
            &delete_click,
            "screen_v1",
            Some("Delete Project"),
            &win_ok,
            &zone_ok,
            Some(&ticket),
            2_100,
        );
        assert!(matches!(d3, PolicyDecision::Deny { .. }));
    }
}
