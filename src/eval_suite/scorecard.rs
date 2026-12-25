use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::eval_suite::elo_bradley_terry::LeaderboardEntry;
use crate::eval_suite::error::EvalResult;
use crate::eval_suite::grader::{GradeResult, Grader, GradingContext};
use crate::eval_suite::reliability::wilson_confidence_interval;
use crate::eval_suite::transcript::TrialExecutionResult;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlicePerformance {
    pub slice_key: String,
    pub total_trials: usize,
    pub passed_trials: usize,
    pub pass_rate: f64,
    pub mean_score: f64,
    pub wilson_95_ci: (f64, f64),
    pub avg_latency_ms: f64,
    pub total_cost_usd: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureCluster {
    pub signature: String,
    pub occurrences: usize,
    pub sample_trial_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GradedTrialRecord {
    pub trial_id: String,
    pub task_id: String,
    pub variant_id: String,
    pub difficulty: String,
    pub tags: Vec<String>,
    pub harness_passed: bool,
    pub grader_result: GradeResult,
    pub combined_passed: bool,
    pub wall_latency_ms: f64,
    pub cost_usd: f64,
}

/// Unified multi-dimensional evaluation scorecard with slice analytics, failure clustering, and JUnit XML / Markdown export.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuiteScorecard {
    pub suite_id: String,
    pub total_trials: usize,
    pub passed_trials: usize,
    pub overall_pass_rate: f64,
    pub mean_grader_score: f64,
    pub by_tag: Vec<SlicePerformance>,
    pub by_difficulty: Vec<SlicePerformance>,
    pub by_variant: Vec<SlicePerformance>,
    pub failure_clusters: Vec<FailureCluster>,
    pub leaderboard: Vec<LeaderboardEntry>,
    pub records: Vec<GradedTrialRecord>,
}

impl SuiteScorecard {
    pub fn build(
        suite_id: impl Into<String>,
        trials: &[TrialExecutionResult],
        grader: &dyn Grader,
        leaderboard: Vec<LeaderboardEntry>,
    ) -> EvalResult<Self> {
        let suite_id = suite_id.into();
        let mut records = Vec::with_capacity(trials.len());

        for item in trials {
            let ctx = GradingContext::from_transcript(
                item.transcript.clone(),
                item.spec.task.expected.reference_answer.clone(),
            );
            let grade = grader.grade(&ctx)?;
            let combined_passed = item.summary.passed && grade.passed;
            records.push(GradedTrialRecord {
                trial_id: item.spec.trial_id.clone(),
                task_id: item.spec.task_id.clone(),
                variant_id: item.spec.variant_id.clone(),
                difficulty: format!("{:?}", item.spec.task.difficulty).to_lowercase(),
                tags: item.spec.task.tags.clone(),
                harness_passed: item.summary.passed,
                grader_result: grade,
                combined_passed,
                wall_latency_ms: item.transcript.total_wall_latency_ms,
                cost_usd: item.transcript.total_cost_usd,
            });
        }

        let total_trials = records.len();
        let passed_trials = records.iter().filter(|r| r.combined_passed).count();
        let overall_pass_rate = if total_trials == 0 {
            0.0
        } else {
            passed_trials as f64 / total_trials as f64
        };
        let mean_grader_score = if total_trials == 0 {
            0.0
        } else {
            records.iter().map(|r| r.grader_result.score).sum::<f64>() / total_trials as f64
        };

        let mut tag_groups: BTreeMap<String, Vec<&GradedTrialRecord>> = BTreeMap::new();
        let mut diff_groups: BTreeMap<String, Vec<&GradedTrialRecord>> = BTreeMap::new();
        let mut var_groups: BTreeMap<String, Vec<&GradedTrialRecord>> = BTreeMap::new();
        let mut clusters: BTreeMap<String, Vec<String>> = BTreeMap::new();

        for rec in &records {
            for tag in &rec.tags {
                tag_groups.entry(tag.clone()).or_default().push(rec);
            }
            diff_groups
                .entry(rec.difficulty.clone())
                .or_default()
                .push(rec);
            var_groups
                .entry(rec.variant_id.clone())
                .or_default()
                .push(rec);

            if !rec.combined_passed {
                let sig = normalize_failure_signature(&rec.grader_result.reason);
                clusters
                    .entry(sig)
                    .or_default()
                    .push(rec.trial_id.clone());
            }
        }

        let by_tag = summarize_slices(tag_groups);
        let by_difficulty = summarize_slices(diff_groups);
        let by_variant = summarize_slices(var_groups);

        let mut failure_clusters: Vec<FailureCluster> = clusters
            .into_iter()
            .map(|(signature, mut ids)| {
                let occurrences = ids.len();
                ids.truncate(5);
                FailureCluster {
                    signature,
                    occurrences,
                    sample_trial_ids: ids,
                }
            })
            .collect();
        failure_clusters.sort_by(|a, b| {
            b.occurrences
                .cmp(&a.occurrences)
                .then_with(|| a.signature.cmp(&b.signature))
        });

        Ok(Self {
            suite_id,
            total_trials,
            passed_trials,
            overall_pass_rate,
            mean_grader_score,
            by_tag,
            by_difficulty,
            by_variant,
            failure_clusters,
            leaderboard,
            records,
        })
    }

    /// Exports scorecard trials as standard JUnit XML for CI pipelines and test dashboards.
    pub fn to_junit_xml(&self) -> String {
        let failures = self.total_trials.saturating_sub(self.passed_trials);
        let total_time_sec: f64 = self
            .records
            .iter()
            .map(|r| r.wall_latency_ms / 1000.0)
            .sum();

        let mut xml = String::new();
        xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
        xml.push_str(&format!(
            "<testsuite name=\"{}\" tests=\"{}\" failures=\"{}\" time=\"{:.4}\">\n",
            xml_escape(&self.suite_id),
            self.total_trials,
            failures,
            total_time_sec
        ));
        for rec in &self.records {
            xml.push_str(&format!(
                "  <testcase classname=\"{}.{}\" name=\"{}\" time=\"{:.4}\">",
                xml_escape(&self.suite_id),
                xml_escape(&rec.variant_id),
                xml_escape(&rec.trial_id),
                rec.wall_latency_ms / 1000.0,
            ));
            if !rec.combined_passed {
                xml.push_str(&format!(
                    "\n    <failure message=\"{}\">{}</failure>\n  ",
                    xml_escape(&rec.grader_result.grader_name),
                    xml_escape(&rec.grader_result.reason),
                ));
            }
            xml.push_str("</testcase>\n");
        }
        xml.push_str("</testsuite>\n");
        xml
    }

    pub fn to_markdown(&self) -> String {
        let mut md = String::new();
        md.push_str(&format!("# Evaluation Scorecard: `{}`\n\n", self.suite_id));
        md.push_str(&format!(
            "- **Combined Pass Rate**: `{:.1}%` ({}/{}) | **Mean Grader Score**: `{:.3}`\n\n",
            self.overall_pass_rate * 100.0,
            self.passed_trials,
            self.total_trials,
            self.mean_grader_score
        ));

        if !self.by_variant.is_empty() {
            md.push_str("## Slice Breakdown by Variant\n\n");
            md.push_str("| Variant | Pass Rate | Mean Score | 95% CI | Avg Latency (ms) | Cost ($) |\n");
            md.push_str("|---|---:|---:|---:|---:|---:|\n");
            for s in &self.by_variant {
                md.push_str(&format!(
                    "| `{}` | {:.1}% ({}/{}) | {:.3} | [{:.1}%, {:.1}%] | {:.1} | {:.4} |\n",
                    s.slice_key,
                    s.pass_rate * 100.0,
                    s.passed_trials,
                    s.total_trials,
                    s.mean_score,
                    s.wilson_95_ci.0 * 100.0,
                    s.wilson_95_ci.1 * 100.0,
                    s.avg_latency_ms,
                    s.total_cost_usd,
                ));
            }
            md.push('\n');
        }

        if !self.leaderboard.is_empty() {
            md.push_str("## Pairwise Bradley-Terry / Elo Leaderboard\n\n");
            md.push_str("| Rank | Competitor | BT Rating | 95% CI | Elo | W-L-T |\n");
            md.push_str("|---:|---|---:|---:|---:|---:|\n");
            for e in &self.leaderboard {
                md.push_str(&format!(
                    "| {} | `{}` | {:.1} | [{:.1}, {:.1}] | {:.1} | {}-{}-{} |\n",
                    e.rank,
                    e.competitor,
                    e.bt_rating,
                    e.ci_95_low,
                    e.ci_95_high,
                    e.elo_rating,
                    e.wins,
                    e.losses,
                    e.ties,
                ));
            }
            md.push('\n');
        }
        md
    }
}

fn summarize_slices(groups: BTreeMap<String, Vec<&GradedTrialRecord>>) -> Vec<SlicePerformance> {
    const Z_95: f64 = 1.959_963_984_540_054;
    let mut out = Vec::with_capacity(groups.len());
    for (key, list) in groups {
        let n = list.len();
        let passed = list.iter().filter(|r| r.combined_passed).count();
        let pass_rate = passed as f64 / n.max(1) as f64;
        let mean_score = list.iter().map(|r| r.grader_result.score).sum::<f64>() / n.max(1) as f64;
        let avg_latency_ms =
            list.iter().map(|r| r.wall_latency_ms).sum::<f64>() / n.max(1) as f64;
        let total_cost_usd = list.iter().map(|r| r.cost_usd).sum();
        out.push(SlicePerformance {
            slice_key: key,
            total_trials: n,
            passed_trials: passed,
            pass_rate,
            mean_score,
            wilson_95_ci: wilson_confidence_interval(passed, n, Z_95),
            avg_latency_ms,
            total_cost_usd,
        });
    }
    out
}

fn normalize_failure_signature(reason: &str) -> String {
    let prefix: String = reason.chars().take(72).collect();
    prefix
        .chars()
        .map(|c| if c.is_ascii_digit() { '#' } else { c })
        .collect()
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
