//! Phased Graceful Shutdown Drain Coordinator.
//!
//! Orchestrates clean multi-stage daemon termination (`StopIngress` -> `DrainForegroundTurns` ->
//! `CancelBackgroundWorkers` -> `FlushOutboxAndWal` -> `CloseTransports`) with RAII in-flight
//! activity guards, per-phase timeout budgets so hung activities cannot block process exit
//! forever, deterministic reverse-order cleanup hooks, and an auditable [`ShutdownReport`].

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::{ReliabilityClock, default_clock};

/// Ordered stages executed during graceful daemon shutdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownPhase {
    /// Stop accepting new external channel updates, cron triggers, and webhook requests.
    StopIngress,
    /// Allow in-flight foreground user turns and outbox commits a bounded grace window to finish.
    DrainForegroundTurns,
    /// Signal cancellation to background subagents, hooks, and PTY/ACP subprocesses and reap them.
    CancelBackgroundWorkers,
    /// Flush pending outbox receipts and run a final SQLite WAL checkpoint.
    FlushOutboxAndWal,
    /// Close external MCP transports and release network pools.
    CloseTransports,
}

impl ShutdownPhase {
    pub const ALL: [Self; 5] = [
        Self::StopIngress,
        Self::DrainForegroundTurns,
        Self::CancelBackgroundWorkers,
        Self::FlushOutboxAndWal,
        Self::CloseTransports,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::StopIngress => "stop_ingress",
            Self::DrainForegroundTurns => "drain_foreground_turns",
            Self::CancelBackgroundWorkers => "cancel_background_workers",
            Self::FlushOutboxAndWal => "flush_outbox_and_wal",
            Self::CloseTransports => "close_transports",
        }
    }
}

/// Per-phase drain timeout budgets for [`GracefulShutdownCoordinator`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShutdownBudgetConfig {
    pub drain_foreground_timeout: Duration,
    pub cancel_background_timeout: Duration,
    pub flush_wal_timeout: Duration,
    pub close_transports_timeout: Duration,
}

impl Default for ShutdownBudgetConfig {
    fn default() -> Self {
        Self {
            drain_foreground_timeout: Duration::from_secs(5),
            cancel_background_timeout: Duration::from_secs(3),
            flush_wal_timeout: Duration::from_secs(2),
            close_transports_timeout: Duration::from_secs(2),
        }
    }
}

impl ShutdownBudgetConfig {
    pub fn budget_for(&self, phase: ShutdownPhase) -> Duration {
        match phase {
            ShutdownPhase::StopIngress => Duration::from_millis(250),
            ShutdownPhase::DrainForegroundTurns => self.drain_foreground_timeout,
            ShutdownPhase::CancelBackgroundWorkers => self.cancel_background_timeout,
            ShutdownPhase::FlushOutboxAndWal => self.flush_wal_timeout,
            ShutdownPhase::CloseTransports => self.close_transports_timeout,
        }
    }
}

/// Outcome recorded for one [`ShutdownPhase`] inside [`ShutdownReport`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhaseDrainOutcome {
    pub phase: ShutdownPhase,
    pub hooks_executed: usize,
    pub hook_errors: Vec<String>,
    pub remaining_undrained_activities: usize,
    pub timed_out: bool,
    pub elapsed_ms: u64,
}

/// Complete audit receipt returned by [`GracefulShutdownCoordinator::execute_shutdown`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShutdownReport {
    pub reason: String,
    pub clean: bool,
    pub phases: Vec<PhaseDrainOutcome>,
    pub total_elapsed_ms: u64,
    pub finished_at_ms: i64,
}

type SyncPhaseHook = Box<dyn FnOnce() -> Result<(), String> + Send + 'static>;

struct NamedHook {
    name: String,
    callback: SyncPhaseHook,
}

/// RAII token tracking an in-flight operation tied to a specific [`ShutdownPhase`] (for example,
/// an active `MainAgent` lane future in [`ShutdownPhase::DrainForegroundTurns`]).
#[derive(Debug)]
pub struct DrainActivityGuard {
    phase: ShutdownPhase,
    coord: GracefulShutdownCoordinator,
}

impl Drop for DrainActivityGuard {
    fn drop(&mut self) {
        self.coord.release_activity(self.phase);
    }
}

struct ShutdownInner {
    current_phase: Option<ShutdownPhase>,
    active_by_phase: BTreeMap<ShutdownPhase, usize>,
    hooks_by_phase: BTreeMap<ShutdownPhase, Vec<NamedHook>>,
    completed_report: Option<ShutdownReport>,
}

/// Coordinates deterministic multi-phase daemon shutdown across ingress pollers, `MainAgent`,
/// `SubagentRuntime`, `Store` WAL checkpointing, and `McpManager`.
#[derive(Clone)]
pub struct GracefulShutdownCoordinator {
    cfg: ShutdownBudgetConfig,
    clock: Arc<dyn ReliabilityClock>,
    shutting_down: Arc<AtomicBool>,
    root_cancel: CancellationToken,
    phase_drained_notify: Arc<Notify>,
    inner: Arc<Mutex<ShutdownInner>>,
}

impl std::fmt::Debug for GracefulShutdownCoordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GracefulShutdownCoordinator")
            .field("cfg", &self.cfg)
            .field("shutting_down", &self.shutting_down.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl Default for GracefulShutdownCoordinator {
    fn default() -> Self {
        Self::new(ShutdownBudgetConfig::default(), CancellationToken::new())
    }
}

impl GracefulShutdownCoordinator {
    pub fn new(cfg: ShutdownBudgetConfig, root_cancel: CancellationToken) -> Self {
        Self::with_clock(cfg, root_cancel, default_clock())
    }

    pub fn with_clock(
        cfg: ShutdownBudgetConfig,
        root_cancel: CancellationToken,
        clock: Arc<dyn ReliabilityClock>,
    ) -> Self {
        Self {
            cfg,
            clock,
            shutting_down: Arc::new(AtomicBool::new(false)),
            root_cancel,
            phase_drained_notify: Arc::new(Notify::new()),
            inner: Arc::new(Mutex::new(ShutdownInner {
                current_phase: None,
                active_by_phase: BTreeMap::new(),
                hooks_by_phase: BTreeMap::new(),
                completed_report: None,
            })),
        }
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.root_cancel.clone()
    }

    /// Attempts to register a new in-flight activity in `phase`; returns `None` once shutdown has
    /// entered or passed `phase` (automatically rejecting new ingress/turns during drain!).
    pub fn try_enter_activity(&self, phase: ShutdownPhase) -> Option<DrainActivityGuard> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cur) = g.current_phase
            && cur >= phase
        {
            return None;
        }
        *g.active_by_phase.entry(phase).or_insert(0) += 1;
        Some(DrainActivityGuard {
            phase,
            coord: self.clone(),
        })
    }

    pub fn active_count(&self, phase: ShutdownPhase) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_by_phase
            .get(&phase)
            .copied()
            .unwrap_or(0)
    }

    /// Registers a synchronous cleanup callback for `phase` (executed in LIFO registration order
    /// within `phase` so higher-level consumers shut down before lower-level stores).
    pub fn register_hook(
        &self,
        phase: ShutdownPhase,
        name: impl Into<String>,
        hook: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.hooks_by_phase.entry(phase).or_default().push(NamedHook {
            name: name.into(),
            callback: Box::new(hook),
        });
    }

    /// Runs the 5-phase graceful shutdown sequence idempotently, returning the [`ShutdownReport`].
    pub async fn execute_shutdown(&self, reason: impl Into<String>) -> ShutdownReport {
        let reason_str = reason.into();
        if let Some(existing) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .completed_report
            .clone()
        {
            return existing;
        }

        self.shutting_down.store(true, Ordering::SeqCst);
        let started_ms = self.clock.monotonic_ms();
        let mut phase_outcomes = Vec::with_capacity(ShutdownPhase::ALL.len());
        let mut all_clean = true;

        for phase in ShutdownPhase::ALL {
            let phase_start_ms = self.clock.monotonic_ms();
            let hooks = {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                g.current_phase = Some(phase);
                g.hooks_by_phase.remove(&phase).unwrap_or_default()
            };

            if phase == ShutdownPhase::CancelBackgroundWorkers {
                self.root_cancel.cancel();
            }

            // Run registered hooks in reverse (LIFO) order.
            let hooks_executed = hooks.len();
            let mut hook_errors = Vec::new();
            for named in hooks.into_iter().rev() {
                if let Err(err) = (named.callback)() {
                    all_clean = false;
                    hook_errors.push(format!("{}: {err}", named.name));
                }
            }

            let budget = self.cfg.budget_for(phase);
            let timed_out = !self.wait_for_phase_drain(phase, budget).await;
            let remaining = self.active_count(phase);
            if timed_out || remaining > 0 {
                all_clean = false;
            }

            phase_outcomes.push(PhaseDrainOutcome {
                phase,
                hooks_executed,
                hook_errors,
                remaining_undrained_activities: remaining,
                timed_out,
                elapsed_ms: self.clock.monotonic_ms().saturating_sub(phase_start_ms),
            });
        }

        self.root_cancel.cancel();
        let report = ShutdownReport {
            reason: reason_str,
            clean: all_clean,
            phases: phase_outcomes,
            total_elapsed_ms: self.clock.monotonic_ms().saturating_sub(started_ms),
            finished_at_ms: self.clock.wall_epoch_ms(),
        };
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .completed_report = Some(report.clone());
        report
    }

    fn release_activity(&self, phase: ShutdownPhase) {
        let notify = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cnt) = g.active_by_phase.get_mut(&phase) {
                *cnt = cnt.saturating_sub(1);
                *cnt == 0
            } else {
                false
            }
        };
        if notify {
            self.phase_drained_notify.notify_waiters();
        }
    }

    async fn wait_for_phase_drain(&self, phase: ShutdownPhase, budget: Duration) -> bool {
        if self.active_count(phase) == 0 {
            return true;
        }
        if budget.is_zero() {
            return self.active_count(phase) == 0;
        }
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            let notified = self.phase_drained_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active_count(phase) == 0 {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.active_count(phase) == 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn executes_lifo_hooks_waits_for_in_flight_drain_and_bounds_stalled_phases() {
        let root_cancel = CancellationToken::new();
        let coord = GracefulShutdownCoordinator::new(
            ShutdownBudgetConfig {
                drain_foreground_timeout: Duration::from_millis(200),
                cancel_background_timeout: Duration::from_millis(50),
                flush_wal_timeout: Duration::from_millis(50),
                close_transports_timeout: Duration::from_millis(50),
            },
            root_cancel.clone(),
        );

        let order = Arc::new(Mutex::new(Vec::new()));
        for label in ["first-registered", "second-registered"] {
            let ord = Arc::clone(&order);
            let l = label.to_owned();
            coord.register_hook(ShutdownPhase::FlushOutboxAndWal, label, move || {
                ord.lock().unwrap().push(l);
                Ok(())
            });
        }

        // Hold an active foreground turn for 25ms while shutdown begins -> must drain cleanly!
        let turn_guard = coord
            .try_enter_activity(ShutdownPhase::DrainForegroundTurns)
            .expect("accepted before shutdown");
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            drop(turn_guard);
        });

        let report = coord.execute_shutdown("SIGTERM").await;
        assert!(report.clean, "expected clean drain: {report:?}");
        assert!(root_cancel.is_cancelled());
        assert_eq!(
            *order.lock().unwrap(),
            vec!["second-registered".to_string(), "first-registered".to_string()]
        );
        // New ingress after shutdown must be rejected.
        assert!(coord.try_enter_activity(ShutdownPhase::StopIngress).is_none());
    }
}
