use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::crystallizer::parameterizer::{
    ParameterizedStep, ParameterizedWorkflow, SkillParamType, SkillParameterSpec, StepArgBinding,
};
use crate::autonomy_loop::{AutonomyError, AutonomyResult};

/// YAML frontmatter header embedded at the top of a crystallized `SKILL.md` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillFrontmatter {
    pub name: String,
    pub version: String,
    pub description: String,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub preconditions: Vec<String>,
    #[serde(default)]
    pub postconditions: Vec<String>,
    #[serde(default)]
    pub prerequisite_skills: Vec<String>,
}

/// Complete crystallized skill package containing `SKILL.md`, structured workflow, and JSON Schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SynthesizedSkillArtifact {
    pub frontmatter: SkillFrontmatter,
    pub workflow: ParameterizedWorkflow,
    pub skill_markdown: String,
}

/// Concrete step invocation produced by binding caller arguments + piped step outputs to a skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConcreteSkillStepCall {
    pub step_index: usize,
    pub tool_name: String,
    pub action_verb: String,
    pub resolved_args: BTreeMap<String, String>,
}

/// `SKILL.md` + parameterized workflow template synthesizer, round-trip parser, and safe binder.
#[derive(Debug, Clone)]
pub struct SkillMarkdownSynthesizer {
    pub default_roles: Vec<String>,
    pub forbid_shell_metacharacters_in_identifiers: bool,
}

impl Default for SkillMarkdownSynthesizer {
    fn default() -> Self {
        Self {
            default_roles: vec!["main".to_string(), "assistant_worker".to_string()],
            forbid_shell_metacharacters_in_identifiers: true,
        }
    }
}

impl SkillMarkdownSynthesizer {
    /// Synthesizes a versioned `SynthesizedSkillArtifact` (`SKILL.md` + embedded workflow spec)
    /// from a `ParameterizedWorkflow`.
    pub fn synthesize(
        &self,
        workflow: &ParameterizedWorkflow,
        version: &str,
        prerequisite_skills: Vec<String>,
    ) -> AutonomyResult<SynthesizedSkillArtifact> {
        let frontmatter = SkillFrontmatter {
            name: workflow.suggested_skill_name.clone(),
            version: version.to_string(),
            description: format!(
                "Auto-crystallized {}-step `{}` workflow ({} parameters)",
                workflow.steps.len(),
                workflow.goal_category,
                workflow.parameters.len()
            ),
            roles: self.default_roles.clone(),
            category: workflow.goal_category.clone(),
            preconditions: workflow.required_pre_tags.iter().cloned().collect(),
            postconditions: workflow.guaranteed_post_tags.iter().cloned().collect(),
            prerequisite_skills,
        };

        let yaml_header = serde_yaml_ng::to_string(&frontmatter)
            .map_err(|e| AutonomyError::Persistence(format!("YAML frontmatter encode failed: {e}")))?;

        let mut md = String::new();
        md.push_str("---\n");
        md.push_str(yaml_header.trim());
        md.push_str("\n---\n\n");

        let _ = writeln!(&mut md, "# Skill: `{}`\n", frontmatter.name);
        let _ = writeln!(&mut md, "{}\n", frontmatter.description);

        if !frontmatter.preconditions.is_empty() {
            md.push_str("## Preconditions\n");
            for pre in &frontmatter.preconditions {
                let _ = writeln!(&mut md, "- `{pre}`");
            }
            md.push('\n');
        }

        md.push_str("## Parameters\n");
        if workflow.parameters.is_empty() {
            md.push_str("_No external input parameters required._\n\n");
        } else {
            for param in &workflow.parameters {
                let req_badge = if param.required { "required" } else { "optional" };
                let _ = writeln!(
                    &mut md,
                    "- **`{}`** (`{}`, {req_badge}): {}",
                    param.name, param.param_type, param.description
                );
            }
            md.push('\n');
        }

        md.push_str("## Workflow Steps\n");
        for step in &workflow.steps {
            let rendered_args: Vec<String> = step
                .arg_bindings
                .iter()
                .map(|(k, b)| format!("{k}=\"{}\"", b.placeholder_expr()))
                .collect();
            let _ = writeln!(
                &mut md,
                "{}. `{}:{}`({})",
                step.step_index + 1,
                step.tool_name,
                step.action_verb,
                rendered_args.join(", ")
            );
        }
        md.push('\n');

        if !frontmatter.postconditions.is_empty() {
            md.push_str("## Postconditions\n");
            for post in &frontmatter.postconditions {
                let _ = writeln!(&mut md, "- `{post}`");
            }
            md.push('\n');
        }

        let workflow_json = serde_json::to_string_pretty(workflow).map_err(|e| {
            AutonomyError::Persistence(format!("workflow template JSON encode failed: {e}"))
        })?;
        md.push_str("## Machine Workflow Specification\n```json\n");
        md.push_str(&workflow_json);
        md.push_str("\n```\n");

        Ok(SynthesizedSkillArtifact {
            frontmatter,
            workflow: workflow.clone(),
            skill_markdown: md,
        })
    }

    /// Parses a `SKILL.md` document back into a `SynthesizedSkillArtifact`, validating YAML
    /// frontmatter and embedded machine workflow JSON consistency.
    pub fn parse_skill_markdown(markdown: &str) -> AutonomyResult<SynthesizedSkillArtifact> {
        let trimmed = markdown.trim_start();
        let Some(after_open) = trimmed.strip_prefix("---\n") else {
            return Err(AutonomyError::MarkdownParse {
                line: 1,
                message: "SKILL.md missing opening `---` YAML frontmatter delimiter".to_string(),
            });
        };
        let Some((yaml_block, body)) = after_open.split_once("\n---\n") else {
            return Err(AutonomyError::MarkdownParse {
                line: 2,
                message: "SKILL.md missing closing `---` YAML frontmatter delimiter".to_string(),
            });
        };

        let frontmatter: SkillFrontmatter = serde_yaml_ng::from_str(yaml_block).map_err(|e| {
            AutonomyError::MarkdownParse {
                line: 2,
                message: format!("invalid SKILL.md YAML frontmatter: {e}"),
            }
        })?;

        let Some((_, after_fence)) = body.split_once("```json\n") else {
            return Err(AutonomyError::MarkdownParse {
                line: 10,
                message: "SKILL.md missing ```json machine workflow block".to_string(),
            });
        };
        let Some((json_payload, _)) = after_fence.split_once("\n```") else {
            return Err(AutonomyError::MarkdownParse {
                line: 12,
                message: "unclosed ```json machine workflow block".to_string(),
            });
        };

        let workflow: ParameterizedWorkflow =
            serde_json::from_str(json_payload).map_err(|e| AutonomyError::MarkdownParse {
                line: 12,
                message: format!("invalid workflow JSON specification: {e}"),
            })?;

        Ok(SynthesizedSkillArtifact {
            frontmatter,
            workflow,
            skill_markdown: markdown.to_string(),
        })
    }

    /// Validates `caller_inputs` against `workflow.parameters` (type checking + injection/path-escape
    /// sanitization) and binds step-by-step calls using `simulated_step_outputs` for piped references.
    pub fn bind_and_instantiate(
        &self,
        workflow: &ParameterizedWorkflow,
        caller_inputs: &BTreeMap<String, String>,
        step_outputs_by_index: &BTreeMap<(usize, String), String>,
    ) -> AutonomyResult<Vec<ConcreteSkillStepCall>> {
        for param in &workflow.parameters {
            match caller_inputs.get(&param.name) {
                None if param.required => {
                    return Err(AutonomyError::ContractFailed {
                        target: workflow.suggested_skill_name.clone(),
                        details: format!("missing required skill parameter `{}`", param.name),
                    });
                }
                None => {}
                Some(val) => {
                    self.validate_parameter_value(
                        &workflow.suggested_skill_name,
                        param,
                        val,
                    )?;
                }
            }
        }

        let mut concrete_calls = Vec::with_capacity(workflow.steps.len());
        for step in &workflow.steps {
            concrete_calls.push(self.bind_single_step(
                &workflow.suggested_skill_name,
                step,
                caller_inputs,
                step_outputs_by_index,
            )?);
        }
        Ok(concrete_calls)
    }

    pub fn bind_single_step(
        &self,
        skill_name: &str,
        step: &ParameterizedStep,
        caller_inputs: &BTreeMap<String, String>,
        step_outputs_by_index: &BTreeMap<(usize, String), String>,
    ) -> AutonomyResult<ConcreteSkillStepCall> {
        let mut resolved_args = BTreeMap::new();
        for (arg_k, binding) in &step.arg_bindings {
            let val = match binding {
                StepArgBinding::Constant { value } => value.clone(),
                StepArgBinding::InputParameter { param_name } => caller_inputs
                    .get(param_name)
                    .cloned()
                    .ok_or_else(|| AutonomyError::UnboundVariable {
                        variable: param_name.clone(),
                        context: format!("{skill_name} step {}", step.step_index),
                    })?,
                StepArgBinding::StepOutputRef {
                    producer_step,
                    output_key,
                } => step_outputs_by_index
                    .get(&(*producer_step, output_key.clone()))
                    .cloned()
                    .ok_or_else(|| AutonomyError::UnboundVariable {
                        variable: format!("step_{producer_step}.{output_key}"),
                        context: format!("{skill_name} step {}", step.step_index),
                    })?,
            };
            resolved_args.insert(arg_k.clone(), val);
        }

        Ok(ConcreteSkillStepCall {
            step_index: step.step_index,
            tool_name: step.tool_name.clone(),
            action_verb: step.action_verb.clone(),
            resolved_args,
        })
    }

    pub fn validate_parameter_value(
        &self,
        skill_name: &str,
        spec: &SkillParameterSpec,
        value: &str,
    ) -> AutonomyResult<()> {
        if value.contains('\0') {
            return Err(AutonomyError::ContractFailed {
                target: skill_name.to_string(),
                details: format!("parameter `{}` contains NUL byte", spec.name),
            });
        }

        match &spec.param_type {
            SkillParamType::Boolean => {
                if !matches!(value, "true" | "false") {
                    return Err(AutonomyError::ContractFailed {
                        target: skill_name.to_string(),
                        details: format!(
                            "parameter `{}` expected boolean, got `{value}`",
                            spec.name
                        ),
                    });
                }
            }
            SkillParamType::Integer => {
                if value.parse::<i64>().is_err() {
                    return Err(AutonomyError::ContractFailed {
                        target: skill_name.to_string(),
                        details: format!(
                            "parameter `{}` expected integer, got `{value}`",
                            spec.name
                        ),
                    });
                }
            }
            SkillParamType::FilePath => {
                if value.contains("../")
                    || value.starts_with("/etc/")
                    || value.starts_with("/opt/antigravity/tokens")
                    || (self.forbid_shell_metacharacters_in_identifiers
                        && contains_shell_injection_tokens(value))
                {
                    return Err(AutonomyError::ContractFailed {
                        target: skill_name.to_string(),
                        details: format!(
                            "parameter `{}` rejected unsafe file path `{value}`",
                            spec.name
                        ),
                    });
                }
            }
            SkillParamType::Url => {
                if !(value.starts_with("https://") || value.starts_with("http://"))
                    || value.chars().any(char::is_whitespace)
                {
                    return Err(AutonomyError::ContractFailed {
                        target: skill_name.to_string(),
                        details: format!("parameter `{}` expected valid HTTP(S) URL", spec.name),
                    });
                }
            }
            SkillParamType::Identifier => {
                if value.is_empty()
                    || !value
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.' | '/'))
                    || value.contains("../")
                {
                    return Err(AutonomyError::ContractFailed {
                        target: skill_name.to_string(),
                        details: format!(
                            "parameter `{}` rejected invalid identifier `{value}`",
                            spec.name
                        ),
                    });
                }
            }
            SkillParamType::EnumStrings(allowed) => {
                if !allowed.iter().any(|a| a == value) {
                    return Err(AutonomyError::ContractFailed {
                        target: skill_name.to_string(),
                        details: format!(
                            "parameter `{}` value `{value}` not in allowed set [{}]",
                            spec.name,
                            allowed.join(", ")
                        ),
                    });
                }
            }
            SkillParamType::FreeText => {
                if self.forbid_shell_metacharacters_in_identifiers
                    && (value.contains("$(") || value.contains('`'))
                {
                    return Err(AutonomyError::ContractFailed {
                        target: skill_name.to_string(),
                        details: format!(
                            "parameter `{}` rejected command-substitution token",
                            spec.name
                        ),
                    });
                }
            }
        }
        Ok(())
    }
}

fn contains_shell_injection_tokens(s: &str) -> bool {
    s.contains(';')
        || s.contains("&&")
        || s.contains("||")
        || s.contains('|')
        || s.contains('`')
        || s.contains("$(")
        || s.contains('\n')
        || s.contains('\r')
}
