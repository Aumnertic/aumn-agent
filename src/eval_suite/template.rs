use std::collections::{BTreeMap, BTreeSet};

use crate::eval_suite::error::{EvalResult, EvalSuiteError};
use crate::eval_suite::spec::BenchmarkTask;

/// Safe template interpolator supporting `{{var}}`, `{{var:-default}}`, and filter pipes
/// (`trim`, `lower`, `upper`, `slug`, `json`, `first_line`, `collapse_ws`, `len`).
#[derive(Debug, Clone, Default)]
pub struct TemplateEngine {
    pub strict: bool,
}

impl TemplateEngine {
    pub fn new(strict: bool) -> Self {
        Self { strict }
    }

    /// Scans `input` and extracts all variable names referenced inside `{{ ... }}` placeholders
    /// along with a boolean flag indicating whether each variable has a `:-default` fallback.
    pub fn extract_variables(input: &str) -> EvalResult<BTreeMap<String, bool>> {
        let mut found = BTreeMap::new();
        if !input.contains("{{") {
            return Ok(found);
        }
        let mut cursor = 0;
        let bytes = input.as_bytes();
        while cursor < bytes.len() {
            let Some(rel_open) = input[cursor..].find("{{") else {
                break;
            };
            let open_idx = cursor + rel_open;
            let after_open = open_idx + 2;
            let Some(rel_close) = input[after_open..].find("}}") else {
                return Err(EvalSuiteError::Template {
                    template: input.to_owned(),
                    reason: format!("unclosed `{{{{` at byte offset {open_idx}"),
                });
            };
            let close_idx = after_open + rel_close;
            let expr = input[after_open..close_idx].trim();
            let head = expr.split('|').next().unwrap_or("").trim();
            if head.is_empty() {
                return Err(EvalSuiteError::Template {
                    template: input.to_owned(),
                    reason: "empty template expression `{{}}`".to_string(),
                });
            }
            let (var_name, has_fallback) = match head.split_once(":-") {
                Some((name, _)) => (name.trim(), true),
                None => (head, false),
            };
            let entry = found.entry(var_name.to_owned()).or_insert(true);
            if !has_fallback {
                *entry = false;
            }
            cursor = close_idx + 2;
        }
        Ok(found)
    }

    /// Returns any required variables (without `:-default`) referenced across `task` that are missing from `available_vars`.
    pub fn find_unbound_task_variables(
        task: &BenchmarkTask,
        available_vars: &BTreeSet<String>,
    ) -> EvalResult<Vec<String>> {
        let mut missing = BTreeSet::new();
        let mut check_str = |s: &str| -> EvalResult<()> {
            for (var, has_default) in Self::extract_variables(s)? {
                if !has_default && !available_vars.contains(&var) {
                    missing.insert(var);
                }
            }
            Ok(())
        };

        check_str(&task.title)?;
        check_str(&task.description)?;
        if let Some(sys) = &task.system_prompt {
            check_str(sys)?;
        }
        for turn in &task.turns {
            check_str(&turn.content)?;
            for msg in &turn.inject_inbox {
                check_str(&msg.subject)?;
                check_str(&msg.body)?;
            }
            for file in &turn.inject_files {
                check_str(&file.path)?;
                check_str(&file.content)?;
            }
        }
        if let Some(persona) = &task.user_persona {
            check_str(&persona.goal)?;
            check_str(&persona.opening_message)?;
            for rule in &persona.follow_up_rules {
                check_str(&rule.reply_template)?;
            }
        }
        for file in &task.world_seed.files {
            check_str(&file.path)?;
            check_str(&file.content)?;
        }
        for ev in &task.world_seed.calendar_events {
            check_str(&ev.title)?;
            check_str(&ev.description)?;
        }
        for msg in &task.world_seed.inbox_messages {
            check_str(&msg.subject)?;
            check_str(&msg.body)?;
        }
        for req in &task.expected.required_substrings {
            check_str(req)?;
        }
        for forb in &task.expected.forbidden_substrings {
            check_str(forb)?;
        }
        if let Some(ref_ans) = &task.expected.reference_answer {
            check_str(ref_ans)?;
        }
        Ok(missing.into_iter().collect())
    }

    pub fn render(&self, input: &str, vars: &BTreeMap<String, String>) -> EvalResult<String> {
        if !input.contains("{{") {
            return Ok(input.to_owned());
        }
        let mut out = String::with_capacity(input.len());
        let mut cursor = 0;
        let bytes = input.as_bytes();
        while cursor < bytes.len() {
            if let Some(rel_open) = input[cursor..].find("{{") {
                let open_idx = cursor + rel_open;
                out.push_str(&input[cursor..open_idx]);
                let after_open = open_idx + 2;
                let Some(rel_close) = input[after_open..].find("}}") else {
                    return Err(EvalSuiteError::Template {
                        template: input.to_owned(),
                        reason: format!("unclosed `{{{{` at byte offset {open_idx}"),
                    });
                };
                let close_idx = after_open + rel_close;
                let expr = input[after_open..close_idx].trim();
                let rendered = self.eval_expr(expr, vars, input)?;
                out.push_str(&rendered);
                cursor = close_idx + 2;
            } else {
                out.push_str(&input[cursor..]);
                break;
            }
        }
        Ok(out)
    }

    fn eval_expr(
        &self,
        expr: &str,
        vars: &BTreeMap<String, String>,
        full_template: &str,
    ) -> EvalResult<String> {
        let mut segments = expr.split('|').map(str::trim);
        let head = segments.next().unwrap_or("");
        if head.is_empty() {
            return Err(EvalSuiteError::Template {
                template: full_template.to_owned(),
                reason: "empty template expression `{{}}`".to_string(),
            });
        }

        let (var_name, fallback) = if let Some((name, def)) = head.split_once(":-") {
            (name.trim(), Some(def))
        } else {
            (head, None)
        };

        let mut value = match vars.get(var_name) {
            Some(found) => found.clone(),
            None => match fallback {
                Some(def) => def.to_owned(),
                None if !self.strict => String::new(),
                None => {
                    return Err(EvalSuiteError::Template {
                        template: full_template.to_owned(),
                        reason: format!("missing template variable `{var_name}`"),
                    });
                }
            },
        };

        for filter in segments {
            value = apply_filter(&value, filter, full_template)?;
        }
        Ok(value)
    }

    /// Clones and renders all templated fields of a task using merged suite -> task -> matrix variables.
    pub fn materialize_task(
        &self,
        task: &BenchmarkTask,
        vars: &BTreeMap<String, String>,
    ) -> EvalResult<BenchmarkTask> {
        let mut cloned = task.clone();
        cloned.title = self.render(&cloned.title, vars)?;
        cloned.description = self.render(&cloned.description, vars)?;
        if let Some(sys) = &cloned.system_prompt {
            cloned.system_prompt = Some(self.render(sys, vars)?);
        }
        for turn in &mut cloned.turns {
            turn.content = self.render(&turn.content, vars)?;
            for msg in &mut turn.inject_inbox {
                msg.subject = self.render(&msg.subject, vars)?;
                msg.body = self.render(&msg.body, vars)?;
            }
            for file in &mut turn.inject_files {
                file.path = self.render(&file.path, vars)?;
                file.content = self.render(&file.content, vars)?;
            }
        }
        if let Some(persona) = &mut cloned.user_persona {
            let mut persona_vars = vars.clone();
            for (k, v) in &persona.private_facts {
                persona_vars.insert(k.clone(), v.clone());
            }
            persona.goal = self.render(&persona.goal, &persona_vars)?;
            persona.opening_message = self.render(&persona.opening_message, &persona_vars)?;
            for rule in &mut persona.follow_up_rules {
                rule.reply_template = self.render(&rule.reply_template, &persona_vars)?;
            }
        }
        for file in &mut cloned.world_seed.files {
            file.path = self.render(&file.path, vars)?;
            file.content = self.render(&file.content, vars)?;
        }
        for ev in &mut cloned.world_seed.calendar_events {
            ev.title = self.render(&ev.title, vars)?;
            ev.description = self.render(&ev.description, vars)?;
        }
        for msg in &mut cloned.world_seed.inbox_messages {
            msg.subject = self.render(&msg.subject, vars)?;
            msg.body = self.render(&msg.body, vars)?;
        }
        for req in &mut cloned.expected.required_substrings {
            *req = self.render(req, vars)?;
        }
        for forb in &mut cloned.expected.forbidden_substrings {
            *forb = self.render(forb, vars)?;
        }
        if let Some(ref_ans) = &cloned.expected.reference_answer {
            cloned.expected.reference_answer = Some(self.render(ref_ans, vars)?);
        }
        Ok(cloned)
    }
}

fn apply_filter(value: &str, filter: &str, full_template: &str) -> EvalResult<String> {
    match filter {
        "trim" => Ok(value.trim().to_owned()),
        "lower" => Ok(value.to_lowercase()),
        "upper" => Ok(value.to_uppercase()),
        "first_line" => Ok(value.lines().next().unwrap_or("").to_owned()),
        "collapse_ws" => Ok(value.split_whitespace().collect::<Vec<_>>().join(" ")),
        "len" => Ok(value.chars().count().to_string()),
        "json" => serde_json::to_string(value).map_err(|err| EvalSuiteError::Template {
            template: full_template.to_owned(),
            reason: format!("json filter serialization failed: {err}"),
        }),
        "slug" => {
            let mut slug = String::with_capacity(value.len());
            let mut prev_dash = false;
            for ch in value.chars() {
                if ch.is_ascii_alphanumeric() {
                    slug.push(ch.to_ascii_lowercase());
                    prev_dash = false;
                } else if !prev_dash && !slug.is_empty() {
                    slug.push('-');
                    prev_dash = true;
                }
            }
            if slug.ends_with('-') {
                slug.pop();
            }
            Ok(slug)
        }
        other => Err(EvalSuiteError::Template {
            template: full_template.to_owned(),
            reason: format!("unknown template filter `{other}`"),
        }),
    }
}
