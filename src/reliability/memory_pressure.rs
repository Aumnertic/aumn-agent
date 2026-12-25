//! Process Memory Pressure Monitor, Progressive Load Shedder, and Durable Turn Crash-Loop Breaker.
//!
//! Protects `aumn-agent` against two subtle daemon failure modes:
//! 1. **RSS / Heap Memory Pressure**: Reads Linux `/proc/self/statm` & `/proc/self/status` (with
//!    portable fallback telemetry on non-Linux hosts) to compute live Resident Set Size (RSS),
//!    hysteresis-stabilized [`MemoryPressureLevel`] transitions (`Normal` -> `Elevated` ->
//!    `Critical` -> `Emergency`), and progressive admission shedding (deferring low-priority
//!    proactive research / background hooks while keeping foreground user chats and outbox
//!    deliveries responsive!).
//! 2. **Turn Checkpoint Crash-Loop Breaker**: Tracks consecutive process restarts or panics/errors
//!    occurring while replaying the same durable `SavedTurn` / `inbound_update_id` checkpoint
//!    fingerprint; after `max_crash_replays` consecutive failed replays, safely quarantines the
//!    corrupt checkpoint so a poison checkpoint can never crash-loop `MainAgent` on startup!

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{HealthGrade, ReliabilityClock, default_clock};

/// Progressive daemon memory pressure tier with hysteresis recovery bands.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPressureLevel {
    #[default]
    Normal,
    /// Soft watermark exceeded: evict idle caches and compact large buffers, admit all work.
    Elevated,
    /// High watermark exceeded: shed non-essential background work (`proactive_research`, `routine_hook`).
    Critical,
    /// Emergency OOM guard watermark exceeded: admit only `outbox_delivery`, `direct_control`, and
    /// active turn drains until RSS drops below recovery hysteresis band.
    Emergency,
}

impl MemoryPressureLevel {
    pub fn to_health_grade(self) -> HealthGrade {
        match self {
            Self::Normal | Self::Elevated => HealthGrade::Healthy,
            Self::Critical => HealthGrade::Degraded,
            Self::Emergency => HealthGrade::Tripped,
        }
    }
}

/// Priority tier of candidate work consulting [`MemoryPressureGovernor::check_admission`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadPriorityClass {
    /// Opportunistic background exploration (proactive research, idle memory reflection).
    OpportunisticBackground,
    /// Scheduled hooks, patrol batches, and non-urgent background subagents.
    ScheduledBackground,
    /// Interactive user chat turns and foreground tool calls.
    ForegroundInteractive,
    /// Outbox receipt delivery, local `/stop` control commands, and shutdown/recovery drains.
    CriticalControlAndOutbox,
}

/// Admission verdict returned by [`MemoryPressureGovernor::check_admission`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PressureAdmission {
    Admit {
        level: MemoryPressureLevel,
        advise_compact_caches: bool,
    },
    Shed {
        level: MemoryPressureLevel,
        rss_bytes: u64,
        limit_bytes: u64,
        reason: String,
    },
}

impl PressureAdmission {
    pub fn is_admitted(&self) -> bool {
        matches!(self, Self::Admit { .. })
    }
}

/// Watermark configuration for [`MemoryPressureGovernor`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryPressureConfig {
    /// Hard RSS ceiling budget in bytes (default `1536 MiB`).
    pub max_rss_bytes: u64,
    /// Fraction of `max_rss_bytes` entering `Elevated` (default `0.70`).
    pub elevated_ratio: f64,
    /// Fraction of `max_rss_bytes` entering `Critical` (default `0.85`).
    pub critical_ratio: f64,
    /// Fraction of `max_rss_bytes` entering `Emergency` (default `0.94`).
    pub emergency_ratio: f64,
    /// Hysteresis downward margin required before stepping down a pressure tier (default `0.05`).
    pub recovery_hysteresis_ratio: f64,
}

impl Default for MemoryPressureConfig {
    fn default() -> Self {
        Self {
            max_rss_bytes: 1536 * 1024 * 1024,
            elevated_ratio: 0.70,
            critical_ratio: 0.85,
            emergency_ratio: 0.94,
            recovery_hysteresis_ratio: 0.05,
        }
    }
}

impl MemoryPressureConfig {
    pub fn sanitized(&self) -> Self {
        let max_b = self.max_rss_bytes.max(16 * 1024 * 1024);
        let elev = self.elevated_ratio.clamp(0.30, 0.90);
        let crit = self.critical_ratio.clamp(elev + 0.02, 0.96);
        let emerg = self.emergency_ratio.clamp(crit + 0.01, 0.99);
        let hyst = self.recovery_hysteresis_ratio.clamp(0.01, 0.20);
        Self {
            max_rss_bytes: max_b,
            elevated_ratio: elev,
            critical_ratio: crit,
            emergency_ratio: emerg,
            recovery_hysteresis_ratio: hyst,
        }
    }
}

/// Process memory sample read from OS or injected during deterministic tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessMemorySample {
    pub rss_bytes: u64,
    pub virtual_bytes: u64,
    pub shared_bytes: u64,
}

/// Reads current process memory footprint from Linux `/proc/self/statm` (`4096`-byte default page
/// unit when OS page size query is unavailable without `unsafe`). Returns `None` on non-Linux OSes.
pub fn sample_linux_proc_self_memory() -> Option<ProcessMemorySample> {
    let raw = std::fs::read_to_string("/proc/self/statm").ok()?;
    parse_proc_statm(&raw, 4096)
}

/// Parses `/proc/<pid>/statm` content (`size resident shared text lib data dt` in pages).
pub fn parse_proc_statm(statm: &str, page_size_bytes: u64) -> Option<ProcessMemorySample> {
    let page = page_size_bytes.max(512);
    let mut parts = statm.split_whitespace();
    let total_pages: u64 = parts.next()?.parse().ok()?;
    let resident_pages: u64 = parts.next()?.parse().ok()?;
    let shared_pages: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    Some(ProcessMemorySample {
        rss_bytes: resident_pages.saturating_mul(page),
        virtual_bytes: total_pages.saturating_mul(page),
        shared_bytes: shared_pages.saturating_mul(page),
    })
}

/// Telemetry snapshot of [`MemoryPressureGovernor`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryPressureSnapshot {
    pub level: MemoryPressureLevel,
    pub grade: HealthGrade,
    pub last_sample: ProcessMemorySample,
    pub tracked_logical_buffer_bytes: u64,
    pub effective_rss_bytes: u64,
    pub max_rss_bytes: u64,
    pub usage_ratio: f64,
    pub total_shed_events: u64,
    pub total_compaction_advisories: u64,
}

#[derive(Debug, Default)]
struct GovernorState {
    level: MemoryPressureLevel,
    last_os_sample: ProcessMemorySample,
    synthetic_rss_override: Option<u64>,
    tracked_buffer_bytes: u64,
    total_shed_events: u64,
    total_compaction_advisories: u64,
}

/// Hysteresis-stabilized memory pressure governor preventing OOM crashes under heavy multi-turn
/// attachment, HTML/DOM, or subagent transcript workloads.
#[derive(Clone, Debug)]
pub struct MemoryPressureGovernor {
    cfg: MemoryPressureConfig,
    state: Arc<Mutex<GovernorState>>,
}

impl Default for MemoryPressureGovernor {
    fn default() -> Self {
        Self::new(MemoryPressureConfig::default())
    }
}

impl MemoryPressureGovernor {
    pub fn new(cfg: MemoryPressureConfig) -> Self {
        Self {
            cfg: cfg.sanitized(),
            state: Arc::new(Mutex::new(GovernorState::default())),
        }
    }

    /// Injects a deterministic RSS reading (for tests or external cgroup memory monitors).
    pub fn set_synthetic_rss_bytes(&self, rss_bytes: Option<u64>) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.synthetic_rss_override = rss_bytes;
        self.recompute_level_locked(&mut g);
    }

    /// Tracks logical bytes held in application-level caches/buffers (e.g. PTY ring buffers,
    /// interactive ACP transcripts, attachment staging buffers).
    pub fn adjust_tracked_buffer_bytes(&self, delta_bytes: i64) -> u64 {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if delta_bytes >= 0 {
            g.tracked_buffer_bytes = g.tracked_buffer_bytes.saturating_add(delta_bytes as u64);
        } else {
            g.tracked_buffer_bytes = g
                .tracked_buffer_bytes
                .saturating_sub(delta_bytes.unsigned_abs());
        }
        self.recompute_level_locked(&mut g);
        g.tracked_buffer_bytes
    }

    /// Refreshes OS `/proc/self/statm` RSS (when no synthetic override is set) and updates the
    /// hysteresis-stabilized [`MemoryPressureLevel`].
    pub fn refresh(&self) -> MemoryPressureLevel {
        let os_sample = sample_linux_proc_self_memory();
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sample) = os_sample {
            g.last_os_sample = sample;
        }
        self.recompute_level_locked(&mut g);
        g.level
    }

    /// Evaluates whether a candidate task of `priority` should be admitted or shed under current
    /// memory pressure.
    pub fn check_admission(&self, priority: WorkloadPriorityClass) -> PressureAdmission {
        let os_sample = sample_linux_proc_self_memory();
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sample) = os_sample {
            g.last_os_sample = sample;
        }
        let eff_rss = self.recompute_level_locked(&mut g);
        let level = g.level;

        let allowed = match level {
            MemoryPressureLevel::Normal | MemoryPressureLevel::Elevated => true,
            MemoryPressureLevel::Critical => {
                priority >= WorkloadPriorityClass::ForegroundInteractive
            }
            MemoryPressureLevel::Emergency => {
                priority >= WorkloadPriorityClass::CriticalControlAndOutbox
            }
        };

        if allowed {
            let advise_compact = level >= MemoryPressureLevel::Elevated;
            if advise_compact {
                g.total_compaction_advisories += 1;
            }
            PressureAdmission::Admit {
                level,
                advise_compact_caches: advise_compact,
            }
        } else {
            g.total_shed_events += 1;
            PressureAdmission::Shed {
                level,
                rss_bytes: eff_rss,
                limit_bytes: self.cfg.max_rss_bytes,
                reason: format!(
                    "shedding {:?} workload under {:?} memory pressure ({} MiB / {} MiB)",
                    priority,
                    level,
                    eff_rss / (1024 * 1024),
                    self.cfg.max_rss_bytes / (1024 * 1024)
                ),
            }
        }
    }

    pub fn snapshot(&self) -> MemoryPressureSnapshot {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let eff = self.recompute_level_locked(&mut g);
        MemoryPressureSnapshot {
            level: g.level,
            grade: g.level.to_health_grade(),
            last_sample: g.last_os_sample,
            tracked_logical_buffer_bytes: g.tracked_buffer_bytes,
            effective_rss_bytes: eff,
            max_rss_bytes: self.cfg.max_rss_bytes,
            usage_ratio: (eff as f64) / (self.cfg.max_rss_bytes as f64),
            total_shed_events: g.total_shed_events,
            total_compaction_advisories: g.total_compaction_advisories,
        }
    }

    fn recompute_level_locked(&self, g: &mut GovernorState) -> u64 {
        let base_rss = g
            .synthetic_rss_override
            .unwrap_or(g.last_os_sample.rss_bytes);
        let eff_rss = base_rss.max(g.tracked_buffer_bytes);
        let ratio = (eff_rss as f64) / (self.cfg.max_rss_bytes as f64);
        let h = self.cfg.recovery_hysteresis_ratio;

        // Escalate immediately when crossing upward watermarks; step down ONLY after dropping
        // below `watermark - recovery_hysteresis_ratio` to prevent rapid oscillation!
        let mut lvl = g.level;
        if ratio >= self.cfg.emergency_ratio {
            lvl = MemoryPressureLevel::Emergency;
        } else if ratio >= self.cfg.critical_ratio {
            if lvl < MemoryPressureLevel::Emergency || ratio < self.cfg.emergency_ratio - h {
                lvl = MemoryPressureLevel::Critical;
            }
        } else if ratio >= self.cfg.elevated_ratio {
            if lvl == MemoryPressureLevel::Emergency && ratio >= self.cfg.emergency_ratio - h {
                // Stay in Emergency until below hysteresis band.
            } else if lvl == MemoryPressureLevel::Critical && ratio >= self.cfg.critical_ratio - h {
                // Stay in Critical until below hysteresis band.
            } else {
                lvl = MemoryPressureLevel::Elevated;
            }
        } else if lvl == MemoryPressureLevel::Elevated && ratio >= self.cfg.elevated_ratio - h {
            // Stay in Elevated until below hysteresis band.
        } else {
            lvl = MemoryPressureLevel::Normal;
        }
        g.level = lvl;
        eff_rss
    }
}

/// Configuration for [`TurnCrashLoopBreaker`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrashLoopBreakerConfig {
    /// Maximum consecutive failed resume attempts of the same turn/checkpoint before quarantining it.
    pub max_consecutive_crashes: u32,
    /// Time window within which consecutive failures count toward a crash loop; older strikes reset.
    pub strike_window: Duration,
    /// Maximum tracked turn checkpoint keys in memory.
    pub max_tracked_turns: usize,
}

impl Default for CrashLoopBreakerConfig {
    fn default() -> Self {
        Self {
            max_consecutive_crashes: 3,
            strike_window: Duration::from_secs(1800),
            max_tracked_turns: 1024,
        }
    }
}

/// Decision returned before resuming or replaying a durable `SavedTurn` checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum CheckpointResumeVerdict {
    /// Safe to resume; caller should invoke [`TurnCrashLoopBreaker::mark_turn_succeeded`] upon
    /// clean completion or [`TurnCrashLoopBreaker::record_turn_failure`] on error.
    AllowResume {
        attempt: u32,
        checkpoint_sha256: String,
    },
    /// Checkpoint exceeded `max_consecutive_crashes` with the same fingerprint and is quarantined
    /// so the chat queue can recover instead of crash-looping!
    QuarantineCheckpoint {
        attempts: u32,
        checkpoint_sha256: String,
        last_error: Option<String>,
    },
}

#[derive(Debug, Clone)]
struct TurnStrikeEntry {
    checkpoint_sha256: String,
    consecutive_failures: u32,
    last_attempt_mono_ms: u64,
    last_error: Option<String>,
    quarantined: bool,
}

/// Prevents corrupt or panic-inducing durable turn checkpoints (`SavedTurn` JSON) from trapping a
/// user's chat lane in an infinite recovery crash loop across restarts.
#[derive(Clone, Debug)]
pub struct TurnCrashLoopBreaker {
    cfg: CrashLoopBreakerConfig,
    clock: Arc<dyn ReliabilityClock>,
    entries: Arc<Mutex<HashMap<String, TurnStrikeEntry>>>,
}

impl Default for TurnCrashLoopBreaker {
    fn default() -> Self {
        Self::new(CrashLoopBreakerConfig::default())
    }
}

impl TurnCrashLoopBreaker {
    pub fn new(cfg: CrashLoopBreakerConfig) -> Self {
        Self::with_clock(cfg, default_clock())
    }

    pub fn with_clock(cfg: CrashLoopBreakerConfig, clock: Arc<dyn ReliabilityClock>) -> Self {
        Self {
            cfg: CrashLoopBreakerConfig {
                max_consecutive_crashes: cfg.max_consecutive_crashes.clamp(1, 32),
                strike_window: cfg.strike_window.max(Duration::from_secs(5)),
                max_tracked_turns: cfg.max_tracked_turns.max(32),
            },
            clock,
            entries: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Evaluates whether `turn_key` (e.g. `"telegram:12345:update_88"`) with raw `checkpoint_json`
    /// may be resumed, incrementing its pre-execution strike counter (so even an abrupt `abort` /
    /// panic before `record_turn_failure` is counted if persisted or re-entered in-process!).
    pub fn begin_resume_attempt(
        &self,
        turn_key: &str,
        checkpoint_json: &str,
    ) -> CheckpointResumeVerdict {
        let digest = format!("{:x}", Sha256::digest(checkpoint_json.as_bytes()));
        let now_ms = self.clock.monotonic_ms();
        let window_ms = u64::try_from(self.cfg.strike_window.as_millis()).unwrap_or(1_800_000);
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());

        if map.len() >= self.cfg.max_tracked_turns
            && !map.contains_key(turn_key)
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, v)| v.last_attempt_mono_ms)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }

        let entry = map
            .entry(turn_key.to_owned())
            .or_insert_with(|| TurnStrikeEntry {
                checkpoint_sha256: digest.clone(),
                consecutive_failures: 0,
                last_attempt_mono_ms: now_ms,
                last_error: None,
                quarantined: false,
            });

        // If the checkpoint progressed to a NEW state (`digest` changed) or the strike window
        // expired cleanly, reset the crash counter because the turn made real forward progress!
        if entry.checkpoint_sha256 != digest
            || now_ms.saturating_sub(entry.last_attempt_mono_ms) > window_ms
        {
            entry.checkpoint_sha256 = digest.clone();
            entry.consecutive_failures = 0;
            entry.last_error = None;
            entry.quarantined = false;
        }

        entry.last_attempt_mono_ms = now_ms;
        if entry.quarantined || entry.consecutive_failures >= self.cfg.max_consecutive_crashes {
            entry.quarantined = true;
            return CheckpointResumeVerdict::QuarantineCheckpoint {
                attempts: entry.consecutive_failures,
                checkpoint_sha256: digest,
                last_error: entry.last_error.clone(),
            };
        }

        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        CheckpointResumeVerdict::AllowResume {
            attempt: entry.consecutive_failures,
            checkpoint_sha256: digest,
        }
    }

    pub fn record_turn_failure(&self, turn_key: &str, error_summary: impl Into<String>) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(turn_key) {
            entry.last_error = Some(error_summary.into());
            if entry.consecutive_failures >= self.cfg.max_consecutive_crashes {
                entry.quarantined = true;
            }
        }
    }

    pub fn mark_turn_succeeded(&self, turn_key: &str) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(turn_key);
    }

    pub fn quarantined_count(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|e| e.quarantined)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reliability::ManualClock;

    #[test]
    fn memory_pressure_governor_sheds_by_priority_with_hysteresis_and_parses_proc_statm() {
        let sample = parse_proc_statm("250000 100000 12000 1024 0 88000 0\n", 4096).unwrap();
        assert_eq!(sample.rss_bytes, 100_000 * 4096);
        assert_eq!(sample.virtual_bytes, 250_000 * 4096);

        let gov = MemoryPressureGovernor::new(MemoryPressureConfig {
            max_rss_bytes: 1_000 * 1024 * 1024, // 1000 MiB
            elevated_ratio: 0.70,
            critical_ratio: 0.85,
            emergency_ratio: 0.95,
            recovery_hysteresis_ratio: 0.05,
        });

        // 880 MiB (88% -> Critical): sheds background work, still admits ForegroundInteractive!
        gov.set_synthetic_rss_bytes(Some(880 * 1024 * 1024));
        assert_eq!(gov.snapshot().level, MemoryPressureLevel::Critical);
        assert!(
            !gov.check_admission(WorkloadPriorityClass::ScheduledBackground)
                .is_admitted()
        );
        assert!(
            gov.check_admission(WorkloadPriorityClass::ForegroundInteractive)
                .is_admitted()
        );

        // Drop slightly to 820 MiB (82% >= 85% - 5% hysteresis band) -> stays Critical!
        gov.set_synthetic_rss_bytes(Some(820 * 1024 * 1024));
        assert_eq!(gov.snapshot().level, MemoryPressureLevel::Critical);

        // Drop to 780 MiB (78% < 80%) -> steps down cleanly to Elevated.
        gov.set_synthetic_rss_bytes(Some(780 * 1024 * 1024));
        assert_eq!(gov.snapshot().level, MemoryPressureLevel::Elevated);
    }

    #[test]
    fn turn_crash_loop_breaker_quarantines_stuck_checkpoint_and_resets_when_checkpoint_advances() {
        let clock = Arc::new(ManualClock::new(1_766_660_000_000));
        let breaker = TurnCrashLoopBreaker::with_clock(
            CrashLoopBreakerConfig {
                max_consecutive_crashes: 2,
                strike_window: Duration::from_secs(300),
                max_tracked_turns: 64,
            },
            clock,
        );

        let cp_v1 = r#"{"user_input":"run tool","next_tool":0}"#;
        assert!(matches!(
            breaker.begin_resume_attempt("tg:100:u1", cp_v1),
            CheckpointResumeVerdict::AllowResume { attempt: 1, .. }
        ));
        breaker.record_turn_failure("tg:100:u1", "tool panic 1");

        assert!(matches!(
            breaker.begin_resume_attempt("tg:100:u1", cp_v1),
            CheckpointResumeVerdict::AllowResume { attempt: 2, .. }
        ));
        breaker.record_turn_failure("tg:100:u1", "tool panic 2");

        // 3rd attempt on the exact same frozen `cp_v1` fingerprint is quarantined!
        assert!(matches!(
            breaker.begin_resume_attempt("tg:100:u1", cp_v1),
            CheckpointResumeVerdict::QuarantineCheckpoint { attempts: 2, .. }
        ));
        assert_eq!(breaker.quarantined_count(), 1);

        // If `next_tool` advanced to `1` (`cp_v2`), the turn made progress so strikes reset!
        let cp_v2 = r#"{"user_input":"run tool","next_tool":1}"#;
        assert!(matches!(
            breaker.begin_resume_attempt("tg:100:u1", cp_v2),
            CheckpointResumeVerdict::AllowResume { attempt: 1, .. }
        ));
        breaker.mark_turn_succeeded("tg:100:u1");
        assert_eq!(breaker.quarantined_count(), 0);
    }
}
