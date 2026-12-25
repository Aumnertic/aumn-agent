use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Individual runtime invocation telemetry sample recorded when executing a promoted skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillInvocationEvent {
    pub skill_name: String,
    pub version: String,
    pub environment_fingerprint: String,
    pub succeeded: bool,
    pub failed_step_index: Option<usize>,
    pub failure_diagnostic: Option<String>,
    pub duration_ms: u64,
    pub raw_steps_saved: usize,
    pub timestamp_ms: u64,
}

/// Aggregated statistical health snapshot for a `(skill_name, version)` pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillHealthSnapshot {
    pub skill_name: String,
    pub version: String,
    pub total_invocations: u64,
    pub successes: u64,
    pub failures: u64,
    pub consecutive_failures: u32,
    pub empirical_success_rate: f64,
    /// Wilson score 95% lower confidence bound (`z = 1.96`) guarding against small-sample optimism.
    pub wilson_lower_bound_95: f64,
    pub ewma_duration_ms: f64,
    pub cumulative_steps_saved: u64,
    pub baseline_environment_fingerprint: Option<String>,
    pub latest_environment_fingerprint: Option<String>,
    pub environment_drifted: bool,
    pub recent_failure_diagnostics: Vec<(Option<usize>, String)>,
    pub needs_drift_intervention: bool,
}

/// Threshold policy determining when a skill's telemetry signals regression or environment drift.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryConfig {
    pub ewma_alpha: f64,
    pub min_samples_for_wilson_gate: u64,
    pub min_wilson_lower_bound: f64,
    pub max_consecutive_failures: u32,
    pub max_stored_recent_failures: usize,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            ewma_alpha: 0.25,
            min_samples_for_wilson_gate: 4,
            min_wilson_lower_bound: 0.55,
            max_consecutive_failures: 3,
            max_stored_recent_failures: 8,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct MutableSkillStats {
    skill_name: String,
    version: String,
    total_invocations: u64,
    successes: u64,
    failures: u64,
    consecutive_failures: u32,
    ewma_duration_ms: f64,
    cumulative_steps_saved: u64,
    baseline_env: Option<String>,
    latest_env: Option<String>,
    recent_failures: Vec<(Option<usize>, String)>,
}

/// Runtime usage telemetry & Wilson-score reliability tracker for promoted Voyager skills.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillTelemetryTracker {
    pub config: TelemetryConfig,
    stats_by_key: BTreeMap<(String, String), MutableSkillStats>,
}

impl Default for SkillTelemetryTracker {
    fn default() -> Self {
        Self::new(TelemetryConfig::default())
    }
}

impl SkillTelemetryTracker {
    pub fn new(config: TelemetryConfig) -> Self {
        Self {
            config,
            stats_by_key: BTreeMap::new(),
        }
    }

    /// Records a runtime skill execution event and returns the updated `SkillHealthSnapshot`.
    pub fn record_invocation(&mut self, event: &SkillInvocationEvent) -> SkillHealthSnapshot {
        let key = (event.skill_name.clone(), event.version.clone());
        let alpha = self.config.ewma_alpha.clamp(0.01, 1.0);
        let max_fail_buf = self.config.max_stored_recent_failures.max(1);

        let entry = self
            .stats_by_key
            .entry(key.clone())
            .or_insert_with(|| MutableSkillStats {
                skill_name: event.skill_name.clone(),
                version: event.version.clone(),
                total_invocations: 0,
                successes: 0,
                failures: 0,
                consecutive_failures: 0,
                ewma_duration_ms: event.duration_ms as f64,
                cumulative_steps_saved: 0,
                baseline_env: if event.succeeded {
                    Some(event.environment_fingerprint.clone())
                } else {
                    None
                },
                latest_env: Some(event.environment_fingerprint.clone()),
                recent_failures: Vec::new(),
            });

        entry.total_invocations += 1;
        entry.latest_env = Some(event.environment_fingerprint.clone());
        if entry.total_invocations == 1 {
            entry.ewma_duration_ms = event.duration_ms as f64;
        } else {
            entry.ewma_duration_ms =
                alpha * (event.duration_ms as f64) + (1.0 - alpha) * entry.ewma_duration_ms;
        }

        if event.succeeded {
            entry.successes += 1;
            entry.consecutive_failures = 0;
            entry.cumulative_steps_saved += event.raw_steps_saved as u64;
            if entry.baseline_env.is_none() {
                entry.baseline_env = Some(event.environment_fingerprint.clone());
            }
        } else {
            entry.failures += 1;
            entry.consecutive_failures += 1;
            let diag = event
                .failure_diagnostic
                .clone()
                .unwrap_or_else(|| "unspecified runtime failure".to_string());
            if entry.recent_failures.len() >= max_fail_buf {
                entry.recent_failures.remove(0);
            }
            entry.recent_failures.push((event.failed_step_index, diag));
        }

        self.snapshot(&key.0, &key.1)
            .expect("just inserted telemetry entry")
    }

    /// Retrieves the current `SkillHealthSnapshot` for `(skill_name, version)`.
    pub fn snapshot(&self, skill_name: &str, version: &str) -> Option<SkillHealthSnapshot> {
        let s = self
            .stats_by_key
            .get(&(skill_name.to_string(), version.to_string()))?;
        Some(self.build_snapshot(s))
    }

    /// Lists all tracked skill versions currently flagged with `needs_drift_intervention == true`.
    pub fn unhealthy_skills(&self) -> Vec<SkillHealthSnapshot> {
        self.stats_by_key
            .values()
            .map(|s| self.build_snapshot(s))
            .filter(|snap| snap.needs_drift_intervention)
            .collect()
    }

    fn build_snapshot(&self, s: &MutableSkillStats) -> SkillHealthSnapshot {
        let n = s.total_invocations;
        let emp = if n == 0 {
            1.0
        } else {
            (s.successes as f64) / (n as f64)
        };
        let wilson = wilson_score_lower_bound(s.successes, n, 1.959_964);

        let environment_drifted = match (&s.baseline_env, &s.latest_env) {
            (Some(base), Some(curr)) => base != curr,
            _ => false,
        };

        let streak_breached = s.consecutive_failures >= self.config.max_consecutive_failures;
        let wilson_breached = n >= self.config.min_samples_for_wilson_gate
            && wilson < self.config.min_wilson_lower_bound;
        let env_failure_combo = environment_drifted && s.consecutive_failures >= 2;

        let needs_drift_intervention = streak_breached || wilson_breached || env_failure_combo;

        SkillHealthSnapshot {
            skill_name: s.skill_name.clone(),
            version: s.version.clone(),
            total_invocations: n,
            successes: s.successes,
            failures: s.failures,
            consecutive_failures: s.consecutive_failures,
            empirical_success_rate: emp,
            wilson_lower_bound_95: wilson,
            ewma_duration_ms: s.ewma_duration_ms,
            cumulative_steps_saved: s.cumulative_steps_saved,
            baseline_environment_fingerprint: s.baseline_env.clone(),
            latest_environment_fingerprint: s.latest_env.clone(),
            environment_drifted,
            recent_failure_diagnostics: s.recent_failures.clone(),
            needs_drift_intervention,
        }
    }
}

/// Computes the Wilson score confidence interval lower bound for `successes` out of `total` trials.
pub fn wilson_score_lower_bound(successes: u64, total: u64, z: f64) -> f64 {
    if total == 0 {
        return 0.0;
    }
    let n = total as f64;
    let p = (successes as f64) / n;
    let z2 = z * z;
    let denom = 1.0 + z2 / n;
    let center = p + z2 / (2.0 * n);
    let spread = z * ((p * (1.0 - p) + z2 / (4.0 * n)) / n).sqrt();
    ((center - spread) / denom).clamp(0.0, 1.0)
}
