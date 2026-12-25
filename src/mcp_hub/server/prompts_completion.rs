//! MCP Prompt Catalog (`prompts/list`, `prompts/get`), conditional template
//! renderer, and fuzzy `completion/complete` autocomplete provider.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::mcp_hub::protocol::{ContentBlock, CursorCodec, JsonRpcError, Role};

/// Argument specification declared on an MCP prompt template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptArgument {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
}

/// Wire descriptor returned inside `prompts/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptDescriptor {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<PromptArgument>,
}

/// Rendered message turn inside `GetPromptResult`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromptMessage {
    pub role: Role,
    pub content: ContentBlock,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListPromptsParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListPromptsResult {
    pub prompts: Vec<PromptDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetPromptParams {
    pub name: String,
    #[serde(default)]
    pub arguments: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetPromptResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub messages: Vec<PromptMessage>,
}

/// Polymorphic reference passed inside `completion/complete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum CompletionReference {
    #[serde(rename = "ref/prompt")]
    Prompt { name: String },
    #[serde(rename = "ref/resource")]
    Resource { uri: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionArgument {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionContext {
    #[serde(default)]
    pub arguments: BTreeMap<String, String>,
}

/// Parameters for `completion/complete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompleteParams {
    #[serde(rename = "ref")]
    pub reference: CompletionReference,
    pub argument: CompletionArgument,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<CompletionContext>,
}

/// Bounded autocomplete payload (maximum 100 values per MCP specification).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionOutcome {
    pub values: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_more: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompleteResult {
    pub completion: CompletionOutcome,
}

/// Unrendered message template step belonging to a prompt definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptMessageTemplate {
    pub role: Role,
    pub template: String,
}

/// Complete declarative prompt definition with argument schema, message steps,
/// and per-argument completion vocabularies.
#[derive(Debug, Clone)]
pub struct RegisteredPrompt {
    pub descriptor: PromptDescriptor,
    pub steps: Vec<PromptMessageTemplate>,
    pub argument_suggestions: BTreeMap<String, Vec<String>>,
}

/// Renders a Mustache-inspired template supporting:
/// - `{{var}}`
/// - `{{var | default:"fallback"}}`
/// - `{{#if var}}...{{#else}}...{{/if}}`
pub fn render_prompt_template(
    template: &str,
    args: &BTreeMap<String, String>,
) -> Result<String, JsonRpcError> {
    let expanded_conditionals = expand_if_blocks(template, args)?;
    let mut out = String::with_capacity(expanded_conditionals.len());
    let mut rest = expanded_conditionals.as_str();

    while let Some(open_idx) = rest.find("{{") {
        out.push_str(&rest[..open_idx]);
        let after_open = &rest[open_idx + 2..];
        let Some(close_idx) = after_open.find("}}") else {
            return Err(JsonRpcError::invalid_params(
                "unclosed `{{` placeholder in prompt template",
            ));
        };
        let expr = after_open[..close_idx].trim();
        let resolved = resolve_placeholder_expr(expr, args);
        out.push_str(&resolved);
        rest = &after_open[close_idx + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn expand_if_blocks(
    input: &str,
    args: &BTreeMap<String, String>,
) -> Result<String, JsonRpcError> {
    let mut out = String::with_capacity(input.len());
    let mut cursor = input;

    while let Some(if_pos) = cursor.find("{{#if ") {
        out.push_str(&cursor[..if_pos]);
        let after_tag_start = &cursor[if_pos + 6..];
        let Some(tag_close) = after_tag_start.find("}}") else {
            return Err(JsonRpcError::invalid_params("unclosed `{{#if ...}}` tag"));
        };
        let var_name = after_tag_start[..tag_close].trim();
        let body_and_rest = &after_tag_start[tag_close + 2..];
        let Some(endif_pos) = body_and_rest.find("{{/if}}") else {
            return Err(JsonRpcError::invalid_params(format!(
                "missing `{{{{/if}}}}` for conditional variable `{var_name}`"
            )));
        };
        let block_body = &body_and_rest[..endif_pos];
        let (truthy_branch, falsy_branch) = match block_body.split_once("{{#else}}") {
            Some((t, f)) => (t, f),
            None => (block_body, ""),
        };
        let is_truthy = args
            .get(var_name)
            .is_some_and(|val| !val.trim().is_empty() && val.trim() != "false");
        out.push_str(if is_truthy {
            truthy_branch
        } else {
            falsy_branch
        });
        cursor = &body_and_rest[endif_pos + 7..];
    }
    out.push_str(cursor);
    Ok(out)
}

fn resolve_placeholder_expr(expr: &str, args: &BTreeMap<String, String>) -> String {
    if let Some((var_part, filter_part)) = expr.split_once('|') {
        let key = var_part.trim();
        if let Some(val) = args.get(key).filter(|v| !v.is_empty()) {
            return val.clone();
        }
        let filter = filter_part.trim();
        if let Some(rest) = filter.strip_prefix("default:") {
            return rest.trim().trim_matches('"').trim_matches('\'').to_owned();
        }
        String::new()
    } else {
        args.get(expr).cloned().unwrap_or_default()
    }
}

/// Ranks completion candidates against `query` using multi-tier prefix,
/// word-boundary, substring, and ordered-subsequence scoring, capping output
/// to 100 items as required by the MCP `completion/complete` specification.
pub fn rank_completion_candidates(candidates: &[String], query: &str) -> CompletionOutcome {
    const MAX_MCP_COMPLETIONS: usize = 100;
    let needle = query.trim();
    let needle_lower = needle.to_lowercase();

    let mut scored: Vec<(i32, &String)> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    for cand in candidates {
        if !seen.insert(cand.as_str()) {
            continue;
        }
        if needle.is_empty() {
            scored.push((100, cand));
            continue;
        }
        let cand_lower = cand.to_lowercase();
        let score = if cand == needle {
            1_000
        } else if cand.starts_with(needle) {
            900 - (cand.len().saturating_sub(needle.len()) as i32).min(100)
        } else if cand_lower.starts_with(&needle_lower) {
            800 - (cand.len().saturating_sub(needle.len()) as i32).min(100)
        } else if cand_lower
            .split(['_', '-', '/', '.', ' '])
            .any(|seg| seg.starts_with(&needle_lower))
        {
            650
        } else if cand_lower.contains(&needle_lower) {
            500
        } else if is_ordered_subsequence(&needle_lower, &cand_lower) {
            300
        } else {
            continue;
        };
        scored.push((score, cand));
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    let total = scored.len();
    let has_more = total > MAX_MCP_COMPLETIONS;
    let values = scored
        .into_iter()
        .take(MAX_MCP_COMPLETIONS)
        .map(|(_, s)| s.clone())
        .collect();

    CompletionOutcome {
        values,
        total: Some(total),
        has_more: Some(has_more),
    }
}

fn is_ordered_subsequence(needle: &str, haystack: &str) -> bool {
    let mut needle_chars = needle.chars();
    let Some(mut target) = needle_chars.next() else {
        return true;
    };
    for ch in haystack.chars() {
        if ch == target {
            match needle_chars.next() {
                Some(next) => target = next,
                None => return true,
            }
        }
    }
    false
}

/// Dynamic prompt & completion catalog backing `prompts/list`, `prompts/get`,
/// and `completion/complete`.
#[derive(Clone)]
pub struct PromptsAndCompletionCatalog {
    prompts: Arc<StdRwLock<BTreeMap<String, RegisteredPrompt>>>,
    resource_var_vocab: Arc<StdRwLock<BTreeMap<(String, String), Vec<String>>>>,
    generation: Arc<AtomicU64>,
    page_size: usize,
}

impl std::fmt::Debug for PromptsAndCompletionCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PromptsAndCompletionCatalog")
            .field("generation", &self.generation())
            .finish()
    }
}

impl Default for PromptsAndCompletionCatalog {
    fn default() -> Self {
        Self::with_builtins(50)
    }
}

impl PromptsAndCompletionCatalog {
    pub fn empty(page_size: usize) -> Self {
        Self {
            prompts: Arc::new(StdRwLock::new(BTreeMap::new())),
            resource_var_vocab: Arc::new(StdRwLock::new(BTreeMap::new())),
            generation: Arc::new(AtomicU64::new(1)),
            page_size: page_size.clamp(1, 500),
        }
    }

    pub fn with_builtins(page_size: usize) -> Self {
        let cat = Self::empty(page_size);
        cat.install_builtins();
        cat
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    pub fn register_prompt(&self, prompt: RegisteredPrompt) -> Result<(), JsonRpcError> {
        let name = prompt.descriptor.name.trim();
        if name.is_empty() {
            return Err(JsonRpcError::invalid_params("prompt name cannot be empty"));
        }
        let mut guard = self
            .prompts
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(name.to_owned(), prompt);
        self.generation.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub fn register_resource_completions(
        &self,
        uri_template: impl Into<String>,
        variable_name: impl Into<String>,
        suggestions: Vec<String>,
    ) {
        let mut guard = self
            .resource_var_vocab
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert((uri_template.into(), variable_name.into()), suggestions);
    }

    pub fn list_prompts(
        &self,
        params: &ListPromptsParams,
        codec: &CursorCodec,
    ) -> Result<ListPromptsResult, JsonRpcError> {
        let offset = if let Some(raw) = &params.cursor {
            codec.decode(raw, "prompts/list")?.0
        } else {
            0
        };
        let current_gen = self.generation();
        let guard = self
            .prompts
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let prompts: Vec<PromptDescriptor> = guard
            .values()
            .skip(offset)
            .take(self.page_size)
            .map(|p| p.descriptor.clone())
            .collect();
        let next_offset = offset + prompts.len();
        let next_cursor = if next_offset < guard.len() {
            Some(codec.encode("prompts/list", next_offset, current_gen))
        } else {
            None
        };
        Ok(ListPromptsResult {
            prompts,
            next_cursor,
        })
    }

    pub fn get_prompt(&self, params: &GetPromptParams) -> Result<GetPromptResult, JsonRpcError> {
        let prompt = {
            let guard = self
                .prompts
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.get(&params.name).cloned().ok_or_else(|| {
                JsonRpcError::invalid_params(format!("unknown prompt: `{}`", params.name))
            })?
        };

        for arg in &prompt.descriptor.arguments {
            if arg.required == Some(true)
                && !params
                    .arguments
                    .get(&arg.name)
                    .is_some_and(|v| !v.trim().is_empty())
            {
                return Err(JsonRpcError::invalid_params(format!(
                    "missing required prompt argument `{}` for prompt `{}`",
                    arg.name, params.name
                )));
            }
        }

        let mut messages = Vec::with_capacity(prompt.steps.len());
        for step in &prompt.steps {
            let rendered = render_prompt_template(&step.template, &params.arguments)?;
            messages.push(PromptMessage {
                role: step.role,
                content: ContentBlock::text(rendered),
            });
        }

        Ok(GetPromptResult {
            description: prompt.descriptor.description.clone(),
            messages,
        })
    }

    pub fn complete(
        &self,
        params: &CompleteParams,
        extra_resource_uris: &[String],
    ) -> Result<CompleteResult, JsonRpcError> {
        let candidates: Vec<String> = match &params.reference {
            CompletionReference::Prompt { name } => {
                let guard = self
                    .prompts
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let Some(prompt) = guard.get(name) else {
                    return Err(JsonRpcError::invalid_params(format!(
                        "unknown prompt reference `{name}`"
                    )));
                };
                prompt
                    .argument_suggestions
                    .get(&params.argument.name)
                    .cloned()
                    .unwrap_or_default()
            }
            CompletionReference::Resource { uri } => {
                let guard = self
                    .resource_var_vocab
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(vocab) = guard.get(&(uri.clone(), params.argument.name.clone())) {
                    vocab.clone()
                } else {
                    extra_resource_uris.to_vec()
                }
            }
        };

        let completion = rank_completion_candidates(&candidates, &params.argument.value);
        Ok(CompleteResult { completion })
    }

    fn install_builtins(&self) {
        let mut review_suggestions = BTreeMap::new();
        review_suggestions.insert(
            "language".to_owned(),
            vec![
                "rust".into(),
                "typescript".into(),
                "python".into(),
                "go".into(),
                "sql".into(),
            ],
        );
        review_suggestions.insert(
            "focus".to_owned(),
            vec![
                "security".into(),
                "concurrency".into(),
                "performance".into(),
                "correctness".into(),
            ],
        );

        let _ = self.register_prompt(RegisteredPrompt {
            descriptor: PromptDescriptor {
                name: "aumn_code_review".to_owned(),
                title: Some("Aumn Deep Code Review".to_owned()),
                description: Some(
                    "Structured engineering review prompt with language and focus specialization."
                        .to_owned(),
                ),
                arguments: vec![
                    PromptArgument {
                        name: "diff".to_owned(),
                        title: Some("Diff or Snippet".to_owned()),
                        description: Some("Code diff to audit".to_owned()),
                        required: Some(true),
                    },
                    PromptArgument {
                        name: "language".to_owned(),
                        title: Some("Language".to_owned()),
                        description: Some("Primary programming language".to_owned()),
                        required: Some(false),
                    },
                    PromptArgument {
                        name: "focus".to_owned(),
                        title: Some("Audit Focus".to_owned()),
                        description: Some("Specific risk dimension".to_owned()),
                        required: Some(false),
                    },
                ],
            },
            steps: vec![PromptMessageTemplate {
                role: Role::User,
                template: "Audit this {{language | default:\"rust\"}} change{{#if focus}} with strict emphasis on {{focus}}{{#else}} across correctness and safety{{/if}}:\n\n{{diff}}".to_owned(),
            }],
            argument_suggestions: review_suggestions,
        });

        self.register_resource_completions(
            "aumn://notes/{topic}{?format}",
            "topic",
            vec![
                "architecture".into(),
                "mcp_protocol".into(),
                "deployment".into(),
                "security_policy".into(),
            ],
        );
        self.register_resource_completions(
            "aumn://notes/{topic}{?format}",
            "format",
            vec!["markdown".into(), "json".into()],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditional_prompt_rendering_and_fuzzy_completion() {
        let cat = PromptsAndCompletionCatalog::with_builtins(20);
        let mut args = BTreeMap::new();
        args.insert("diff".into(), "+ let x = 42;".into());
        args.insert("focus".into(), "concurrency".into());

        let rendered = cat
            .get_prompt(&GetPromptParams {
                name: "aumn_code_review".into(),
                arguments: args,
            })
            .unwrap();
        let ContentBlock::Text { text, .. } = &rendered.messages[0].content else {
            panic!("expected text block");
        };
        assert!(text.contains("rust"));
        assert!(text.contains("emphasis on concurrency"));

        let comp = cat
            .complete(
                &CompleteParams {
                    reference: CompletionReference::Prompt {
                        name: "aumn_code_review".into(),
                    },
                    argument: CompletionArgument {
                        name: "focus".into(),
                        value: "sec".into(),
                    },
                    context: None,
                },
                &[],
            )
            .unwrap();
        assert_eq!(comp.completion.values.first().unwrap(), "security");
    }
}
