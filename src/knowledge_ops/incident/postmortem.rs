//! Automated Incident Timeline Reconstructor & Blameless 5-Whys Postmortem Generator.
//!
//! Synthesizes chronological incident timelines across deployments, CUSUM metric
//! shifts, Drain novel error signatures, paging alerts, and operator mitigation
//! actions; computes SRE response metrics (`TTD`, `TTE`, `TTM`, `TTR`, SLO error
//! budget burn); constructs structured 5-Whys root-cause chains; and renders
//! blameless Markdown postmortems with `Prevent` / `Detect` / `Mitigate` action items.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::incident::{
    drain_miner::LogTemplateAnomaly,
    hypothesis_correlator::{ChangeDeploymentEvent, FailureArchetype, RootCauseHypothesis},
    timeseries_detector::MetricChangePoint,
};

/// Milestone classification along an incident lifecycle timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TimelineEventKind {
    PrecursorChangeDeployed,
    LatentMetricDriftOnset,
    FirstErrorLogSignature,
    AlertFired,
    ResponderEngaged,
    MitigationApplied,
    ServiceRecovered,
}

/// Single chronological milestone in a reconstructed incident timeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncidentTimelineEntry {
    pub timestamp_epoch_secs: i64,
    pub kind: TimelineEventKind,
    pub service_unit: String,
    pub summary: String,
}

/// Operational response latency & SLO impact metrics computed from an incident timeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncidentResponseMetrics {
    pub impact_onset_epoch_secs: i64,
    pub alert_detected_epoch_secs: Option<i64>,
    pub responder_engaged_epoch_secs: Option<i64>,
    pub mitigated_epoch_secs: Option<i64>,
    pub resolved_epoch_secs: Option<i64>,
    /// Time-to-Detect in seconds (`alert - onset`).
    pub ttd_secs: Option<i64>,
    /// Time-to-Engage in seconds (`engaged - alert`).
    pub tte_secs: Option<i64>,
    /// Time-to-Mitigate in seconds (`mitigated - onset`).
    pub ttm_secs: Option<i64>,
    /// Time-to-Resolve in seconds (`resolved - onset`).
    pub ttr_secs: Option<i64>,
    /// Percentage of 30-day `99.9%` availability error budget (`43.2 min`) consumed by this outage.
    pub monthly_999_slo_budget_burned_pct: f64,
}

/// Single causal link in a blameless 5-Whys analysis chain.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FiveWhyStep {
    pub depth: u8,
    pub question: String,
    pub answer: String,
    pub supporting_signal: String,
}

/// Action-item category ensuring balanced preventative, detective, and mitigative follow-ups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionCategory {
    Prevent,
    Detect,
    Mitigate,
}

/// Concrete engineering follow-up item generated in a postmortem.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostmortemActionItem {
    pub id: String,
    pub category: ActionCategory,
    pub priority: String,
    pub owner_service: String,
    pub description: String,
}

/// Complete structured SRE postmortem artifact.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneratedPostmortem {
    pub incident_id: String,
    pub title: String,
    pub severity_label: String,
    pub primary_hypothesis: Option<RootCauseHypothesis>,
    pub metrics: IncidentResponseMetrics,
    pub timeline: Vec<IncidentTimelineEntry>,
    pub five_whys: Vec<FiveWhyStep>,
    pub action_items: Vec<PostmortemActionItem>,
    pub markdown: String,
}

/// External operational timestamps supplied by alert/on-call telemetry.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LifecycleTimestamps {
    pub alert_fired_epoch_secs: Option<i64>,
    pub responder_engaged_epoch_secs: Option<i64>,
    pub mitigation_applied_epoch_secs: Option<i64>,
    pub mitigation_summary: Option<String>,
    pub service_recovered_epoch_secs: Option<i64>,
}

/// Automated SRE timeline reconstructor and blameless 5-Whys postmortem synthesizer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PostmortemGenerator;

impl PostmortemGenerator {
    #[allow(clippy::too_many_arguments)]
    pub fn generate(
        &self,
        incident_id: &str,
        title: &str,
        severity_label: &str,
        deployments: &[ChangeDeploymentEvent],
        metric_cps: &[MetricChangePoint],
        log_anomalies: &[LogTemplateAnomaly],
        hypotheses: &[RootCauseHypothesis],
        lifecycle: &LifecycleTimestamps,
    ) -> GeneratedPostmortem {
        let mut timeline = Vec::new();

        for dep in deployments {
            timeline.push(IncidentTimelineEntry {
                timestamp_epoch_secs: dep.timestamp_epoch_secs,
                kind: TimelineEventKind::PrecursorChangeDeployed,
                service_unit: dep.service_unit.clone(),
                summary: format!(
                    "Deployed `{}`: {}",
                    dep.version_or_sha, dep.change_summary
                ),
            });
        }

        for cp in metric_cps {
            timeline.push(IncidentTimelineEntry {
                timestamp_epoch_secs: cp.onset_epoch_secs,
                kind: TimelineEventKind::LatentMetricDriftOnset,
                service_unit: cp.service_unit.clone(),
                summary: format!(
                    "Metric `{}` shifted ({:?}) from {:.2} to {:.2} (CUSUM={:.1})",
                    cp.metric_name,
                    cp.direction,
                    cp.pre_change_mean,
                    cp.post_change_mean,
                    cp.peak_cusum_statistic
                ),
            });
        }

        for la in log_anomalies {
            timeline.push(IncidentTimelineEntry {
                timestamp_epoch_secs: la.onset_epoch_secs,
                kind: TimelineEventKind::FirstErrorLogSignature,
                service_unit: la.service_unit.clone(),
                summary: format!(
                    "Anomalous {:?} log template surged: `{}`",
                    la.severity, la.template
                ),
            });
        }

        let primary = hypotheses.first().cloned();
        let primary_svc = primary
            .as_ref()
            .map(|h| h.suspect_service.clone())
            .unwrap_or_else(|| "platform".to_string());

        if let Some(alert_ts) = lifecycle.alert_fired_epoch_secs {
            timeline.push(IncidentTimelineEntry {
                timestamp_epoch_secs: alert_ts,
                kind: TimelineEventKind::AlertFired,
                service_unit: primary_svc.clone(),
                summary: "Automated paging alert triggered on SLO burn-rate threshold.".to_string(),
            });
        }
        if let Some(eng_ts) = lifecycle.responder_engaged_epoch_secs {
            timeline.push(IncidentTimelineEntry {
                timestamp_epoch_secs: eng_ts,
                kind: TimelineEventKind::ResponderEngaged,
                service_unit: primary_svc.clone(),
                summary: "On-call responder acknowledged page and initiated diagnostic runbook."
                    .to_string(),
            });
        }
        if let Some(mit_ts) = lifecycle.mitigation_applied_epoch_secs {
            timeline.push(IncidentTimelineEntry {
                timestamp_epoch_secs: mit_ts,
                kind: TimelineEventKind::MitigationApplied,
                service_unit: primary_svc.clone(),
                summary: lifecycle
                    .mitigation_summary
                    .clone()
                    .unwrap_or_else(|| "Executed approved mitigation action.".to_string()),
            });
        }
        if let Some(rec_ts) = lifecycle.service_recovered_epoch_secs {
            timeline.push(IncidentTimelineEntry {
                timestamp_epoch_secs: rec_ts,
                kind: TimelineEventKind::ServiceRecovered,
                service_unit: primary_svc.clone(),
                summary: "Error rates and p99 latency returned within normal seasonal baseline."
                    .to_string(),
            });
        }

        timeline.sort_by(|a, b| {
            a.timestamp_epoch_secs
                .cmp(&b.timestamp_epoch_secs)
                .then_with(|| a.kind.cmp(&b.kind))
        });

        let metrics = compute_response_metrics(&timeline, lifecycle);
        let five_whys = build_five_whys_chain(primary.as_ref(), metric_cps, log_anomalies, &metrics);
        let action_items = synthesize_corrective_actions(incident_id, primary.as_ref(), &metrics);
        let markdown = render_postmortem_markdown(
            incident_id,
            title,
            severity_label,
            primary.as_ref(),
            &metrics,
            &timeline,
            &five_whys,
            &action_items,
        );

        GeneratedPostmortem {
            incident_id: incident_id.to_string(),
            title: title.to_string(),
            severity_label: severity_label.to_string(),
            primary_hypothesis: primary,
            metrics,
            timeline,
            five_whys,
            action_items,
            markdown,
        }
    }
}

fn compute_response_metrics(
    timeline: &[IncidentTimelineEntry],
    lifecycle: &LifecycleTimestamps,
) -> IncidentResponseMetrics {
    let onset = timeline
        .iter()
        .filter(|e| {
            matches!(
                e.kind,
                TimelineEventKind::LatentMetricDriftOnset
                    | TimelineEventKind::FirstErrorLogSignature
            )
        })
        .map(|e| e.timestamp_epoch_secs)
        .min()
        .or_else(|| timeline.first().map(|e| e.timestamp_epoch_secs))
        .unwrap_or(0);

    let ttd = lifecycle
        .alert_fired_epoch_secs
        .map(|a| (a - onset).max(0));
    let tte = match (
        lifecycle.alert_fired_epoch_secs,
        lifecycle.responder_engaged_epoch_secs,
    ) {
        (Some(a), Some(e)) => Some((e - a).max(0)),
        _ => None,
    };
    let ttm = lifecycle
        .mitigation_applied_epoch_secs
        .map(|m| (m - onset).max(0));
    let ttr = lifecycle
        .service_recovered_epoch_secs
        .map(|r| (r - onset).max(0));

    let outage_duration_secs = ttr.or(ttm).unwrap_or(300).max(0) as f64;
    // 30-day 99.9% availability budget = 30 * 86,400 * 0.001 = 2,592 seconds (43.2 minutes)
    let budget_burned_pct = ((outage_duration_secs / 2_592.0) * 100.0).clamp(0.0, 999.9);

    IncidentResponseMetrics {
        impact_onset_epoch_secs: onset,
        alert_detected_epoch_secs: lifecycle.alert_fired_epoch_secs,
        responder_engaged_epoch_secs: lifecycle.responder_engaged_epoch_secs,
        mitigated_epoch_secs: lifecycle.mitigation_applied_epoch_secs,
        resolved_epoch_secs: lifecycle.service_recovered_epoch_secs,
        ttd_secs: ttd,
        tte_secs: tte,
        ttm_secs: ttm,
        ttr_secs: ttr,
        monthly_999_slo_budget_burned_pct: budget_burned_pct,
    }
}

fn build_five_whys_chain(
    primary: Option<&RootCauseHypothesis>,
    metric_cps: &[MetricChangePoint],
    log_anomalies: &[LogTemplateAnomaly],
    metrics: &IncidentResponseMetrics,
) -> Vec<FiveWhyStep> {
    let Some(hyp) = primary else {
        return Vec::new();
    };

    let downstream_desc = if hyp.explained_downstream_services.is_empty() {
        format!("service `{}` endpoints", hyp.suspect_service)
    } else {
        format!(
            "downstream service(s) ({})",
            hyp.explained_downstream_services.join(", ")
        )
    };

    let first_ev = hyp
        .supporting_evidence
        .first()
        .cloned()
        .unwrap_or_else(|| "Correlated multi-signal anomaly".to_string());

    let metric_ev = metric_cps
        .first()
        .map(|c| {
            format!(
                "`{}` shifted {:.1} -> {:.1}",
                c.metric_name, c.pre_change_mean, c.post_change_mean
            )
        })
        .unwrap_or_else(|| first_ev.clone());

    let log_ev = log_anomalies
        .first()
        .map(|l| l.template.clone())
        .unwrap_or_else(|| first_ev.clone());

    let (why2_ans, why3_ans, why4_ans, why5_ans) = match hyp.archetype {
        FailureArchetype::DatabasePoolOrLockContention => (
            format!("`{}` saturated connection/lock queues, stalling request workers.", hyp.suspect_service),
            "Unbounded lock wait / pool acquisition timeout permitted cascading queue buildup.".to_string(),
            "Staging load tests did not exercise concurrent lock contention under peak write skew.".to_string(),
            "Automated statement_timeout, lock_timeout, and circuit-breaker admission limits were not enforced in service defaults.".to_string(),
        ),
        FailureArchetype::MemoryLeakOrOomKill => (
            format!("`{}` exceeded resident memory limits and triggered Linux OOM termination.", hyp.suspect_service),
            "Unbounded in-memory allocation growth accumulated without backpressure eviction.".to_string(),
            "Pre-exhaustion memory slope alerts were absent prior to hard cgroup OOM kill.".to_string(),
            "Continuous soak testing and bounded memory admission quotas were not gated in CI/release checks.".to_string(),
        ),
        FailureArchetype::BadDeploymentRegression => (
            format!("Release deployed to `{}` introduced a runtime regression immediately preceding error surge.", hyp.suspect_service),
            "Canary rollout promoted full traffic before automated error-signature comparison completed.".to_string(),
            "Pre-production synthetic checks lacked coverage for the failing production request path.".to_string(),
            "Automated canary rollback gates on novel Drain error signatures were not wired into the deployment pipeline.".to_string(),
        ),
        _ => (
            format!("`{}` experienced `{:?}` degradation.", hyp.suspect_service, hyp.archetype),
            "Retry amplification without jitter/circuit-breaking compounded upstream saturation.".to_string(),
            "Early saturation drift occurred before static threshold paging fired.".to_string(),
            "Automated CUSUM change-point alerting and graceful degradation shedding were not active.".to_string(),
        ),
    };

    vec![
        FiveWhyStep {
            depth: 1,
            question: format!("Why did callers experience elevated errors or latency on {downstream_desc}?"),
            answer: format!(
                "Upstream dependency `{}` degraded due to `{:?}` (posterior confidence {:.0}%).",
                hyp.suspect_service,
                hyp.archetype,
                hyp.posterior_probability * 100.0
            ),
            supporting_signal: first_ev,
        },
        FiveWhyStep {
            depth: 2,
            question: format!("Why did `{}` degrade at t={}?", hyp.suspect_service, hyp.earliest_signal_epoch_secs),
            answer: why2_ans,
            supporting_signal: log_ev,
        },
        FiveWhyStep {
            depth: 3,
            question: "Why did local resource degradation cascade instead of failing fast?".to_string(),
            answer: why3_ans,
            supporting_signal: metric_ev,
        },
        FiveWhyStep {
            depth: 4,
            question: "Why was the condition not prevented or caught before user-visible SLO burn?".to_string(),
            answer: why4_ans,
            supporting_signal: format!("TTD: {:?}s", metrics.ttd_secs.unwrap_or(0)),
        },
        FiveWhyStep {
            depth: 5,
            question: "What systemic architecture or release guardrail gap allowed this class of failure?".to_string(),
            answer: why5_ans,
            supporting_signal: format!(
                "Burned {:.1}% of 30-day 99.9% SLO error budget",
                metrics.monthly_999_slo_budget_burned_pct
            ),
        },
    ]
}

fn synthesize_corrective_actions(
    incident_id: &str,
    primary: Option<&RootCauseHypothesis>,
    metrics: &IncidentResponseMetrics,
) -> Vec<PostmortemActionItem> {
    let svc = primary
        .map(|h| h.suspect_service.clone())
        .unwrap_or_else(|| "core-platform".to_string());
    let arch = primary.map(|h| h.archetype);

    let prevent_desc = match arch {
        Some(FailureArchetype::DatabasePoolOrLockContention) => {
            "Enforce bounded `lock_timeout`, `statement_timeout`, and pool queue-depth shedding."
        }
        Some(FailureArchetype::MemoryLeakOrOomKill) => {
            "Cap in-memory cache/buffer capacity and add soak-test RSS regression gate in CI."
        }
        Some(FailureArchetype::BadDeploymentRegression) => {
            "Gate progressive canary promotion on zero novel Drain error templates over 10-minute bake."
        }
        _ => "Add adaptive concurrency limits and decorrelated-jitter circuit breakers on upstream calls.",
    };

    let detect_desc = if metrics.ttd_secs.unwrap_or(300) > 180 {
        "Replace static threshold alert with CUSUM sequential change-point + novel error-template trigger to cut TTD below 120s."
    } else {
        "Add saturation-ETA forecast alert to page on-call 30 minutes prior to hard resource ceiling."
    };

    let rb_tag = primary
        .map(|h| h.recommended_runbook_tag.as_str())
        .unwrap_or("standard-triage");

    vec![
        PostmortemActionItem {
            id: format!("{incident_id}-ACT-1"),
            category: ActionCategory::Prevent,
            priority: "P1".to_string(),
            owner_service: svc.clone(),
            description: prevent_desc.to_string(),
        },
        PostmortemActionItem {
            id: format!("{incident_id}-ACT-2"),
            category: ActionCategory::Detect,
            priority: "P1".to_string(),
            owner_service: svc.clone(),
            description: detect_desc.to_string(),
        },
        PostmortemActionItem {
            id: format!("{incident_id}-ACT-3"),
            category: ActionCategory::Mitigate,
            priority: "P2".to_string(),
            owner_service: svc,
            description: format!(
                "Pre-stage automated read-only diagnostic bundle for runbook `{rb_tag}` on alert firing."
            ),
        },
    ]
}

#[allow(clippy::too_many_arguments)]
fn render_postmortem_markdown(
    incident_id: &str,
    title: &str,
    severity: &str,
    primary: Option<&RootCauseHypothesis>,
    metrics: &IncidentResponseMetrics,
    timeline: &[IncidentTimelineEntry],
    five_whys: &[FiveWhyStep],
    actions: &[PostmortemActionItem],
) -> String {
    let mut md = String::with_capacity(3072);
    let _ = writeln!(md, "# Blameless Incident Postmortem — {incident_id}: {title}");
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "**Severity:** {severity} | **30-Day 99.9% SLO Budget Burned:** {:.1}%",
        metrics.monthly_999_slo_budget_burned_pct
    );
    let _ = writeln!(
        md,
        "**TTD:** {}s | **TTE:** {}s | **TTM:** {}s | **TTR:** {}s",
        metrics.ttd_secs.unwrap_or(0),
        metrics.tte_secs.unwrap_or(0),
        metrics.ttm_secs.unwrap_or(0),
        metrics.ttr_secs.unwrap_or(0),
    );
    let _ = writeln!(md);

    if let Some(h) = primary {
        let _ = writeln!(md, "## Root Cause Summary");
        let _ = writeln!(
            md,
            "Primary suspect `{}` exhibited `{:?}` (posterior probability {:.0}%), impacting {}.",
            h.suspect_service,
            h.archetype,
            h.posterior_probability * 100.0,
            if h.explained_downstream_services.is_empty() {
                "direct callers".to_string()
            } else {
                h.explained_downstream_services.join(", ")
            }
        );
        let _ = writeln!(md);
    }

    let _ = writeln!(md, "## Reconstructed Chronological Timeline");
    for item in timeline {
        let _ = writeln!(
            md,
            "- `t={}` [**{:?}**] (`{}`): {}",
            item.timestamp_epoch_secs, item.kind, item.service_unit, item.summary
        );
    }
    let _ = writeln!(md);

    if !five_whys.is_empty() {
        let _ = writeln!(md, "## Blameless 5-Whys Causal Analysis");
        for step in five_whys {
            let _ = writeln!(md, "{}. **{}**", step.depth, step.question);
            let _ = writeln!(
                md,
                "   - *Finding:* {} *(Signal: {})*",
                step.answer, step.supporting_signal
            );
        }
        let _ = writeln!(md);
    }

    let _ = writeln!(md, "## Corrective Action Items (Prevent / Detect / Mitigate)");
    let _ = writeln!(md, "| ID | Category | Priority | Owner | Action |");
    let _ = writeln!(md, "| :--- | :--- | :--- | :--- | :--- |");
    for act in actions {
        let _ = writeln!(
            md,
            "| {} | {:?} | {} | `{}` | {} |",
            act.id, act.category, act.priority, act.owner_service, act.description
        );
    }

    md
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_ttd_ttm_ttr_slo_burn_and_renders_5_whys_postmortem() {
        let hyp = RootCauseHypothesis {
            rank: 1,
            suspect_service: "postgres-primary".into(),
            archetype: FailureArchetype::DatabasePoolOrLockContention,
            posterior_probability: 0.88,
            earliest_signal_epoch_secs: 1_000,
            recommended_runbook_tag: "db-contention-triage".into(),
            supporting_evidence: vec!["Deadlock burst on orders table".into()],
            explained_downstream_services: vec!["checkout-api".into()],
        };
        let lifecycle = LifecycleTimestamps {
            alert_fired_epoch_secs: Some(1_120),
            responder_engaged_epoch_secs: Some(1_180),
            mitigation_applied_epoch_secs: Some(1_420),
            mitigation_summary: Some("Cancelled stuck batch migration PID and reloaded pgbouncer.".into()),
            service_recovered_epoch_secs: Some(1_600),
        };

        let generator = PostmortemGenerator;
        let pm = generator.generate(
            "INC-2026-042",
            "Checkout API Elevated 502s via DB Lock Contention",
            "SEV-2",
            &[],
            &[],
            &[],
            &[hyp],
            &lifecycle,
        );

        // No metric/log entries passed, so onset falls back to earliest timeline item (alert=1120) or we check timeline ordering
        assert_eq!(pm.five_whys.len(), 5);
        assert_eq!(pm.action_items.len(), 3);
        assert!(pm.markdown.contains("## Blameless 5-Whys Causal Analysis"));
        assert!(pm.markdown.contains("INC-2026-042-ACT-1"));
    }
}
