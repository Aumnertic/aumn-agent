//! Core reliability primitives for `aumn-agent`:
//! - [`utf8`]: UTF-8, UAX #29 grapheme/emoji/ZWJ cluster, HTML-entity, filename, streaming pipe,
//!   and CJK-aware semantic text slicing/chunking utilities.
//! - [`circuit_breaker`]: Sliding-window failure-rate & slow-call circuit breaker with RAII
//!   half-open probe permits and keyed service registry.
//! - [`retry`]: Exponential backoff with AWS-style decorrelated jitter, full/equal jitter,
//!   `Retry-After` hints, and sliding-window retry-storm budgets.
//! - [`rate_limit`]: Drift-free fractional token buckets, GCRA virtual-scheduling leaky buckets,
//!   AIMD adaptive rate controllers, and hierarchical/keyed multi-tenant rate limiters.

#![forbid(unsafe_code)]

pub mod bulkhead;
pub mod circuit_breaker;
pub mod dead_letter;
pub mod diagnostics;
pub mod health_reporter;
pub mod idempotency;
pub mod memory_pressure;
pub mod outbox_sweeper;
pub mod rate_limit;
pub mod retry;
pub mod shutdown;
pub mod sqlite_wal;
pub mod transport_supervisor;
pub mod utf8;
pub mod watchdog;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub use bulkhead::{
    BudgetVerdict, BulkheadAcquireError, BulkheadIsolationPool, BulkheadPartitionConfig,
    BulkheadPartitionSnapshot, BulkheadPermit, ResourceBudgetGuard, ResourceQuotaLimits,
};
pub use circuit_breaker::{
    CircuitBreaker, CircuitBreakerConfig, CircuitBreakerError, CircuitBreakerRegistry,
    CircuitBreakerSnapshot, CircuitPermit, CircuitState, CircuitTransitionEvent, WindowKind,
};
pub use dead_letter::{
    ClassifiedFailure, DeadLetterEntry, DeadLetterFilter, DeadLetterState, DeadLetterSummary,
    FailedDeliveryDescriptor, FailureAttemptLog, FailureCategory, FailureDisposition,
    PoisonMessageTracker, QuarantinePolicy, classify_delivery_failure,
};
pub use diagnostics::{
    RemediationAction, SelfHealingConfig, SelfHealingDiagnosticsEngine, SystemDiagnosticsBundle,
};
pub use health_reporter::{
    IncidentSeverity, IncidentTimeline, IncidentTimelineConfig, ReliabilityIncidentEvent,
    render_markdown_health_report, render_openmetrics_exposition,
};
pub use idempotency::{
    IdempotencyClaim, IdempotencyConfig, IdempotencyLedger, IdempotencySnapshot,
    canonical_json_fingerprint,
};
pub use memory_pressure::{
    CheckpointResumeVerdict, CrashLoopBreakerConfig, MemoryPressureConfig, MemoryPressureGovernor,
    MemoryPressureLevel, MemoryPressureSnapshot, PressureAdmission, ProcessMemorySample,
    TurnCrashLoopBreaker, WorkloadPriorityClass, parse_proc_statm, sample_linux_proc_self_memory,
};
pub use outbox_sweeper::{
    ExpectedTableSpec, OutboxLeaseSweeper, OutboxSweepConfig, OutboxSweepReport,
    OutboxSweeperSnapshot, QueueBacklogMetrics, SchemaDriftReport, VerifiedSnapshotReceipt,
    create_verified_online_snapshot, default_agent_schema_specs, verify_agent_schema_posture,
    verify_schema_posture,
};
pub use rate_limit::{
    AdaptiveRateConfig, AdaptiveRateLimiter, AdaptiveRateSnapshot, GcraConfig, GcraDecision,
    GcraLimiter, HierarchicalRateLimiter, KeyedRateLimiter, RateLimitDecision, TokenBucket,
    TokenBucketConfig, TokenBucketSnapshot,
};
pub use retry::{
    AttemptOutcome, AttemptRecord, BackoffPolicy, JitterKind, RetryBudget, RetryBudgetConfig,
    RetryBudgetSnapshot, RetryConfig, RetryDecision, RetryError, RetryExecutor, RetryHint,
    RetryOutcome,
};
pub use shutdown::{
    DrainActivityGuard, GracefulShutdownCoordinator, PhaseDrainOutcome, ShutdownBudgetConfig,
    ShutdownPhase, ShutdownReport,
};
pub use sqlite_wal::{
    ForeignKeyViolation, IntegrityScanDepth, SqliteHealthReport, SqlitePragmaReport,
    SqliteWalSupervisor, WalCheckpointMode, WalCheckpointStats, WalHealthThresholds,
    WalSupervisorMetrics,
};
pub use transport_supervisor::{
    EndpointHealthSnapshot, EndpointRoute, TransportHandshakeError, TransportPhase,
    TransportSupervisor, TransportSupervisorConfig, is_stale_uds_connect_error,
    is_transport_disconnect_error,
};
pub use utf8::{
    GraphemeClusters, SemanticChunkConfig, SemanticTextChunk, Utf8StreamBuffer,
    ceil_grapheme_byte_boundary, chunk_text_semantic, floor_grapheme_byte_boundary,
    is_cjk_clause_punct, is_cjk_sentence_punct, is_grapheme_boundary, lossy_trimmed_head,
    lossy_trimmed_tail, next_grapheme_cluster_end, prev_grapheme_cluster_start,
    trim_incomplete_utf8_head, trim_incomplete_utf8_tail, truncate_filename_preserving_ext,
    truncate_grapheme_bytes, truncate_grapheme_chars, truncate_preserving_html_entities,
    truncate_utf16_units,
};
pub use watchdog::{
    DeadlockCycle, HangWatchdog, MonitoredTaskReport, ReapedSubprocessInfo, StallSeverity,
    SubprocessLeaseRegistry, TaskHeartbeatHandle, WaitForGraph, WatchdogConfig,
    WatchdogScanReport,
};

/// Monotonic & wall-clock time source abstracted for deterministic reliability testing.
pub trait ReliabilityClock: Send + Sync + std::fmt::Debug {
    /// Monotonic elapsed nanoseconds since clock origin.
    fn monotonic_nanos(&self) -> u64;

    /// Monotonic elapsed milliseconds since clock origin.
    fn monotonic_ms(&self) -> u64 {
        self.monotonic_nanos() / 1_000_000
    }

    /// Wall-clock UTC epoch milliseconds.
    fn wall_epoch_ms(&self) -> i64;
}

/// Production monotonic + system wall clock.
#[derive(Debug)]
pub struct SystemReliabilityClock {
    origin: Instant,
}

impl Default for SystemReliabilityClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemReliabilityClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl ReliabilityClock for SystemReliabilityClock {
    fn monotonic_nanos(&self) -> u64 {
        let nanos = self.origin.elapsed().as_nanos();
        u64::try_from(nanos).unwrap_or(u64::MAX)
    }

    fn wall_epoch_ms(&self) -> i64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
            Err(_) => 0,
        }
    }
}

/// Lock-free deterministic clock for unit testing circuit breakers, token buckets, and retry budgets.
#[derive(Debug)]
pub struct ManualClock {
    mono_nanos: AtomicU64,
    base_wall_ms: i64,
}

impl Default for ManualClock {
    fn default() -> Self {
        Self::new(1_766_660_000_000)
    }
}

impl ManualClock {
    pub fn new(initial_wall_ms: i64) -> Self {
        Self {
            mono_nanos: AtomicU64::new(0),
            base_wall_ms: initial_wall_ms,
        }
    }

    pub fn advance(&self, delta: Duration) {
        let add_ns = u64::try_from(delta.as_nanos()).unwrap_or(u64::MAX / 2);
        let mut cur = self.mono_nanos.load(Ordering::SeqCst);
        while let Err(actual) = self.mono_nanos.compare_exchange_weak(
            cur,
            cur.saturating_add(add_ns),
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            cur = actual;
        }
    }

    pub fn advance_ms(&self, ms: u64) {
        self.advance(Duration::from_millis(ms));
    }

    pub fn set_monotonic(&self, elapsed: Duration) {
        let ns = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        self.mono_nanos.store(ns, Ordering::SeqCst);
    }
}

impl ReliabilityClock for ManualClock {
    fn monotonic_nanos(&self) -> u64 {
        self.mono_nanos.load(Ordering::SeqCst)
    }

    fn wall_epoch_ms(&self) -> i64 {
        let elapsed_ms = i64::try_from(self.monotonic_ms()).unwrap_or(i64::MAX / 2);
        self.base_wall_ms.saturating_add(elapsed_ms)
    }
}

/// Returns a shared process-wide default [`SystemReliabilityClock`].
pub fn default_clock() -> Arc<dyn ReliabilityClock> {
    static CLOCK: std::sync::OnceLock<Arc<SystemReliabilityClock>> = std::sync::OnceLock::new();
    Arc::clone(CLOCK.get_or_init(|| Arc::new(SystemReliabilityClock::new()))) as Arc<dyn ReliabilityClock>
}

/// High-level health status aggregated across reliability subsystems.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthGrade {
    #[default]
    Healthy,
    Degraded,
    Tripped,
}

/// Aggregated telemetry snapshot for an endpoint or subsystem protected by reliability guards.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentReliabilityReport {
    pub component: String,
    pub grade: HealthGrade,
    pub circuit: Option<CircuitBreakerSnapshot>,
    pub rate_limit: Option<TokenBucketSnapshot>,
    pub retry_budget: Option<RetryBudgetSnapshot>,
    pub captured_at_ms: i64,
}

impl ComponentReliabilityReport {
    pub fn evaluate(
        component: impl Into<String>,
        circuit: Option<CircuitBreakerSnapshot>,
        rate_limit: Option<TokenBucketSnapshot>,
        retry_budget: Option<RetryBudgetSnapshot>,
        captured_at_ms: i64,
    ) -> Self {
        let mut grade = HealthGrade::Healthy;
        if let Some(ref cb) = circuit {
            match cb.state {
                CircuitState::Open | CircuitState::ForcedOpen => grade = HealthGrade::Tripped,
                CircuitState::HalfOpen if grade < HealthGrade::Degraded => {
                    grade = HealthGrade::Degraded;
                }
                _ => {}
            }
        }
        if let Some(ref rl) = rate_limit
            && rl.in_cooldown
            && grade < HealthGrade::Degraded
        {
            grade = HealthGrade::Degraded;
        }
        if let Some(ref rb) = retry_budget
            && rb.exhausted
            && grade < HealthGrade::Degraded
        {
            grade = HealthGrade::Degraded;
        }
        Self {
            component: component.into(),
            grade,
            circuit,
            rate_limit,
            retry_budget,
            captured_at_ms,
        }
    }
}
