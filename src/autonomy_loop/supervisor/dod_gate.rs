use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::plan_coordinator::HtnGoalPlanner;
use crate::autonomy_loop::htn::todo_ledger::{TodoItem, TodoPriority, TodoState};
use crate::autonomy_loop::htn::world_state::VariableBindings;
use crate::autonomy_loop::supervisor::async_poller::AdaptiveAsyncPoller;
use crate::autonomy_loop::AutonomyResult;

/// Verification pillar evaluated by the `DefinitionOfDoneGate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DodCheckCategory {
    GoalAcceptanceCriteria,
    DagExecutionCleanliness,
    CausalLinkIntegrity,
    TodoLedgerResolution,
    VerificationArtifactEvidence,
    AsyncJobsDrained,
}

/// Result of a single verification pillar inside `DodVerificationReport`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DodCheckItem {
    pub category: DodCheckCategory,
    pub passed: bool,
    pub summary: String,
    pub blocking_defects: Vec<String>,
}

/// Actionable remediation directive emitted when `DefinitionOfDoneGate` rejects premature termination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DodRejectionDirective {
    pub directive_id: String,
    pub category: DodCheckCategory,
    pub remediation_title: String,
    pub detail: String,
}

/// Full multi-gate Definition-of-Done verification verdict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DodVerificationReport {
    pub goal_id: String,
    pub approved_to_complete: bool,
    pub acceptance_score_ratio: f64,
    pub checks: Vec<DodCheckItem>,
    pub rejection_directives: Vec<DodRejectionDirective>,
    pub verified_at_ms: u64,
}

/// Policy switches governing strictness of `DefinitionOfDoneGate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DodGateConfig {
    pub require_all_high_priority_todos_resolved: bool,
    pub require_at_least_one_verification_artifact: bool,
    pub required_artifact_schemes: Vec<String>,
    pub auto_inject_remediation_todos_on_rejection: bool,
}

impl Default for DodGateConfig {
    fn default() -> Self {
        Self {
            require_all_high_priority_todos_resolved: true,
            require_at_least_one_verification_artifact: true,
            required_artifact_schemes: Vec::new(),
            auto_inject_remediation_todos_on_rejection: true,
        }
    }
}

/// Strict multi-pillar Definition-of-Done (DoD) verifier gate preventing `/goal` sessions from
/// declaring victory while acceptance contracts, verification evidence, Todo items, or async jobs remain incomplete.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefinitionOfDoneGate {
    pub config: DodGateConfig,
    rejection_counter: usize,
}

impl DefinitionOfDoneGate {
    pub fn new(config: DodGateConfig) -> Self {
        Self {
            config,
            rejection_counter: 0,
        }
    }

    pub fn rejection_count(&self) -> usize {
        self.rejection_counter
    }

    /// Evaluates all 6 Definition-of-Done verification pillars against `planner`, `async_poller`,
    /// and `collected_artifact_uris`. If any pillar fails and `auto_inject_remediation_todos_on_rejection`
    /// is enabled, appends concrete remediation `TodoItem`s back into `planner.todo_ledger`!
    pub fn verify(
        &mut self,
        planner: &mut HtnGoalPlanner,
        async_poller: &AdaptiveAsyncPoller,
        collected_artifact_uris: &BTreeSet<String>,
        now_ms: u64,
    ) -> AutonomyResult<DodVerificationReport> {
        let mut checks = Vec::with_capacity(6);
        let mut directives = Vec::new();

        // Pillar 1: Goal-level AcceptanceSuite contracts & weighted score threshold.
        let (ac_report, ac_score) = planner
            .acceptance_suite
            .evaluate(&planner.world_state, &VariableBindings::new())?;
        let ac_defects: Vec<String> = ac_report
            .violations
            .iter()
            .filter(|v| v.blocking || !ac_report.passed)
            .map(|v| format!("{}: {}", v.rule_label, v.message))
            .collect();
        if !ac_report.passed {
            for d in &ac_defects {
                directives.push(DodRejectionDirective {
                    directive_id: format!("dod_ac_{}", directives.len() + 1),
                    category: DodCheckCategory::GoalAcceptanceCriteria,
                    remediation_title: "Satisfy unmet goal acceptance criterion".to_string(),
                    detail: d.clone(),
                });
            }
        }
        checks.push(DodCheckItem {
            category: DodCheckCategory::GoalAcceptanceCriteria,
            passed: ac_report.passed,
            summary: format!(
                "Acceptance suite score {:.1}% ({} rules checked)",
                ac_score * 100.0,
                ac_report.checked_count
            ),
            blocking_defects: ac_defects,
        });

        // Pillar 2: Execution DAG cleanliness (zero non-terminal nodes, zero failed/blocked nodes).
        let mut dag_defects = Vec::new();
        for (nid, node) in planner.dag.nodes() {
            if !node.status.is_terminal() {
                dag_defects.push(format!(
                    "DAG node `{nid}` (`{}`) is still `{}`",
                    node.operator_name, node.status
                ));
            }
        }
        if !dag_defects.is_empty() {
            directives.push(DodRejectionDirective {
                directive_id: format!("dod_dag_{}", directives.len() + 1),
                category: DodCheckCategory::DagExecutionCleanliness,
                remediation_title: "Complete or repair unfinished execution DAG tasks".to_string(),
                detail: dag_defects.join("; "),
            });
        }
        checks.push(DodCheckItem {
            category: DodCheckCategory::DagExecutionCleanliness,
            passed: dag_defects.is_empty(),
            summary: format!("Checked {} execution DAG nodes", planner.dag.len()),
            blocking_defects: dag_defects,
        });

        // Pillar 3: Causal-link threat & postcondition integrity.
        let threats = planner.dag.detect_causal_threats()?;
        let threat_defects: Vec<String> = threats
            .iter()
            .map(|t| {
                format!(
                    "unresolved causal threat {} -> {} on `{}` by `{}`",
                    t.producer_id, t.consumer_id, t.fluent_key, t.clobberer_id
                )
            })
            .collect();
        checks.push(DodCheckItem {
            category: DodCheckCategory::CausalLinkIntegrity,
            passed: threat_defects.is_empty(),
            summary: format!("Audited {} causal links", planner.dag.causal_links().len()),
            blocking_defects: threat_defects,
        });

        // Pillar 4: Todo-Ledger resolution (zero unresolved Critical/High items or items stuck in Verifying).
        let mut todo_defects = Vec::new();
        for item in planner.todo_ledger.items().values() {
            let must_resolve = item.priority == TodoPriority::Critical
                || (self.config.require_all_high_priority_todos_resolved
                    && item.priority == TodoPriority::High);
            if must_resolve && !item.state.is_resolved() {
                todo_defects.push(format!(
                    "Todo `{}` [{}] (`{}`) is in state `{}`",
                    item.id,
                    item.priority.tag(),
                    item.title,
                    item.state
                ));
            } else if item.state == TodoState::Verifying {
                todo_defects.push(format!(
                    "Todo `{}` (`{}`) is still parked in `verifying` awaiting evidence",
                    item.id, item.title
                ));
            }
        }
        if !todo_defects.is_empty() {
            directives.push(DodRejectionDirective {
                directive_id: format!("dod_todo_{}", directives.len() + 1),
                category: DodCheckCategory::TodoLedgerResolution,
                remediation_title: "Resolve remaining critical/high Todo-ledger items".to_string(),
                detail: todo_defects.join("; "),
            });
        }
        checks.push(DodCheckItem {
            category: DodCheckCategory::TodoLedgerResolution,
            passed: todo_defects.is_empty(),
            summary: format!("Audited {} Todo-ledger items", planner.todo_ledger.len()),
            blocking_defects: todo_defects,
        });

        // Pillar 5: Concrete verification artifact & evidence audit.
        let mut artifact_defects = Vec::new();
        let ledger_evidence_count: usize = planner
            .todo_ledger
            .items()
            .values()
            .map(|i| i.evidence.len())
            .sum();
        let total_evidence = collected_artifact_uris.len() + ledger_evidence_count;

        if self.config.require_at_least_one_verification_artifact && total_evidence == 0 {
            artifact_defects.push(
                "zero verification artifacts or Todo evidence attachments recorded".to_string(),
            );
        }
        for scheme in &self.config.required_artifact_schemes {
            let matched = collected_artifact_uris
                .iter()
                .any(|u| u.starts_with(scheme))
                || planner
                    .todo_ledger
                    .items()
                    .values()
                    .flat_map(|i| &i.evidence)
                    .any(|e| e.reference.starts_with(scheme));
            if !matched {
                artifact_defects.push(format!(
                    "missing required verification artifact matching prefix `{scheme}`"
                ));
            }
        }
        if !artifact_defects.is_empty() {
            directives.push(DodRejectionDirective {
                directive_id: format!("dod_art_{}", directives.len() + 1),
                category: DodCheckCategory::VerificationArtifactEvidence,
                remediation_title: "Attach build/test verification evidence".to_string(),
                detail: artifact_defects.join("; "),
            });
        }
        checks.push(DodCheckItem {
            category: DodCheckCategory::VerificationArtifactEvidence,
            passed: artifact_defects.is_empty(),
            summary: format!("Found {total_evidence} total verification evidence records"),
            blocking_defects: artifact_defects,
        });

        // Pillar 6: All tracked external async jobs must have reached terminal completion without failure.
        let mut async_defects = Vec::new();
        for job in async_poller.jobs().values() {
            if !job.state.is_terminal() {
                async_defects.push(format!(
                    "external async job `{}` (`{}`) is still `{:?}`",
                    job.job_id, job.job_category, job.state
                ));
            }
        }
        if !async_defects.is_empty() {
            directives.push(DodRejectionDirective {
                directive_id: format!("dod_async_{}", directives.len() + 1),
                category: DodCheckCategory::AsyncJobsDrained,
                remediation_title: "Await pending external async jobs".to_string(),
                detail: async_defects.join("; "),
            });
        }
        checks.push(DodCheckItem {
            category: DodCheckCategory::AsyncJobsDrained,
            passed: async_defects.is_empty(),
            summary: format!(
                "{} active async jobs remaining",
                async_poller.active_job_count()
            ),
            blocking_defects: async_defects,
        });

        let approved = checks.iter().all(|c| c.passed);
        if !approved {
            self.rejection_counter += 1;
            if self.config.auto_inject_remediation_todos_on_rejection {
                for (idx, dir) in directives.iter().enumerate() {
                    let rem_id = format!("dod_rem_r{}_{}", self.rejection_counter, idx + 1);
                    if planner.todo_ledger.get(&rem_id).is_none() {
                        let item = TodoItem::new(
                            rem_id,
                            format!("[DoD Remediation] {}: {}", dir.remediation_title, dir.detail),
                            TodoPriority::High,
                            now_ms,
                        );
                        let _ = planner.todo_ledger.add_item(item);
                    }
                }
            }
        }

        Ok(DodVerificationReport {
            goal_id: planner.goal.goal_id.clone(),
            approved_to_complete: approved,
            acceptance_score_ratio: ac_score,
            checks,
            rejection_directives: directives,
            verified_at_ms: now_ms,
        })
    }
}
