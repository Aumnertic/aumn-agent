use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::crystallizer::parameterizer::{
    ParameterizedWorkflow, StepArgBinding,
};
use crate::autonomy_loop::crystallizer::pattern_miner::MinedWorkflowMotif;
use crate::autonomy_loop::crystallizer::registry::{CurriculumRegistry, SkillLifecycleState};
use crate::autonomy_loop::crystallizer::sandbox_gate::SkillSandboxGate;
use crate::autonomy_loop::crystallizer::synthesizer::SkillMarkdownSynthesizer;
use crate::autonomy_loop::crystallizer::telemetry::SkillHealthSnapshot;
use crate::autonomy_loop::AutonomyResult;

/// Root-cause category classified when an active skill regresses under environment drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "drift_type", rename_all = "snake_case")]
pub enum EnvironmentDriftKind {
    /// A CLI flag or tool argument key changed (`old_key` -> `suggested_key`).
    CliFlagOrArgRenamed {
        step_index: usize,
        old_key: String,
        suggested_key: String,
    },
    /// A fixed constant path or tool name moved (`old_value` -> `new_value`).
    ConstantValueRelocated {
        step_index: usize,
        arg_key: String,
        old_value: String,
        new_value: String,
    },
    /// Environment now requires an additional precondition state tag before invoking the skill.
    MissingPreconditionGuard { required_tag: String },
    /// Unclassified or structural breakage requiring rollback or deprecation fallback to raw HTN.
    IrreparableStructuralBreakage { summary: String },
}

/// Automated remediation outcome executed by `SkillDriftRepairEngine`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "repair_outcome", rename_all = "snake_case")]
pub enum SkillRepairOutcome {
    /// Synthesized, sandbox-verified, and promoted a patched skill version (`new_version`).
    RepairedAndPromoted {
        skill_name: String,
        previous_version: String,
        new_version: String,
        applied_drift: EnvironmentDriftKind,
    },
    /// Repair patch failed sandbox verification; rolled back to an older working version.
    RolledBackToPriorVersion {
        skill_name: String,
        restored_version: String,
        reason: String,
    },
    /// Skill quarantined or deprecated so the planner falls back cleanly to raw HTN decomposition.
    DeprecatedToRawHtn {
        skill_name: String,
        new_state: SkillLifecycleState,
        reason: String,
    },
}

/// Explicit environment migration hint (learned from Reflexion or doctor probes) guiding automated skill repair.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftMigrationHints {
    /// Maps `(tool_name, deprecated_arg_key) -> replacement_arg_key`.
    pub arg_renames: BTreeMap<(String, String), String>,
    /// Maps `old_constant_literal -> relocated_constant_literal`.
    pub constant_relocations: BTreeMap<String, String>,
    /// Maps `diagnostic_substring -> additional_precondition_tag`.
    pub inferred_preconditions: BTreeMap<String, String>,
}

impl DriftMigrationHints {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_arg_rename(
        mut self,
        tool_name: impl Into<String>,
        old_arg: impl Into<String>,
        new_arg: impl Into<String>,
    ) -> Self {
        self.arg_renames
            .insert((tool_name.into(), old_arg.into()), new_arg.into());
        self
    }

    pub fn add_constant_relocation(
        mut self,
        old_val: impl Into<String>,
        new_val: impl Into<String>,
    ) -> Self {
        self.constant_relocations
            .insert(old_val.into(), new_val.into());
        self
    }

    pub fn add_precondition_rule(
        mut self,
        diagnostic_substr: impl Into<String>,
        required_tag: impl Into<String>,
    ) -> Self {
        self.inferred_preconditions
            .insert(diagnostic_substr.into(), required_tag.into());
        self
    }
}

/// Automated drift classifier, skill patch synthesizer, sandbox re-verifier, and deprecation manager.
#[derive(Debug, Clone, Default)]
pub struct SkillDriftRepairEngine {
    synthesizer: SkillMarkdownSynthesizer,
    sandbox_gate: SkillSandboxGate,
}

impl SkillDriftRepairEngine {
    pub fn new(synthesizer: SkillMarkdownSynthesizer, sandbox_gate: SkillSandboxGate) -> Self {
        Self {
            synthesizer,
            sandbox_gate,
        }
    }

    /// Diagnoses the drift category affecting `health` by correlating recent failure diagnostics
    /// against the skill's `ParameterizedWorkflow` and known `hints`.
    pub fn diagnose_drift(
        &self,
        workflow: &ParameterizedWorkflow,
        health: &SkillHealthSnapshot,
        hints: &DriftMigrationHints,
    ) -> EnvironmentDriftKind {
        let combined_diag: String = health
            .recent_failure_diagnostics
            .iter()
            .map(|(_, d)| d.as_str())
            .collect::<Vec<_>>()
            .join(" | ");
        let failed_step_hint = health
            .recent_failure_diagnostics
            .last()
            .and_then(|(idx, _)| *idx);

        // 1. Check explicit or diagnostic-parsed CLI flag / argument rename (`unknown flag --foo, use --bar`).
        for step in &workflow.steps {
            if failed_step_hint.is_some_and(|idx| idx != step.step_index) {
                continue;
            }
            for arg_k in step.arg_bindings.keys() {
                if let Some(new_k) = hints
                    .arg_renames
                    .get(&(step.tool_name.clone(), arg_k.clone()))
                {
                    return EnvironmentDriftKind::CliFlagOrArgRenamed {
                        step_index: step.step_index,
                        old_key: arg_k.clone(),
                        suggested_key: new_k.clone(),
                    };
                }
                if let Some(parsed_new) = Self::parse_rename_suggestion(&combined_diag, arg_k) {
                    return EnvironmentDriftKind::CliFlagOrArgRenamed {
                        step_index: step.step_index,
                        old_key: arg_k.clone(),
                        suggested_key: parsed_new,
                    };
                }
            }

            // 2. Check constant path/endpoint relocation.
            for (arg_k, binding) in &step.arg_bindings {
                if let StepArgBinding::Constant { value } = binding
                    && let Some(new_val) = hints.constant_relocations.get(value)
                {
                    return EnvironmentDriftKind::ConstantValueRelocated {
                        step_index: step.step_index,
                        arg_key: arg_k.clone(),
                        old_value: value.clone(),
                        new_value: new_val.clone(),
                    };
                }
            }
        }

        // 3. Check missing precondition tag rule.
        for (needle, req_tag) in &hints.inferred_preconditions {
            if combined_diag.to_ascii_lowercase().contains(&needle.to_ascii_lowercase())
                && !workflow.required_pre_tags.contains(req_tag)
            {
                return EnvironmentDriftKind::MissingPreconditionGuard {
                    required_tag: req_tag.clone(),
                };
            }
        }

        EnvironmentDriftKind::IrreparableStructuralBreakage {
            summary: if combined_diag.is_empty() {
                format!(
                    "Wilson lower bound {:.2} fell below threshold across {} failures",
                    health.wilson_lower_bound_95, health.failures
                )
            } else {
                combined_diag
            },
        }
    }

    /// Executes self-repair or graceful deprecation for an unhealthy active skill in `registry`:
    /// 1. Classifies `EnvironmentDriftKind`.
    /// 2. If patchable, mutates a cloned `ParameterizedWorkflow` + migrated `MinedWorkflowMotif` fixtures,
    ///    bumps patch version (`x.y.z -> x.y.(z+1)`), re-verifies via `SkillSandboxGate`, and promotes!
    /// 3. Otherwise attempts rollback to an earlier superseded version, or deprecates to raw HTN planning.
    pub fn remediate_unhealthy_skill(
        &self,
        registry: &mut CurriculumRegistry,
        health: &SkillHealthSnapshot,
        originating_motif: Option<&MinedWorkflowMotif>,
        hints: &DriftMigrationHints,
        now_ms: u64,
    ) -> AutonomyResult<SkillRepairOutcome> {
        let Some(active_entry) = registry.get_active(&health.skill_name).cloned() else {
            return Ok(SkillRepairOutcome::DeprecatedToRawHtn {
                skill_name: health.skill_name.clone(),
                new_state: SkillLifecycleState::Deprecated,
                reason: "skill already inactive".to_string(),
            });
        };

        let diagnosis =
            self.diagnose_drift(&active_entry.artifact.workflow, health, hints);

        if let Some((patched_workflow, patched_motif)) = self.apply_workflow_patch(
            &active_entry.artifact.workflow,
            originating_motif,
            &diagnosis,
        ) {
            let next_ver = bump_patch_semver(&active_entry.version);
            let prereqs = active_entry.artifact.frontmatter.prerequisite_skills.clone();
            let candidate_artifact =
                self.synthesizer
                    .synthesize(&patched_workflow, &next_ver, prereqs)?;
            let verdict = self
                .sandbox_gate
                .verify_candidate(&candidate_artifact, &patched_motif);

            if verdict.promoted_approved {
                registry.promote_verified_skill(candidate_artifact, verdict, now_ms)?;
                return Ok(SkillRepairOutcome::RepairedAndPromoted {
                    skill_name: health.skill_name.clone(),
                    previous_version: active_entry.version,
                    new_version: next_ver,
                    applied_drift: diagnosis,
                });
            }
        }

        // Patch unavailable or rejected by SandboxGate -> try rolling back to a known-good prior version,
        // else deprecate cleanly so the autonomous planner falls back to raw HTN decomposition.
        if let Some(restored_ver) = registry.rollback_to_previous(&health.skill_name)? {
            return Ok(SkillRepairOutcome::RolledBackToPriorVersion {
                skill_name: health.skill_name.clone(),
                restored_version: restored_ver,
                reason: format!("auto-repair unverified for drift: {diagnosis:?}"),
            });
        }

        let target_state = if health.environment_drifted {
            SkillLifecycleState::Deprecated
        } else {
            SkillLifecycleState::Quarantined
        };
        let reason = format!("deprecated after unrepairable drift: {diagnosis:?}");
        let _ = registry.quarantine_or_deprecate(&health.skill_name, target_state, &reason);

        Ok(SkillRepairOutcome::DeprecatedToRawHtn {
            skill_name: health.skill_name.clone(),
            new_state: target_state,
            reason,
        })
    }

    fn apply_workflow_patch(
        &self,
        workflow: &ParameterizedWorkflow,
        motif_opt: Option<&MinedWorkflowMotif>,
        drift: &EnvironmentDriftKind,
    ) -> Option<(ParameterizedWorkflow, MinedWorkflowMotif)> {
        let mut wf = workflow.clone();
        let mut motif = motif_opt?.clone();

        match drift {
            EnvironmentDriftKind::CliFlagOrArgRenamed {
                step_index,
                old_key,
                suggested_key,
            } => {
                let step = wf.steps.get_mut(*step_index)?;
                let binding = step.arg_bindings.remove(old_key)?;
                step.arg_bindings.insert(suggested_key.clone(), binding);

                for p in &mut wf.parameters {
                    for loc in &mut p.bound_locations {
                        if loc.0 == *step_index && &loc.1 == old_key {
                            loc.1 = suggested_key.clone();
                        }
                    }
                }
                for inst in &mut motif.instances {
                    if let Some(s) = inst.steps.get_mut(*step_index)
                        && let Some(val) = s.arguments.remove(old_key)
                    {
                        s.arguments.insert(suggested_key.clone(), val);
                    }
                }
                Some((wf, motif))
            }
            EnvironmentDriftKind::ConstantValueRelocated {
                step_index,
                arg_key,
                new_value,
                ..
            } => {
                let step = wf.steps.get_mut(*step_index)?;
                step.arg_bindings.insert(
                    arg_key.clone(),
                    StepArgBinding::Constant {
                        value: new_value.clone(),
                    },
                );
                for inst in &mut motif.instances {
                    if let Some(s) = inst.steps.get_mut(*step_index) {
                        s.arguments.insert(arg_key.clone(), new_value.clone());
                    }
                }
                Some((wf, motif))
            }
            EnvironmentDriftKind::MissingPreconditionGuard { required_tag } => {
                wf.required_pre_tags.insert(required_tag.clone());
                for inst in &mut motif.instances {
                    if let Some(first_s) = inst.steps.first_mut() {
                        first_s.pre_state_tags.insert(required_tag.clone());
                    }
                }
                Some((wf, motif))
            }
            EnvironmentDriftKind::IrreparableStructuralBreakage { .. } => None,
        }
    }

    /// Parses common CLI deprecation hints like `flag 'old_arg' renamed to 'new_arg'` or `use --new_arg instead of --old_arg`.
    fn parse_rename_suggestion(diagnostic: &str, old_key: &str) -> Option<String> {
        if !diagnostic.contains(old_key) {
            return None;
        }
        for marker in ["renamed to ", "use --", "replaced by "] {
            if let Some((_, after)) = diagnostic.split_once(marker) {
                let token: String = after
                    .trim_start_matches(['\'', '"', '`', '-'])
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                    .collect();
                if !token.is_empty() && token != old_key {
                    return Some(token);
                }
            }
        }
        None
    }
}

pub fn bump_patch_semver(version: &str) -> String {
    let parts: Vec<&str> = version.trim().split('.').collect();
    if parts.len() == 3
        && let (Ok(maj), Ok(min), Ok(pat)) = (
            parts[0].parse::<u32>(),
            parts[1].parse::<u32>(),
            parts[2].parse::<u32>(),
        )
    {
        return format!("{maj}.{min}.{}", pat + 1);
    }
    format!("{version}.1")
}
