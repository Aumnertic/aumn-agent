//! Step-by-Step UI Trajectory Verifier, Loop/Oscillation Detector, Hash-Chained Audit Ledger,
//! and Unified [`ComputerUseRuntime`] Safety Coordinator.
//!
//! Orchestrates the complete Anthropic-style computer-use execution pipeline:
//! 1. Validates [`GuiAction`] protocol invariants;
//! 2. Verifies TOCTOU screen fingerprint freshness (`expected_pre_hash == current_screen.hash`);
//! 3. Runs [`SafetyHaltDetector`] on any active DOM snapshot (immediately halting on CAPTCHA,
//!    anti-bot challenge, login/MFA wall, or payment gate);
//! 4. Normalizes model screenshot coordinates to logical & HiDPI physical pixels;
//! 5. Evaluates [`WindowBlocklistPolicy`] (including Z-order popup occlusion);
//! 6. Evaluates [`SpatialZonePolicy`] (including Liang-Barsky drag clipping);
//! 7. Evaluates [`ConfirmationPolicyEngine`] (risk tier, velocity governor, [`ApprovalTicket`]);
//! 8. Verifies post-step trajectory progress (detecting no-op click loops & `A -> B -> A -> B`
//!    state oscillations) and appends a tamper-evident SHA-256 hash-chained [`AuditLedgerEntry`].

use sha2::{Digest, Sha256};
use serde::{Deserialize, Serialize};

use crate::computer_use::{
    ComputerUseError, DistilledPage,
    confirmation_policy::{
        ActionRiskTier, ApprovalTicket, ConfirmationPolicyEngine, PolicyDecision,
        compute_action_digest,
    },
    display_coords::{CoordinateNormalizer, ResolvedCoordinate},
    gui_protocol::{GuiAction, GuiProtocolLimits, interpolate_drag_waypoints},
    safety_zones::{SpatialZonePolicy, ZoneDisposition, ZoneVerdict},
    window_guard::{WindowBlocklistPolicy, WindowDescriptor, WindowGuardVerdict},
};

///Observed desktop & optional browser DOM snapshot at a point in a UI trajectory.
#[derive(Debug, Clone)]
pub struct DesktopObservation {
    pub screen_hash: String,
    pub epoch_ms: u64,
    pub windows: Vec<WindowDescriptor>,
    pub active_dom: Option<DistilledPage>,
}

/// Trajectory anomaly detected across multi-step execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "anomaly", rename_all = "snake_case")]
pub enum TrajectoryAnomaly {
    /// Screen changed between when the model planned the step and when dispatch was attempted.
    StalePreStateHash {
        expected: String,
        actual: String,
    },
    /// Identical mutating action repeated `count` consecutive times with zero change in `screen_hash`.
    NoOpActionLoop {
        repeated_action_digest: String,
        consecutive_count: usize,
    },
    /// Screen hash alternated `A -> B -> A -> B` across consecutive steps.
    StateOscillation {
        state_a: String,
        state_b: String,
    },
    /// Cumulative episode step budget exhausted.
    StepBudgetExhausted {
        max_steps: usize,
    },
}

/// Tamper-evident hash-chained audit record logged for every evaluated runtime proposal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditLedgerEntry {
    pub step_seq: usize,
    pub epoch_ms: u64,
    pub pre_screen_hash: String,
    pub post_screen_hash: Option<String>,
    pub action_digest: String,
    pub risk_tier: ActionRiskTier,
    pub outcome_tag: String,
    pub prev_entry_hash: String,
    pub entry_hash: String,
}

/// Stateful verifier tracking trajectory progress, loops, oscillations, and audit hash chain.
#[derive(Debug, Clone)]
pub struct TrajectoryVerifier {
    pub max_steps: usize,
    pub max_consecutive_no_ops: usize,
    recent_steps: Vec<(String, String, String)>, // (pre_hash, action_digest, post_hash)
    ledger: Vec<AuditLedgerEntry>,
}

impl Default for TrajectoryVerifier {
    fn default() -> Self {
        Self {
            max_steps: 100,
            max_consecutive_no_ops: 3,
            recent_steps: Vec::new(),
            ledger: Vec::new(),
        }
    }
}

impl TrajectoryVerifier {
    pub fn ledger(&self) -> &[AuditLedgerEntry] {
        &self.ledger
    }

    pub fn completed_step_count(&self) -> usize {
        self.recent_steps.len()
    }

    /// Check pre-dispatch invariants (step budget, TOCTOU screen freshness, and predicted no-op loop).
    pub fn check_pre_dispatch(
        &self,
        expected_pre_hash: &str,
        actual_pre_hash: &str,
        action_digest: &str,
        is_mutating: bool,
    ) -> Result<(), TrajectoryAnomaly> {
        if self.recent_steps.len() >= self.max_steps {
            return Err(TrajectoryAnomaly::StepBudgetExhausted {
                max_steps: self.max_steps,
            });
        }
        if expected_pre_hash != actual_pre_hash {
            return Err(TrajectoryAnomaly::StalePreStateHash {
                expected: expected_pre_hash.to_owned(),
                actual: actual_pre_hash.to_owned(),
            });
        }

        if is_mutating && self.max_consecutive_no_ops >= 2 {
            let prior_no_ops = self
                .recent_steps
                .iter()
                .rev()
                .take_while(|(pre, act, post)| {
                    act == action_digest && pre == post && post == actual_pre_hash
                })
                .count();
            if prior_no_ops + 1 >= self.max_consecutive_no_ops {
                return Err(TrajectoryAnomaly::NoOpActionLoop {
                    repeated_action_digest: action_digest.to_owned(),
                    consecutive_count: prior_no_ops + 1,
                });
            }
        }
        Ok(())
    }

    /// Record post-execution screen hash and detect `A -> B -> A -> B` oscillations.
    pub fn record_post_observation(
        &mut self,
        pre_hash: &str,
        action_digest: &str,
        post_hash: &str,
    ) -> Option<TrajectoryAnomaly> {
        self.recent_steps.push((
            pre_hash.to_owned(),
            action_digest.to_owned(),
            post_hash.to_owned(),
        ));

        let n = self.recent_steps.len();
        if n >= 3 {
            // Check 4-state alternation: s0 -> s1 -> s0 -> s1
            let s0 = &self.recent_steps[n - 3].0;
            let s1 = &self.recent_steps[n - 3].2;
            let s2 = &self.recent_steps[n - 2].2;
            let s3 = &self.recent_steps[n - 1].2;
            if s0 != s1 && s0 == s2 && s1 == s3 {
                return Some(TrajectoryAnomaly::StateOscillation {
                    state_a: s0.clone(),
                    state_b: s1.clone(),
                });
            }
        }
        None
    }

    /// Append a cryptographically chained entry to the audit ledger.
    pub fn append_audit_entry(
        &mut self,
        epoch_ms: u64,
        pre_screen_hash: &str,
        post_screen_hash: Option<&str>,
        action_digest: &str,
        risk_tier: ActionRiskTier,
        outcome_tag: &str,
    ) -> AuditLedgerEntry {
        let prev_entry_hash = self
            .ledger
            .last()
            .map_or_else(|| "GENESIS".to_owned(), |e| e.entry_hash.clone());
        let step_seq = self.ledger.len() + 1;
        let entry_hash = compute_ledger_hash(
            step_seq,
            epoch_ms,
            pre_screen_hash,
            post_screen_hash,
            action_digest,
            risk_tier,
            outcome_tag,
            &prev_entry_hash,
        );
        let entry = AuditLedgerEntry {
            step_seq,
            epoch_ms,
            pre_screen_hash: pre_screen_hash.to_owned(),
            post_screen_hash: post_screen_hash.map(str::to_owned),
            action_digest: action_digest.to_owned(),
            risk_tier,
            outcome_tag: outcome_tag.to_owned(),
            prev_entry_hash,
            entry_hash,
        };
        self.ledger.push(entry.clone());
        entry
    }

    /// Verify integrity of the entire SHA-256 hash chain from `GENESIS` to head.
    pub fn verify_ledger_integrity(&self) -> bool {
        let mut expected_prev = "GENESIS";
        for entry in &self.ledger {
            if entry.prev_entry_hash != expected_prev {
                return false;
            }
            let recomputed = compute_ledger_hash(
                entry.step_seq,
                entry.epoch_ms,
                &entry.pre_screen_hash,
                entry.post_screen_hash.as_deref(),
                &entry.action_digest,
                entry.risk_tier,
                &entry.outcome_tag,
                expected_prev,
            );
            if entry.entry_hash != recomputed {
                return false;
            }
            expected_prev = &entry.entry_hash;
        }
        true
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_ledger_hash(
    step_seq: usize,
    epoch_ms: u64,
    pre_hash: &str,
    post_hash: Option<&str>,
    action_digest: &str,
    risk_tier: ActionRiskTier,
    outcome_tag: &str,
    prev_hash: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prev_hash.as_bytes());
    hasher.update(b"|");
    hasher.update(step_seq.to_string().as_bytes());
    hasher.update(b"|");
    hasher.update(epoch_ms.to_string().as_bytes());
    hasher.update(b"|");
    hasher.update(pre_hash.as_bytes());
    hasher.update(b"|");
    hasher.update(post_hash.unwrap_or("").as_bytes());
    hasher.update(b"|");
    hasher.update(action_digest.as_bytes());
    hasher.update(b"|");
    hasher.update(format!("{risk_tier:?}").as_bytes());
    hasher.update(b"|");
    hasher.update(outcome_tag.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Verified, coordinate-normalized dispatch plan ready for an OS input driver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifiedDispatchPlan {
    pub primary_coordinate: Option<ResolvedCoordinate>,
    pub drag_end_coordinate: Option<ResolvedCoordinate>,
    pub drag_logical_waypoints: Vec<(i32, i32)>,
    pub risk_tier: ActionRiskTier,
    pub action_digest: String,
    pub hit_dom_label: Option<String>,
}

/// Outcome of submitting a proposed step to [`ComputerUseRuntime::evaluate_step`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum StepEvaluationOutcome {
    Approved(VerifiedDispatchPlan),
    NeedsUserApproval {
        action_digest: String,
        expected_screen_hash: String,
        reason: String,
    },
    HaltedByDomSafetyGate {
        headline: String,
    },
    RejectedByPolicy {
        reason: String,
    },
    HaltedByTrajectoryAnomaly {
        anomaly: TrajectoryAnomaly,
    },
}

/// Unified Anthropic-style Computer-Use Coordinate & Action Safety Runtime.
#[derive(Debug, Clone)]
pub struct ComputerUseRuntime {
    pub normalizer: CoordinateNormalizer,
    pub protocol_limits: GuiProtocolLimits,
    pub zone_policy: SpatialZonePolicy,
    pub window_policy: WindowBlocklistPolicy,
    pub confirmation: ConfirmationPolicyEngine,
    pub verifier: TrajectoryVerifier,
}

impl ComputerUseRuntime {
    pub fn new(normalizer: CoordinateNormalizer, session_secret: impl Into<Vec<u8>>) -> Self {
        Self {
            normalizer,
            protocol_limits: GuiProtocolLimits::default(),
            zone_policy: SpatialZonePolicy::default(),
            window_policy: WindowBlocklistPolicy::default(),
            confirmation: ConfirmationPolicyEngine::new(session_secret),
            verifier: TrajectoryVerifier::default(),
        }
    }

    /// Run all 7 safety, coordinate, occlusion, zone, confirmation, and trajectory gates on `action`.
    pub fn evaluate_step(
        &mut self,
        expected_pre_hash: &str,
        observation: &DesktopObservation,
        action: &GuiAction,
        approval_ticket: Option<&ApprovalTicket>,
    ) -> Result<StepEvaluationOutcome, ComputerUseError> {
        // 1. Structural action protocol check
        action.validate(&self.protocol_limits)?;
        let action_digest = compute_action_digest(action);
        let is_mutating = !action.is_read_only() && !matches!(action, GuiAction::MouseMove { .. });

        // 2. Active DOM safety halt check (CAPTCHA / anti-bot / login / MFA / payment gate)
        if let Some(dom_page) = &observation.active_dom {
            if let Err(ComputerUseError::SafetyHaltTriggered { headline, .. }) =
                dom_page.ensure_safe_to_act()
            {
                let _ = self.verifier.append_audit_entry(
                    observation.epoch_ms,
                    &observation.screen_hash,
                    None,
                    &action_digest,
                    ActionRiskTier::CriticalBlocked,
                    "HALTED_DOM_SAFETY_GATE",
                );
                return Ok(StepEvaluationOutcome::HaltedByDomSafetyGate { headline });
            }
        }

        // 3. Trajectory step budget, TOCTOU pre-state hash, & no-op loop guard
        if let Err(anomaly) = self.verifier.check_pre_dispatch(
            expected_pre_hash,
            &observation.screen_hash,
            &action_digest,
            is_mutating,
        ) {
            let _ = self.verifier.append_audit_entry(
                observation.epoch_ms,
                &observation.screen_hash,
                None,
                &action_digest,
                ActionRiskTier::CriticalBlocked,
                "TRAJECTORY_ANOMALY",
            );
            return Ok(StepEvaluationOutcome::HaltedByTrajectoryAnomaly { anomaly });
        }

        // 4. Coordinate normalization, Z-order window occlusion, and spatial safety zones
        let mut primary_coord = None;
        let mut drag_end_coord = None;
        let mut drag_waypoints = Vec::new();

        let (win_verdict, zone_verdict) = match action {
            GuiAction::MouseMove {
                monitor_id,
                coordinate,
            }
            | GuiAction::Click {
                monitor_id,
                coordinate,
                ..
            }
            | GuiAction::DoubleClick {
                monitor_id,
                coordinate,
            }
            | GuiAction::TripleClick {
                monitor_id,
                coordinate,
            }
            | GuiAction::Scroll {
                monitor_id,
                coordinate,
                ..
            } => {
                let resolved = self
                    .normalizer
                    .resolve_screenshot_point(*monitor_id, *coordinate)?;
                primary_coord = Some(resolved);
                let wv = self
                    .window_policy
                    .evaluate_pointer_target(&observation.windows, resolved.logical);
                let zv = self
                    .zone_policy
                    .evaluate_point(resolved.logical, is_mutating);
                (wv, zv)
            }
            GuiAction::MouseDrag {
                monitor_id,
                start,
                end,
                ..
            } => {
                let r_start = self
                    .normalizer
                    .resolve_screenshot_point(*monitor_id, *start)?;
                let r_end = self
                    .normalizer
                    .resolve_screenshot_point(*monitor_id, *end)?;
                primary_coord = Some(r_start);
                drag_end_coord = Some(r_end);
                drag_waypoints = interpolate_drag_waypoints(
                    (r_start.logical.x, r_start.logical.y),
                    (r_end.logical.x, r_end.logical.y),
                    16,
                );
                let wv = self.window_policy.evaluate_drag_target(
                    &observation.windows,
                    r_start.logical,
                    r_end.logical,
                );
                let zv = self
                    .zone_policy
                    .evaluate_drag(r_start.logical, r_end.logical);
                (wv, zv)
            }
            GuiAction::TypeText { .. } | GuiAction::KeyCombo { .. } => {
                let wv = self
                    .window_policy
                    .evaluate_keyboard_focus(&observation.windows);
                let zv = ZoneVerdict {
                    disposition: ZoneDisposition::Allow,
                    matched_zone_id: None,
                    reason: "Keyboard focus target".to_owned(),
                };
                (wv, zv)
            }
            GuiAction::Screenshot { .. } | GuiAction::CursorPosition | GuiAction::Wait { .. } => (
                WindowGuardVerdict::Allowed {
                    target_window_id: None,
                    target_app: None,
                },
                ZoneVerdict {
                    disposition: ZoneDisposition::Allow,
                    matched_zone_id: None,
                    reason: "Non-interactive action".to_owned(),
                },
            ),
        };

        // Cross-reference SoM bounding-box hit label if DOM is attached
        let hit_dom_label = match (&observation.active_dom, primary_coord) {
            (Some(page), Some(coord)) => page
                .som
                .hit_test_point(coord.logical.x as f64, coord.logical.y as f64)
                .map(|m| m.label.clone())
                .filter(|l| !l.is_empty()),
            _ => None,
        };

        // 5. Confirmation policy, risk tier, velocity governor, & bound approval ticket check
        let decision = self.confirmation.evaluate(
            action,
            &observation.screen_hash,
            hit_dom_label.as_deref(),
            &win_verdict,
            &zone_verdict,
            approval_ticket,
            observation.epoch_ms,
        );

        match decision {
            PolicyDecision::Allow {
                risk_tier,
                action_digest,
            } => {
                let _ = self.verifier.append_audit_entry(
                    observation.epoch_ms,
                    &observation.screen_hash,
                    None,
                    &action_digest,
                    risk_tier,
                    "APPROVED",
                );
                Ok(StepEvaluationOutcome::Approved(VerifiedDispatchPlan {
                    primary_coordinate: primary_coord,
                    drag_end_coordinate: drag_end_coord,
                    drag_logical_waypoints: drag_waypoints,
                    risk_tier,
                    action_digest,
                    hit_dom_label,
                }))
            }
            PolicyDecision::RequireUserApproval {
                risk_tier,
                action_digest,
                expected_screen_hash,
                reason,
            } => {
                let _ = self.verifier.append_audit_entry(
                    observation.epoch_ms,
                    &observation.screen_hash,
                    None,
                    &action_digest,
                    risk_tier,
                    "NEEDS_USER_APPROVAL",
                );
                Ok(StepEvaluationOutcome::NeedsUserApproval {
                    action_digest,
                    expected_screen_hash,
                    reason,
                })
            }
            PolicyDecision::Deny { risk_tier, reason } => {
                let _ = self.verifier.append_audit_entry(
                    observation.epoch_ms,
                    &observation.screen_hash,
                    None,
                    &action_digest,
                    risk_tier,
                    "DENIED",
                );
                Ok(StepEvaluationOutcome::RejectedByPolicy { reason })
            }
        }
    }

    /// Commit the post-action screen hash to the trajectory verifier and return any oscillation warning.
    pub fn commit_step_observation(
        &mut self,
        pre_hash: &str,
        action: &GuiAction,
        post_hash: &str,
    ) -> Option<TrajectoryAnomaly> {
        let digest = compute_action_digest(action);
        self.verifier
            .record_post_observation(pre_hash, &digest, post_hash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer_use::{
        DomDistiller,
        display_coords::{DisplayTopology, ScreenshotPoint, ScreenshotScalingMode},
        gui_protocol::{ModifierMask, MouseButton},
        safety_zones::DesktopRect,
    };

    #[test]
    fn runtime_detects_noop_loops_halts_on_captcha_and_verifies_hash_chain() {
        let topo = DisplayTopology::single_primary(1024, 768, 2.0);
        let norm = CoordinateNormalizer::new(
            topo,
            1024,
            768,
            ScreenshotScalingMode::LetterboxAspectFit,
        );
        let mut rt = ComputerUseRuntime::new(norm, b"runtime-secret".as_slice());
        rt.verifier.max_consecutive_no_ops = 3;

        let click = GuiAction::Click {
            monitor_id: 0,
            coordinate: ScreenshotPoint { x: 200.0, y: 200.0 },
            button: MouseButton::Left,
            modifiers: ModifierMask::none(),
        };
        let obs = DesktopObservation {
            screen_hash: "hash_same".to_owned(),
            epoch_ms: 1_000,
            windows: vec![WindowDescriptor {
                window_id: 1,
                title: "Notes App".to_owned(),
                app_class: "notes".to_owned(),
                process_name: "notes".to_owned(),
                bounds: DesktopRect::from_xywh(0, 0, 1024, 768),
                is_focused: true,
                is_minimized: false,
                is_elevated_root: false,
                z_order: 0,
            }],
            active_dom: None,
        };

        // Steps 1 & 2 execute but fail to change `hash_same`; Step 3 is caught as a NoOpActionLoop!
        assert!(matches!(
            rt.evaluate_step("hash_same", &obs, &click, None).unwrap(),
            StepEvaluationOutcome::Approved(_)
        ));
        let _ = rt.commit_step_observation("hash_same", &click, "hash_same");

        assert!(matches!(
            rt.evaluate_step("hash_same", &obs, &click, None).unwrap(),
            StepEvaluationOutcome::Approved(_)
        ));
        let _ = rt.commit_step_observation("hash_same", &click, "hash_same");

        assert!(matches!(
            rt.evaluate_step("hash_same", &obs, &click, None).unwrap(),
            StepEvaluationOutcome::HaltedByTrajectoryAnomaly {
                anomaly: TrajectoryAnomaly::NoOpActionLoop { consecutive_count: 3, .. }
            }
        ));

        // Active DOM containing Cloudflare Turnstile immediately halts runtime before any click!
        let captcha_dom = DomDistiller::default().distill_html(
            r#"<html><body><div class="cf-turnstile" data-sitekey="0x4AAA"></div></body></html>"#,
            Some("https://example.com"),
        );
        let gated_obs = DesktopObservation {
            screen_hash: "hash_captcha".to_owned(),
            epoch_ms: 2_000,
            windows: obs.windows.clone(),
            active_dom: Some(captcha_dom),
        };
        assert!(matches!(
            rt.evaluate_step("hash_captcha", &gated_obs, &click, None).unwrap(),
            StepEvaluationOutcome::HaltedByDomSafetyGate { .. }
        ));

        assert!(rt.verifier.verify_ledger_integrity());
        assert_eq!(rt.verifier.ledger().len(), 4);
    }
}
