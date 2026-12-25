//! Deadlock/Hang Heartbeat Watchdog, Wait-For-Graph Cycle Detector, and Subprocess Lease Reaper.
//!
//! Monitors long-running turns, subagents, and spawned tool subprocesses:
//! - [`HangWatchdog`]: Tracks per-task phase heartbeats (`"awaiting_llm"`, `"tool:shell"`,
//!   `"acp_handshake"`), detects stalled tasks exceeding phase budgets, and optionally fires
//!   cooperative [`CancellationToken`] cancellation on confirmed hangs.
//! - [`WaitForGraph`]: Directed resource/lock wait-graph analyzer reporting exact deadlock cycles
//!   (`task_a -> resource_x -> task_b -> resource_y -> task_a`) before tasks hang indefinitely.
//! - [`SubprocessLeaseRegistry`]: Tracks active child process leases (PID / task label / TTL /
//!   cancellation token) so orphaned or runaway background processes are detected and reaped.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::{HealthGrade, ReliabilityClock, default_clock};

/// Severity of a stall detected by [`HangWatchdog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StallSeverity {
    Healthy,
    SuspectedHang,
    ConfirmedDeadlock,
}

/// Configuration for [`HangWatchdog`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchdogConfig {
    /// Default stall duration before a task without heartbeat progress enters `SuspectedHang`.
    pub suspect_threshold: Duration,
    /// Hard stall duration before a task enters `ConfirmedDeadlock` and triggers auto-cancel (if opted in).
    pub confirm_deadlock_threshold: Duration,
    /// Maximum monitored tasks before stale finished entries are pruned.
    pub max_tracked_tasks: usize,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            suspect_threshold: Duration::from_secs(90),
            confirm_deadlock_threshold: Duration::from_secs(240),
            max_tracked_tasks: 2048,
        }
    }
}

/// Snapshot of a stalled or active task monitored by [`HangWatchdog`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitoredTaskReport {
    pub task_id: String,
    pub component: String,
    pub phase: String,
    pub severity: StallSeverity,
    pub stalled_for_ms: u64,
    pub total_heartbeats: u64,
    pub auto_cancelled: bool,
}

/// Summary report returned by [`HangWatchdog::scan_stalled_tasks`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchdogScanReport {
    pub active_tasks: usize,
    pub suspected_hangs: Vec<MonitoredTaskReport>,
    pub confirmed_deadlocks: Vec<MonitoredTaskReport>,
    pub auto_cancelled_count: usize,
    pub grade: HealthGrade,
    pub scanned_at_ms: i64,
}

#[derive(Debug)]
struct WatchedTask {
    task_id: String,
    component: String,
    phase: String,
    last_beat_mono_ms: u64,
    custom_deadlock_ms: Option<u64>,
    heartbeats: u64,
    cancel_on_deadlock: Option<CancellationToken>,
    auto_cancelled: bool,
}

/// RAII handle held by an in-flight turn, subagent, or tool execution; automatically deregisters
/// the task from [`HangWatchdog`] when dropped!
#[derive(Debug)]
pub struct TaskHeartbeatHandle {
    task_id: String,
    watchdog: HangWatchdog,
}

impl TaskHeartbeatHandle {
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    /// Records forward progress and updates the task's current execution phase label.
    pub fn beat(&self, phase: impl Into<String>) {
        self.watchdog.record_heartbeat(&self.task_id, phase.into());
    }
}

impl Drop for TaskHeartbeatHandle {
    fn drop(&mut self) {
        self.watchdog.unregister(&self.task_id);
    }
}

/// Monotonic progress watchdog detecting wedged turns, hung MCP/HTTP calls, and stalled workers.
#[derive(Clone, Debug)]
pub struct HangWatchdog {
    cfg: WatchdogConfig,
    clock: Arc<dyn ReliabilityClock>,
    tasks: Arc<Mutex<HashMap<String, WatchedTask>>>,
}

impl Default for HangWatchdog {
    fn default() -> Self {
        Self::new(WatchdogConfig::default())
    }
}

impl HangWatchdog {
    pub fn new(cfg: WatchdogConfig) -> Self {
        Self::with_clock(cfg, default_clock())
    }

    pub fn with_clock(cfg: WatchdogConfig, clock: Arc<dyn ReliabilityClock>) -> Self {
        let suspect = cfg.suspect_threshold.max(Duration::from_millis(50));
        let confirm = cfg.confirm_deadlock_threshold.max(suspect);
        Self {
            cfg: WatchdogConfig {
                suspect_threshold: suspect,
                confirm_deadlock_threshold: confirm,
                max_tracked_tasks: cfg.max_tracked_tasks.max(32),
            },
            clock,
            tasks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Registers a monitored task and returns an RAII [`TaskHeartbeatHandle`].
    pub fn register(
        &self,
        task_id: impl Into<String>,
        component: impl Into<String>,
        initial_phase: impl Into<String>,
        custom_deadlock_timeout: Option<Duration>,
        cancel_on_deadlock: Option<CancellationToken>,
    ) -> TaskHeartbeatHandle {
        let id = task_id.into();
        let now_ms = self.clock.monotonic_ms();
        let mut map = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= self.cfg.max_tracked_tasks
            && !map.contains_key(&id)
            && let Some(oldest) = map
                .iter()
                .filter(|(_, t)| t.auto_cancelled)
                .min_by_key(|(_, t)| t.last_beat_mono_ms)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
        map.insert(
            id.clone(),
            WatchedTask {
                task_id: id.clone(),
                component: component.into(),
                phase: initial_phase.into(),
                last_beat_mono_ms: now_ms,
                custom_deadlock_ms: custom_deadlock_timeout
                    .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX).max(50)),
                heartbeats: 1,
                cancel_on_deadlock,
                auto_cancelled: false,
            },
        );
        TaskHeartbeatHandle {
            task_id: id,
            watchdog: self.clone(),
        }
    }

    pub fn record_heartbeat(&self, task_id: &str, phase: String) {
        let now_ms = self.clock.monotonic_ms();
        let mut map = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(task) = map.get_mut(task_id) {
            task.last_beat_mono_ms = now_ms;
            task.phase = phase;
            task.heartbeats = task.heartbeats.saturating_add(1);
        }
    }

    pub fn unregister(&self, task_id: &str) {
        self.tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(task_id);
    }

    /// Scans all active tasks, firing `cancel_on_deadlock` tokens for newly confirmed hangs when
    /// `enforce_cancellation` is `true`.
    pub fn scan_stalled_tasks(&self, enforce_cancellation: bool) -> WatchdogScanReport {
        let now_ms = self.clock.monotonic_ms();
        let wall_ms = self.clock.wall_epoch_ms();
        let default_suspect_ms =
            u64::try_from(self.cfg.suspect_threshold.as_millis()).unwrap_or(90_000);
        let default_deadlock_ms =
            u64::try_from(self.cfg.confirm_deadlock_threshold.as_millis()).unwrap_or(240_000);

        let mut suspected_hangs = Vec::new();
        let mut confirmed_deadlocks = Vec::new();
        let mut to_cancel = Vec::new();
        let active_tasks;

        {
            let mut map = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            active_tasks = map.len();
            for task in map.values_mut() {
                let stalled_ms = now_ms.saturating_sub(task.last_beat_mono_ms);
                let confirm_ms = task.custom_deadlock_ms.unwrap_or(default_deadlock_ms);
                let suspect_ms = default_suspect_ms.min(confirm_ms / 2).max(10);

                if stalled_ms >= confirm_ms {
                    if enforce_cancellation
                        && !task.auto_cancelled
                        && let Some(ref tok) = task.cancel_on_deadlock
                    {
                        task.auto_cancelled = true;
                        to_cancel.push(tok.clone());
                    }
                    confirmed_deadlocks.push(MonitoredTaskReport {
                        task_id: task.task_id.clone(),
                        component: task.component.clone(),
                        phase: task.phase.clone(),
                        severity: StallSeverity::ConfirmedDeadlock,
                        stalled_for_ms: stalled_ms,
                        total_heartbeats: task.heartbeats,
                        auto_cancelled: task.auto_cancelled,
                    });
                } else if stalled_ms >= suspect_ms {
                    suspected_hangs.push(MonitoredTaskReport {
                        task_id: task.task_id.clone(),
                        component: task.component.clone(),
                        phase: task.phase.clone(),
                        severity: StallSeverity::SuspectedHang,
                        stalled_for_ms: stalled_ms,
                        total_heartbeats: task.heartbeats,
                        auto_cancelled: task.auto_cancelled,
                    });
                }
            }
        }

        let auto_cancelled_count = to_cancel.len();
        for tok in to_cancel {
            tok.cancel();
        }

        suspected_hangs.sort_by(|a, b| b.stalled_for_ms.cmp(&a.stalled_for_ms));
        confirmed_deadlocks.sort_by(|a, b| b.stalled_for_ms.cmp(&a.stalled_for_ms));

        let grade = if !confirmed_deadlocks.is_empty() {
            HealthGrade::Tripped
        } else if !suspected_hangs.is_empty() {
            HealthGrade::Degraded
        } else {
            HealthGrade::Healthy
        };

        WatchdogScanReport {
            active_tasks,
            suspected_hangs,
            confirmed_deadlocks,
            auto_cancelled_count,
            grade,
            scanned_at_ms: wall_ms,
        }
    }
}

/// Cycle description reported by [`WaitForGraph`] when logical lock/lane dependencies deadlock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeadlockCycle {
    /// Ordered sequence of actors `[A, B, ..., A]` forming a wait cycle.
    pub actor_chain: Vec<String>,
    /// Resources waited on along each edge in `actor_chain`.
    pub resources: Vec<String>,
}

#[derive(Debug, Default)]
struct WaitGraphInner {
    resource_owners: BTreeMap<String, String>,
    actor_waiting_on: BTreeMap<String, String>,
}

/// Deterministic Wait-For-Graph deadlock detector tracking logical resource ownership and waiters
/// (e.g. mailbox lanes, interactive subagent permission barriers, or exclusive archive locks).
#[derive(Clone, Debug, Default)]
pub struct WaitForGraph {
    inner: Arc<Mutex<WaitGraphInner>>,
}

impl WaitForGraph {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that `actor` now holds exclusive ownership of `resource` (clearing any wait edge).
    pub fn record_acquired(&self, actor: &str, resource: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.actor_waiting_on.get(actor).is_some_and(|r| r == resource) {
            g.actor_waiting_on.remove(actor);
        }
        g.resource_owners
            .insert(resource.to_owned(), actor.to_owned());
    }

    /// Records that `actor` is waiting to acquire `resource`; immediately returns `Some(DeadlockCycle)`
    /// if adding this wait edge closes a cycle (`actor -> ... -> actor`)!
    pub fn record_waiting(&self, actor: &str, resource: &str) -> Option<DeadlockCycle> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.actor_waiting_on
            .insert(actor.to_owned(), resource.to_owned());
        Self::trace_cycle_from(&g, actor)
    }

    pub fn release_resource(&self, actor: &str, resource: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.resource_owners.get(resource).is_some_and(|o| o == actor) {
            g.resource_owners.remove(resource);
        }
    }

    pub fn clear_actor(&self, actor: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.actor_waiting_on.remove(actor);
        g.resource_owners.retain(|_, owner| owner != actor);
    }

    /// Scans the entire graph and returns all distinct deadlock cycles currently present.
    pub fn detect_all_cycles(&self) -> Vec<DeadlockCycle> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen_canonical = BTreeSet::new();
        let mut cycles = Vec::new();
        for start in g.actor_waiting_on.keys() {
            if let Some(cycle) = Self::trace_cycle_from(&g, start) {
                let mut members = cycle.actor_chain[..cycle.actor_chain.len() - 1].to_vec();
                members.sort();
                let key = members.join("|");
                if seen_canonical.insert(key) {
                    cycles.push(cycle);
                }
            }
        }
        cycles
    }

    fn trace_cycle_from(g: &WaitGraphInner, start_actor: &str) -> Option<DeadlockCycle> {
        let mut visited_pos: HashMap<&str, usize> = HashMap::new();
        let mut actors: Vec<&str> = Vec::new();
        let mut resources: Vec<&str> = Vec::new();
        let mut cur = start_actor;

        while let Some(res) = g.actor_waiting_on.get(cur) {
            if let Some(&loop_idx) = visited_pos.get(cur) {
                let mut chain: Vec<String> =
                    actors[loop_idx..].iter().map(|s| (*s).to_owned()).collect();
                chain.push(cur.to_owned());
                let res_chain: Vec<String> = resources[loop_idx..]
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect();
                return Some(DeadlockCycle {
                    actor_chain: chain,
                    resources: res_chain,
                });
            }
            let Some(owner) = g.resource_owners.get(res) else {
                return None;
            };
            if owner == cur {
                return None;
            }
            visited_pos.insert(cur, actors.len());
            actors.push(cur);
            resources.push(res.as_str());
            cur = owner.as_str();
        }
        None
    }
}

/// Metadata for a tracked child process / subagent runtime lease in [`SubprocessLeaseRegistry`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReapedSubprocessInfo {
    pub lease_id: String,
    pub pid: Option<u32>,
    pub label: String,
    pub expired_by_ms: u64,
}

#[derive(Debug)]
struct SubprocessEntry {
    lease_id: String,
    pid: Option<u32>,
    label: String,
    expires_mono_ms: u64,
    cancel: CancellationToken,
}

/// Tracks spawned tool/ACP/MCP child-process leases so runaway or orphaned tasks whose parent
/// future timed out or disconnected are deterministically cancelled and reaped.
#[derive(Clone, Debug)]
pub struct SubprocessLeaseRegistry {
    clock: Arc<dyn ReliabilityClock>,
    leases: Arc<Mutex<HashMap<String, SubprocessEntry>>>,
    total_reaped: Arc<std::sync::atomic::AtomicU64>,
}

impl Default for SubprocessLeaseRegistry {
    fn default() -> Self {
        Self::with_clock(default_clock())
    }
}

impl SubprocessLeaseRegistry {
    pub fn with_clock(clock: Arc<dyn ReliabilityClock>) -> Self {
        Self {
            clock,
            leases: Arc::new(Mutex::new(HashMap::new())),
            total_reaped: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    pub fn register_lease(
        &self,
        lease_id: impl Into<String>,
        pid: Option<u32>,
        label: impl Into<String>,
        ttl: Duration,
        cancel: CancellationToken,
    ) {
        let now_ms = self.clock.monotonic_ms();
        let ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(300_000).max(50);
        let id = lease_id.into();
        self.leases.lock().unwrap_or_else(|e| e.into_inner()).insert(
            id.clone(),
            SubprocessEntry {
                lease_id: id,
                pid,
                label: label.into(),
                expires_mono_ms: now_ms.saturating_add(ttl_ms),
                cancel,
            },
        );
    }

    pub fn renew_lease(&self, lease_id: &str, ttl: Duration) -> bool {
        let now_ms = self.clock.monotonic_ms();
        let ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(300_000).max(50);
        let mut map = self.leases.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(lease_id) {
            entry.expires_mono_ms = now_ms.saturating_add(ttl_ms);
            return true;
        }
        false
    }

    pub fn release_lease(&self, lease_id: &str) -> bool {
        self.leases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(lease_id)
            .is_some()
    }

    pub fn active_count(&self) -> usize {
        self.leases.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn total_reaped(&self) -> u64 {
        self.total_reaped.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Cancels and removes all expired subprocess leases, returning structured audit records.
    pub fn reap_expired(&self) -> Vec<ReapedSubprocessInfo> {
        let now_ms = self.clock.monotonic_ms();
        let mut expired = Vec::new();
        let mut tokens = Vec::new();
        {
            let mut map = self.leases.lock().unwrap_or_else(|e| e.into_inner());
            map.retain(|_, entry| {
                if now_ms >= entry.expires_mono_ms {
                    expired.push(ReapedSubprocessInfo {
                        lease_id: entry.lease_id.clone(),
                        pid: entry.pid,
                        label: entry.label.clone(),
                        expired_by_ms: now_ms - entry.expires_mono_ms,
                    });
                    tokens.push(entry.cancel.clone());
                    false
                } else {
                    true
                }
            });
        }
        if !tokens.is_empty() {
            self.total_reaped
                .fetch_add(tokens.len() as u64, std::sync::atomic::Ordering::SeqCst);
            for tok in tokens {
                tok.cancel();
            }
        }
        expired
    }

    /// Force-cancels every active subprocess lease during daemon shutdown.
    pub fn reap_all_for_shutdown(&self) -> usize {
        let entries: Vec<CancellationToken> = {
            let mut map = self.leases.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, e)| e.cancel).collect()
        };
        let count = entries.len();
        if count > 0 {
            self.total_reaped
                .fetch_add(count as u64, std::sync::atomic::Ordering::SeqCst);
            for tok in entries {
                tok.cancel();
            }
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reliability::ManualClock;

    #[test]
    fn watchdog_detects_hangs_cancels_deadlocks_finds_wait_cycles_and_reaps_expired_leases() {
        let clock = Arc::new(ManualClock::new(1_766_660_000_000));
        let watchdog = HangWatchdog::with_clock(
            WatchdogConfig {
                suspect_threshold: Duration::from_secs(10),
                confirm_deadlock_threshold: Duration::from_secs(30),
                max_tracked_tasks: 64,
            },
            clock.clone(),
        );

        let cancel = CancellationToken::new();
        let handle = watchdog.register(
            "turn-42",
            "main_agent",
            "awaiting_llm",
            None,
            Some(cancel.clone()),
        );
        clock.advance(Duration::from_secs(12));
        let scan1 = watchdog.scan_stalled_tasks(true);
        assert_eq!(scan1.suspected_hangs.len(), 1);
        assert!(!cancel.is_cancelled());

        // Heartbeat resets stall timer back to Healthy!
        handle.beat("tool:shell");
        assert_eq!(watchdog.scan_stalled_tasks(true).grade, HealthGrade::Healthy);

        // Stall past 30s -> ConfirmedDeadlock triggers cooperative cancellation!
        clock.advance(Duration::from_secs(35));
        let scan2 = watchdog.scan_stalled_tasks(true);
        assert_eq!(scan2.confirmed_deadlocks.len(), 1);
        assert!(cancel.is_cancelled());
        drop(handle);
        assert_eq!(watchdog.scan_stalled_tasks(false).active_tasks, 0);

        // Wait-For-Graph detects 2-party deadlock cycle `worker_1 -> lock_b -> worker_2 -> lock_a -> worker_1`.
        let wfg = WaitForGraph::new();
        wfg.record_acquired("worker_1", "lock_a");
        wfg.record_acquired("worker_2", "lock_b");
        assert!(wfg.record_waiting("worker_1", "lock_b").is_none());
        let cycle = wfg
            .record_waiting("worker_2", "lock_a")
            .expect("must detect cycle");
        assert_eq!(cycle.actor_chain, vec!["worker_2", "worker_1", "worker_2"]);

        // SubprocessLeaseRegistry reaps expired lease.
        let proc_reg = SubprocessLeaseRegistry::with_clock(clock.clone());
        let proc_tok = CancellationToken::new();
        proc_reg.register_lease("pty_99", Some(12345), "codex-acp", Duration::from_secs(5), proc_tok.clone());
        clock.advance(Duration::from_secs(6));
        let reaped = proc_reg.reap_expired();
        assert_eq!(reaped.len(), 1);
        assert!(proc_tok.is_cancelled());
    }
}
