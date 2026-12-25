use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::autonomy_loop::crystallizer::pattern_miner::MinedWorkflowMotif;

/// Inferred domain type of an abstracted skill parameter slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillParamType {
    Boolean,
    Integer,
    FilePath,
    Url,
    Identifier,
    EnumStrings(Vec<String>),
    FreeText,
}

impl fmt::Display for SkillParamType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Boolean => f.write_str("boolean"),
            Self::Integer => f.write_str("integer"),
            Self::FilePath => f.write_str("file_path"),
            Self::Url => f.write_str("url"),
            Self::Identifier => f.write_str("identifier"),
            Self::EnumStrings(vals) => write!(f, "enum({})", vals.join("|")),
            Self::FreeText => f.write_str("string"),
        }
    }
}

/// Formal input parameter declaration lifted from varying concrete trajectory literals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillParameterSpec {
    pub name: String,
    pub param_type: SkillParamType,
    pub description: String,
    pub required: bool,
    pub example_values: Vec<String>,
    pub bound_locations: Vec<(usize, String)>,
}

/// Abstracted argument binding inside a parameterized workflow step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "binding_kind", rename_all = "snake_case")]
pub enum StepArgBinding {
    /// Fixed literal constant shared identically across all observed motif instances.
    Constant { value: String },
    /// Input parameter supplied by the caller (`${param_name}`).
    InputParameter { param_name: String },
    /// Piped output value produced by an earlier step inside the same workflow (`${step_k.out_key}`).
    StepOutputRef {
        producer_step: usize,
        output_key: String,
    },
}

impl StepArgBinding {
    pub fn placeholder_expr(&self) -> String {
        match self {
            Self::Constant { value } => value.clone(),
            Self::InputParameter { param_name } => format!("${{{param_name}}}"),
            Self::StepOutputRef {
                producer_step,
                output_key,
            } => format!("${{step_{producer_step}.{output_key}}}"),
        }
    }
}

/// Single lifted step inside a `ParameterizedWorkflow`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParameterizedStep {
    pub step_index: usize,
    pub tool_name: String,
    pub action_verb: String,
    pub arg_bindings: BTreeMap<String, StepArgBinding>,
    pub exported_outputs: Vec<String>,
}

/// Lifted workflow template ready for `SKILL.md` synthesis and sandbox verification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParameterizedWorkflow {
    pub source_motif_id: String,
    pub suggested_skill_name: String,
    pub goal_category: String,
    pub parameters: Vec<SkillParameterSpec>,
    pub steps: Vec<ParameterizedStep>,
    pub required_pre_tags: BTreeSet<String>,
    pub guaranteed_post_tags: BTreeSet<String>,
    pub json_schema: Value,
}

/// Concrete-to-parameterized workflow abstraction engine unifying co-varying step arguments,
/// wiring internal step-output dataflows, and generating JSON Schemas.
#[derive(Debug, Clone)]
pub struct WorkflowParameterizer {
    /// Maximum distinct values to classify a non-path, non-URL short string slot as an `EnumStrings` only
    /// when observed across at least `min_instances_for_enum` episodes.
    pub max_enum_cardinality: usize,
    pub min_instances_for_enum: usize,
}

impl Default for WorkflowParameterizer {
    fn default() -> Self {
        Self {
            max_enum_cardinality: 4,
            min_instances_for_enum: 6,
        }
    }
}

impl WorkflowParameterizer {
    /// Lifts a `MinedWorkflowMotif` and its concrete `MotifInstance`s into a `ParameterizedWorkflow`.
    pub fn lift_motif(&self, motif: &MinedWorkflowMotif) -> Option<ParameterizedWorkflow> {
        let first_inst = motif.instances.first()?;
        let step_count = first_inst.steps.len();
        if step_count == 0 {
            return None;
        }

        // 1. Identify argument slots `(step_idx, arg_key)` consistently fed by an earlier step's output
        // across ALL motif instances!
        let mut consistent_pipes: BTreeMap<(usize, String), (usize, String)> = BTreeMap::new();
        for edge in &first_inst.internal_dataflow {
            let candidate_src = (edge.producer_pos, edge.producer_output_key.clone());
            let target_slot = (edge.consumer_pos, edge.consumer_arg_key.clone());
            let holds_everywhere = motif.instances.iter().skip(1).all(|inst| {
                inst.internal_dataflow.iter().any(|e| {
                    e.consumer_pos == target_slot.0
                        && e.consumer_arg_key == target_slot.1
                        && e.producer_pos == candidate_src.0
                        && e.producer_output_key == candidate_src.1
                })
            });
            if holds_everywhere {
                consistent_pipes.insert(target_slot, candidate_src);
            }
        }

        // 2. Group remaining `(step_idx, arg_key)` slots by their per-instance value vector!
        // Slots with identical value vectors `[v_1, v_2, ..., v_k]` where `v_i` varies across episodes
        // are unified into a SINGLE input parameter!
        let mut varying_vector_groups: BTreeMap<Vec<String>, Vec<(usize, String)>> =
            BTreeMap::new();
        let mut constant_slots: BTreeMap<(usize, String), String> = BTreeMap::new();

        for step_idx in 0..step_count {
            let arg_keys: Vec<String> = first_inst.steps[step_idx]
                .arguments
                .keys()
                .cloned()
                .collect();
            for arg_key in arg_keys {
                let loc = (step_idx, arg_key.clone());
                if consistent_pipes.contains_key(&loc) {
                    continue;
                }
                let values_across_instances: Vec<String> = motif
                    .instances
                    .iter()
                    .map(|inst| {
                        inst.steps
                            .get(step_idx)
                            .and_then(|s| s.arguments.get(&arg_key))
                            .cloned()
                            .unwrap_or_default()
                    })
                    .collect();

                let unique_vals: BTreeSet<&str> =
                    values_across_instances.iter().map(String::as_str).collect();
                if unique_vals.len() <= 1 {
                    constant_slots.insert(loc, values_across_instances[0].clone());
                } else {
                    varying_vector_groups
                        .entry(values_across_instances)
                        .or_default()
                        .push(loc);
                }
            }
        }

        // 3. Assign clean snake_case parameter names, infer types, and build parameter specs.
        let mut used_param_names = BTreeSet::new();
        let mut slot_to_param: BTreeMap<(usize, String), String> = BTreeMap::new();
        let mut parameters = Vec::new();

        // Sort groups by earliest bound step index for deterministic parameter ordering.
        let mut sorted_groups: Vec<(Vec<String>, Vec<(usize, String)>)> =
            varying_vector_groups.into_iter().collect();
        sorted_groups.sort_by_key(|(_, locs)| locs[0].clone());

        for (values, locs) in sorted_groups {
            let base_key = sanitize_identifier(&locs[0].1);
            let param_name = allocate_unique_name(&base_key, &mut used_param_names);
            let param_type = self.infer_param_type(&values);

            let mut dedup_examples = Vec::new();
            for v in &values {
                if !dedup_examples.contains(v) && dedup_examples.len() < 3 {
                    dedup_examples.push(v.clone());
                }
            }

            for loc in &locs {
                slot_to_param.insert(loc.clone(), param_name.clone());
            }

            let step_refs: Vec<String> = locs
                .iter()
                .map(|(idx, k)| format!("step_{idx}.{k}"))
                .collect();
            parameters.push(SkillParameterSpec {
                name: param_name,
                param_type,
                description: format!("Input parameter bound to {}", step_refs.join(", ")),
                required: true,
                example_values: dedup_examples,
                bound_locations: locs,
            });
        }

        // 4. Construct ParameterizedStep sequence and intersection of pre/post tags across instances.
        let mut steps = Vec::with_capacity(step_count);
        for step_idx in 0..step_count {
            let proto = &first_inst.steps[step_idx];
            let mut arg_bindings = BTreeMap::new();
            for key in proto.arguments.keys() {
                let loc = (step_idx, key.clone());
                let binding = if let Some((p_step, out_k)) = consistent_pipes.get(&loc) {
                    StepArgBinding::StepOutputRef {
                        producer_step: *p_step,
                        output_key: out_k.clone(),
                    }
                } else if let Some(p_name) = slot_to_param.get(&loc) {
                    StepArgBinding::InputParameter {
                        param_name: p_name.clone(),
                    }
                } else {
                    let c_val = constant_slots.get(&loc).cloned().unwrap_or_default();
                    StepArgBinding::Constant { value: c_val }
                };
                arg_bindings.insert(key.clone(), binding);
            }

            let exported_outputs: Vec<String> = proto.output_bindings.keys().cloned().collect();
            steps.push(ParameterizedStep {
                step_index: step_idx,
                tool_name: proto.tool_name.clone(),
                action_verb: proto.action_verb.clone(),
                arg_bindings,
                exported_outputs,
            });
        }

        // Preconditions = intersection of entry pre_state_tags; postconditions = intersection of exit post_state_tags.
        let mut required_pre_tags = first_inst.steps[0].pre_state_tags.clone();
        let mut guaranteed_post_tags = first_inst.steps[step_count - 1].post_state_tags.clone();
        for inst in motif.instances.iter().skip(1) {
            if let Some(first_s) = inst.steps.first() {
                required_pre_tags.retain(|t| first_s.pre_state_tags.contains(t));
            }
            if let Some(last_s) = inst.steps.last() {
                guaranteed_post_tags.retain(|t| last_s.post_state_tags.contains(t));
            }
        }

        let suggested_skill_name = Self::derive_skill_slug(&motif.dominant_goal_category, &steps);
        let json_schema = Self::build_json_schema(&parameters);

        Some(ParameterizedWorkflow {
            source_motif_id: motif.motif_id.clone(),
            suggested_skill_name,
            goal_category: motif.dominant_goal_category.clone(),
            parameters,
            steps,
            required_pre_tags,
            guaranteed_post_tags,
            json_schema,
        })
    }

    fn infer_param_type(&self, samples: &[String]) -> SkillParamType {
        let non_empty: Vec<&str> = samples
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if non_empty.is_empty() {
            return SkillParamType::FreeText;
        }
        if non_empty
            .iter()
            .all(|s| matches!(*s, "true" | "false"))
        {
            return SkillParamType::Boolean;
        }
        if non_empty.iter().all(|s| s.parse::<i64>().is_ok()) {
            return SkillParamType::Integer;
        }
        if non_empty
            .iter()
            .all(|s| s.starts_with("http://") || s.starts_with("https://"))
        {
            return SkillParamType::Url;
        }
        if non_empty
            .iter()
            .all(|s| (s.contains('/') || s.contains('.')) && !s.contains(' '))
        {
            return SkillParamType::FilePath;
        }

        let distinct: BTreeSet<String> = non_empty.iter().map(|s| (*s).to_string()).collect();
        if samples.len() >= self.min_instances_for_enum
            && distinct.len() <= self.max_enum_cardinality
        {
            return SkillParamType::EnumStrings(distinct.into_iter().collect());
        }

        if non_empty.iter().all(|s| {
            s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':'))
        }) {
            return SkillParamType::Identifier;
        }
        SkillParamType::FreeText
    }

    fn derive_skill_slug(goal_category: &str, steps: &[ParameterizedStep]) -> String {
        let cat = sanitize_identifier(goal_category);
        let first_verb = steps
            .first()
            .map(|s| sanitize_identifier(&s.action_verb))
            .unwrap_or_else(|| "run".to_string());
        let last_verb = steps
            .last()
            .map(|s| sanitize_identifier(&s.action_verb))
            .unwrap_or_else(|| "finish".to_string());
        if first_verb == last_verb {
            format!("{cat}_{first_verb}_workflow")
        } else {
            format!("{cat}_{first_verb}_to_{last_verb}")
        }
    }

    pub fn build_json_schema(parameters: &[SkillParameterSpec]) -> Value {
        let mut props = serde_json::Map::new();
        let mut required = Vec::new();

        for p in parameters {
            let mut field_obj = serde_json::Map::new();
            field_obj.insert("description".into(), Value::String(p.description.clone()));
            match &p.param_type {
                SkillParamType::Boolean => {
                    field_obj.insert("type".into(), Value::String("boolean".into()));
                }
                SkillParamType::Integer => {
                    field_obj.insert("type".into(), Value::String("integer".into()));
                }
                SkillParamType::Url => {
                    field_obj.insert("type".into(), Value::String("string".into()));
                    field_obj.insert("format".into(), Value::String("uri".into()));
                }
                SkillParamType::FilePath => {
                    field_obj.insert("type".into(), Value::String("string".into()));
                    field_obj.insert(
                        "pattern".into(),
                        Value::String(r"^[^\0\r\n]+$".into()),
                    );
                }
                SkillParamType::Identifier => {
                    field_obj.insert("type".into(), Value::String("string".into()));
                    field_obj.insert(
                        "pattern".into(),
                        Value::String(r"^[A-Za-z0-9_.:/-]+$".into()),
                    );
                }
                SkillParamType::EnumStrings(choices) => {
                    field_obj.insert("type".into(), Value::String("string".into()));
                    field_obj.insert(
                        "enum".into(),
                        Value::Array(choices.iter().cloned().map(Value::String).collect()),
                    );
                }
                SkillParamType::FreeText => {
                    field_obj.insert("type".into(), Value::String("string".into()));
                }
            }
            if !p.example_values.is_empty() {
                field_obj.insert(
                    "examples".into(),
                    Value::Array(p.example_values.iter().cloned().map(Value::String).collect()),
                );
            }
            props.insert(p.name.clone(), Value::Object(field_obj));
            if p.required {
                required.push(Value::String(p.name.clone()));
            }
        }

        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": Value::Object(props),
            "required": Value::Array(required),
        })
    }
}

fn sanitize_identifier(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_under = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_under = false;
        } else if !prev_under && !out.is_empty() {
            out.push('_');
            prev_under = true;
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "param".to_string()
    } else if trimmed.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        format!("p_{trimmed}")
    } else {
        trimmed
    }
}

fn allocate_unique_name(base: &str, used: &mut BTreeSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    let mut idx = 2usize;
    loop {
        let cand = format!("{base}_{idx}");
        if used.insert(cand.clone()) {
            return cand;
        }
        idx += 1;
    }
}
