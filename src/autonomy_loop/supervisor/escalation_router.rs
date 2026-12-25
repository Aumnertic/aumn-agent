use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::dag::{DagNodeStatus, DynamicTaskDag};
use crate::autonomy_loop::htn::plan_coordinator::HtnGoalPlanner;
use crate::autonomy_loop::supervisor::session_runner::SupervisorPhase;

/// Urgency policy controlling whether an overnight blocker interrupts immediately or waits for morning handoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationUrgency {
    /// Non-blocking advisory question queued for morning review while independent branches continue.
    DeferToMorningBriefing,
    /// Work on one sub-branch is paused, but safe sibling DAG branches can still execute overnight.
    ContinueSafeBranchesDeferHandoff,
    /// Entire goal is halted (missing critical secret, destructive ambiguity, or hard safety stop).
    ImmediateHaltAndNotify,
}

/// Concrete decision prompt formulated for the user when human judgment is required.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanActionQuestion {
    pub question_id: String,
    pub blocked_node_id: Option<String>,
    pub prompt: String,
    pub recommended_option: String,
    pub alternatives: Vec<String>,
}

/// Ticket recorded when `OvernightEscalationRouter` isolates a blocked branch during overnight execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EscalationTicket {
    pub ticket_id: String,
    pub urgency: EscalationUrgency,
    pub category: String,
    pub summary: String,
    pub isolated_blocked_nodes: Vec<String>,
    pub runnable_independent_nodes: Vec<String>,
    pub question: Option<HumanActionQuestion>,
    pub created_at_ms: u64,
}

/// Complete morning handoff dossier summarizing overnight achievements, isolated blockers, and resume choices.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MorningHandoffPackage {
    pub session_id: String,
    pub goal_id: String,
    pub goal_title: String,
    pub current_phase: SupervisorPhase,
    pub overall_progress_pct: f64,
    pub completed_task_ids: Vec<String>,
    pub open_tickets: Vec<EscalationTicket>,
    pub verification_artifacts: Vec<String>,
    pub markdown_handoff: String,
}

/// Overnight Human-in-the-Loop Escalation & Safe-Branch Isolation Router allowing `/goal` to finish
/// every independent DAG branch overnight before presenting a crisp morning handoff package.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OvernightEscalationRouter {
    tickets: Vec<EscalationTicket>,
    pub allow_quiet_hours_interrupt: bool,
}

impl OvernightEscalationRouter {
    pub fn new(allow_quiet_hours_interrupt: bool) -> Self {
        Self {
            tickets: Vec::new(),
            allow_quiet_hours_interrupt,
        }
    }

    pub fn tickets(&self) -> &[EscalationTicket] {
        &self.tickets
    }

    /// Isolates the transitive downstream cone of `blocked_node_id` in `dag`, identifies all
    /// independent `Ready`/`Pending` sibling branches that remain completely unaffected and safe
    /// to execute overnight, and records an `EscalationTicket`.
    pub fn isolate_blocker_and_route(
        &mut self,
        dag: &DynamicTaskDag,
        blocked_node_id: Option<&str>,
        category: impl Into<String>,
        summary: impl Into<String>,
        question: Option<HumanActionQuestion>,
        now_ms: u64,
    ) -> EscalationTicket {
        let mut isolated_cone = BTreeSet::new();
        if let Some(bid) = blocked_node_id {
            let mut seed = BTreeSet::new();
            seed.insert(bid.to_string());
            isolated_cone = dag.transitive_unfinished_dependents(&seed);
            isolated_cone.insert(bid.to_string());
        }

        let mut runnable_independent = Vec::new();
        for (nid, node) in dag.nodes() {
            if isolated_cone.contains(nid) || node.status.is_terminal() {
                continue;
            }
            if matches!(node.status, DagNodeStatus::Ready | DagNodeStatus::Pending) {
                runnable_independent.push(nid.clone());
            }
        }

        let urgency = if runnable_independent.is_empty() {
            if self.allow_quiet_hours_interrupt {
                EscalationUrgency::ImmediateHaltAndNotify
            } else {
                EscalationUrgency::DeferToMorningBriefing
            }
        } else {
            EscalationUrgency::ContinueSafeBranchesDeferHandoff
        };

        let ticket_id = format!("esc_{:03}", self.tickets.len() + 1);
        let ticket = EscalationTicket {
            ticket_id,
            urgency,
            category: category.into(),
            summary: summary.into(),
            isolated_blocked_nodes: isolated_cone.into_iter().collect(),
            runnable_independent_nodes: runnable_independent,
            question,
            created_at_ms: now_ms,
        };
        self.tickets.push(ticket.clone());
        ticket
    }

    /// Compiles a complete `MorningHandoffPackage` rendering overnight progress, verification artifacts,
    /// and numbered human decision questions for instant morning resolution.
    pub fn compile_morning_handoff(
        &self,
        session_id: &str,
        planner: &HtnGoalPlanner,
        phase: SupervisorPhase,
        artifacts: &BTreeSet<String>,
    ) -> MorningHandoffPackage {
        let stats = planner.todo_ledger.rollup_stats();
        let completed_task_ids: Vec<String> = planner
            .dag
            .nodes()
            .values()
            .filter(|n| n.status == DagNodeStatus::Succeeded)
            .map(|n| n.node_id.clone())
            .collect();
        let verification_artifacts: Vec<String> = artifacts.iter().cloned().collect();

        let mut md = String::new();
        let _ = writeln!(
            &mut md,
            "# Morning `/goal` Handoff: {} (`{session_id}`)\n",
            planner.goal.title
        );
        let _ = writeln!(
            &mut md,
            "- **Status**: `{phase}` | **Weighted Progress**: {:.1}% ({} DAG tasks succeeded)",
            stats.weighted_progress_pct,
            completed_task_ids.len()
        );

        if !verification_artifacts.is_empty() {
            md.push_str("\n## Verification Artifacts\n");
            for uri in &verification_artifacts {
                let _ = writeln!(&mut md, "- `{uri}`");
            }
        }

        if !self.tickets.is_empty() {
            md.push_str("\n## Decisions Needed to Unblock Remaining Scope\n");
            for t in &self.tickets {
                let _ = writeln!(
                    &mut md,
                    "- **[{} | `{:?}`]** {}",
                    t.ticket_id, t.urgency, t.summary
                );
                if let Some(q) = &t.question {
                    let _ = writeln!(
                        &mut md,
                        "  - Question: {}\n  - Recommended: `{}` (Alternatives: {})",
                        q.prompt,
                        q.recommended_option,
                        q.alternatives.join(", ")
                    );
                }
            }
        }

        MorningHandoffPackage {
            session_id: session_id.to_string(),
            goal_id: planner.goal.goal_id.clone(),
            goal_title: planner.goal.title.clone(),
            current_phase: phase,
            overall_progress_pct: stats.weighted_progress_pct,
            completed_task_ids,
            open_tickets: self.tickets.clone(),
            verification_artifacts,
            markdown_handoff: md,
        }
    }
}
