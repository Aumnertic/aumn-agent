use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::plan_coordinator::HtnGoalPlanner;
use crate::autonomy_loop::supervisor::budget_guard::{BudgetConsumption, BurnRateForecast};

/// Urgency level attached to a `MilestoneEvent` or emitted `StructuredDigestPayload`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DigestSeverity {
    RoutineProgress,
    MilestoneReached,
    WarningAttention,
    CriticalBlocker,
    GoalCompleted,
}

/// Event logged into `MilestoneDigestReporter` during overnight `/goal` execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneEvent {
    pub sequence: usize,
    pub severity: DigestSeverity,
    pub category: String,
    pub summary: String,
    pub timestamp_ms: u64,
}

/// Delta metrics comparing current session progress against the previous digest emission.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DigestDeltaSummary {
    pub prev_progress_pct: f64,
    pub current_progress_pct: f64,
    pub progress_delta_pct: f64,
    pub newly_completed_tasks: usize,
    pub replans_since_last_digest: usize,
    pub new_events_included: usize,
}

/// Complete structured & Markdown-formatted milestone digest ready for Telegram / mailbox delivery.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StructuredDigestPayload {
    pub digest_number: usize,
    pub session_id: String,
    pub goal_id: String,
    pub goal_title: String,
    pub highest_severity: DigestSeverity,
    pub supervisor_phase: String,
    pub delta: DigestDeltaSummary,
    pub highlights: Vec<MilestoneEvent>,
    pub active_blockers: Vec<String>,
    pub newly_crystallized_skills: Vec<String>,
    pub falsified_hypotheses: Vec<String>,
    pub tokens_used: u64,
    pub elapsed_wall_ms: u64,
    pub projected_exhaustion_in_ms: Option<u64>,
    pub markdown_body: String,
    pub emitted_at_ms: u64,
}

/// Throttling & coalescing rules preventing notification spam during overnight `/goal` runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DigestThrottleConfig {
    /// Minimum interval between routine progress digests (default 30 minutes).
    pub min_routine_interval_ms: u64,
    /// Minimum percentage-point progress jump required to emit an early milestone digest.
    pub progress_jump_trigger_pct: f64,
    /// Always emit immediately on `CriticalBlocker` or `GoalCompleted`.
    pub bypass_throttle_on_critical_or_done: bool,
    pub max_highlights_per_digest: usize,
}

impl Default for DigestThrottleConfig {
    fn default() -> Self {
        Self {
            min_routine_interval_ms: 30 * 60 * 1_000,
            progress_jump_trigger_pct: 25.0,
            bypass_throttle_on_critical_or_done: true,
            max_highlights_per_digest: 12,
        }
    }
}

/// Coalesces overnight autonomous events, computes progress deltas, and formats Markdown + JSON
/// milestone digests and morning briefings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MilestoneDigestReporter {
    pub config: DigestThrottleConfig,
    session_id: String,
    pending_events: Vec<MilestoneEvent>,
    pending_new_skills: Vec<String>,
    pending_falsified_hypotheses: Vec<String>,
    emitted_digests: Vec<StructuredDigestPayload>,
    next_event_seq: usize,
    last_emitted_at_ms: u64,
    last_progress_pct: f64,
    last_completed_count: usize,
    last_replan_epoch: usize,
}

impl MilestoneDigestReporter {
    pub fn new(
        session_id: impl Into<String>,
        config: DigestThrottleConfig,
        started_at_ms: u64,
    ) -> Self {
        Self {
            config,
            session_id: session_id.into(),
            pending_events: Vec::new(),
            pending_new_skills: Vec::new(),
            pending_falsified_hypotheses: Vec::new(),
            emitted_digests: Vec::new(),
            next_event_seq: 0,
            last_emitted_at_ms: started_at_ms,
            last_progress_pct: 0.0,
            last_completed_count: 0,
            last_replan_epoch: 0,
        }
    }

    pub fn emitted_digests(&self) -> &[StructuredDigestPayload] {
        &self.emitted_digests
    }

    pub fn pending_event_count(&self) -> usize {
        self.pending_events.len()
    }

    pub fn record_event(
        &mut self,
        severity: DigestSeverity,
        category: impl Into<String>,
        summary: impl Into<String>,
        now_ms: u64,
    ) {
        self.next_event_seq += 1;
        self.pending_events.push(MilestoneEvent {
            sequence: self.next_event_seq,
            severity,
            category: category.into(),
            summary: summary.into(),
            timestamp_ms: now_ms,
        });
    }

    pub fn record_promoted_skill(&mut self, skill_name: impl Into<String>, now_ms: u64) {
        let name = skill_name.into();
        self.record_event(
            DigestSeverity::MilestoneReached,
            "skill_crystallized",
            format!("Promoted verified Voyager skill `{name}`"),
            now_ms,
        );
        if !self.pending_new_skills.contains(&name) {
            self.pending_new_skills.push(name);
        }
    }

    pub fn record_falsified_hypothesis(&mut self, hypothesis_id: impl Into<String>, now_ms: u64) {
        let hid = hypothesis_id.into();
        self.record_event(
            DigestSeverity::RoutineProgress,
            "hypothesis_falsified",
            format!("Refuted competing hypothesis `{hid}` via experimental evidence"),
            now_ms,
        );
        if !self.pending_falsified_hypotheses.contains(&hid) {
            self.pending_falsified_hypotheses.push(hid);
        }
    }

    /// Checks throttling & progress-jump triggers and emits a `StructuredDigestPayload` if due
    /// (or unconditionally when `force_emit == true`).
    #[allow(clippy::too_many_arguments)]
    pub fn maybe_emit_digest(
        &mut self,
        planner: &HtnGoalPlanner,
        supervisor_phase: &str,
        usage: &BudgetConsumption,
        forecast: Option<&BurnRateForecast>,
        force_emit: bool,
        now_ms: u64,
    ) -> Option<StructuredDigestPayload> {
        let todo_stats = planner.todo_ledger.rollup_stats();
        let current_pct = todo_stats.weighted_progress_pct;
        let highest_sev = self
            .pending_events
            .iter()
            .map(|e| e.severity)
            .max()
            .unwrap_or(DigestSeverity::RoutineProgress);

        let critical_bypass = self.config.bypass_throttle_on_critical_or_done
            && matches!(
                highest_sev,
                DigestSeverity::CriticalBlocker | DigestSeverity::GoalCompleted
            );
        let interval_due = !self.pending_events.is_empty()
            && now_ms.saturating_sub(self.last_emitted_at_ms)
                >= self.config.min_routine_interval_ms;
        let progress_jump_due =
            (current_pct - self.last_progress_pct) >= self.config.progress_jump_trigger_pct;

        if !force_emit && !critical_bypass && !interval_due && !progress_jump_due {
            return None;
        }

        let completed_now = todo_stats.completed + todo_stats.skipped;
        let cur_replan_epoch = planner.replanner.replan_epoch();

        let delta = DigestDeltaSummary {
            prev_progress_pct: self.last_progress_pct,
            current_progress_pct: current_pct,
            progress_delta_pct: current_pct - self.last_progress_pct,
            newly_completed_tasks: completed_now.saturating_sub(self.last_completed_count),
            replans_since_last_digest: cur_replan_epoch.saturating_sub(self.last_replan_epoch),
            new_events_included: self.pending_events.len(),
        };

        // Keep highest-severity + newest events up to `max_highlights_per_digest`.
        let mut sorted_events = std::mem::take(&mut self.pending_events);
        sorted_events.sort_by(|a, b| {
            b.severity
                .cmp(&a.severity)
                .then_with(|| b.sequence.cmp(&a.sequence))
        });
        sorted_events.truncate(self.config.max_highlights_per_digest.max(1));
        sorted_events.sort_by_key(|e| e.sequence);

        let active_blockers: Vec<String> = planner
            .todo_ledger
            .items()
            .values()
            .filter_map(|item| {
                item.blocker_reason
                    .as_ref()
                    .map(|b| format!("`{}` ({}): {b}", item.id, item.title))
            })
            .collect();

        let new_skills = std::mem::take(&mut self.pending_new_skills);
        let falsified = std::mem::take(&mut self.pending_falsified_hypotheses);
        let digest_number = self.emitted_digests.len() + 1;
        let projected_eta = forecast.and_then(|f| f.projected_exhaustion_in_ms);

        let markdown_body = Self::render_digest_markdown(
            digest_number,
            &self.session_id,
            &planner.goal.title,
            supervisor_phase,
            highest_sev,
            &delta,
            &sorted_events,
            &active_blockers,
            &new_skills,
            &falsified,
            usage,
        );

        let payload = StructuredDigestPayload {
            digest_number,
            session_id: self.session_id.clone(),
            goal_id: planner.goal.goal_id.clone(),
            goal_title: planner.goal.title.clone(),
            highest_severity: highest_sev,
            supervisor_phase: supervisor_phase.to_string(),
            delta,
            highlights: sorted_events,
            active_blockers,
            newly_crystallized_skills: new_skills,
            falsified_hypotheses: falsified,
            tokens_used: usage.llm_tokens_used,
            elapsed_wall_ms: usage.elapsed_wall_ms(),
            projected_exhaustion_in_ms: projected_eta,
            markdown_body,
            emitted_at_ms: now_ms,
        };

        self.last_emitted_at_ms = now_ms;
        self.last_progress_pct = current_pct;
        self.last_completed_count = completed_now;
        self.last_replan_epoch = cur_replan_epoch;
        self.emitted_digests.push(payload.clone());
        Some(payload)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_digest_markdown(
        digest_number: usize,
        session_id: &str,
        goal_title: &str,
        phase: &str,
        severity: DigestSeverity,
        delta: &DigestDeltaSummary,
        highlights: &[MilestoneEvent],
        blockers: &[String],
        skills: &[String],
        falsified: &[String],
        usage: &BudgetConsumption,
    ) -> String {
        let mut md = String::new();
        let _ = writeln!(
            &mut md,
            "## `/goal` Digest #{digest_number}: {goal_title} (`{session_id}`)"
        );
        let _ = writeln!(
            &mut md,
            "- **Phase**: `{phase}` | **Severity**: `{severity:?}`"
        );
        let _ = writeln!(
            &mut md,
            "- **Progress**: {:.1}% ({:+.1}% delta, +{} tasks completed, {} replans)",
            delta.current_progress_pct,
            delta.progress_delta_pct,
            delta.newly_completed_tasks,
            delta.replans_since_last_digest
        );
        let _ = writeln!(
            &mut md,
            "- **Resource Burn**: {} tokens, {} tool calls, {:.1}s elapsed\n",
            usage.llm_tokens_used,
            usage.tool_invocations_used,
            usage.elapsed_wall_ms() as f64 / 1_000.0
        );

        if !highlights.is_empty() {
            md.push_str("### Key Milestones & Decisions\n");
            for ev in highlights {
                let _ = writeln!(&mut md, "- `[{}]` {}", ev.category, ev.summary);
            }
            md.push('\n');
        }
        if !skills.is_empty() {
            let _ = writeln!(
                &mut md,
                "### Newly Crystallized Skills\n- {}\n",
                skills.join(", ")
            );
        }
        if !falsified.is_empty() {
            let _ = writeln!(
                &mut md,
                "### Falsified Hypotheses\n- {}\n",
                falsified.join(", ")
            );
        }
        if !blockers.is_empty() {
            md.push_str("### Active Blockers\n");
            for b in blockers {
                let _ = writeln!(&mut md, "- {b}");
            }
        }
        md
    }
}
