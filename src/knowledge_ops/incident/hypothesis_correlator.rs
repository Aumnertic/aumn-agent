//! HolmesGPT-Inspired Multi-Signal Root-Cause Hypothesis Correlator.
//!
//! Triangulates Drain log template anomalies, CUSUM metric change-points,
//! deployment/configuration change events, and upstream/downstream service
//! dependency topology to rank competing root-cause hypotheses and recommend
//! targeted diagnostic runbooks.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::incident::{
    drain_miner::LogTemplateAnomaly,
    timeseries_detector::{ChangeDirection, MetricChangePoint, MetricLeadLagEdge},
};

/// Canonical failure-mode archetype used to route diagnostic runbooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum FailureArchetype {
    MemoryLeakOrOomKill,
    DatabasePoolOrLockContention,
    BadDeploymentRegression,
    UpstreamDependencyTimeout,
    DiskOrFilesystemSaturation,
    AuthOrTlsCertificateFailure,
    TrafficSurgeSaturation,
}

impl FailureArchetype {
    pub fn recommended_runbook_tag(self) -> &'static str {
        match self {
            Self::MemoryLeakOrOomKill => "oom-memory-investigation",
            Self::DatabasePoolOrLockContention => "db-contention-triage",
            Self::BadDeploymentRegression => "deployment-rollback-check",
            Self::UpstreamDependencyTimeout => "upstream-network-triage",
            Self::DiskOrFilesystemSaturation => "disk-pressure-cleanup",
            Self::AuthOrTlsCertificateFailure => "tls-auth-verification",
            Self::TrafficSurgeSaturation => "rate-limit-autoscale-triage",
        }
    }
}

/// Recent deployment, feature-flag flip, or infrastructure change event near the incident window.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangeDeploymentEvent {
    pub event_id: String,
    pub timestamp_epoch_secs: i64,
    pub service_unit: String,
    pub change_summary: String,
    pub version_or_sha: String,
}

/// Directed service dependency topology (`caller -> callee`, meaning `caller` depends on `callee`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServiceDependencyGraph {
    /// `caller_service -> BTreeSet<upstream_dependency_service>`
    dependencies: BTreeMap<String, BTreeSet<String>>,
}

impl ServiceDependencyGraph {
    pub fn new() -> Self {
        Self::default()
    }

    /// Declares that `caller` depends on `callee` (so a failure in `callee` propagates to `caller`).
    pub fn add_dependency(&mut self, caller: impl Into<String>, callee: impl Into<String>) {
        self.dependencies
            .entry(caller.into())
            .or_default()
            .insert(callee.into());
    }

    pub fn dependencies_of(&self, caller: &str) -> Option<&BTreeSet<String>> {
        self.dependencies.get(caller)
    }

    /// Counts how many symptomatic downstream callers transitively depend on `candidate_root`.
    pub fn downstream_blast_count(
        &self,
        candidate_root: &str,
        symptomatic_services: &BTreeSet<String>,
    ) -> usize {
        symptomatic_services
            .iter()
            .filter(|svc| *svc != candidate_root && self.depends_transitively(svc, candidate_root))
            .count()
    }

    pub fn depends_transitively(&self, caller: &str, target_callee: &str) -> bool {
        let mut visited = BTreeSet::new();
        let mut stack = vec![caller];
        while let Some(curr) = stack.pop() {
            if let Some(callees) = self.dependencies.get(curr) {
                for c in callees {
                    if c == target_callee {
                        return true;
                    }
                    if visited.insert(c.as_str()) {
                        stack.push(c.as_str());
                    }
                }
            }
        }
        false
    }
}

/// Ranked root-cause hypothesis backed by multi-modal log, metric, and change evidence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RootCauseHypothesis {
    pub rank: usize,
    pub suspect_service: String,
    pub archetype: FailureArchetype,
    pub posterior_probability: f64,
    pub earliest_signal_epoch_secs: i64,
    pub recommended_runbook_tag: String,
    pub supporting_evidence: Vec<String>,
    pub explained_downstream_services: Vec<String>,
}

/// Multi-signal root-cause hypothesis correlator.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HypothesisCorrelator {
    /// Maximum seconds before symptom onset for a deployment event to receive causal proximity credit.
    pub deployment_lookback_secs: i64,
}

impl HypothesisCorrelator {
    pub fn new(deployment_lookback_secs: i64) -> Self {
        Self {
            deployment_lookback_secs: deployment_lookback_secs.max(60),
        }
    }

    pub fn rank_hypotheses(
        &self,
        topology: &ServiceDependencyGraph,
        log_anomalies: &[LogTemplateAnomaly],
        metric_cps: &[MetricChangePoint],
        lead_lags: &[MetricLeadLagEdge],
        deployments: &[ChangeDeploymentEvent],
    ) -> Vec<RootCauseHypothesis> {
        let lookback = if self.deployment_lookback_secs == 0 {
            1_800
        } else {
            self.deployment_lookback_secs
        };

        let mut symptomatic_services = BTreeSet::new();
        let mut global_earliest = i64::MAX;

        for la in log_anomalies {
            symptomatic_services.insert(la.service_unit.clone());
            global_earliest = global_earliest.min(la.onset_epoch_secs);
        }
        for cp in metric_cps {
            symptomatic_services.insert(cp.service_unit.clone());
            global_earliest = global_earliest.min(cp.onset_epoch_secs);
        }

        if symptomatic_services.is_empty() {
            return Vec::new();
        }

        // Accumulate raw score and evidence bullets per `(service, archetype)` candidate
        let mut raw_scores: BTreeMap<(String, FailureArchetype), (f64, i64, Vec<String>)> =
            BTreeMap::new();

        for la in log_anomalies {
            let archetypes = classify_log_archetypes(&la.template, &la.sample_message);
            for (arch, weight) in archetypes {
                let entry = raw_scores
                    .entry((la.service_unit.clone(), arch))
                    .or_insert_with(|| (0.0, la.onset_epoch_secs, Vec::new()));
                entry.0 += la.anomaly_score * weight;
                entry.1 = entry.1.min(la.onset_epoch_secs);
                entry.2.push(format!(
                    "Log anomaly on `{}` at t={}: `{}`",
                    la.service_unit, la.onset_epoch_secs, la.template
                ));
            }
        }

        for cp in metric_cps {
            let archetypes = classify_metric_archetypes(&cp.metric_name, cp.direction);
            for (arch, weight) in archetypes {
                let entry = raw_scores
                    .entry((cp.service_unit.clone(), arch))
                    .or_insert_with(|| (0.0, cp.onset_epoch_secs, Vec::new()));
                entry.0 += cp.magnitude_z.max(1.5) * weight;
                entry.1 = entry.1.min(cp.onset_epoch_secs);
                entry.2.push(format!(
                    "Metric `{}` on `{}` shifted ({:?}) at t={} ({:.1} -> {:.1})",
                    cp.metric_name,
                    cp.service_unit,
                    cp.direction,
                    cp.onset_epoch_secs,
                    cp.pre_change_mean,
                    cp.post_change_mean
                ));
            }
        }

        // Deployment temporal proximity correlation
        for dep in deployments {
            let delta = global_earliest - dep.timestamp_epoch_secs;
            if (-120..=lookback).contains(&delta) {
                let proximity_factor =
                    1.0 - ((delta.abs() as f64) / (lookback as f64)).clamp(0.0, 0.85);
                let entry = raw_scores
                    .entry((
                        dep.service_unit.clone(),
                        FailureArchetype::BadDeploymentRegression,
                    ))
                    .or_insert_with(|| (0.0, dep.timestamp_epoch_secs, Vec::new()));
                entry.0 += 6.5 * proximity_factor;
                entry.1 = entry.1.min(dep.timestamp_epoch_secs);
                entry.2.push(format!(
                    "Deployment `{}` on `{}` preceded incident onset by {}s: {}",
                    dep.version_or_sha, dep.service_unit, delta, dep.change_summary
                ));
            }
        }

        // Apply topological upstream root-cause bonus & lead-lag temporal precedence bonus
        let mut candidates = Vec::new();
        for ((svc, arch), (mut score, earliest_ts, mut evidence)) in raw_scores {
            let explained_downstream: Vec<String> = symptomatic_services
                .iter()
                .filter(|other| *other != &svc && topology.depends_transitively(other, &svc))
                .cloned()
                .collect();

            if !explained_downstream.is_empty() {
                let topo_mult = 1.0 + 0.32 * (explained_downstream.len() as f64);
                score *= topo_mult;
                evidence.push(format!(
                    "Upstream dependency root for affected caller(s): {}",
                    explained_downstream.join(", ")
                ));
            }

            let lead_count = lead_lags
                .iter()
                .filter(|e| e.leading_service == svc && e.pearson_r_at_lag >= 0.4)
                .count();
            if lead_count > 0 {
                score *= 1.0 + 0.18 * (lead_count as f64);
                evidence.push(format!(
                    "Led {} downstream metric shift(s) with positive lagged correlation",
                    lead_count
                ));
            }

            // Temporal onset precedence bonus: earliest mover gets priority over secondary symptoms
            let lag_after_global = (earliest_ts - global_earliest).max(0) as f64;
            let precedence_decay = (-lag_after_global / 900.0).exp().clamp(0.45, 1.0);
            score *= precedence_decay;

            candidates.push((svc, arch, score, earliest_ts, evidence, explained_downstream));
        }

        candidates.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));

        // Normalize top scores into calibrated posterior probabilities via temperature softmax / normalization
        let total_mass: f64 = candidates.iter().map(|c| c.2.max(0.01)).sum::<f64>();
        candidates
            .into_iter()
            .enumerate()
            .map(|(idx, (svc, arch, score, ts, ev, downstream))| RootCauseHypothesis {
                rank: idx + 1,
                suspect_service: svc,
                archetype: arch,
                posterior_probability: (score / total_mass.max(1e-9)).clamp(0.01, 0.99),
                earliest_signal_epoch_secs: ts,
                recommended_runbook_tag: arch.recommended_runbook_tag().to_string(),
                supporting_evidence: ev,
                explained_downstream_services: downstream,
            })
            .collect()
    }
}

fn classify_log_archetypes(template: &str, sample: &str) -> Vec<(FailureArchetype, f64)> {
    let lower = format!("{template} {sample}").to_ascii_lowercase();
    let mut out = Vec::new();

    if lower.contains("out of memory")
        || lower.contains("oom")
        || lower.contains("status=9/kill")
        || lower.contains("cannot allocate memory")
    {
        out.push((FailureArchetype::MemoryLeakOrOomKill, 1.8));
    }
    if lower.contains("deadlock")
        || lower.contains("pgpool")
        || lower.contains("connection pool")
        || lower.contains("too many clients")
        || lower.contains("lock timeout")
    {
        out.push((FailureArchetype::DatabasePoolOrLockContention, 1.7));
    }
    if lower.contains("no space left")
        || lower.contains("enospc")
        || lower.contains("disk full")
        || lower.contains("read-only file system")
    {
        out.push((FailureArchetype::DiskOrFilesystemSaturation, 1.8));
    }
    if lower.contains("certificate")
        || lower.contains("x509")
        || lower.contains("tls handshake")
        || lower.contains("unauthorized")
    {
        out.push((FailureArchetype::AuthOrTlsCertificateFailure, 1.7));
    }
    if lower.contains("upstream")
        || lower.contains("connection refused")
        || lower.contains("status=502")
        || lower.contains("status=504")
        || lower.contains("timed out")
    {
        out.push((FailureArchetype::UpstreamDependencyTimeout, 1.3));
    }
    if lower.contains("panic") || lower.contains("nullpointer") || lower.contains("undefined") {
        out.push((FailureArchetype::BadDeploymentRegression, 1.5));
    }

    if out.is_empty() {
        out.push((FailureArchetype::UpstreamDependencyTimeout, 0.8));
    }
    out
}

fn classify_metric_archetypes(
    metric_name: &str,
    direction: ChangeDirection,
) -> Vec<(FailureArchetype, f64)> {
    let lower = metric_name.to_ascii_lowercase();
    let mut out = Vec::new();

    if (lower.contains("mem") || lower.contains("rss") || lower.contains("heap"))
        && matches!(
            direction,
            ChangeDirection::StepIncrease | ChangeDirection::MonotonicLeakTrend
        )
    {
        out.push((FailureArchetype::MemoryLeakOrOomKill, 1.6));
    }
    if lower.contains("disk") || lower.contains("inode") || lower.contains("fs_used") {
        out.push((FailureArchetype::DiskOrFilesystemSaturation, 1.7));
    }
    if lower.contains("pool") || lower.contains("db_") || lower.contains("lock") || lower.contains("query") {
        out.push((FailureArchetype::DatabasePoolOrLockContention, 1.5));
    }
    if lower.contains("rps") || lower.contains("qps") || lower.contains("req_rate") {
        if direction == ChangeDirection::StepIncrease {
            out.push((FailureArchetype::TrafficSurgeSaturation, 1.5));
        } else {
            out.push((FailureArchetype::UpstreamDependencyTimeout, 1.1));
        }
    }
    if out.is_empty() {
        out.push((FailureArchetype::UpstreamDependencyTimeout, 0.9));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ops::incident::{
        drain_miner::LogAnomalyKind,
        log_formats::LogSeverity,
    };

    #[test]
    fn ranks_upstream_database_contention_above_downstream_gateway_502_symptoms() {
        let mut topo = ServiceDependencyGraph::new();
        topo.add_dependency("nginx-gateway", "checkout-api");
        topo.add_dependency("checkout-api", "postgres-primary");

        let logs = vec![
            LogTemplateAnomaly {
                cluster_id: 1,
                service_unit: "postgres-primary".into(),
                severity: LogSeverity::Error,
                template: "ERROR deadlock detected waiting for ShareLock on transaction <*>".into(),
                sample_message: "ERROR deadlock detected".into(),
                onset_epoch_secs: 1_000,
                anomaly_score: 6.2,
                kind: LogAnomalyKind::NovelErrorSignature {
                    onset_epoch_secs: 1_000,
                    burst_count: 14,
                },
            },
            LogTemplateAnomaly {
                cluster_id: 2,
                service_unit: "nginx-gateway".into(),
                severity: LogSeverity::Error,
                template: "HTTP POST /api/orders status=502".into(),
                sample_message: "HTTP POST /api/orders status=502".into(),
                onset_epoch_secs: 1_045,
                anomaly_score: 5.8,
                kind: LogAnomalyKind::FrequencyBurstSpike {
                    baseline_mean_per_bucket: 0.1,
                    peak_bucket_count: 40,
                    z_score: 5.8,
                },
            },
        ];

        let correlator = HypothesisCorrelator::new(1_800);
        let ranked = correlator.rank_hypotheses(&topo, &logs, &[], &[], &[]);
        assert!(!ranked.is_empty());
        assert_eq!(ranked[0].suspect_service, "postgres-primary");
        assert_eq!(
            ranked[0].archetype,
            FailureArchetype::DatabasePoolOrLockContention
        );
        assert!(ranked[0].explained_downstream_services.contains(&"nginx-gateway".to_string()));
    }
}
