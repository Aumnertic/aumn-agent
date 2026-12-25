use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::crystallizer::parameterizer::{
    ParameterizedWorkflow, StepArgBinding,
};
use crate::autonomy_loop::crystallizer::registry::{
    CurriculumRegistry, RegisteredSkillVersion,
};
use crate::autonomy_loop::htn::contracts::{ConditionExpr, EffectOp, TaskContract};
use crate::autonomy_loop::htn::domain::{
    CompoundTask, DecompositionMethod, HtnDomain, PrimitiveOperator, SubtaskSpec, TaskSignature,
    Term,
};
use crate::autonomy_loop::AutonomyResult;

/// Summary of HTN operators and compound methods materialized from promoted Voyager skills.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDomainSyncReport {
    pub registered_compound_skills: Vec<String>,
    pub registered_step_primitives: Vec<String>,
    pub skipped_inactive_skills: Vec<String>,
}

/// Bridges `CurriculumRegistry` with `HtnDomain`, compiling active Voyager skills into high-preference
/// HTN `CompoundTask` methods so the planner reuses crystallized multi-step workflows automatically.
#[derive(Debug, Clone)]
pub struct SkillHtnAdapter {
    /// Base preference score assigned to crystallized skill methods (higher than raw default `100`).
    pub crystallized_method_preference: i64,
    /// Namespace prefix applied to auto-generated step primitives to prevent collisions with core operators.
    pub primitive_prefix: String,
}

impl Default for SkillHtnAdapter {
    fn default() -> Self {
        Self {
            crystallized_method_preference: 350,
            primitive_prefix: "voyager_step".to_string(),
        }
    }
}

impl SkillHtnAdapter {
    pub fn new(crystallized_method_preference: i64, primitive_prefix: impl Into<String>) -> Self {
        Self {
            crystallized_method_preference,
            primitive_prefix: primitive_prefix.into(),
        }
    }

    /// Compiles a single active `RegisteredSkillVersion` into `domain`, registering:
    /// 1. Atomic step `PrimitiveOperator`s for each `ParameterizedStep` with pre/post tag fluent contracts.
    /// 2. A high-preference `CompoundTask` + `DecompositionMethod` named `skill_<skill_name>` (or `target_compound` if provided).
    pub fn register_skill_in_domain(
        &self,
        domain: &mut HtnDomain,
        skill_entry: &RegisteredSkillVersion,
        target_compound_override: Option<&str>,
    ) -> AutonomyResult<(String, Vec<String>)> {
        let wf = &skill_entry.artifact.workflow;
        let param_names: Vec<String> = wf.parameters.iter().map(|p| p.name.clone()).collect();
        let compound_name = target_compound_override
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("skill_{}", skill_entry.skill_name));

        if domain.get_compound(&compound_name).is_none() {
            domain.register_compound(CompoundTask::new(
                compound_name.clone(),
                param_names.len(),
                skill_entry.artifact.frontmatter.description.clone(),
            ))?;
        }

        let mut created_primitives = Vec::new();
        let mut subtasks = Vec::with_capacity(wf.steps.len());

        for step in &wf.steps {
            let step_op_name = format!(
                "{}_{}_s{}",
                self.primitive_prefix, skill_entry.skill_name, step.step_index
            );
            let step_params = Self::collect_step_input_params(wf, step.step_index);

            if domain.get_primitive(&step_op_name).is_none() {
                let contract = self.build_step_contract(wf, step.step_index);
                let prim = PrimitiveOperator::new(
                    step_op_name.clone(),
                    step_params.clone(),
                    format!("{}:{}", step.tool_name, step.action_verb),
                )
                .with_description(format!(
                    "Crystallized step {} of `{}` v{}",
                    step.step_index, skill_entry.skill_name, skill_entry.version
                ))
                .with_cost(5)
                .with_duration_ms(400)
                .with_contract(contract);

                domain.register_primitive(prim)?;
                created_primitives.push(step_op_name.clone());
            }

            let call_terms: Vec<Term> = step_params.iter().map(Term::var).collect();
            subtasks.push(SubtaskSpec::new(
                format!("step_{}", step.step_index),
                TaskSignature::new(step_op_name, call_terms),
            ));
        }

        let method_id = format!(
            "m_voyager_{}_v{}",
            skill_entry.skill_name,
            skill_entry.version.replace('.', "_")
        );

        let tier_bonus = (skill_entry.curriculum_tier as i64) * 25;
        let method_contract = Self::build_method_contract(wf);

        let method = DecompositionMethod::new(method_id, compound_name.clone(), param_names)
            .with_preference(self.crystallized_method_preference + tier_bonus)
            .with_contract(method_contract)
            .with_total_order_subtasks(subtasks);

        domain.register_method(method)?;
        Ok((compound_name, created_primitives))
    }

    /// Synchronizes all currently `Active` skills from `registry` into a fresh or existing `HtnDomain`.
    pub fn sync_active_registry_to_domain(
        &self,
        registry: &CurriculumRegistry,
        skill_names: &[String],
        domain: &mut HtnDomain,
    ) -> AutonomyResult<SkillDomainSyncReport> {
        let mut report = SkillDomainSyncReport::default();

        for name in skill_names {
            let Some(active) = registry.get_active(name) else {
                report.skipped_inactive_skills.push(name.clone());
                continue;
            };
            let (comp_name, prims) = self.register_skill_in_domain(domain, active, None)?;
            report.registered_compound_skills.push(comp_name);
            report.registered_step_primitives.extend(prims);
        }

        Ok(report)
    }

    fn collect_step_input_params(wf: &ParameterizedWorkflow, step_index: usize) -> Vec<String> {
        let Some(step) = wf.steps.get(step_index) else {
            return Vec::new();
        };
        let mut seen = BTreeSet::new();
        let mut ordered = Vec::new();
        for binding in step.arg_bindings.values() {
            if let StepArgBinding::InputParameter { param_name } = binding
                && seen.insert(param_name.clone())
            {
                ordered.push(param_name.clone());
            }
        }
        ordered
    }

    fn build_step_contract(&self, wf: &ParameterizedWorkflow, step_index: usize) -> TaskContract {
        let mut contract = TaskContract::new();

        // Entry step checks workflow required_pre_tags; internal steps chain via synthetic pipe fluents.
        if step_index == 0 {
            for tag in &wf.required_pre_tags {
                contract = contract.with_precondition(
                    format!("pre_tag_{tag}"),
                    ConditionExpr::bool_true(format!("skill_tag.{tag}")),
                );
            }
        } else {
            let prev_done_key = format!(
                "voyager.{}.step_{}.done",
                wf.suggested_skill_name,
                step_index - 1
            );
            contract = contract.with_precondition(
                "prev_step_complete",
                ConditionExpr::bool_true(prev_done_key),
            );
        }

        let cur_done_key = format!("voyager.{}.step_{step_index}.done", wf.suggested_skill_name);
        contract = contract.with_effect(EffectOp::set_bool(cur_done_key, true));

        // Final step asserts guaranteed_post_tags into WorldState!
        if step_index + 1 == wf.steps.len() {
            for post in &wf.guaranteed_post_tags {
                let fluent = format!("skill_tag.{post}");
                contract = contract
                    .with_effect(EffectOp::set_bool(fluent.clone(), true))
                    .with_postcondition(
                        format!("post_tag_{post}"),
                        ConditionExpr::bool_true(fluent),
                    );
            }
        }

        contract
    }

    fn build_method_contract(wf: &ParameterizedWorkflow) -> TaskContract {
        let mut contract = TaskContract::new();
        for tag in &wf.required_pre_tags {
            contract = contract.with_precondition(
                format!("method_pre_{tag}"),
                ConditionExpr::bool_true(format!("skill_tag.{tag}")),
            );
        }
        for post in &wf.guaranteed_post_tags {
            contract = contract.with_postcondition(
                format!("method_post_{post}"),
                ConditionExpr::bool_true(format!("skill_tag.{post}")),
            );
        }
        contract
    }
}
