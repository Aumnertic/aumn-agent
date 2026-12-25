//! Reliability Telemetry Exporter, Incident Event Ring Buffer, and Operator Health Report Renderer.
//!
//! Renders [`SystemDiagnosticsBundle`], [`MemoryPressureSnapshot`], and historical
//! [`ReliabilityIncidentEvent`]s into:
//! - Prometheus / OpenMetrics text exposition format (`# TYPE ...`, `# HELP ...`) for scraping
//!   circuit breakers, bulkheads, WAL frames, queue backlogs, DLQ counts, and RSS pressure;
//! - Concise Markdown operator health briefings suitable for CLI `/doctor` and Telegram status cards;
//! - Bounded deduplicating [`IncidentTimeline`] coalescing repeated flapping alerts within a
//!   suppression window so operators receive actionable root-cause timelines instead of alert storms.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::diagnostics::SystemDiagnosticsBundle;
use super::memory_pressure::MemoryPressureSnapshot;
use super::{CircuitState, HealthGrade, ReliabilityClock, default_clock};

/// Severity level of an entry recorded in [`IncidentTimeline`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentSeverity {
    Info,
    Warning,
    Critical,
    Resolved,
}

impl IncidentSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warning => "WARN",
            Self::Critical => "CRIT",
            Self::Resolved => "RESOLVED",
        }
    }
}

/// Deduplicated reliability incident record stored in [`IncidentTimeline`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReliabilityIncidentEvent {
    pub incident_key: String,
    pub subsystem: String,
    pub severity: IncidentSeverity,
    pub summary: String,
    pub occurrences: u64,
    pub first_seen_at_ms: i64,
    pub last_seen_at_ms: i64,
}

/// Configuration for [`IncidentTimeline`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncidentTimelineConfig {
    /// Maximum distinct incident entries retained in the ring buffer.
    pub max_events: usize,
    /// Coalescing window within which identical `(incident_key, severity)` alerts increment
    /// `occurrences` in-place rather than appending duplicate timeline rows.
    pub coalesce_window: Duration,
}

impl Default for IncidentTimelineConfig {
    fn default() -> Self {
        Self {
            max_events: 256,
            coalesce_window: Duration::from_secs(300),
        }
    }
}

#[derive(Debug)]
struct TimelineInner {
    events: VecDeque<ReliabilityIncidentEvent>,
    total_recorded: u64,
    total_coalesced: u64,
}

/// Thread-safe, storm-suppressing incident ring buffer tracking reliability state transitions.
#[derive(Clone, Debug)]
pub struct IncidentTimeline {
    cfg: IncidentTimelineConfig,
    clock: Arc<dyn ReliabilityClock>,
    inner: Arc<Mutex<TimelineInner>>,
}

impl Default for IncidentTimeline {
    fn default() -> Self {
        Self::new(IncidentTimelineConfig::default())
    }
}

impl IncidentTimeline {
    pub fn new(cfg: IncidentTimelineConfig) -> Self {
        Self::with_clock(cfg, default_clock())
    }

    pub fn with_clock(cfg: IncidentTimelineConfig, clock: Arc<dyn ReliabilityClock>) -> Self {
        Self {
            cfg: IncidentTimelineConfig {
                max_events: cfg.max_events.clamp(16, 4096),
                coalesce_window: cfg.coalesce_window,
            },
            clock,
            inner: Arc::new(Mutex::new(TimelineInner {
                events: VecDeque::new(),
                total_recorded: 0,
                total_coalesced: 0,
            })),
        }
    }

    /// Records or coalesces an incident event; returns `true` if a new row was emitted (`false` if
    /// coalesced into an active recent incident within `coalesce_window`).
    pub fn record(
        &self,
        incident_key: impl Into<String>,
        subsystem: impl Into<String>,
        severity: IncidentSeverity,
        summary: impl Into<String>,
    ) -> bool {
        let key = incident_key.into();
        let sub = subsystem.into();
        let sum = summary.into();
        let now_ms = self.clock.wall_epoch_ms();
        let window_ms = i64::try_from(self.cfg.coalesce_window.as_millis()).unwrap_or(300_000);

        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.total_recorded += 1;

        if let Some(existing) = g
            .events
            .iter_mut()
            .rev()
            .find(|ev| ev.incident_key == key && ev.severity == severity)
            && now_ms.saturating_sub(existing.last_seen_at_ms) <= window_ms
        {
            existing.occurrences = existing.occurrences.saturating_add(1);
            existing.last_seen_at_ms = now_ms;
            existing.summary = sum;
            g.total_coalesced += 1;
            return false;
        }

        if g.events.len() >= self.cfg.max_events {
            g.events.pop_front();
        }
        g.events.push_back(ReliabilityIncidentEvent {
            incident_key: key,
            subsystem: sub,
            severity,
            summary: sum,
            occurrences: 1,
            first_seen_at_ms: now_ms,
            last_seen_at_ms: now_ms,
        });
        true
    }

    /// Ingests findings and remediations from a [`SystemDiagnosticsBundle`] into the timeline.
    pub fn ingest_diagnostics_bundle(&self, bundle: &SystemDiagnosticsBundle) -> usize {
        let mut newly_emitted = 0usize;
        let sev = match bundle.overall_grade {
            HealthGrade::Healthy => IncidentSeverity::Info,
            HealthGrade::Degraded => IncidentSeverity::Warning,
            HealthGrade::Tripped => IncidentSeverity::Critical,
        };
        for finding in &bundle.findings {
            let key = format!("finding:{:.48}", finding);
            if self.record(key, "diagnostics", sev, finding.clone()) {
                newly_emitted += 1;
            }
        }
        for rem in &bundle.remediations_applied {
            if let Ok(rem_json) = serde_json::to_string(rem)
                && self.record(
                    format!("remediation:{:.48}", rem_json),
                    "self_healing",
                    IncidentSeverity::Info,
                    format!("applied automated remediation: {rem_json}"),
                )
            {
                newly_emitted += 1;
            }
        }
        newly_emitted
    }

    pub fn recent_events(&self, limit: usize) -> Vec<ReliabilityIncidentEvent> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let cap = limit.clamp(1, self.cfg.max_events);
        g.events.iter().rev().take(cap).cloned().collect()
    }

    pub fn counts_by_severity(&self) -> HashMap<String, usize> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut map = HashMap::new();
        for ev in &g.events {
            *map.entry(ev.severity.label().to_owned()).or_insert(0) += 1;
        }
        map
    }

    pub fn totals(&self) -> (u64, u64) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (g.total_recorded, g.total_coalesced)
    }
}

fn escape_prom_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

fn grade_numeric(grade: HealthGrade) -> u8 {
    match grade {
        HealthGrade::Healthy => 0,
        HealthGrade::Degraded => 1,
        HealthGrade::Tripped => 2,
    }
}

fn circuit_state_numeric(state: CircuitState) -> u8 {
    match state {
        CircuitState::Closed => 0,
        CircuitState::HalfOpen => 1,
        CircuitState::Open => 2,
        CircuitState::ForcedOpen => 3,
        CircuitState::Disabled => 4,
    }
}

/// Renders a [`SystemDiagnosticsBundle`] and optional [`MemoryPressureSnapshot`] into standard
/// Prometheus / OpenMetrics text exposition format (`0.0.4`).
pub fn render_openmetrics_exposition(
    bundle: &SystemDiagnosticsBundle,
    memory: Option<&MemoryPressureSnapshot>,
) -> String {
    let mut out = String::with_capacity(4096);

    let _ = writeln!(
        out,
        "# HELP aumn_reliability_health_grade Overall daemon health grade (0=healthy, 1=degraded, 2=tripped)."
    );
    let _ = writeln!(out, "# TYPE aumn_reliability_health_grade gauge");
    let _ = writeln!(
        out,
        "aumn_reliability_health_grade {}",
        grade_numeric(bundle.overall_grade)
    );

    if let Some(mem) = memory {
        let _ = writeln!(
            out,
            "# HELP aumn_memory_effective_rss_bytes Effective Resident Set Size in bytes."
        );
        let _ = writeln!(out, "# TYPE aumn_memory_effective_rss_bytes gauge");
        let _ = writeln!(out, "aumn_memory_effective_rss_bytes {}", mem.effective_rss_bytes);

        let _ = writeln!(
            out,
            "# HELP aumn_memory_shed_events_total Cumulative low-priority tasks shed under memory pressure."
        );
        let _ = writeln!(out, "# TYPE aumn_memory_shed_events_total counter");
        let _ = writeln!(out, "aumn_memory_shed_events_total {}", mem.total_shed_events);
    }

    if let Some(ref sql) = bundle.sqlite_health {
        let _ = writeln!(
            out,
            "# HELP aumn_sqlite_db_bytes Total SQLite main database file size in bytes."
        );
        let _ = writeln!(out, "# TYPE aumn_sqlite_db_bytes gauge");
        let _ = writeln!(out, "aumn_sqlite_db_bytes {}", sql.pragmas.total_db_bytes);

        let _ = writeln!(
            out,
            "# HELP aumn_sqlite_reclaimable_bytes Reclaimable freelist bytes in SQLite main file."
        );
        let _ = writeln!(out, "# TYPE aumn_sqlite_reclaimable_bytes gauge");
        let _ = writeln!(
            out,
            "aumn_sqlite_reclaimable_bytes {}",
            sql.pragmas.reclaimable_bytes
        );

        let _ = writeln!(
            out,
            "# HELP aumn_sqlite_integrity_ok 1 when SQLite integrity check succeeded, 0 otherwise."
        );
        let _ = writeln!(out, "# TYPE aumn_sqlite_integrity_ok gauge");
        let _ = writeln!(
            out,
            "aumn_sqlite_integrity_ok {}",
            u8::from(sql.integrity_ok)
        );

        if let Some(cp) = sql.checkpoint {
            let _ = writeln!(
                out,
                "# HELP aumn_sqlite_wal_uncheckpointed_frames Remaining uncheckpointed frames in WAL."
            );
            let _ = writeln!(out, "# TYPE aumn_sqlite_wal_uncheckpointed_frames gauge");
            let _ = writeln!(
                out,
                "aumn_sqlite_wal_uncheckpointed_frames {}",
                cp.uncheckpointed_frames()
            );
        }
    }

    if let Some(ref q) = bundle.queue_backlog {
        let _ = writeln!(
            out,
            "# HELP aumn_queue_pending_items Pending items across durable SQLite runtime queues."
        );
        let _ = writeln!(out, "# TYPE aumn_queue_pending_items gauge");
        let _ = writeln!(
            out,
            "aumn_queue_pending_items{{queue=\"outbound_deliveries\"}} {}",
            q.pending_outbox_count
        );
        let _ = writeln!(
            out,
            "aumn_queue_pending_items{{queue=\"wakeup_events\"}} {}",
            q.pending_wakeups_count
        );
        let _ = writeln!(
            out,
            "aumn_queue_pending_items{{queue=\"inbound_updates\"}} {}",
            q.pending_inbound_count
        );
    }

    if let Some(ref dlq) = bundle.dead_letters {
        let _ = writeln!(
            out,
            "# HELP aumn_dlq_quarantined_items Active quarantined items in reliability_dead_letters."
        );
        let _ = writeln!(out, "# TYPE aumn_dlq_quarantined_items gauge");
        let _ = writeln!(out, "aumn_dlq_quarantined_items {}", dlq.active_quarantined);
    }

    if !bundle.circuits.is_empty() {
        let _ = writeln!(
            out,
            "# HELP aumn_circuit_breaker_state Circuit state (0=closed, 1=half_open, 2=open, 3=forced_open, 4=disabled)."
        );
        let _ = writeln!(out, "# TYPE aumn_circuit_breaker_state gauge");
        for cb in &bundle.circuits {
            let name = escape_prom_label(&cb.name);
            let _ = writeln!(
                out,
                "aumn_circuit_breaker_state{{breaker=\"{name}\"}} {}",
                circuit_state_numeric(cb.state)
            );
        }
    }

    if !bundle.bulkheads.is_empty() {
        let _ = writeln!(
            out,
            "# HELP aumn_bulkhead_in_flight Active concurrent executions per bulkhead compartment."
        );
        let _ = writeln!(out, "# TYPE aumn_bulkhead_in_flight gauge");
        for bh in &bundle.bulkheads {
            let part = escape_prom_label(&bh.partition);
            let _ = writeln!(
                out,
                "aumn_bulkhead_in_flight{{partition=\"{part}\"}} {}",
                bh.in_flight
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP aumn_watchdog_stalled_tasks Active tasks flagged by HangWatchdog."
    );
    let _ = writeln!(out, "# TYPE aumn_watchdog_stalled_tasks gauge");
    let _ = writeln!(
        out,
        "aumn_watchdog_stalled_tasks{{severity=\"suspected\"}} {}",
        bundle.watchdog.suspected_hangs.len()
    );
    let _ = writeln!(
        out,
        "aumn_watchdog_stalled_tasks{{severity=\"deadlocked\"}} {}",
        bundle.watchdog.confirmed_deadlocks.len()
    );

    out
}

/// Renders a concise, human-readable Markdown operator health report from [`SystemDiagnosticsBundle`].
pub fn render_markdown_health_report(
    bundle: &SystemDiagnosticsBundle,
    memory: Option<&MemoryPressureSnapshot>,
    timeline: Option<&IncidentTimeline>,
) -> String {
    let mut md = String::with_capacity(2048);
    let badge = match bundle.overall_grade {
        HealthGrade::Healthy => "HEALTHY",
        HealthGrade::Degraded => "DEGRADED",
        HealthGrade::Tripped => "TRIPPED",
    };
    let _ = writeln!(md, "## Reliability Posture: **{badge}**\n");

    if let Some(mem) = memory {
        let _ = writeln!(
            md,
            "- **Memory Pressure**: `{:?}` ({:.1} MiB / {:.1} MiB, {:.1}%, shed={})",
            mem.level,
            (mem.effective_rss_bytes as f64) / (1024.0 * 1024.0),
            (mem.max_rss_bytes as f64) / (1024.0 * 1024.0),
            mem.usage_ratio * 100.0,
            mem.total_shed_events
        );
    }

    if let Some(ref sql) = bundle.sqlite_health {
        let _ = writeln!(
            md,
            "- **SQLite Storage**: mode=`{}`, schema=`v{}`, size=`{} KiB`, integrity_ok=`{}`, fk_violations=`{}`",
            sql.pragmas.journal_mode,
            sql.pragmas.user_version,
            sql.pragmas.total_db_bytes / 1024,
            sql.integrity_ok,
            sql.foreign_key_violations.len()
        );
    }

    if let Some(ref q) = bundle.queue_backlog {
        let _ = writeln!(
            md,
            "- **Durable Queues**: outbox_pending=`{}` (leased=`{}`), wakeups_pending=`{}` (processing=`{}`), inbound_pending=`{}`",
            q.pending_outbox_count,
            q.leased_outbox_count,
            q.pending_wakeups_count,
            q.processing_wakeups_count,
            q.pending_inbound_count
        );
    }

    if let Some(ref dlq) = bundle.dead_letters {
        let _ = writeln!(
            md,
            "- **Dead-Letter Quarantine**: active=`{}`, replayed=`{}`, discarded=`{}`",
            dlq.active_quarantined, dlq.total_replayed, dlq.total_discarded
        );
    }

    let _ = writeln!(
        md,
        "- **Watchdog & Subprocesses**: monitored=`{}`, suspected_hangs=`{}`, deadlocks=`{}`, wait_cycles=`{}`, reaped_procs=`{}`",
        bundle.watchdog.active_tasks,
        bundle.watchdog.suspected_hangs.len(),
        bundle.watchdog.confirmed_deadlocks.len(),
        bundle.wait_graph_cycles.len(),
        bundle.reaped_subprocesses.len()
    );

    if !bundle.findings.is_empty() {
        let _ = writeln!(md, "\n### Active Findings");
        for finding in &bundle.findings {
            let _ = writeln!(md, "- {finding}");
        }
    }

    if !bundle.remediations_applied.is_empty() {
        let _ = writeln!(md, "\n### Automated Remediations Applied");
        for rem in &bundle.remediations_applied {
            if let Ok(text) = serde_json::to_string(rem) {
                let _ = writeln!(md, "- `{text}`");
            }
        }
    }

    if let Some(tl) = timeline {
        let recent = tl.recent_events(5);
        if !recent.is_empty() {
            let _ = writeln!(md, "\n### Recent Incident Timeline");
            for ev in recent {
                let _ = writeln!(
                    md,
                    "- `[{}]` **{}** (x{}): {}",
                    ev.severity.label(),
                    ev.subsystem,
                    ev.occurrences,
                    ev.summary
                );
            }
        }
    }

    md
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reliability::{
        ManualClock, MemoryPressureConfig, MemoryPressureGovernor, SelfHealingConfig,
        SelfHealingDiagnosticsEngine,
    };

    #[test]
    fn coalesces_incident_storms_and_exports_openmetrics_and_markdown_reports() {
        let clock = Arc::new(ManualClock::new(1_766_660_000_000));
        let timeline = IncidentTimeline::with_clock(
            IncidentTimelineConfig {
                max_events: 32,
                coalesce_window: Duration::from_secs(60),
            },
            clock.clone(),
        );

        assert!(timeline.record("mcp:github:down", "mcp", IncidentSeverity::Warning, "timeout 1"));
        assert!(!timeline.record("mcp:github:down", "mcp", IncidentSeverity::Warning, "timeout 2"));
        let events = timeline.recent_events(10);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].occurrences, 2);

        let engine = SelfHealingDiagnosticsEngine::with_clock(SelfHealingConfig::default(), clock);
        let _cb = engine.circuits.get_or_create("tavily");
        let _p = engine.bulkheads.try_acquire("foreground_chat").unwrap();
        let bundle = engine.evaluate_and_heal(None).unwrap();
        timeline.ingest_diagnostics_bundle(&bundle);

        let gov = MemoryPressureGovernor::new(MemoryPressureConfig::default());
        gov.set_synthetic_rss_bytes(Some(256 * 1024 * 1024));
        let mem_snap = gov.snapshot();

        let prom = render_openmetrics_exposition(&bundle, Some(&mem_snap));
        assert!(prom.contains("aumn_reliability_health_grade 0"));
        assert!(prom.contains("aumn_circuit_breaker_state{breaker=\"tavily\"} 0"));
        assert!(prom.contains("aumn_bulkhead_in_flight{partition=\"foreground_chat\"} 1"));

        let md = render_markdown_health_report(&bundle, Some(&mem_snap), Some(&timeline));
        assert!(md.contains("Reliability Posture: **HEALTHY**"));
        assert!(md.contains("Recent Incident Timeline"));
    }
}
