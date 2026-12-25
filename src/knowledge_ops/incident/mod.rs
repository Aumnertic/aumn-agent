//! HolmesGPT-Inspired DevOps & Server Incident Autopilot.
//!
//! Coordinates autonomous incident investigation end-to-end:
//! 1. Multi-format log normalization (`log_formats`: systemd/journald, nginx, JSON, syslog)
//! 2. Online Drain fixed-depth log template mining & spike/novel-signature detection (`drain_miner`)
//! 3. Seasonal MAD baseline & Page's two-sided CUSUM metric change-point detection (`timeseries_detector`)
//! 4. Topological multi-signal root-cause hypothesis ranking (`hypothesis_correlator`)
//! 5. Declarative diagnostic runbooks with 5-tier blast-radius safety classification & dry-run plans (`runbook_engine`)
//! 6. Chronological timeline reconstruction & blameless 5-Whys postmortem generation (`postmortem`)

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::knowledge_ops::KnowledgeOpsResult;

pub mod drain_miner;
pub mod hypothesis_correlator;
pub mod log_formats;
pub mod postmortem;
pub mod runbook_engine;
pub mod timeseries_detector;

use drain_miner::{DrainMinerConfig, DrainTemplateMiner, LogTemplateAnomaly, LogTemplateCluster};
use hypothesis_correlator::{
    ChangeDeploymentEvent, HypothesisCorrelator, RootCauseHypothesis, ServiceDependencyGraph,
};
use log_formats::parse_server_log_line;
use postmortem::{GeneratedPostmortem, LifecycleTimestamps, PostmortemGenerator};
use runbook_engine::{RunbookDryRunPlan, RunbookEngine, RunbookSafetyPolicy};
use timeseries_detector::{
    MetricChangePoint, MetricLeadLagEdge, MetricSeries, TimeSeriesAnomalyDetector,
    TimeSeriesDetectorConfig,
};

/// Unified configuration for `IncidentAutopilotEngine`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncidentAutopilotConfig {
    pub drain: DrainMinerConfig,
    pub timeseries: TimeSeriesDetectorConfig,
    pub runbook_policy: RunbookSafetyPolicy,
    pub deployment_lookback_secs: i64,
    pub max_metric_lead_lag_secs: i64,
}

impl Default for IncidentAutopilotConfig {
    fn default() -> Self {
        Self {
            drain: DrainMinerConfig::default(),
            timeseries: TimeSeriesDetectorConfig::default(),
            runbook_policy: RunbookSafetyPolicy::default(),
            deployment_lookback_secs: 1_800,
            max_metric_lead_lag_secs: 600,
        }
    }
}

/// Telemetry bundle submitted to `IncidentAutopilotEngine::investigate_incident`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IncidentInvestigationInput {
    pub incident_id: String,
    pub title: String,
    pub severity_label: String,
    pub default_log_service: String,
    pub raw_log_lines: Vec<String>,
    pub metric_streams: Vec<MetricSeries>,
    pub deployments: Vec<ChangeDeploymentEvent>,
    pub topology: ServiceDependencyGraph,
    pub lifecycle: LifecycleTimestamps,
    pub custom_runbook_params: BTreeMap<String, String>,
}

/// Complete investigation dossier produced by `IncidentAutopilotEngine`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncidentInvestigationReport {
    pub incident_id: String,
    pub parsed_log_count: usize,
    pub mined_templates: Vec<LogTemplateCluster>,
    pub log_anomalies: Vec<LogTemplateAnomaly>,
    pub metric_change_points: Vec<MetricChangePoint>,
    pub metric_lead_lags: Vec<MetricLeadLagEdge>,
    pub ranked_hypotheses: Vec<RootCauseHypothesis>,
    pub recommended_dry_run_plan: Option<RunbookDryRunPlan>,
    pub postmortem: GeneratedPostmortem,
}

/// SQLite persistence store archiving incident investigations, dry-run plans, and postmortems.
pub struct IncidentSqliteStore {
    conn: Connection,
}

impl IncidentSqliteStore {
    pub fn open_in_memory() -> KnowledgeOpsResult<Self> {
        let conn = Connection::open_in_memory()?;
        let s = Self { conn };
        s.init_schema()?;
        Ok(s)
    }

    pub fn open_path(path: impl AsRef<Path>) -> KnowledgeOpsResult<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        let s = Self { conn };
        s.init_schema()?;
        Ok(s)
    }

    fn init_schema(&self) -> KnowledgeOpsResult<()> {
        self.conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS autopilot_incidents (
                incident_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                severity_label TEXT NOT NULL,
                top_suspect_service TEXT,
                top_archetype TEXT,
                ttd_secs INTEGER,
                ttr_secs INTEGER,
                report_json TEXT NOT NULL,
                postmortem_markdown TEXT NOT NULL
            );
            ",
        )?;
        Ok(())
    }

    pub fn save_investigation(&self, report: &IncidentInvestigationReport) -> KnowledgeOpsResult<()> {
        let top_svc = report
            .ranked_hypotheses
            .first()
            .map(|h| h.suspect_service.clone());
        let top_arch = report
            .ranked_hypotheses
            .first()
            .map(|h| format!("{:?}", h.archetype));
        let json = serde_json::to_string(report)?;

        self.conn.execute(
            "
            INSERT INTO autopilot_incidents (
                incident_id, title, severity_label, top_suspect_service, top_archetype,
                ttd_secs, ttr_secs, report_json, postmortem_markdown
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ON CONFLICT(incident_id) DO UPDATE SET
                top_suspect_service = excluded.top_suspect_service,
                top_archetype = excluded.top_archetype,
                ttd_secs = excluded.ttd_secs,
                ttr_secs = excluded.ttr_secs,
                report_json = excluded.report_json,
                postmortem_markdown = excluded.postmortem_markdown
            ",
            params![
                report.incident_id,
                report.postmortem.title,
                report.postmortem.severity_label,
                top_svc,
                top_arch,
                report.postmortem.metrics.ttd_secs,
                report.postmortem.metrics.ttr_secs,
                json,
                report.postmortem.markdown,
            ],
        )?;
        Ok(())
    }

    pub fn load_investigation(
        &self,
        incident_id: &str,
    ) -> KnowledgeOpsResult<Option<IncidentInvestigationReport>> {
        let json_opt: Option<String> = self
            .conn
            .query_row(
                "SELECT report_json FROM autopilot_incidents WHERE incident_id = ?1",
                params![incident_id],
                |r| r.get(0),
            )
            .optional()?;
        match json_opt {
            Some(j) => Ok(Some(serde_json::from_str(&j)?)),
            None => Ok(None),
        }
    }
}

/// High-level HolmesGPT-style Incident Autopilot orchestrator.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncidentAutopilotEngine {
    pub config: IncidentAutopilotConfig,
    pub runbook_engine: RunbookEngine,
}

impl Default for IncidentAutopilotEngine {
    fn default() -> Self {
        Self::new(IncidentAutopilotConfig::default())
    }
}

impl IncidentAutopilotEngine {
    pub fn new(config: IncidentAutopilotConfig) -> Self {
        let mut rb_engine = RunbookEngine::new(config.runbook_policy.clone());
        for rb in runbook_engine::builtin_sre_runbooks() {
            rb_engine.register_runbook(rb);
        }
        Self {
            config,
            runbook_engine: rb_engine,
        }
    }

    /// Executes full autonomous triage across raw logs, metric series, deployments, and topology.
    pub fn investigate_incident(
        &self,
        input: &IncidentInvestigationInput,
    ) -> KnowledgeOpsResult<IncidentInvestigationReport> {
        // 1. Parse raw logs & stream through Drain template miner
        let mut miner = DrainTemplateMiner::new(self.config.drain.clone());
        let mut parsed_count = 0usize;
        let default_svc = if input.default_log_service.is_empty() {
            "app"
        } else {
            &input.default_log_service
        };

        for line in &input.raw_log_lines {
            if let Some(rec) = parse_server_log_line(line, default_svc) {
                miner.ingest(&rec);
                parsed_count += 1;
            }
        }

        let mined_templates: Vec<LogTemplateCluster> =
            miner.clusters().into_iter().cloned().collect();
        let log_anomalies = miner.detect_anomalies();

        // 2. Run seasonal MAD + two-sided CUSUM across all metric streams
        let ts_detector = TimeSeriesAnomalyDetector::new(self.config.timeseries.clone());
        let (metric_change_points, metric_lead_lags) = ts_detector.analyze_fleet(
            &input.metric_streams,
            self.config.max_metric_lead_lag_secs,
        );

        // 3. Correlate signals across service dependency graph
        let correlator = HypothesisCorrelator::new(self.config.deployment_lookback_secs);
        let ranked_hypotheses = correlator.rank_hypotheses(
            &input.topology,
            &log_anomalies,
            &metric_change_points,
            &metric_lead_lags,
            &input.deployments,
        );

        // 4. Select & compile blast-radius-audited dry-run runbook plan for top hypothesis
        let mut recommended_dry_run_plan = None;
        if let Some(top) = ranked_hypotheses.first()
            && let Some(rb) = self.runbook_engine.get_by_tag(&top.recommended_runbook_tag)
        {
            let mut params = input.custom_runbook_params.clone();
            params
                .entry("service".to_string())
                .or_insert_with(|| sanitize_service_identifier(&top.suspect_service));
            if let Ok(plan) = self.runbook_engine.compile_dry_run(rb, &params) {
                recommended_dry_run_plan = Some(plan);
            }
        }

        // 5. Reconstruct timeline & generate blameless 5-Whys postmortem
        let postmortem = PostmortemGenerator.generate(
            &input.incident_id,
            &input.title,
            &input.severity_label,
            &input.deployments,
            &metric_change_points,
            &log_anomalies,
            &ranked_hypotheses,
            &input.lifecycle,
        );

        Ok(IncidentInvestigationReport {
            incident_id: input.incident_id.clone(),
            parsed_log_count: parsed_count,
            mined_templates,
            log_anomalies,
            metric_change_points,
            metric_lead_lags,
            ranked_hypotheses,
            recommended_dry_run_plan,
            postmortem,
        })
    }
}

fn sanitize_service_identifier(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .collect();
    if cleaned.is_empty() {
        "service".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use timeseries_detector::MetricPoint;

    #[test]
    fn end_to_end_autopilot_mines_logs_detects_cusum_ranks_root_cause_and_compiles_safe_runbook() {
        let mut raw_logs = Vec::new();
        // 5 minutes steady traffic
        for m in 0..5 {
            let ts = 1_766_700_000 + m * 60;
            for i in 0..4 {
                raw_logs.push(format!(
                    "{} web-1 checkout-api[220]: INFO Completed payment tx_{m}_{i}",
                    ts + i
                ));
            }
        }
        // Minute 6: postgres deadlock burst + nginx 502s
        let err_ts = 1_766_700_000 + 6 * 60;
        for i in 0..6 {
            raw_logs.push(format!(
                "{} db-1 postgresql[901]: ERROR deadlock detected waiting for ShareLock tx={i}",
                err_ts + i
            ));
        }

        let db_pts: Vec<MetricPoint> = (0..12)
            .map(|i| MetricPoint {
                timestamp_epoch_secs: 1_766_700_000 + i * 30,
                value: if i >= 8 { 95.0 } else { 8.0 },
            })
            .collect();
        let db_series = MetricSeries::new("db_lock_wait_ms", "postgresql", db_pts);

        let mut topo = ServiceDependencyGraph::new();
        topo.add_dependency("checkout-api", "postgresql");

        let input = IncidentInvestigationInput {
            incident_id: "INC-900".into(),
            title: "Database Lock Contention Outage".into(),
            severity_label: "SEV-1".into(),
            default_log_service: "checkout-api".into(),
            raw_log_lines: raw_logs,
            metric_streams: vec![db_series],
            deployments: Vec::new(),
            topology: topo,
            lifecycle: LifecycleTimestamps {
                alert_fired_epoch_secs: Some(err_ts + 45),
                responder_engaged_epoch_secs: Some(err_ts + 90),
                mitigation_applied_epoch_secs: Some(err_ts + 240),
                mitigation_summary: Some("Reloaded postgresql pooler".into()),
                service_recovered_epoch_secs: Some(err_ts + 300),
            },
            custom_runbook_params: BTreeMap::new(),
        };

        let mut cfg = IncidentAutopilotConfig::default();
        cfg.timeseries.seasonal_period_secs = 0;
        let engine = IncidentAutopilotEngine::new(cfg);

        let report = engine.investigate_incident(&input).expect("investigate");
        assert!(!report.log_anomalies.is_empty());
        assert!(!report.metric_change_points.is_empty());
        assert_eq!(report.ranked_hypotheses[0].suspect_service, "postgresql");

        let plan = report.recommended_dry_run_plan.as_ref().expect("runbook plan");
        assert!(plan.auto_executable_count >= 2);
        assert_eq!(plan.blocked_violation_count, 0);

        let store = IncidentSqliteStore::open_in_memory().unwrap();
        store.save_investigation(&report).unwrap();
        assert!(store.load_investigation("INC-900").unwrap().is_some());
    }
}
