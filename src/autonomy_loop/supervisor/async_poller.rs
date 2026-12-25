use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::{AutonomyError, AutonomyResult};

/// Lifecycle state reported by an external asynchronous job (CI pipeline, build task, batch eval).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalJobState {
    Queued,
    Running,
    Succeeded,
    Failed,
    TimedOut,
    Cancelled,
}

impl ExternalJobState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::TimedOut | Self::Cancelled
        )
    }
}

/// Active or completed external asynchronous job tracked by `AdaptiveAsyncPoller`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackedAsyncJob {
    pub job_id: String,
    pub job_category: String,
    pub linked_dag_node_id: Option<String>,
    pub state: ExternalJobState,
    pub submitted_at_ms: u64,
    pub last_polled_at_ms: u64,
    pub next_poll_at_ms: u64,
    pub last_state_change_at_ms: u64,
    pub poll_count: u32,
    pub current_interval_ms: u64,
    pub expected_duration_ms: Option<u64>,
    pub hard_timeout_ms: u64,
    pub status_detail: String,
}

/// Scheduling recommendation returned by `AdaptiveAsyncPoller::next_wake_decision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "poll_action", rename_all = "snake_case")]
pub enum PollScheduleDecision {
    /// Zero pending async jobs remain.
    NoActiveJobs,
    /// One or more jobs are due for polling immediately at `now_ms`.
    PollDueJobsNow { due_job_ids: Vec<String> },
    /// All active jobs are sleeping; wake the supervisor after `sleep_duration_ms` (at `wake_at_ms`).
    SleepUntilNextPoll {
        wake_at_ms: u64,
        sleep_duration_ms: u64,
        next_job_id: String,
    },
}

/// Backoff, ETA hazard-window boost, and timeout tuning for `AdaptiveAsyncPoller`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AsyncPollerConfig {
    pub initial_interval_ms: u64,
    pub max_interval_ms: u64,
    pub fast_eta_window_interval_ms: u64,
    pub backoff_multiplier: f64,
    /// Deterministic jitter amplitude `[0.0, 0.4]` preventing synchronized poll storms across many jobs.
    pub jitter_fraction: f64,
    pub default_hard_timeout_ms: u64,
}

impl Default for AsyncPollerConfig {
    fn default() -> Self {
        Self {
            initial_interval_ms: 2_000,
            max_interval_ms: 60_000,
            fast_eta_window_interval_ms: 1_500,
            backoff_multiplier: 1.65,
            jitter_fraction: 0.15,
            default_hard_timeout_ms: 3_600_000, // 1 hour per job default
        }
    }
}

/// Multiplexed adaptive sleep/wait polling scheduler for external asynchronous jobs, combining
/// exponential backoff + deterministic jitter with historical-ETA completion-window boost.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdaptiveAsyncPoller {
    pub config: AsyncPollerConfig,
    jobs: BTreeMap<String, TrackedAsyncJob>,
    /// Historical EWMA completion durations in ms keyed by `job_category`.
    historical_eta_by_category: BTreeMap<String, f64>,
}

impl Default for AdaptiveAsyncPoller {
    fn default() -> Self {
        Self::new(AsyncPollerConfig::default())
    }
}

impl AdaptiveAsyncPoller {
    pub fn new(config: AsyncPollerConfig) -> Self {
        Self {
            config,
            jobs: BTreeMap::new(),
            historical_eta_by_category: BTreeMap::new(),
        }
    }

    pub fn active_job_count(&self) -> usize {
        self.jobs.values().filter(|j| !j.state.is_terminal()).count()
    }

    pub fn get_job(&self, job_id: &str) -> Option<&TrackedAsyncJob> {
        self.jobs.get(job_id)
    }

    pub fn jobs(&self) -> &BTreeMap<String, TrackedAsyncJob> {
        &self.jobs
    }

    /// Seeds or updates the historical expected duration for `job_category`.
    pub fn record_historical_duration(&mut self, job_category: impl Into<String>, duration_ms: u64) {
        let cat = job_category.into();
        let sample = duration_ms.max(100) as f64;
        self.historical_eta_by_category
            .entry(cat)
            .and_modify(|ewma| *ewma = 0.30 * sample + 0.70 * (*ewma))
            .or_insert(sample);
    }

    /// Registers a new external async job for adaptive multiplexed polling.
    pub fn register_job(
        &mut self,
        job_id: impl Into<String>,
        job_category: impl Into<String>,
        linked_dag_node_id: Option<String>,
        explicit_expected_duration_ms: Option<u64>,
        custom_timeout_ms: Option<u64>,
        now_ms: u64,
    ) -> AutonomyResult<TrackedAsyncJob> {
        let id = job_id.into();
        if self.jobs.contains_key(&id) {
            return Err(AutonomyError::InvalidDomain(format!(
                "duplicate async job `{id}`"
            )));
        }
        let cat = job_category.into();
        let expected_dur = explicit_expected_duration_ms.or_else(|| {
            self.historical_eta_by_category
                .get(&cat)
                .map(|v| v.round() as u64)
        });

        let init_iv = self.config.initial_interval_ms.max(200);
        let job = TrackedAsyncJob {
            job_id: id.clone(),
            job_category: cat,
            linked_dag_node_id,
            state: ExternalJobState::Queued,
            submitted_at_ms: now_ms,
            last_polled_at_ms: now_ms,
            next_poll_at_ms: now_ms.saturating_add(init_iv),
            last_state_change_at_ms: now_ms,
            poll_count: 0,
            current_interval_ms: init_iv,
            expected_duration_ms: expected_dur,
            hard_timeout_ms: custom_timeout_ms.unwrap_or(self.config.default_hard_timeout_ms),
            status_detail: "submitted".to_string(),
        };
        self.jobs.insert(id, job.clone());
        Ok(job)
    }

    /// Computes whether any active jobs are due right now or how long the supervisor can safely sleep.
    pub fn next_wake_decision(&mut self, now_ms: u64) -> PollScheduleDecision {
        // First mark any jobs exceeding their hard timeout as TimedOut!
        for job in self.jobs.values_mut() {
            if !job.state.is_terminal()
                && now_ms.saturating_sub(job.submitted_at_ms) >= job.hard_timeout_ms
            {
                job.state = ExternalJobState::TimedOut;
                job.last_state_change_at_ms = now_ms;
                job.status_detail = format!(
                    "exceeded hard_timeout_ms ({})",
                    job.hard_timeout_ms
                );
            }
        }

        let mut due_ids = Vec::new();
        let mut earliest_future: Option<(u64, String)> = None;

        for job in self.jobs.values() {
            if job.state.is_terminal() {
                continue;
            }
            if job.next_poll_at_ms <= now_ms {
                due_ids.push(job.job_id.clone());
            } else if earliest_future
                .as_ref()
                .is_none_or(|(best_t, _)| job.next_poll_at_ms < *best_t)
            {
                earliest_future = Some((job.next_poll_at_ms, job.job_id.clone()));
            }
        }

        if !due_ids.is_empty() {
            return PollScheduleDecision::PollDueJobsNow {
                due_job_ids: due_ids,
            };
        }

        match earliest_future {
            Some((wake_at_ms, next_job_id)) => PollScheduleDecision::SleepUntilNextPoll {
                wake_at_ms,
                sleep_duration_ms: wake_at_ms.saturating_sub(now_ms),
                next_job_id,
            },
            None => PollScheduleDecision::NoActiveJobs,
        }
    }

    /// Records the latest status returned when polling `job_id`, computing the next adaptive poll
    /// timestamp (boosting poll frequency on state transitions or inside the expected ETA finish window!).
    pub fn record_poll_observation(
        &mut self,
        job_id: &str,
        observed_state: ExternalJobState,
        status_detail: impl Into<String>,
        now_ms: u64,
    ) -> AutonomyResult<TrackedAsyncJob> {
        let cfg = self.config.clone();
        let (completed_cat, completed_dur, snapshot) = {
            let job = self
                .jobs
                .get_mut(job_id)
                .ok_or_else(|| AutonomyError::NodeNotFound(job_id.to_string()))?;

            let prev_state = job.state;
            job.state = observed_state;
            job.last_polled_at_ms = now_ms;
            job.poll_count += 1;
            job.status_detail = status_detail.into();

            if observed_state != prev_state {
                job.last_state_change_at_ms = now_ms;
            }

            if !observed_state.is_terminal() {
                let elapsed = now_ms.saturating_sub(job.submitted_at_ms);
                let in_eta_finish_window = job.expected_duration_ms.is_some_and(|eta| {
                    let low = (eta as f64 * 0.80) as u64;
                    let high = (eta as f64 * 1.30) as u64;
                    elapsed >= low && elapsed <= high
                });

                let base_next_iv = if in_eta_finish_window {
                    // Accelerate polling near expected completion so finish latency stays tight!
                    cfg.fast_eta_window_interval_ms.max(200)
                } else if observed_state != prev_state {
                    // State transition (`Queued -> Running`) resets backoff to catch early fast failures.
                    cfg.initial_interval_ms.max(200)
                } else {
                    let grown =
                        ((job.current_interval_ms as f64) * cfg.backoff_multiplier).round() as u64;
                    grown.clamp(cfg.initial_interval_ms.max(200), cfg.max_interval_ms.max(500))
                };

                let jittered_iv = Self::apply_deterministic_jitter(
                    base_next_iv,
                    cfg.jitter_fraction,
                    &job.job_id,
                    job.poll_count,
                );
                job.current_interval_ms = jittered_iv;
                job.next_poll_at_ms = now_ms.saturating_add(jittered_iv);
            }

            let finished_sample = if observed_state == ExternalJobState::Succeeded {
                Some((
                    job.job_category.clone(),
                    now_ms.saturating_sub(job.submitted_at_ms),
                ))
            } else {
                None
            };

            (
                finished_sample.as_ref().map(|(c, _)| c.clone()),
                finished_sample.map(|(_, d)| d),
                job.clone(),
            )
        };

        if let (Some(cat), Some(dur)) = (completed_cat, completed_dur) {
            self.record_historical_duration(cat, dur);
        }
        Ok(snapshot)
    }

    fn apply_deterministic_jitter(
        base_ms: u64,
        jitter_fraction: f64,
        job_id: &str,
        poll_count: u32,
    ) -> u64 {
        let amp = jitter_fraction.clamp(0.0, 0.40);
        if amp <= 1e-6 {
            return base_ms;
        }
        // FNV-1a mix of `(job_id, poll_count)` mapped onto `[-amp, +amp]`.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in job_id.as_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= u64::from(poll_count);
        h = h.wrapping_mul(0x0100_0000_01b3);
        let unit = ((h & 0xFFFF) as f64) / 65535.0; // [0.0, 1.0]
        let signed = (2.0 * unit - 1.0) * amp;
        ((base_ms as f64) * (1.0 + signed)).round().max(100.0) as u64
    }
}
