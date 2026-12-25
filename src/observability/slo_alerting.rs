//! Google SRE Multi-Window Multi-Burn-Rate SLO & Error-Budget Alert Engine (`SloBurnAlertEngine`).
//!
//! Monitors Service Level Indicators (SLIs) derived from GenAI OpenTelemetry spans —
//! **Availability** (non-error completion ratio), **End-to-End Latency** (`duration <= threshold`),
//! **Streaming TTFT** (`ttft <= threshold`), and **Tool Reliability** — tracking remaining
//! 30-day error budgets and evaluating paired short/long burn-rate alert tiers:
//! - **Page / Critical**: `1h` long + `5m` short window burning `>= 14.4x` (2% budget in 1h)
//! - **Ticket / High**: `6h` long + `30m` short window burning `>= 6.0x` (5% budget in 6h)
//! - **Warning**: `24h` long + `2h` short window burning `>= 3.0x` (10% budget in 24h)

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::observability::collector::SpanProcessor;
use crate::observability::semconv::{
    AttributeValue, GEN_AI_SERVER_TTFT_MS, GEN_AI_TOOL_IS_ERROR,
};
use crate::observability::span::SpanData;

const NS_PER_SECOND: u64 = 1_000_000_000;
const NS_PER_MINUTE: u64 = 60 * NS_PER_SECOND;
const NS_PER_HOUR: u64 = 3_600 * NS_PER_SECOND;

/// Service Level Indicator (SLI) predicate defining what counts as a "good" vs "bad" event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SliDefinition {
    /// Good event = span status is NOT `Error` (optionally scoped to `operation` or `model`).
    Availability {
        operation_filter: Option<String>,
        model_filter: Option<String>,
    },
    /// Good event = span completes without error AND `duration_ms <= max_duration_ms`.
    LatencyThresholdMs {
        operation_filter: Option<String>,
        max_duration_ms: f64,
    },
    /// Good event = streaming chat span has `gen_ai.server.time_to_first_token_ms <= max_ttft_ms`.
    StreamingTtftMs {
        model_filter: Option<String>,
        max_ttft_ms: f64,
    },
    /// Good event = `gen_ai.execute_tool` span succeeds (`!is_error`).
    ToolSuccessRate { tool_filter: Option<String> },
}

impl SliDefinition {
    /// Return `Some(true)` for a good SLI event, `Some(false)` for a bad SLI event,
    /// or `None` if this span does not belong to the SLI's population denominator.
    pub fn classify_span(&self, span: &SpanData) -> Option<bool> {
        let summary = span.extract_genai_summary();
        match self {
            Self::Availability {
                operation_filter,
                model_filter,
            } => {
                if let Some(op) = operation_filter
                    && summary.operation.as_deref() != Some(op.as_str())
                {
                    return None;
                }
                if let Some(m) = model_filter
                    && summary.model.as_deref() != Some(m.as_str())
                {
                    return None;
                }
                Some(!span.status.is_error())
            }
            Self::LatencyThresholdMs {
                operation_filter,
                max_duration_ms,
            } => {
                if let Some(op) = operation_filter
                    && summary.operation.as_deref() != Some(op.as_str())
                {
                    return None;
                }
                Some(!span.status.is_error() && span.duration_ms() <= *max_duration_ms)
            }
            Self::StreamingTtftMs {
                model_filter,
                max_ttft_ms,
            } => {
                if let Some(m) = model_filter
                    && summary.model.as_deref() != Some(m.as_str())
                {
                    return None;
                }
                let ttft = span
                    .attributes
                    .get(GEN_AI_SERVER_TTFT_MS)
                    .and_then(AttributeValue::as_f64)?;
                Some(!span.status.is_error() && ttft <= *max_ttft_ms)
            }
            Self::ToolSuccessRate { tool_filter } => {
                let tool = summary.tool_name.as_deref()?;
                if let Some(tf) = tool_filter
                    && tool != tf.as_str()
                {
                    return None;
                }
                let tool_err = span.status.is_error()
                    || span
                        .attributes
                        .get(GEN_AI_TOOL_IS_ERROR)
                        .and_then(AttributeValue::as_bool)
                        .unwrap_or(false);
                Some(!tool_err)
            }
        }
    }
}

/// Paired long/short multi-window burn-rate alert rule per Google SRE Workbook Chapter 5.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MultiWindowBurnRule {
    pub severity: SloAlertSeverity,
    pub long_window_ns: u64,
    pub short_window_ns: u64,
    pub burn_rate_multiplier: f64,
    pub min_events_in_long_window: u64,
}

impl MultiWindowBurnRule {
    pub const fn default_tiers() -> [Self; 3] {
        [
            Self {
                severity: SloAlertSeverity::CriticalPage,
                long_window_ns: NS_PER_HOUR,
                short_window_ns: 5 * NS_PER_MINUTE,
                burn_rate_multiplier: 14.4,
                min_events_in_long_window: 10,
            },
            Self {
                severity: SloAlertSeverity::HighTicket,
                long_window_ns: 6 * NS_PER_HOUR,
                short_window_ns: 30 * NS_PER_MINUTE,
                burn_rate_multiplier: 6.0,
                min_events_in_long_window: 20,
            },
            Self {
                severity: SloAlertSeverity::Warning,
                long_window_ns: 24 * NS_PER_HOUR,
                short_window_ns: 2 * NS_PER_HOUR,
                burn_rate_multiplier: 3.0,
                min_events_in_long_window: 30,
            },
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SloAlertSeverity {
    Warning = 1,
    HighTicket = 2,
    CriticalPage = 3,
}

impl SloAlertSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::HighTicket => "high",
            Self::CriticalPage => "critical",
        }
    }
}

/// Alert state machine lifecycle for an SLO.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SloAlertState {
    Healthy,
    Firing(SloAlertSeverity),
    Resolved,
}

/// Service Level Objective specification (e.g. `target_objective = 0.995` over `compliance_horizon_days = 30`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SloSpec {
    pub slo_id: String,
    pub display_name: String,
    pub sli: SliDefinition,
    /// Target success ratio in `(0.0, 1.0)`, e.g. `0.99` (99.0%) or `0.995` (99.5%).
    pub target_objective: f64,
    pub compliance_window_ns: u64,
    pub burn_rules: Vec<MultiWindowBurnRule>,
}

impl SloSpec {
    pub fn new(
        slo_id: impl Into<String>,
        display_name: impl Into<String>,
        sli: SliDefinition,
        target_objective: f64,
    ) -> Self {
        Self {
            slo_id: slo_id.into(),
            display_name: display_name.into(),
            sli,
            target_objective: target_objective.clamp(0.50, 0.999_999),
            compliance_window_ns: 30 * 24 * NS_PER_HOUR,
            burn_rules: MultiWindowBurnRule::default_tiers().to_vec(),
        }
    }

    /// Allowed error fraction `1.0 - target_objective` (e.g. `0.01` for a 99% SLO).
    pub fn error_budget_fraction(&self) -> f64 {
        (1.0 - self.target_objective).max(1e-9)
    }
}

/// Transition / firing notification emitted when an SLO crosses a burn-rate threshold or resolves.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SloBurnAlertEvent {
    pub slo_id: String,
    pub display_name: String,
    pub state: SloAlertState,
    pub timestamp_unix_nano: u64,
    pub observed_sli: f64,
    pub target_objective: f64,
    pub long_window_burn_rate: f64,
    pub short_window_burn_rate: f64,
    pub error_budget_remaining_ratio: f64,
    pub summary: String,
}

/// Point-in-time status report for a registered `SloSpec`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SloStatusSnapshot {
    pub slo_id: String,
    pub display_name: String,
    pub target_objective: f64,
    pub total_events: u64,
    pub bad_events: u64,
    pub compliance_sli: f64,
    pub error_budget_remaining_ratio: f64,
    pub burn_rate_1h: f64,
    pub burn_rate_6h: f64,
    pub state: SloAlertState,
}

#[derive(Debug, Clone, Copy, Default)]
struct MinuteCounter {
    total: u64,
    bad: u64,
}

#[derive(Debug)]
struct TrackedSlo {
    spec: SloSpec,
    /// Keyed by `minute_bucket = timestamp_ns / NS_PER_MINUTE` (retains up to 30 days = 43,200 buckets)
    minutes: BTreeMap<u64, MinuteCounter>,
    state: SloAlertState,
}

impl TrackedSlo {
    fn window_counts(&self, now_ns: u64, lookback_ns: u64) -> (u64, u64) {
        let end_min = now_ns / NS_PER_MINUTE;
        let span_mins = (lookback_ns / NS_PER_MINUTE).max(1);
        let start_min = end_min.saturating_sub(span_mins - 1);
        let mut total = 0u64;
        let mut bad = 0u64;
        for (_, c) in self.minutes.range(start_min..=end_min) {
            total = total.saturating_add(c.total);
            bad = bad.saturating_add(c.bad);
        }
        (total, bad)
    }

    fn window_burn_rate(&self, now_ns: u64, lookback_ns: u64) -> (u64, f64) {
        let (total, bad) = self.window_counts(now_ns, lookback_ns);
        if total == 0 {
            return (0, 0.0);
        }
        let err_rate = (bad as f64) / (total as f64);
        let burn = err_rate / self.spec.error_budget_fraction();
        (total, burn)
    }

    fn evaluate_at(&mut self, now_ns: u64) -> (SloStatusSnapshot, Option<SloBurnAlertEvent>) {
        // Prune buckets older than compliance_window_ns
        let min_keep = now_ns.saturating_sub(self.spec.compliance_window_ns) / NS_PER_MINUTE;
        self.minutes.retain(|&m, _| m >= min_keep);

        let (comp_total, comp_bad) = self.window_counts(now_ns, self.spec.compliance_window_ns);
        let comp_err_rate = if comp_total == 0 {
            0.0
        } else {
            (comp_bad as f64) / (comp_total as f64)
        };
        let comp_sli = 1.0 - comp_err_rate;
        let budget_consumed = comp_err_rate / self.spec.error_budget_fraction();
        let budget_remaining = (1.0 - budget_consumed).clamp(-10.0, 1.0);

        let (_, burn_1h) = self.window_burn_rate(now_ns, NS_PER_HOUR);
        let (_, burn_6h) = self.window_burn_rate(now_ns, 6 * NS_PER_HOUR);

        let mut triggered_rule: Option<(MultiWindowBurnRule, f64, f64)> = None;
        for rule in &self.spec.burn_rules {
            let (long_cnt, long_burn) = self.window_burn_rate(now_ns, rule.long_window_ns);
            let (short_cnt, short_burn) = self.window_burn_rate(now_ns, rule.short_window_ns);
            if long_cnt >= rule.min_events_in_long_window
                && short_cnt > 0
                && long_burn >= rule.burn_rate_multiplier
                && short_burn >= rule.burn_rate_multiplier
            {
                match triggered_rule {
                    None => triggered_rule = Some((*rule, long_burn, short_burn)),
                    Some((prev, _, _)) if rule.severity > prev.severity => {
                        triggered_rule = Some((*rule, long_burn, short_burn));
                    }
                    _ => {}
                }
            }
        }

        let prev_state = self.state;
        let mut emitted: Option<SloBurnAlertEvent> = None;

        match triggered_rule {
            Some((rule, long_burn, short_burn)) => {
                let next_state = SloAlertState::Firing(rule.severity);
                let escalated = match prev_state {
                    SloAlertState::Firing(prev_sev) => rule.severity > prev_sev,
                    _ => true,
                };
                self.state = next_state;
                if escalated {
                    emitted = Some(SloBurnAlertEvent {
                        slo_id: self.spec.slo_id.clone(),
                        display_name: self.spec.display_name.clone(),
                        state: next_state,
                        timestamp_unix_nano: now_ns,
                        observed_sli: comp_sli,
                        target_objective: self.spec.target_objective,
                        long_window_burn_rate: long_burn,
                        short_window_burn_rate: short_burn,
                        error_budget_remaining_ratio: budget_remaining,
                        summary: format!(
                            "SLO '{}' [{}] burning {:.1}x (long) / {:.1}x (short); remaining error budget {:.1}%",
                            self.spec.display_name,
                            rule.severity.as_str().to_ascii_uppercase(),
                            long_burn,
                            short_burn,
                            budget_remaining * 100.0
                        ),
                    });
                }
            }
            None => {
                if matches!(prev_state, SloAlertState::Firing(_)) {
                    self.state = SloAlertState::Resolved;
                    emitted = Some(SloBurnAlertEvent {
                        slo_id: self.spec.slo_id.clone(),
                        display_name: self.spec.display_name.clone(),
                        state: SloAlertState::Resolved,
                        timestamp_unix_nano: now_ns,
                        observed_sli: comp_sli,
                        target_objective: self.spec.target_objective,
                        long_window_burn_rate: burn_1h,
                        short_window_burn_rate: burn_1h,
                        error_budget_remaining_ratio: budget_remaining,
                        summary: format!(
                            "SLO '{}' RESOLVED: burn rate returned to {:.2}x (remaining budget {:.1}%)",
                            self.spec.display_name,
                            burn_1h,
                            budget_remaining * 100.0
                        ),
                    });
                } else {
                    self.state = SloAlertState::Healthy;
                }
            }
        }

        let snap = SloStatusSnapshot {
            slo_id: self.spec.slo_id.clone(),
            display_name: self.spec.display_name.clone(),
            target_objective: self.spec.target_objective,
            total_events: comp_total,
            bad_events: comp_bad,
            compliance_sli: comp_sli,
            error_budget_remaining_ratio: budget_remaining,
            burn_rate_1h: burn_1h,
            burn_rate_6h: burn_6h,
            state: self.state,
        };
        (snap, emitted)
    }
}

/// Thread-safe Google SRE Multi-Window Multi-Burn-Rate SLO Engine.
#[derive(Debug, Default)]
pub struct SloBurnAlertEngine {
    slos: Mutex<BTreeMap<String, TrackedSlo>>,
    alert_history: Mutex<Vec<SloBurnAlertEvent>>,
}

impl SloBurnAlertEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_slo(&self, spec: SloSpec) {
        let mut guard = self.slos.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            spec.slo_id.clone(),
            TrackedSlo {
                spec,
                minutes: BTreeMap::new(),
                state: SloAlertState::Healthy,
            },
        );
    }

    /// Record a completed `SpanData` against all matching SLOs and return any newly fired/resolved alerts.
    pub fn ingest_span(&self, span: &SpanData) -> Vec<SloBurnAlertEvent> {
        let now_ns = span.end_time_unix_nano;
        let min_bucket = now_ns / NS_PER_MINUTE;
        let mut alerts = Vec::new();

        let mut guard = self.slos.lock().unwrap_or_else(|e| e.into_inner());
        for tracked in guard.values_mut() {
            let Some(is_good) = tracked.spec.sli.classify_span(span) else {
                continue;
            };
            let slot = tracked.minutes.entry(min_bucket).or_default();
            slot.total = slot.total.saturating_add(1);
            if !is_good {
                slot.bad = slot.bad.saturating_add(1);
            }
            let (_, maybe_alert) = tracked.evaluate_at(now_ns);
            if let Some(ev) = maybe_alert {
                alerts.push(ev);
            }
        }
        drop(guard);

        if !alerts.is_empty() {
            let mut hist = self.alert_history.lock().unwrap_or_else(|e| e.into_inner());
            for a in &alerts {
                if hist.len() >= 512 {
                    hist.remove(0);
                }
                hist.push(a.clone());
            }
        }
        alerts
    }

    ///Directly record `(good_count, bad_count)` synthetic/batch SLI counts on `slo_id` at `timestamp_ns`.
    pub fn record_counts(
        &self,
        slo_id: &str,
        good_count: u64,
        bad_count: u64,
        timestamp_ns: u64,
    ) -> Option<(SloStatusSnapshot, Option<SloBurnAlertEvent>)> {
        let mut guard = self.slos.lock().unwrap_or_else(|e| e.into_inner());
        let tracked = guard.get_mut(slo_id)?;
        let slot = tracked
            .minutes
            .entry(timestamp_ns / NS_PER_MINUTE)
            .or_default();
        slot.total = slot.total.saturating_add(good_count.saturating_add(bad_count));
        slot.bad = slot.bad.saturating_add(bad_count);
        let (snap, alert) = tracked.evaluate_at(timestamp_ns);
        drop(guard);

        if let Some(ref ev) = alert {
            let mut hist = self.alert_history.lock().unwrap_or_else(|e| e.into_inner());
            if hist.len() >= 512 {
                hist.remove(0);
            }
            hist.push(ev.clone());
        }
        Some((snap, alert))
    }

    pub fn evaluate_all(&self, now_ns: u64) -> Vec<SloStatusSnapshot> {
        let mut guard = self.slos.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .values_mut()
            .map(|t| t.evaluate_at(now_ns).0)
            .collect()
    }

    pub fn alert_history(&self) -> Vec<SloBurnAlertEvent> {
        self.alert_history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// `SpanProcessor` feeding completed spans directly into `SloBurnAlertEngine`.
#[derive(Debug, Clone)]
pub struct SloSpanProcessor {
    engine: Arc<SloBurnAlertEngine>,
}

impl SloSpanProcessor {
    pub fn new(engine: Arc<SloBurnAlertEngine>) -> Self {
        Self { engine }
    }
}

impl SpanProcessor for SloSpanProcessor {
    fn on_end(&self, span: &SpanData) {
        let _ = self.engine.ingest_span(span);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_window_slo_engine_fires_14_4x_critical_page_and_resolves() {
        let engine = SloBurnAlertEngine::new();
        // 99.0% availability SLO -> 1% error budget -> 14.4x critical burn = 14.4% error rate over 1h & 5m!
        engine.register_slo(SloSpec::new(
            "chat-avail",
            "GenAI Chat Availability 99%",
            SliDefinition::Availability {
                operation_filter: Some("chat".to_owned()),
                model_filter: None,
            },
            0.99,
        ));

        let t0 = 100 * NS_PER_HOUR;
        // Inject 80 good + 20 bad (20% error rate = 20x burn >= 14.4x!) at t0
        let (snap, alert) = engine
            .record_counts("chat-avail", 80, 20, t0)
            .expect("registered slo");
        let fired = alert.expect("14.4x critical burn must fire");
        assert_eq!(
            fired.state,
            SloAlertState::Firing(SloAlertSeverity::CriticalPage)
        );
        assert!(snap.burn_rate_1h >= 19.9);

        // 2 hours later, 500 good + 0 bad -> both 1h and 5m burn drop to 0 -> Resolved!
        let (snap_recovered, resolved) = engine
            .record_counts("chat-avail", 500, 0, t0 + 2 * NS_PER_HOUR)
            .unwrap();
        assert_eq!(resolved.expect("resolved event").state, SloAlertState::Resolved);
        assert_eq!(snap_recovered.state, SloAlertState::Resolved);
    }
}
