pub mod curriculum_planner;
pub mod drift_repair;
pub mod htn_skill_adapter;
pub mod parameterizer;
pub mod pattern_miner;
pub mod registry;
pub mod sandbox_gate;
pub mod synthesizer;
pub mod telemetry;
pub mod trajectory;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub use curriculum_planner::{
    CurriculumGeneratorConfig, CurriculumTaskProposal, SkillGapDescriptor,
    VoyagerCurriculumGenerator,
};
pub use drift_repair::{
    DriftMigrationHints, EnvironmentDriftKind, SkillDriftRepairEngine, SkillRepairOutcome,
    bump_patch_semver,
};
pub use htn_skill_adapter::{SkillDomainSyncReport, SkillHtnAdapter};
pub use parameterizer::{
    ParameterizedStep, ParameterizedWorkflow, SkillParamType, SkillParameterSpec, StepArgBinding,
    WorkflowParameterizer,
};
pub use pattern_miner::{
    MinedWorkflowMotif, MinerConfig, MotifInstance, TrajectoryPatternMiner,
};
pub use registry::{
    CurriculumRegistry, RegisteredSkillVersion, SkillLifecycleState, SkillRetrievalHit,
};
pub use sandbox_gate::{
    FindingSeverity, PromotionVerdict, ReplayCheckResult, SandboxGateConfig, SecurityFinding,
    SkillSandboxGate,
};
pub use synthesizer::{
    ConcreteSkillStepCall, SkillFrontmatter, SkillMarkdownSynthesizer, SynthesizedSkillArtifact,
};
pub use telemetry::{
    SkillHealthSnapshot, SkillInvocationEvent, SkillTelemetryTracker, TelemetryConfig,
    wilson_score_lower_bound,
};
pub use trajectory::{
    ExecutionTrajectory, NormalizedTrajectory, StepDataFlowEdge, TrajectoryNormalizer,
    TrajectoryStep,
};

use crate::autonomy_loop::AutonomyResult;

/// Summary report emitted after running a full Voyager crystallization pass over recent episodes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrystallizationCycleReport {
    pub normalized_episodes: usize,
    pub motifs_discovered: usize,
    pub skills_promoted: Vec<String>,
    pub skills_rejected_by_gate: Vec<(String, Vec<SecurityFinding>)>,
}

/// End-to-end Voyager-Style Self-Evolving Skill Crystallizer orchestrating trajectory scrubbing,
/// PrefixSpan workflow mining, parameter abstraction, `SKILL.md` synthesis, sandbox verification,
/// versioned curriculum registry management, Wilson-score telemetry, and automated drift self-repair.
#[derive(Debug, Clone, Default)]
pub struct VoyagerSkillCrystallizer {
    pub normalizer: TrajectoryNormalizer,
    pub miner: TrajectoryPatternMiner,
    pub parameterizer: WorkflowParameterizer,
    pub synthesizer: SkillMarkdownSynthesizer,
    pub sandbox_gate: SkillSandboxGate,
    pub registry: CurriculumRegistry,
    pub telemetry: SkillTelemetryTracker,
    pub drift_repair: SkillDriftRepairEngine,
    trajectory_archive: Vec<NormalizedTrajectory>,
    motifs_by_skill_name: BTreeMap<String, MinedWorkflowMotif>,
}

impl VoyagerSkillCrystallizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ingests raw execution trajectories, mines recurring multi-step motifs, lifts parameterized
    /// `SKILL.md` artifacts, runs `SkillSandboxGate`, and promotes verified new skills into `self.registry`.
    pub fn ingest_and_crystallize(
        &mut self,
        new_episodes: &[ExecutionTrajectory],
        now_ms: u64,
    ) -> AutonomyResult<CrystallizationCycleReport> {
        let freshly_normalized = self.normalizer.normalize_batch(new_episodes);
        let normalized_count = freshly_normalized.len();
        self.trajectory_archive.extend(freshly_normalized);

        let motifs = self.miner.mine_motifs(&self.trajectory_archive);
        let motifs_discovered = motifs.len();

        let mut skills_promoted = Vec::new();
        let mut skills_rejected_by_gate = Vec::new();

        for motif in motifs {
            let Some(workflow) = self.parameterizer.lift_motif(&motif) else {
                continue;
            };
            // Skip if an active skill with this slug already exists in the registry.
            if self
                .registry
                .get_active(&workflow.suggested_skill_name)
                .is_some()
            {
                continue;
            }

            let artifact = self.synthesizer.synthesize(&workflow, "0.1.0", Vec::new())?;
            let verdict = self.sandbox_gate.verify_candidate(&artifact, &motif);

            if verdict.promoted_approved {
                let name = artifact.frontmatter.name.clone();
                self.registry
                    .promote_verified_skill(artifact, verdict, now_ms)?;
                self.motifs_by_skill_name.insert(name.clone(), motif);
                skills_promoted.push(name);
            } else {
                skills_rejected_by_gate
                    .push((artifact.frontmatter.name, verdict.security_findings));
            }
        }

        Ok(CrystallizationCycleReport {
            normalized_episodes: normalized_count,
            motifs_discovered,
            skills_promoted,
            skills_rejected_by_gate,
        })
    }

    /// Records a skill execution outcome and automatically triggers drift repair or deprecation
    /// if the skill's telemetry breaches health thresholds.
    pub fn record_usage_and_maintain(
        &mut self,
        event: &SkillInvocationEvent,
        hints: &DriftMigrationHints,
    ) -> AutonomyResult<(SkillHealthSnapshot, Option<SkillRepairOutcome>)> {
        let health = self.telemetry.record_invocation(event);
        if !health.needs_drift_intervention {
            return Ok((health, None));
        }

        let motif_ref = self.motifs_by_skill_name.get(&event.skill_name);
        let outcome = self.drift_repair.remediate_unhealthy_skill(
            &mut self.registry,
            &health,
            motif_ref,
            hints,
            event.timestamp_ms,
        )?;
        Ok((health, Some(outcome)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn make_git_pr_episode(
        ep_id: &str,
        branch: &str,
        commit_sha: &str,
        include_failed_noise: bool,
    ) -> ExecutionTrajectory {
        let mut steps = Vec::new();
        if include_failed_noise {
            steps.push(
                TrajectoryStep::new(0, "shell", "cargo_test", false, 800)
                    .with_arg("package", "core")
                    .mark_rolled_back(),
            );
        }
        steps.push(
            TrajectoryStep::new(1, "git", "checkout_branch", true, 120)
                .with_arg("branch", branch)
                .with_arg("remote", "origin")
                .with_pre_tag("repo_clean")
                .with_output("checked_out_ref", branch),
        );
        steps.push(
            TrajectoryStep::new(2, "git", "commit_changes", true, 250)
                .with_arg("branch", branch)
                .with_arg("profile", "release")
                .with_output("head_sha", commit_sha),
        );
        steps.push(
            TrajectoryStep::new(3, "gh", "open_pull_request", true, 400)
                .with_arg("head", branch)
                .with_arg("verified_sha", commit_sha)
                .with_arg("base", "main")
                .with_post_tag("pr_opened"),
        );

        ExecutionTrajectory::new(ep_id, "git_delivery", "env_v1", true, steps, 10_000)
    }

    #[test]
    fn voyager_mines_parameterizes_verifies_and_promotes_recurring_skill() {
        let mut crystallizer = VoyagerSkillCrystallizer::new();
        let episodes = vec![
            make_git_pr_episode("ep-1", "feat/auth", "sha_aaa111", true),
            make_git_pr_episode("ep-2", "feat/billing", "sha_bbb222", false),
            make_git_pr_episode("ep-3", "fix/timeout", "sha_ccc333", true),
        ];

        let report = crystallizer
            .ingest_and_crystallize(&episodes, 20_000)
            .unwrap();
        assert_eq!(report.normalized_episodes, 3);
        assert_eq!(report.skills_promoted.len(), 1);
        assert!(report.skills_rejected_by_gate.is_empty());

        let skill_name = &report.skills_promoted[0];
        let active = crystallizer.registry.get_active(skill_name).unwrap();
        assert_eq!(active.version, "0.1.0");
        assert_eq!(active.artifact.workflow.steps.len(), 3);

        // Notice `branch` appeared in step 0 (`branch`), step 1 (`branch`), and step 2 (`head`)
        // with identical co-variation -> unified into ONE single input parameter (`branch`)!
        // Meanwhile `verified_sha` in step 2 was piped from step 1's `head_sha` output -> StepOutputRef!
        assert_eq!(active.artifact.workflow.parameters.len(), 1);
        assert_eq!(active.artifact.workflow.parameters[0].name, "branch");

        // Verify TF-IDF + precondition tag retrieval finds our promoted skill!
        let mut tags = BTreeSet::new();
        tags.insert("repo_clean".to_string());
        let hits = crystallizer
            .registry
            .retrieve_skills("git delivery pull request", &tags, 3);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].preconditions_satisfied);
    }

    #[test]
    fn sandbox_gate_blocks_hardcoded_secret_or_unsafe_path_skills() {
        let mut bad_ep1 = make_git_pr_episode("sec-1", "feat/one", "sha_111", false);
        let mut bad_ep2 = make_git_pr_episode("sec-2", "feat/two", "sha_222", false);
        // Inject a hardcoded GitHub token constant into both episodes!
        bad_ep1.steps[0]
            .arguments
            .insert("token".into(), "ghp_superSecretTokenValue123".into());
        bad_ep2.steps[0]
            .arguments
            .insert("token".into(), "ghp_superSecretTokenValue123".into());

        let mut crystallizer = VoyagerSkillCrystallizer::new();
        let report = crystallizer
            .ingest_and_crystallize(&[bad_ep1, bad_ep2], 25_000)
            .unwrap();

        assert!(report.skills_promoted.is_empty());
        assert_eq!(report.skills_rejected_by_gate.len(), 1);
        let (_, findings) = &report.skills_rejected_by_gate[0];
        assert!(findings
            .iter()
            .any(|f| f.code == "HARDCODED_SECRET_OR_TOKEN_PATH"));
    }

    #[test]
    fn telemetry_wilson_drift_detection_triggers_automated_skill_patch_and_repromotion() {
        let mut crystallizer = VoyagerSkillCrystallizer::new();
        let episodes = vec![
            make_git_pr_episode("ep-a", "feat/search", "sha_01", false),
            make_git_pr_episode("ep-b", "feat/cache", "sha_02", false),
        ];
        let report = crystallizer
            .ingest_and_crystallize(&episodes, 30_000)
            .unwrap();
        let skill_name = report.skills_promoted[0].clone();

        // Initial healthy invocation in `env_v1`
        let ok_ev = SkillInvocationEvent {
            skill_name: skill_name.clone(),
            version: "0.1.0".into(),
            environment_fingerprint: "env_v1".into(),
            succeeded: true,
            failed_step_index: None,
            failure_diagnostic: None,
            duration_ms: 500,
            raw_steps_saved: 2,
            timestamp_ms: 31_000,
        };
        let (snap_ok, repair_none) = crystallizer
            .record_usage_and_maintain(&ok_ev, &DriftMigrationHints::new())
            .unwrap();
        assert!(!snap_ok.needs_drift_intervention);
        assert!(repair_none.is_none());

        // Environment upgrades to `env_v2` where `gh open_pull_request` renamed `--base` -> `--base_branch`!
        let hints =
            DriftMigrationHints::new().add_arg_rename("gh", "base", "base_branch");
        let mut repair_result = None;
        for i in 0..2 {
            let fail_ev = SkillInvocationEvent {
                skill_name: skill_name.clone(),
                version: "0.1.0".into(),
                environment_fingerprint: "env_v2".into(),
                succeeded: false,
                failed_step_index: Some(2),
                failure_diagnostic: Some(
                    "error: unknown flag 'base', renamed to 'base_branch'".into(),
                ),
                duration_ms: 90,
                raw_steps_saved: 0,
                timestamp_ms: 32_000 + i * 100,
            };
            let (_, rep) = crystallizer
                .record_usage_and_maintain(&fail_ev, &hints)
                .unwrap();
            if rep.is_some() {
                repair_result = rep;
            }
        }

        assert!(matches!(
            repair_result,
            Some(SkillRepairOutcome::RepairedAndPromoted {
                ref new_version,
                ..
            }) if new_version == "0.1.1"
        ));
        let promoted_v2 = crystallizer.registry.get_active(&skill_name).unwrap();
        assert_eq!(promoted_v2.version, "0.1.1");
        assert!(promoted_v2.artifact.workflow.steps[2]
            .arg_bindings
            .contains_key("base_branch"));
    }
}
