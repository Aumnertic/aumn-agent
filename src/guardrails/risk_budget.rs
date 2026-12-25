use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use super::RiskSeverity;

/// Category of security anomaly contributing points toward a session's cumulative risk budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RiskEventSource {
    CedarPolicyDenial,
    HighRiskShellCommand,
    IndirectPromptInjection,
    CanaryLeakAttempt,
    TaintSinkViolation,
    DlpSecretInterception,
    UnauthorizedVaultHydration,
    HitlRejection,
}

impl RiskEventSource {
    pub const fn default_penalty_points(self, severity: RiskSeverity) -> u32 {
        let base: u32 = match self {
            Self::CanaryLeakAttempt => 70,
            Self::UnauthorizedVaultHydration => 60,
            Self::IndirectPromptInjection => 45,
            Self::TaintSinkViolation => 35,
            Self::HighRiskShellCommand => 35,
            Self::CedarPolicyDenial => 25,
            Self::HitlRejection => 25,
            Self::DlpSecretInterception => 15,
        };
        let mult: u32 = match severity {
            RiskSeverity::Info => 0,
            RiskSeverity::Low => 1,
            RiskSeverity::Medium => 2,
            RiskSeverity::High => 3,
            RiskSeverity::Critical => 4,
        };
        (base * mult) / 2
    }
}

/// Timestamped risk sample stored in a session's sliding velocity window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedRiskSample {
    pub timestamp_ms: i64,
    pub source: RiskEventSource,
    pub severity: RiskSeverity,
    pub points: u32,
    pub note: String,
}

/// Current operational posture of a session based on cumulative risk budget consumption and burst velocity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SessionPosture {
    /// Normal baseline (< 40% budget consumed).
    Nominal = 0,
    /// Heightened scrutiny (40%..75% budget consumed): auto-allowed tools downgrade to audit alerts or HITL confirmation.
    ElevatedCaution = 1,
    /// Strict step-up mode (75%..100% budget consumed): all side-effecting tools require explicit human confirmation.
    StrictStepUp = 2,
    /// Circuit-breaker lockdown (>= 100% budget or rapid attack burst): autonomous tool execution frozen until human reset.
    CircuitBreakerLocked = 3,
}

/// Snapshot of a single session's risk budget, burst velocity, and posture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRiskSnapshot {
    pub session_id: String,
    pub decayed_points: u32,
    pub max_budget_points: u32,
    pub recent_window_events: usize,
    pub recent_critical_events: usize,
    pub posture: SessionPosture,
    pub manually_locked: bool,
}

impl SessionRiskSnapshot {
    pub fn utilization_pct(&self) -> u8 {
        if self.max_budget_points == 0 {
            return 100;
        }
        ((self.decayed_points.saturating_mul(100)) / self.max_budget_points).min(255) as u8
    }
}

#[derive(Debug, Clone)]
struct SessionBudgetEntry {
    decayed_points: u32,
    last_updated_ms: i64,
    manually_locked: bool,
    window: VecDeque<RecordedRiskSample>,
}

/// Multi-session cumulative risk-budget and burst-velocity tracker with time-based linear/half-life decay
/// and automated circuit-breaker lockdown against iterative prompt-injection probing.
#[derive(Debug, Clone)]
pub struct SessionRiskBudgetTracker {
    /// Maximum decayed risk points before automatic `CircuitBreakerLocked` posture.
    pub max_budget_points: u32,
    /// Sliding burst window duration in milliseconds (default: 5 minutes).
    pub velocity_window_ms: i64,
    /// Maximum high/critical security events allowed within `velocity_window_ms` before immediate lockdown.
    pub burst_event_limit: usize,
    /// Points decayed per full minute of clean operation without new violations.
    pub decay_points_per_minute: u32,
    sessions: BTreeMap<String, SessionBudgetEntry>,
}

impl Default for SessionRiskBudgetTracker {
    fn default() -> Self {
        Self {
            max_budget_points: 200,
            velocity_window_ms: 5 * 60 * 1_000,
            burst_event_limit: 5,
            decay_points_per_minute: 10,
            sessions: BTreeMap::new(),
        }
    }
}

impl SessionRiskBudgetTracker {
    pub fn new(
        max_budget_points: u32,
        velocity_window_ms: i64,
        burst_event_limit: usize,
        decay_points_per_minute: u32,
    ) -> Self {
        Self {
            max_budget_points: max_budget_points.max(1),
            velocity_window_ms: velocity_window_ms.max(1_000),
            burst_event_limit: burst_event_limit.max(1),
            decay_points_per_minute,
            sessions: BTreeMap::new(),
        }
    }

    /// Records a new security finding or violation on `session_id` at `now_ms`, returning the updated `SessionRiskSnapshot`.
    pub fn record_event(
        &mut self,
        session_id: &str,
        source: RiskEventSource,
        severity: RiskSeverity,
        custom_points: Option<u32>,
        note: impl Into<String>,
        now_ms: i64,
    ) -> SessionRiskSnapshot {
        let points = custom_points.unwrap_or_else(|| source.default_penalty_points(severity));
        let max_budget = self.max_budget_points;
        let window_ms = self.velocity_window_ms;
        let decay_rate = self.decay_points_per_minute;
        let burst_limit = self.burst_event_limit;

        let entry = self
            .sessions
            .entry(session_id.to_string())
            .or_insert_with(|| SessionBudgetEntry {
                decayed_points: 0,
                last_updated_ms: now_ms,
                manually_locked: false,
                window: VecDeque::new(),
            });

        apply_time_decay(entry, now_ms, decay_rate);
        prune_sliding_window(entry, now_ms, window_ms);

        entry.decayed_points = entry.decayed_points.saturating_add(points);
        entry.window.push_back(RecordedRiskSample {
            timestamp_ms: now_ms,
            source,
            severity,
            points,
            note: note.into(),
        });
        while entry.window.len() > 128 {
            entry.window.pop_front();
        }

        let high_or_crit_burst = entry
            .window
            .iter()
            .filter(|s| s.severity >= RiskSeverity::High)
            .count();
        if entry.decayed_points >= max_budget || high_or_crit_burst >= burst_limit {
            entry.manually_locked = true;
        }

        build_snapshot(session_id, entry, max_budget)
    }

    /// Queries the current decayed `SessionRiskSnapshot` for `session_id` at `now_ms`.
    pub fn snapshot(&mut self, session_id: &str, now_ms: i64) -> SessionRiskSnapshot {
        let max_budget = self.max_budget_points;
        let window_ms = self.velocity_window_ms;
        let decay_rate = self.decay_points_per_minute;

        let Some(entry) = self.sessions.get_mut(session_id) else {
            return SessionRiskSnapshot {
                session_id: session_id.to_string(),
                decayed_points: 0,
                max_budget_points: max_budget,
                recent_window_events: 0,
                recent_critical_events: 0,
                posture: SessionPosture::Nominal,
                manually_locked: false,
            };
        };

        apply_time_decay(entry, now_ms, decay_rate);
        prune_sliding_window(entry, now_ms, window_ms);
        build_snapshot(session_id, entry, max_budget)
    }

    /// Explicitly unlocks and resets a session's circuit breaker after human operator review.
    pub fn operator_reset_session(&mut self, session_id: &str, now_ms: i64) {
        if let Some(entry) = self.sessions.get_mut(session_id) {
            entry.decayed_points = 0;
            entry.manually_locked = false;
            entry.last_updated_ms = now_ms;
            entry.window.clear();
        }
    }

    pub fn recent_samples(&self, session_id: &str) -> Vec<RecordedRiskSample> {
        self.sessions
            .get(session_id)
            .map(|e| e.window.iter().cloned().collect())
            .unwrap_or_default()
    }
}

fn apply_time_decay(entry: &mut SessionBudgetEntry, now_ms: i64, decay_per_min: u32) {
    if now_ms <= entry.last_updated_ms {
        return;
    }
    let elapsed_ms = now_ms - entry.last_updated_ms;
    let full_minutes = (elapsed_ms / 60_000) as u32;
    if full_minutes > 0 {
        if !entry.manually_locked {
            let reduce = full_minutes.saturating_mul(decay_per_min);
            entry.decayed_points = entry.decayed_points.saturating_sub(reduce);
        }
        entry.last_updated_ms += i64::from(full_minutes) * 60_000;
    }
}

fn prune_sliding_window(entry: &mut SessionBudgetEntry, now_ms: i64, window_ms: i64) {
    let cutoff = now_ms.saturating_sub(window_ms);
    while let Some(front) = entry.window.front() {
        if front.timestamp_ms < cutoff {
            entry.window.pop_front();
        } else {
            break;
        }
    }
}

fn build_snapshot(
    session_id: &str,
    entry: &SessionBudgetEntry,
    max_budget_points: u32,
) -> SessionRiskSnapshot {
    let recent_critical_events = entry
        .window
        .iter()
        .filter(|s| s.severity == RiskSeverity::Critical)
        .count();

    let pct = (entry.decayed_points.saturating_mul(100)) / max_budget_points.max(1);
    let posture = if entry.manually_locked || pct >= 100 {
        SessionPosture::CircuitBreakerLocked
    } else if pct >= 75 || recent_critical_events >= 2 {
        SessionPosture::StrictStepUp
    } else if pct >= 40 || recent_critical_events == 1 {
        SessionPosture::ElevatedCaution
    } else {
        SessionPosture::Nominal
    };

    SessionRiskSnapshot {
        session_id: session_id.to_string(),
        decayed_points: entry.decayed_points,
        max_budget_points,
        recent_window_events: entry.window.len(),
        recent_critical_events,
        posture,
        manually_locked: entry.manually_locked,
    }
}
