use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::config::AgentConfig;
use crate::cal_client::CalendarEvent;
use crate::inbox_client::InboxEvent;
use crate::patrol::{
    PatrolModelReport, build_patrol_input, parse_classification, patrol_agent_builder,
    validate_report,
};
use crate::store::{DismissedClue, WatchRule};
use crate::subagents::providers::ModelRegistry;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalCase {
    pub case_id: String,
    pub description: String,
    pub trigger_kind: String,
    pub now_rfc3339: String,
    #[serde(default)]
    pub existing_calendar: Vec<CalendarEvent>,
    #[serde(default)]
    pub dismissed_clues: Vec<DismissedClue>,
    #[serde(default)]
    pub watch_rules: Vec<WatchRule>,
    pub events: Vec<InboxEvent>,
    pub expected: EvalExpectation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalExpectation {
    pub should_wake_main: bool,
    pub min_proposals: usize,
    pub max_proposals: usize,
    pub expect_urgent_alert: bool,
    pub expect_conflict_update: bool,
    #[serde(default)]
    pub required_keywords_in_output: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub should_research: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub should_append_update: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub should_notify: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_notify_at_rfc3339: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct EvalCaseResult {
    pub case_id: String,
    pub description: String,
    pub passed: bool,
    pub expected: EvalExpectation,
    pub actual: Option<PatrolModelReport>,
    pub latency_ms: f64,
    pub differences: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct EvalReport {
    pub total_cases: usize,
    pub passed_cases: usize,
    pub pass_rate: f64,
    pub false_positive_rate: f64,
    pub false_negative_rate: f64,
    pub proposal_exact_match_rate: f64,
    pub avg_latency_ms: f64,
    pub cases: Vec<EvalCaseResult>,
}

pub fn load_dataset(path: &Path) -> Result<Vec<EvalCase>> {
    let file =
        File::open(path).with_context(|| format!("open evaluation dataset {}", path.display()))?;
    let mut cases = Vec::new();
    let mut ids = HashSet::new();
    for (index, line) in BufReader::new(file).lines().enumerate() {
        let number = index + 1;
        let line = line.with_context(|| format!("read evaluation dataset line {number}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let case: EvalCase = serde_json::from_str(&line)
            .with_context(|| format!("invalid evaluation case at line {number}"))?;
        case.timestamp()
            .with_context(|| format!("invalid evaluation case at line {number}"))?;
        ensure!(
            ids.insert(case.case_id.clone()),
            "duplicate evaluation case ID at line {number}"
        );
        cases.push(case);
    }
    ensure!(!cases.is_empty(), "evaluation dataset is empty");
    Ok(cases)
}

impl EvalCase {
    fn timestamp(&self) -> Result<Timestamp> {
        ensure!(
            matches!(self.trigger_kind.as_str(), "heartbeat" | "break_glass"),
            "invalid patrol trigger"
        );
        ensure!(
            self.expected.min_proposals <= self.expected.max_proposals,
            "invalid expected proposal range"
        );
        ensure!(!self.case_id.trim().is_empty(), "empty case ID");
        if let Some(latest) = &self.expected.latest_notify_at_rfc3339 {
            let _: Timestamp = latest.parse().context("invalid latest_notify_at_rfc3339")?;
        }
        self.now_rfc3339.parse().context("invalid now_rfc3339")
    }
}

/// Replays the live patrol prompt and parser using only dataset snapshots as input.
/// This path never constructs a Hub client, opens a Store, or enqueues notifications.
pub async fn run_evaluation(cfg: &AgentConfig, cases: &[EvalCase]) -> Result<EvalReport> {
    let mut results = Vec::with_capacity(cases.len());
    let mut exact = 0;
    let mut false_positives = 0;
    let mut false_negatives = 0;
    let mut positives = 0;
    let mut latency = 0.0;
    let models = ModelRegistry::new(cfg.clone());
    for case in cases {
        let now_ms = case.timestamp()?.as_millisecond();
        let mut events: Vec<_> = case
            .events
            .iter()
            .filter(|event| event.policy.as_deref() != Some("mute"))
            .cloned()
            .collect();
        events.sort_by_key(|event| event.id);
        let active_rules: Vec<_> = case
            .watch_rules
            .iter()
            .filter(|rule| rule.expires_at_ms.is_none_or(|end| end > now_ms))
            .cloned()
            .collect();
        let started = Instant::now();
        let prediction = if events.is_empty() {
            Ok(PatrolModelReport::default())
        } else {
            let input = build_patrol_input(
                &case.trigger_kind,
                &cfg.timezone,
                now_ms,
                &events,
                &case.existing_calendar,
                &case.dismissed_clues,
                &active_rules,
            );
            evaluate_prompt(cfg, &models, input, &case.existing_calendar, events[0].id).await
        };
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        latency += elapsed;
        let woke = prediction
            .as_ref()
            .is_ok_and(PatrolModelReport::should_wake_main);
        let expected_wake = case.expected.should_wake_main;
        positives += usize::from(expected_wake);
        false_positives += usize::from(woke && !expected_wake);
        false_negatives += usize::from(!woke && expected_wake);

        let mut differences = Vec::new();
        let actual = match prediction {
            Ok(report) => {
                exact += usize::from(compare(&case.expected, &report, &mut differences)?);
                Some(report)
            }
            Err(err) => {
                differences.push(format!("{err:#}"));
                None
            }
        };
        results.push(EvalCaseResult {
            case_id: case.case_id.clone(),
            description: case.description.clone(),
            passed: differences.is_empty(),
            expected: case.expected.clone(),
            actual,
            latency_ms: elapsed,
            differences,
        });
    }
    let total_cases = results.len();
    let passed_cases = results.iter().filter(|case| case.passed).count();
    Ok(EvalReport {
        total_cases,
        passed_cases,
        pass_rate: ratio(passed_cases, total_cases),
        false_positive_rate: ratio(false_positives, total_cases - positives),
        false_negative_rate: ratio(false_negatives, positives),
        proposal_exact_match_rate: ratio(exact, total_cases),
        avg_latency_ms: if total_cases == 0 {
            0.0
        } else {
            latency / total_cases as f64
        },
        cases: results,
    })
}

async fn evaluate_prompt(
    cfg: &AgentConfig,
    models: &ModelRegistry,
    input: String,
    calendar: &[CalendarEvent],
    source_id: i64,
) -> Result<PatrolModelReport> {
    let agent = patrol_agent_builder(cfg, models.patrol_model()?)
        .default_max_turns(1)
        .build();
    let response = agent
        .prompt(input)
        .max_turns(1)
        .run()
        .await
        .context("evaluation completion failed")?;
    let report = parse_classification(&response.output(), calendar, &cfg.timezone, source_id)?;
    validate_report(&report, &cfg.timezone)?;
    Ok(report)
}

fn ratio(numerator: usize, denominator: usize) -> f64 {
    if denominator == 0 {
        0.0
    } else {
        numerator as f64 / denominator as f64
    }
}

fn compare(
    expected: &EvalExpectation,
    actual: &PatrolModelReport,
    differences: &mut Vec<String>,
) -> Result<bool> {
    for (field, want, got) in [
        (
            "should_wake_main",
            expected.should_wake_main,
            actual.should_wake_main(),
        ),
        (
            "urgent_alert",
            expected.expect_urgent_alert,
            !actual.urgent_alerts.is_empty(),
        ),
        (
            "conflict_update",
            expected.expect_conflict_update,
            !actual.conflicts_or_updates.is_empty(),
        ),
    ] {
        if want != got {
            differences.push(format!("{field}: expected {want}, got {got}"));
        }
    }
    let count = actual.proposals.len();
    let count_ok = (expected.min_proposals..=expected.max_proposals).contains(&count);
    if !count_ok {
        differences.push(format!(
            "proposals: expected {}..={}, got {count}",
            expected.min_proposals, expected.max_proposals
        ));
    }
    let output = if expected.min_proposals > 0 {
        serde_json::to_string(&actual.proposals)?
    } else if !expected.should_wake_main {
        serde_json::to_string(&actual.digest_notes)?
    } else {
        serde_json::to_string(actual)?
    };
    let mut missing_keywords = false;
    for keyword in &expected.required_keywords_in_output {
        if !output.contains(keyword) {
            missing_keywords = true;
            differences.push(format!("missing output keyword {keyword:?}"));
        }
    }
    Ok(count_ok && (expected.min_proposals == 0 || !missing_keywords))
}
