//! SQLite WAL health monitor, adaptive checkpoint escalation (`PASSIVE` -> `RESTART` -> `TRUNCATE`),
//! quick/full B-tree & FTS integrity verification, foreign-key audit, freelist fragmentation
//! analyzer, and periodic `PRAGMA optimize` maintenance runner.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::{HealthGrade, ReliabilityClock, default_clock};

/// SQLite `PRAGMA wal_checkpoint(...)` execution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WalCheckpointMode {
    /// Non-blocking checkpoint; checkpoints frames not pinned by active readers.
    Passive,
    /// Waits for current writers and checkpoints up to latest frame without resetting WAL file.
    Full,
    /// Checkpoints all frames and waits for readers so the next writer restarts WAL from frame 0.
    Restart,
    /// Checkpoints all frames and truncates the `-wal` file on disk to 0 bytes.
    Truncate,
}

impl WalCheckpointMode {
    pub fn pragma_keyword(self) -> &'static str {
        match self {
            Self::Passive => "PASSIVE",
            Self::Full => "FULL",
            Self::Restart => "RESTART",
            Self::Truncate => "TRUNCATE",
        }
    }
}

/// Raw result returned by SQLite `PRAGMA wal_checkpoint(<MODE>)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalCheckpointStats {
    pub mode: WalCheckpointMode,
    /// Non-zero (`1`) when checkpoint could not complete because of concurrent readers/writers.
    pub busy: i64,
    /// Total modified pages present in the WAL file (`-1` if database is not in WAL mode).
    pub log_frames: i64,
    /// Number of WAL frames successfully backfilled into the main database file.
    pub checkpointed_frames: i64,
    pub duration_ms: u64,
}

impl WalCheckpointStats {
    pub fn uncheckpointed_frames(&self) -> i64 {
        if self.log_frames < 0 || self.checkpointed_frames < 0 {
            return 0;
        }
        (self.log_frames - self.checkpointed_frames).max(0)
    }

    pub fn is_fully_checkpointed(&self) -> bool {
        self.busy == 0 && self.log_frames >= 0 && self.checkpointed_frames >= self.log_frames
    }
}

/// Threshold policy driving adaptive WAL checkpoint escalation and fragmentation alerts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalHealthThresholds {
    /// WAL frame count above which a passive checkpoint should run automatically.
    pub passive_checkpoint_frames: i64,
    /// WAL frame count above which `TRUNCATE` escalation is triggered to bound disk usage.
    pub truncate_checkpoint_frames: i64,
    /// Consecutive busy/starved passive checkpoints before escalating to `RESTART` / `TRUNCATE`.
    pub max_starved_checkpoints: u32,
    /// Freelist page ratio (`freelist_count / page_count`) above which fragmentation is flagged.
    pub fragmentation_warn_ratio: f64,
    /// Minimum free pages before fragmentation ratio warning activates.
    pub min_freelist_pages_for_warn: i64,
    /// Maximum errors returned by `PRAGMA quick_check(N)` / `PRAGMA integrity_check(N)`.
    pub max_integrity_messages: u32,
    /// Minimum interval between `PRAGMA optimize` executions.
    pub optimize_interval: Duration,
}

impl Default for WalHealthThresholds {
    fn default() -> Self {
        Self {
            passive_checkpoint_frames: 1_000,
            truncate_checkpoint_frames: 4_096,
            max_starved_checkpoints: 4,
            fragmentation_warn_ratio: 0.25,
            min_freelist_pages_for_warn: 256,
            max_integrity_messages: 16,
            optimize_interval: Duration::from_secs(3600),
        }
    }
}

impl WalHealthThresholds {
    pub fn sanitized(&self) -> Self {
        let passive = self.passive_checkpoint_frames.max(32);
        let trunc = self.truncate_checkpoint_frames.max(passive);
        Self {
            passive_checkpoint_frames: passive,
            truncate_checkpoint_frames: trunc,
            max_starved_checkpoints: self.max_starved_checkpoints.clamp(1, 64),
            fragmentation_warn_ratio: self.fragmentation_warn_ratio.clamp(0.05, 0.95),
            min_freelist_pages_for_warn: self.min_freelist_pages_for_warn.max(16),
            max_integrity_messages: self.max_integrity_messages.clamp(1, 100),
            optimize_interval: self.optimize_interval.max(Duration::from_secs(30)),
        }
    }
}

/// Core storage & PRAGMA posture read from a SQLite connection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlitePragmaReport {
    pub journal_mode: String,
    pub synchronous_level: i64,
    pub foreign_keys_enabled: bool,
    pub busy_timeout_ms: i64,
    pub user_version: i64,
    pub page_size: i64,
    pub page_count: i64,
    pub freelist_count: i64,
    pub total_db_bytes: u64,
    pub reclaimable_bytes: u64,
    pub fragmentation_ratio: f64,
}

/// Single foreign-key violation row emitted by `PRAGMA foreign_key_check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignKeyViolation {
    pub table: String,
    pub rowid: Option<i64>,
    pub parent_table: String,
    pub fkid: i64,
}

/// Integrity verification depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrityScanDepth {
    /// Skips B-tree scan (PRAGMA & WAL inspection only).
    MetadataOnly,
    /// Runs `PRAGMA quick_check(N)` (verifies page structure and cell ordering; skips index cross-check).
    QuickCheck,
    /// Runs full `PRAGMA integrity_check(N)` + `PRAGMA foreign_key_check`.
    FullCheck,
}

/// Complete SQLite & WAL health diagnostic report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqliteHealthReport {
    pub grade: HealthGrade,
    pub pragmas: SqlitePragmaReport,
    pub checkpoint: Option<WalCheckpointStats>,
    pub integrity_depth: IntegrityScanDepth,
    pub integrity_ok: bool,
    pub integrity_messages: Vec<String>,
    pub foreign_key_violations: Vec<ForeignKeyViolation>,
    pub starvation_streak: u32,
    pub optimize_executed: bool,
    pub recommendations: Vec<String>,
    pub inspected_at_ms: i64,
}

#[derive(Debug, Default)]
struct SupervisorState {
    starvation_streak: u32,
    total_checkpoints: u64,
    total_truncates: u64,
    total_busy_checkpoints: u64,
    last_optimize_mono_ms: Option<u64>,
    last_known_wal_frames: i64,
}

/// Snapshot of [`SqliteWalSupervisor`] cumulative operational counters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalSupervisorMetrics {
    pub starvation_streak: u32,
    pub total_checkpoints: u64,
    pub total_truncates: u64,
    pub total_busy_checkpoints: u64,
    pub last_known_wal_frames: i64,
}

/// Stateful SQLite WAL & database health supervisor tracking reader-starvation streaks,
/// adaptive checkpoint escalation, `PRAGMA optimize` cadence, and integrity audits.
#[derive(Clone, Debug)]
pub struct SqliteWalSupervisor {
    thresholds: WalHealthThresholds,
    clock: Arc<dyn ReliabilityClock>,
    state: Arc<Mutex<SupervisorState>>,
}

impl Default for SqliteWalSupervisor {
    fn default() -> Self {
        Self::new(WalHealthThresholds::default())
    }
}

impl SqliteWalSupervisor {
    pub fn new(thresholds: WalHealthThresholds) -> Self {
        Self::with_clock(thresholds, default_clock())
    }

    pub fn with_clock(
        thresholds: WalHealthThresholds,
        clock: Arc<dyn ReliabilityClock>,
    ) -> Self {
        Self {
            thresholds: thresholds.sanitized(),
            clock,
            state: Arc::new(Mutex::new(SupervisorState::default())),
        }
    }

    pub fn thresholds(&self) -> &WalHealthThresholds {
        &self.thresholds
    }

    pub fn metrics(&self) -> WalSupervisorMetrics {
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        WalSupervisorMetrics {
            starvation_streak: g.starvation_streak,
            total_checkpoints: g.total_checkpoints,
            total_truncates: g.total_truncates,
            total_busy_checkpoints: g.total_busy_checkpoints,
            last_known_wal_frames: g.last_known_wal_frames,
        }
    }

    /// Reads current SQLite PRAGMA configuration, page counts, and freelist fragmentation metrics.
    pub fn inspect_pragmas(&self, conn: &Connection) -> Result<SqlitePragmaReport> {
        let journal_mode: String = conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap_or_else(|_| "unknown".into());
        let synchronous_level: i64 = conn
            .pragma_query_value(None, "synchronous", |r| r.get(0))
            .unwrap_or(-1);
        let fk_raw: i64 = conn
            .pragma_query_value(None, "foreign_keys", |r| r.get(0))
            .unwrap_or(0);
        let busy_timeout_ms: i64 = conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap_or(0);
        let user_version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap_or(0);
        let page_size: i64 = conn
            .pragma_query_value(None, "page_size", |r| r.get(0))
            .unwrap_or(4096)
            .max(512);
        let page_count: i64 = conn
            .pragma_query_value(None, "page_count", |r| r.get(0))
            .unwrap_or(0)
            .max(0);
        let freelist_count: i64 = conn
            .pragma_query_value(None, "freelist_count", |r| r.get(0))
            .unwrap_or(0)
            .max(0);

        let ps = page_size as u64;
        let total_db_bytes = (page_count as u64).saturating_mul(ps);
        let reclaimable_bytes = (freelist_count as u64).saturating_mul(ps);
        let fragmentation_ratio = if page_count > 0 {
            (freelist_count as f64) / (page_count as f64)
        } else {
            0.0
        };

        Ok(SqlitePragmaReport {
            journal_mode: journal_mode.to_ascii_lowercase(),
            synchronous_level,
            foreign_keys_enabled: fk_raw != 0,
            busy_timeout_ms,
            user_version,
            page_size,
            page_count,
            freelist_count,
            total_db_bytes,
            reclaimable_bytes,
            fragmentation_ratio,
        })
    }

    /// Runs an explicit `PRAGMA wal_checkpoint(<mode>)` and updates supervisor telemetry.
    pub fn run_checkpoint(
        &self,
        conn: &Connection,
        mode: WalCheckpointMode,
    ) -> Result<WalCheckpointStats> {
        let start_ms = self.clock.monotonic_ms();
        let sql = format!("PRAGMA wal_checkpoint({});", mode.pragma_keyword());
        let (busy, log_frames, checkpointed_frames): (i64, i64, i64) = conn
            .query_row(&sql, [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .with_context(|| format!("failed executing `{sql}`"))?;
        let duration_ms = self.clock.monotonic_ms().saturating_sub(start_ms);

        let stats = WalCheckpointStats {
            mode,
            busy,
            log_frames,
            checkpointed_frames,
            duration_ms,
        };

        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.total_checkpoints += 1;
        if mode == WalCheckpointMode::Truncate && stats.is_fully_checkpointed() {
            g.total_truncates += 1;
        }
        g.last_known_wal_frames = if mode == WalCheckpointMode::Truncate && stats.is_fully_checkpointed() {
            0
        } else {
            stats.uncheckpointed_frames()
        };
        if stats.busy != 0 || stats.uncheckpointed_frames() > 0 {
            g.total_busy_checkpoints += 1;
            g.starvation_streak = g.starvation_streak.saturating_add(1);
        } else {
            g.starvation_streak = 0;
        }
        Ok(stats)
    }

    /// Performs an adaptive WAL maintenance checkpoint:
    /// 1. Executes a non-blocking `PASSIVE` probe/checkpoint first.
    /// 2. Escalates to `TRUNCATE` (or `RESTART` if `allow_blocking_truncate` is `false`) when
    ///    total WAL frames exceed `truncate_checkpoint_frames` or reader starvation has persisted
    ///    for `>= max_starved_checkpoints` cycles.
    pub fn adaptive_checkpoint(
        &self,
        conn: &Connection,
        allow_blocking_truncate: bool,
    ) -> Result<WalCheckpointStats> {
        let passive = self.run_checkpoint(conn, WalCheckpointMode::Passive)?;
        if passive.log_frames < 0 {
            // In-memory or non-WAL journal mode: nothing further to escalate.
            return Ok(passive);
        }

        let streak = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .starvation_streak;

        let needs_truncate = passive.log_frames >= self.thresholds.truncate_checkpoint_frames
            || (streak >= self.thresholds.max_starved_checkpoints
                && passive.log_frames >= self.thresholds.passive_checkpoint_frames);

        if needs_truncate {
            let escalated_mode = if allow_blocking_truncate {
                WalCheckpointMode::Truncate
            } else {
                WalCheckpointMode::Full
            };
            return self.run_checkpoint(conn, escalated_mode);
        }

        Ok(passive)
    }

    /// Runs `PRAGMA quick_check(N)` or `PRAGMA integrity_check(N)` and returns `(is_ok, messages)`.
    pub fn verify_integrity(
        &self,
        conn: &Connection,
        full: bool,
    ) -> Result<(bool, Vec<String>)> {
        let max_msgs = self.thresholds.max_integrity_messages;
        let pragma = if full { "integrity_check" } else { "quick_check" };
        let sql = format!("PRAGMA {pragma}({max_msgs});");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut messages = Vec::new();
        for item in rows {
            messages.push(item?);
        }
        let ok = messages.len() == 1 && messages[0].eq_ignore_ascii_case("ok");
        if ok {
            Ok((true, Vec::new()))
        } else {
            Ok((false, messages))
        }
    }

    /// Audits referential integrity across all tables via `PRAGMA foreign_key_check`.
    pub fn verify_foreign_keys(&self, conn: &Connection) -> Result<Vec<ForeignKeyViolation>> {
        let mut stmt = conn.prepare("PRAGMA foreign_key_check;")?;
        let rows = stmt.query_map([], |row| {
            Ok(ForeignKeyViolation {
                table: row.get(0)?,
                rowid: row.get(1)?,
                parent_table: row.get(2)?,
                fkid: row.get(3)?,
            })
        })?;
        let mut violations = Vec::with_capacity(8);
        for row in rows {
            violations.push(row?);
            if violations.len() >= self.thresholds.max_integrity_messages as usize {
                break;
            }
        }
        Ok(violations)
    }

    /// Runs `PRAGMA optimize` when `optimize_interval` has elapsed since the previous run.
    pub fn maybe_optimize(&self, conn: &Connection) -> Result<bool> {
        let now_ms = self.clock.monotonic_ms();
        let interval_ms = u64::try_from(self.thresholds.optimize_interval.as_millis())
            .unwrap_or(3_600_000);
        {
            let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(last) = g.last_optimize_mono_ms
                && now_ms.saturating_sub(last) < interval_ms
            {
                return Ok(false);
            }
        }
        conn.execute_batch("PRAGMA optimize;")?;
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.last_optimize_mono_ms = Some(now_ms);
        Ok(true)
    }

    /// Executes a comprehensive health audit combining PRAGMA posture, optional adaptive WAL
    /// checkpoint, configurable B-tree/FTS integrity check, foreign-key verification, and
    /// `PRAGMA optimize`.
    pub fn run_maintenance_audit(
        &self,
        conn: &Connection,
        depth: IntegrityScanDepth,
        checkpoint: bool,
        allow_blocking_truncate: bool,
    ) -> Result<SqliteHealthReport> {
        let pragmas = self.inspect_pragmas(conn)?;
        let mut recommendations = Vec::new();
        let mut grade = HealthGrade::Healthy;

        if pragmas.journal_mode != "wal" && pragmas.journal_mode != "memory" {
            grade = grade.max(HealthGrade::Degraded);
            recommendations.push(format!(
                "journal_mode is `{}`; enable `PRAGMA journal_mode = WAL` for concurrent reader/writer safety",
                pragmas.journal_mode
            ));
        }
        if !pragmas.foreign_keys_enabled {
            grade = grade.max(HealthGrade::Degraded);
            recommendations.push("PRAGMA foreign_keys is OFF; enable referential integrity enforcement".into());
        }
        if pragmas.busy_timeout_ms < 1_000 && pragmas.journal_mode != "memory" {
            recommendations.push(format!(
                "busy_timeout is {}ms; recommend >= 5000ms under multi-worker load",
                pragmas.busy_timeout_ms
            ));
        }
        if pragmas.freelist_count >= self.thresholds.min_freelist_pages_for_warn
            && pragmas.fragmentation_ratio >= self.thresholds.fragmentation_warn_ratio
        {
            recommendations.push(format!(
                "freelist fragmentation is {:.1}% ({} KiB reclaimable); schedule maintenance VACUUM during quiet window",
                pragmas.fragmentation_ratio * 100.0,
                pragmas.reclaimable_bytes / 1024
            ));
        }

        let checkpoint_stats = if checkpoint && pragmas.journal_mode == "wal" {
            let stats = self.adaptive_checkpoint(conn, allow_blocking_truncate)?;
            if stats.uncheckpointed_frames() >= self.thresholds.truncate_checkpoint_frames {
                grade = grade.max(HealthGrade::Degraded);
                recommendations.push(format!(
                    "WAL retains {} uncheckpointed frames (busy={}); check for leaked long-lived read transactions",
                    stats.uncheckpointed_frames(),
                    stats.busy
                ));
            }
            Some(stats)
        } else {
            None
        };

        let (integrity_ok, integrity_messages, fk_violations) = match depth {
            IntegrityScanDepth::MetadataOnly => (true, Vec::new(), Vec::new()),
            IntegrityScanDepth::QuickCheck => {
                let (ok, msgs) = self.verify_integrity(conn, false)?;
                (ok, msgs, Vec::new())
            }
            IntegrityScanDepth::FullCheck => {
                let (ok, msgs) = self.verify_integrity(conn, true)?;
                let fks = self.verify_foreign_keys(conn)?;
                (ok, msgs, fks)
            }
        };

        if !integrity_ok {
            grade = HealthGrade::Tripped;
            recommendations.push("SQLite B-tree/index integrity check failed; quarantine database and restore/rebuild".into());
        }
        if !fk_violations.is_empty() {
            grade = grade.max(HealthGrade::Degraded);
            recommendations.push(format!(
                "detected {} foreign-key constraint violation(s)",
                fk_violations.len()
            ));
        }

        let optimize_executed = if integrity_ok {
            self.maybe_optimize(conn).unwrap_or(false)
        } else {
            false
        };

        let starvation_streak = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .starvation_streak;
        if starvation_streak >= self.thresholds.max_starved_checkpoints {
            grade = grade.max(HealthGrade::Degraded);
        }

        Ok(SqliteHealthReport {
            grade,
            pragmas,
            checkpoint: checkpoint_stats,
            integrity_depth: depth,
            integrity_ok,
            integrity_messages,
            foreign_key_violations: fk_violations,
            starvation_streak,
            optimize_executed,
            recommendations,
            inspected_at_ms: self.clock.wall_epoch_ms(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reliability::ManualClock;

    #[test]
    fn adaptive_wal_checkpoint_truncates_file_backed_db_and_audits_integrity_and_fks() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db_path = tmp.path().join("wal_test.db");
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE parent (id INTEGER PRIMARY KEY);
             CREATE TABLE child (id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL REFERENCES parent(id));
             INSERT INTO parent (id) VALUES (1);
             INSERT INTO child (id, parent_id) VALUES (10, 1);",
        )?;
        for i in 2..=80 {
            conn.execute("INSERT INTO parent (id) VALUES (?1)", [i])?;
        }

        let clock = Arc::new(ManualClock::new(1_766_660_000_000));
        let sup = SqliteWalSupervisor::with_clock(
            WalHealthThresholds {
                passive_checkpoint_frames: 2,
                truncate_checkpoint_frames: 2,
                optimize_interval: Duration::from_secs(60),
                ..WalHealthThresholds::default()
            },
            clock.clone(),
        );

        let report = sup.run_maintenance_audit(
            &conn,
            IntegrityScanDepth::FullCheck,
            true,
            true,
        )?;
        assert_eq!(report.grade, HealthGrade::Healthy);
        assert!(report.integrity_ok);
        assert!(report.foreign_key_violations.is_empty());
        assert!(report.optimize_executed);
        let cp = report.checkpoint.expect("checkpoint stats");
        assert_eq!(cp.mode, WalCheckpointMode::Truncate);
        assert!(cp.is_fully_checkpointed());
        assert_eq!(sup.metrics().total_truncates, 1);

        // Second immediate audit skips `PRAGMA optimize` until `optimize_interval` elapses.
        let second = sup.run_maintenance_audit(&conn, IntegrityScanDepth::QuickCheck, false, false)?;
        assert!(!second.optimize_executed);
        clock.advance(Duration::from_secs(65));
        let third = sup.run_maintenance_audit(&conn, IntegrityScanDepth::QuickCheck, false, false)?;
        assert!(third.optimize_executed);

        // Inject an orphaned FK row while foreign_keys = OFF and verify FullCheck catches it!
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO child (id, parent_id) VALUES (99, 9999);
             PRAGMA foreign_keys = ON;",
        )?;
        let degraded = sup.run_maintenance_audit(&conn, IntegrityScanDepth::FullCheck, false, false)?;
        assert_eq!(degraded.grade, HealthGrade::Degraded);
        assert_eq!(degraded.foreign_key_violations.len(), 1);
        assert_eq!(degraded.foreign_key_violations[0].table, "child");
        Ok(())
    }
}
