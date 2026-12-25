use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::crystallizer::registry::CurriculumRegistry;
use crate::autonomy_loop::crystallizer::telemetry::SkillTelemetryTracker;
use crate::autonomy_loop::htn::domain::HtnDomain;

/// Rationale explaining why `VoyagerCurriculumGenerator` proposed a practice or composition task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "gap_kind", rename_all = "snake_case")]
pub enum SkillGapDescriptor {
    /// An `HtnDomain` operator or tool binding has zero coverage in the active `CurriculumRegistry`.
    UncoveredToolBinding { tool_binding: String },
    /// Two reliable active skills share compatible postcondition -> precondition state tags and can be composed!
    CompositionalBridgeOpportunity {
        upstream_skill: String,
        downstream_skill: String,
        shared_tags: Vec<String>,
    },
    /// An active skill has too few runtime samples to achieve high Wilson confidence.
    CalibrationSamplesNeeded {
        skill_name: String,
        current_invocations: u64,
        target_invocations: u64,
    },
}

/// Self-directed exploration task proposed by Voyager's automatic curriculum engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CurriculumTaskProposal {
    pub proposal_id: String,
    pub title: String,
    pub target_tier: usize,
    pub expected_learning_value: f64,
    pub gap: SkillGapDescriptor,
    pub required_entry_tags: Vec<String>,
    pub target_exit_tags: Vec<String>,
}

/// Tuning parameters for Voyager-style automatic curriculum task generation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CurriculumGeneratorConfig {
    pub min_wilson_for_composition: f64,
    pub target_calibration_samples: u64,
    pub max_proposals: usize,
}

impl Default for CurriculumGeneratorConfig {
    fn default() -> Self {
        Self {
            min_wilson_for_composition: 0.60,
            target_calibration_samples: 5,
            max_proposals: 10,
        }
    }
}

/// Voyager-inspired Automatic Curriculum Generator proposing progressive skill-discovery,
/// calibration, and hierarchical composition tasks at the frontier of the agent's capability graph.
#[derive(Debug, Clone, Default)]
pub struct VoyagerCurriculumGenerator {
    pub config: CurriculumGeneratorConfig,
}

impl VoyagerCurriculumGenerator {
    pub fn new(config: CurriculumGeneratorConfig) -> Self {
        Self { config }
    }

    /// Analyzes `domain`, `registry`, and `telemetry` to propose up to `max_proposals` ranked
    /// frontier learning tasks.
    pub fn propose_frontier_curriculum(
        &self,
        domain: &HtnDomain,
        known_operator_names: &[String],
        registry: &CurriculumRegistry,
        telemetry: &SkillTelemetryTracker,
        active_skill_names: &[String],
    ) -> Vec<CurriculumTaskProposal> {
        let mut proposals = Vec::new();
        let mut covered_tools = BTreeSet::new();
        let mut active_entries = Vec::new();

        for sname in active_skill_names {
            if let Some(entry) = registry.get_active(sname) {
                for step in &entry.artifact.workflow.steps {
                    covered_tools.insert(step.tool_name.clone());
                    covered_tools.insert(format!("{}:{}", step.tool_name, step.action_verb));
                }
                active_entries.push(entry);
            }
        }

        // 1. Identify uncovered primitive tool bindings in `domain` (Tier-0 exploration frontier).
        for op_name in known_operator_names {
            let Some(prim) = domain.get_primitive(op_name) else {
                continue;
            };
            if !covered_tools.contains(&prim.tool_binding) {
                let id = format!("curr_explore_{}", proposals.len() + 1);
                proposals.push(CurriculumTaskProposal {
                    proposal_id: id,
                    title: format!(
                        "Explore and crystallize base workflow using `{}` (`{}`)",
                        prim.name, prim.tool_binding
                    ),
                    target_tier: 0,
                    expected_learning_value: 0.85,
                    gap: SkillGapDescriptor::UncoveredToolBinding {
                        tool_binding: prim.tool_binding.clone(),
                    },
                    required_entry_tags: Vec::new(),
                    target_exit_tags: vec![format!("mastered_{}", prim.name)],
                });
            }
        }

        // 2. Identify compositional bridges (`Skill A` postconditions intersect `Skill B` preconditions!).
        for (i, up) in active_entries.iter().enumerate() {
            let up_reliable = telemetry
                .snapshot(&up.skill_name, &up.version)
                .is_none_or(|s| {
                    s.total_invocations < 2
                        || s.wilson_lower_bound_95 >= self.config.min_wilson_for_composition
                });
            if !up_reliable {
                continue;
            }

            for (j, down) in active_entries.iter().enumerate() {
                if i == j {
                    continue;
                }
                // Skip if `down` already declares `up` as a prerequisite!
                if down
                    .artifact
                    .frontmatter
                    .prerequisite_skills
                    .contains(&up.skill_name)
                {
                    continue;
                }

                let shared: Vec<String> = up
                    .artifact
                    .workflow
                    .guaranteed_post_tags
                    .intersection(&down.artifact.workflow.required_pre_tags)
                    .cloned()
                    .collect();

                if !shared.is_empty() {
                    let target_tier = up.curriculum_tier.max(down.curriculum_tier) + 1;
                    let id = format!("curr_compose_{}", proposals.len() + 1);
                    let value = 0.90 + 0.05 * (shared.len() as f64) + 0.04 * (target_tier as f64);

                    proposals.push(CurriculumTaskProposal {
                        proposal_id: id,
                        title: format!(
                            "Compose Tier-{target_tier} workflow chaining `{}` -> `{}`",
                            up.skill_name, down.skill_name
                        ),
                        target_tier,
                        expected_learning_value: value.min(1.5),
                        gap: SkillGapDescriptor::CompositionalBridgeOpportunity {
                            upstream_skill: up.skill_name.clone(),
                            downstream_skill: down.skill_name.clone(),
                            shared_tags: shared,
                        },
                        required_entry_tags: up
                            .artifact
                            .workflow
                            .required_pre_tags
                            .iter()
                            .cloned()
                            .collect(),
                        target_exit_tags: down
                            .artifact
                            .workflow
                            .guaranteed_post_tags
                            .iter()
                            .cloned()
                            .collect(),
                    });
                }
            }
        }

        // 3. Identify under-sampled skills needing calibration episodes.
        for entry in &active_entries {
            let count = telemetry
                .snapshot(&entry.skill_name, &entry.version)
                .map_or(0, |s| s.total_invocations);
            if count < self.config.target_calibration_samples {
                let deficit = self.config.target_calibration_samples - count;
                let id = format!("curr_calib_{}", proposals.len() + 1);
                proposals.push(CurriculumTaskProposal {
                    proposal_id: id,
                    title: format!(
                        "Run {deficit} calibration episodes for `{}` v{}",
                        entry.skill_name, entry.version
                    ),
                    target_tier: entry.curriculum_tier,
                    expected_learning_value: 0.55 + 0.05 * (deficit as f64),
                    gap: SkillGapDescriptor::CalibrationSamplesNeeded {
                        skill_name: entry.skill_name.clone(),
                        current_invocations: count,
                        target_invocations: self.config.target_calibration_samples,
                    },
                    required_entry_tags: entry
                        .artifact
                        .workflow
                        .required_pre_tags
                        .iter()
                        .cloned()
                        .collect(),
                    target_exit_tags: entry
                        .artifact
                        .workflow
                        .guaranteed_post_tags
                        .iter()
                        .cloned()
                        .collect(),
                });
            }
        }

        proposals.sort_by(|a, b| {
            b.expected_learning_value
                .partial_cmp(&a.expected_learning_value)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.proposal_id.cmp(&b.proposal_id))
        });
        proposals.truncate(self.config.max_proposals);
        proposals
    }
}
