//! MemGPT / Letta-style Core Memory Pinned Blocks (`persona`, `human`, `project`, `scratchpad`)
//! with self-editing operations (`core_memory_append`, `core_memory_replace`, `core_memory_rethink`),
//! budget enforcement, optimistic revision guards, and XML/Markdown prompt compilation.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::edit_journal::{CoreEditJournal, CoreEditKind, CoreEditRecord, compute_unified_line_diff};
use super::types::{
    CognitiveMemoryConfig, CognitiveMemoryError, ContentDigest, MemoryBlockId, MetadataMap,
    Revision, TokenEstimator, current_epoch_ms, format_epoch_ms_iso,
};

/// Semantic role of a pinned Core Memory block inside the agent's active prompt window.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockRole {
    /// Agent identity, behavioral invariants, tone, and self-evolved working habits.
    Persona,
    /// Persistent facts, preferences, communication style, and context about the user.
    Human,
    /// Active codebase, project milestones, architectural constraints, and domain glossary.
    Project,
    /// Runtime environment constraints, OS details, active workspace paths, and capabilities.
    Environment,
    /// Short-horizon agent scratchpad for multi-step plans, hypotheses, and pending checklists.
    Scratchpad,
    /// User- or tool-defined custom pinned block category.
    Custom(String),
}

impl BlockRole {
    pub fn as_tag(&self) -> &str {
        match self {
            Self::Persona => "persona",
            Self::Human => "human",
            Self::Project => "project",
            Self::Environment => "environment",
            Self::Scratchpad => "scratchpad",
            Self::Custom(name) => name.as_str(),
        }
    }

    pub fn default_render_priority(&self) -> i32 {
        match self {
            Self::Persona => 100,
            Self::Human => 90,
            Self::Project => 80,
            Self::Environment => 70,
            Self::Scratchpad => 60,
            Self::Custom(_) => 50,
        }
    }
}

/// Specification used to create or register a Core Memory pinned block.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoreBlockSpec {
    pub label: String,
    pub role: BlockRole,
    pub description: String,
    pub initial_value: String,
    pub char_limit: Option<usize>,
    pub token_limit: Option<usize>,
    pub read_only: bool,
    pub render_priority: Option<i32>,
    pub metadata: MetadataMap,
}

impl CoreBlockSpec {
    pub fn new(
        label: impl Into<String>,
        role: BlockRole,
        description: impl Into<String>,
        initial_value: impl Into<String>,
    ) -> Self {
        Self {
            label: label.into(),
            role,
            description: description.into(),
            initial_value: initial_value.into(),
            char_limit: None,
            token_limit: None,
            read_only: false,
            render_priority: None,
            metadata: MetadataMap::new(),
        }
    }

    pub fn with_limits(mut self, char_limit: usize, token_limit: usize) -> Self {
        self.char_limit = Some(char_limit);
        self.token_limit = Some(token_limit);
        self
    }

    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    pub fn with_priority(mut self, priority: i32) -> Self {
        self.render_priority = Some(priority);
        self
    }
}

/// A single pinned Core Memory block always visible inside the compiled system prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreMemoryBlock {
    pub id: MemoryBlockId,
    pub role: BlockRole,
    pub description: String,
    pub value: String,
    pub char_count: usize,
    pub token_count: usize,
    pub char_limit: usize,
    pub token_limit: usize,
    pub read_only: bool,
    pub render_priority: i32,
    pub revision: Revision,
    pub content_digest: ContentDigest,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub metadata: MetadataMap,
}

impl CoreMemoryBlock {
    /// Returns character utilization in `[0.0, 1.0+]`.
    pub fn char_utilization(&self) -> f64 {
        if self.char_limit == 0 {
            return 1.0;
        }
        self.char_count as f64 / self.char_limit as f64
    }

    /// Returns token utilization in `[0.0, 1.0+]`.
    pub fn token_utilization(&self) -> f64 {
        if self.token_limit == 0 {
            return 1.0;
        }
        self.token_count as f64 / self.token_limit as f64
    }

    /// Remaining character headroom before hitting `char_limit`.
    pub fn remaining_chars(&self) -> usize {
        self.char_limit.saturating_sub(self.char_count)
    }

    /// Remaining token headroom before hitting `token_limit`.
    pub fn remaining_tokens(&self) -> usize {
        self.token_limit.saturating_sub(self.token_count)
    }

    /// Recomputes `char_count`, `token_count`, and `content_digest` from `self.value`.
    pub fn refresh_derived_metrics(&mut self) {
        self.char_count = TokenEstimator::count_chars(&self.value);
        self.token_count = TokenEstimator::estimate_tokens(&self.value);
        self.content_digest = ContentDigest::compute_str(&self.value);
    }
}

/// Outcome returned from any Core Memory self-editing operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfEditOutcome {
    pub block_id: MemoryBlockId,
    pub previous_revision: Revision,
    pub new_revision: Revision,
    pub char_count: usize,
    pub char_limit: usize,
    pub token_count: usize,
    pub token_limit: usize,
    pub total_core_tokens: usize,
    pub total_core_budget: usize,
    pub unified_diff: String,
    pub near_capacity_warning: Option<String>,
}

/// Prompt rendering format for compiled Core Memory blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CorePromptFormat {
    /// MemGPT/Letta XML block tags (`<core_memory><block label="persona" ...>...</block></core_memory>`).
    LettaXml,
    /// Structured Markdown headers with inline meter badges.
    MarkdownSections,
}

/// Manages all pinned Core Memory blocks, aggregate token budgets, and self-editing operations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoreMemoryBank {
    blocks: BTreeMap<MemoryBlockId, CoreMemoryBlock>,
    total_token_budget: usize,
    default_char_limit: usize,
    default_token_limit: usize,
}

impl CoreMemoryBank {
    pub fn new(config: &CognitiveMemoryConfig) -> Self {
        Self {
            blocks: BTreeMap::new(),
            total_token_budget: config.core_memory_budget_tokens,
            default_char_limit: config.default_block_char_limit,
            default_token_limit: config.default_block_token_limit,
        }
    }

    /// Initializes a standard MemGPT/Letta 4-block core bank (`persona`, `human`, `project`, `scratchpad`).
    pub fn with_default_memgpt_blocks(
        config: &CognitiveMemoryConfig,
        persona_seed: &str,
        human_seed: &str,
        project_seed: &str,
    ) -> Result<Self, CognitiveMemoryError> {
        let mut bank = Self::new(config);
        let per_block_tokens = (config.core_memory_budget_tokens / 4).max(96);
        let per_block_chars = (per_block_tokens * 4).max(256);

        bank.register_block(
            CoreBlockSpec::new(
                "persona",
                BlockRole::Persona,
                "Core identity, behavioral traits, operating principles, and learned habits of the assistant.",
                persona_seed,
            )
            .with_limits(per_block_chars, per_block_tokens),
        )?;
        bank.register_block(
            CoreBlockSpec::new(
                "human",
                BlockRole::Human,
                "Key facts, preferences, communication norms, and goals of the human user.",
                human_seed,
            )
            .with_limits(per_block_chars, per_block_tokens),
        )?;
        bank.register_block(
            CoreBlockSpec::new(
                "project",
                BlockRole::Project,
                "Active codebase architecture, conventions, current sprint goals, and invariants.",
                project_seed,
            )
            .with_limits(per_block_chars, per_block_tokens),
        )?;
        bank.register_block(
            CoreBlockSpec::new(
                "scratchpad",
                BlockRole::Scratchpad,
                "Ephemeral working memory for active plans, hypotheses, and pending verification steps.",
                "",
            )
            .with_limits(per_block_chars, per_block_tokens),
        )?;
        Ok(bank)
    }

    pub fn total_token_budget(&self) -> usize {
        self.total_token_budget
    }

    pub fn total_used_tokens(&self) -> usize {
        self.blocks.values().map(|b| b.token_count).sum()
    }

    pub fn total_used_chars(&self) -> usize {
        self.blocks.values().map(|b| b.char_count).sum()
    }

    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    pub fn get_block(&self, label: &str) -> Result<&CoreMemoryBlock, CognitiveMemoryError> {
        let id = MemoryBlockId::new(label)?;
        self.blocks
            .get(&id)
            .ok_or_else(|| CognitiveMemoryError::BlockNotFound(id.0))
    }

    pub fn list_blocks_ordered(&self) -> Vec<&CoreMemoryBlock> {
        let mut list: Vec<&CoreMemoryBlock> = self.blocks.values().collect();
        list.sort_by(|a, b| {
            b.render_priority
                .cmp(&a.render_priority)
                .then_with(|| a.id.cmp(&b.id))
        });
        list
    }

    pub fn upsert_restored_block(&mut self, mut block: CoreMemoryBlock) {
        block.refresh_derived_metrics();
        self.blocks.insert(block.id.clone(), block);
    }

    /// Registers a new Core Memory block after verifying per-block and total core budgets.
    pub fn register_block(
        &mut self,
        spec: CoreBlockSpec,
    ) -> Result<CoreMemoryBlock, CognitiveMemoryError> {
        let id = MemoryBlockId::new(&spec.label)?;
        if self.blocks.contains_key(&id) {
            return Err(CognitiveMemoryError::BlockAlreadyExists(id.0));
        }

        let char_limit = spec.char_limit.unwrap_or(self.default_char_limit);
        let token_limit = spec.token_limit.unwrap_or(self.default_token_limit);
        let normalized_value = normalize_newlines(&spec.initial_value);
        let char_count = TokenEstimator::count_chars(&normalized_value);
        let token_count = TokenEstimator::estimate_tokens(&normalized_value);

        if char_count > char_limit || token_count > token_limit {
            return Err(CognitiveMemoryError::BlockCapacityExceeded {
                label: id.0,
                actual_chars: char_count,
                max_chars: char_limit,
                actual_tokens: token_count,
                max_tokens: token_limit,
            });
        }

        let projected_total = self.total_used_tokens().saturating_add(token_count);
        if projected_total > self.total_token_budget {
            return Err(CognitiveMemoryError::TotalCoreBudgetExceeded {
                requested_tokens: projected_total,
                budget_tokens: self.total_token_budget,
            });
        }

        let now = current_epoch_ms();
        let priority = spec
            .render_priority
            .unwrap_or_else(|| spec.role.default_render_priority());
        let block = CoreMemoryBlock {
            id: id.clone(),
            role: spec.role,
            description: spec.description.trim().to_owned(),
            content_digest: ContentDigest::compute_str(&normalized_value),
            value: normalized_value,
            char_count,
            token_count,
            char_limit,
            token_limit,
            read_only: spec.read_only,
            render_priority: priority,
            revision: Revision::INITIAL,
            created_at_ms: now,
            updated_at_ms: now,
            metadata: spec.metadata,
        };
        self.blocks.insert(id, block.clone());
        Ok(block)
    }

    /// Removes a non-read-only block from Core Memory and returns it.
    pub fn remove_block(&mut self, label: &str) -> Result<CoreMemoryBlock, CognitiveMemoryError> {
        let id = MemoryBlockId::new(label)?;
        let existing = self
            .blocks
            .get(&id)
            .ok_or_else(|| CognitiveMemoryError::BlockNotFound(id.0.clone()))?;
        if existing.read_only {
            return Err(CognitiveMemoryError::BlockReadOnly(id.0));
        }
        self.blocks
            .remove(&id)
            .ok_or_else(|| CognitiveMemoryError::BlockNotFound(id.0))
    }

    /// MemGPT `core_memory_append`: appends `addition` to the target block using `separator`
    /// (defaults to `"\n"` when block is non-empty), enforcing character and token caps.
    pub fn core_memory_append(
        &mut self,
        label: &str,
        addition: &str,
        separator: Option<&str>,
        expected_revision: Option<Revision>,
        journal: Option<&mut CoreEditJournal>,
    ) -> Result<SelfEditOutcome, CognitiveMemoryError> {
        let clean_addition = normalize_newlines(addition);
        if clean_addition.trim().is_empty() {
            return Err(CognitiveMemoryError::Validation(
                "core_memory_append addition must not be empty or whitespace-only".to_owned(),
            ));
        }
        let block = self.get_block(label)?;
        let sep = separator.unwrap_or("\n");
        let candidate = if block.value.is_empty() {
            clean_addition.clone()
        } else if block.value.ends_with('\n') && sep == "\n" {
            format!("{}{}", block.value, clean_addition)
        } else {
            format!("{}{}{}", block.value, sep, clean_addition)
        };

        self.commit_block_value(
            label,
            candidate,
            CoreEditKind::Append {
                appended_chars: TokenEstimator::count_chars(&clean_addition),
            },
            Some("core_memory_append".to_owned()),
            expected_revision,
            journal,
        )
    }

    /// MemGPT `core_memory_replace`: replaces a unique occurrence of `old_content` with
    /// `new_content` inside the target block. Fails if `old_content` is missing or ambiguous (>1 match).
    pub fn core_memory_replace(
        &mut self,
        label: &str,
        old_content: &str,
        new_content: &str,
        expected_revision: Option<Revision>,
        journal: Option<&mut CoreEditJournal>,
    ) -> Result<SelfEditOutcome, CognitiveMemoryError> {
        let norm_old = normalize_newlines(old_content);
        let norm_new = normalize_newlines(new_content);
        if norm_old.is_empty() {
            return Err(CognitiveMemoryError::Validation(
                "core_memory_replace old_content must not be empty; use core_memory_append or core_memory_rethink".to_owned(),
            ));
        }

        let block = self.get_block(label)?;
        let matches: Vec<usize> = block
            .value
            .match_indices(&norm_old)
            .map(|(idx, _)| idx)
            .collect();

        if matches.is_empty() {
            let hint = diagnose_missing_substring(&block.value, &norm_old);
            return Err(CognitiveMemoryError::ReplaceTargetNotFound {
                label: block.id.0.clone(),
                hint,
            });
        }
        if matches.len() > 1 {
            return Err(CognitiveMemoryError::ReplaceTargetAmbiguous {
                label: block.id.0.clone(),
                occurrences: matches.len(),
            });
        }

        let pos = matches[0];
        let mut candidate =
            String::with_capacity(block.value.len() - norm_old.len() + norm_new.len());
        candidate.push_str(&block.value[..pos]);
        candidate.push_str(&norm_new);
        candidate.push_str(&block.value[pos + norm_old.len()..]);

        self.commit_block_value(
            label,
            candidate,
            CoreEditKind::Replace {
                removed_chars: TokenEstimator::count_chars(&norm_old),
                inserted_chars: TokenEstimator::count_chars(&norm_new),
            },
            Some("core_memory_replace".to_owned()),
            expected_revision,
            journal,
        )
    }

    /// Letta `rethink`: synthesizes and rewrites an entire Core Memory block to consolidate
    /// redundant facts, resolve stale lines, and reclaim character/token headroom, recording rationale.
    pub fn core_memory_rethink(
        &mut self,
        label: &str,
        synthesized_content: &str,
        rationale: &str,
        expected_revision: Option<Revision>,
        journal: Option<&mut CoreEditJournal>,
    ) -> Result<SelfEditOutcome, CognitiveMemoryError> {
        let clean_rationale = rationale.trim();
        if clean_rationale.is_empty() {
            return Err(CognitiveMemoryError::Validation(
                "core_memory_rethink requires a non-empty consolidation rationale".to_owned(),
            ));
        }
        let candidate = normalize_newlines(synthesized_content);
        self.commit_block_value(
            label,
            candidate,
            CoreEditKind::Rethink,
            Some(clean_rationale.to_owned()),
            expected_revision,
            journal,
        )
    }

    /// Rolls a Core Memory block back to an earlier revision stored in `journal`.
    pub fn rollback_to_revision(
        &mut self,
        label: &str,
        target_revision: Revision,
        journal: &mut CoreEditJournal,
    ) -> Result<SelfEditOutcome, CognitiveMemoryError> {
        let id = MemoryBlockId::new(label)?;
        let snapshot_value = journal
            .reconstruct_value_at_revision(&id, target_revision)
            .ok_or_else(|| CognitiveMemoryError::RevisionNotFound {
                label: id.0.clone(),
                revision: target_revision.value(),
            })?;

        self.commit_block_value(
            label,
            snapshot_value,
            CoreEditKind::Rollback {
                restored_revision: target_revision,
            },
            Some(format!("rollback to {target_revision}")),
            None,
            Some(journal),
        )
    }

    /// Internal atomic validator and mutator shared by `append`, `replace`, `rethink`, and `rollback`.
    fn commit_block_value(
        &mut self,
        label: &str,
        candidate: String,
        kind: CoreEditKind,
        rationale: Option<String>,
        expected_revision: Option<Revision>,
        journal: Option<&mut CoreEditJournal>,
    ) -> Result<SelfEditOutcome, CognitiveMemoryError> {
        let id = MemoryBlockId::new(label)?;
        let current = self
            .blocks
            .get(&id)
            .ok_or_else(|| CognitiveMemoryError::BlockNotFound(id.0.clone()))?;

        if current.read_only {
            return Err(CognitiveMemoryError::BlockReadOnly(id.0.clone()));
        }
        if let Some(expected) = expected_revision
            && current.revision != expected
        {
            return Err(CognitiveMemoryError::RevisionConflict {
                resource: id.0.clone(),
                expected: expected.value(),
                actual: current.revision.value(),
            });
        }

        let new_chars = TokenEstimator::count_chars(&candidate);
        let new_tokens = TokenEstimator::estimate_tokens(&candidate);

        if new_chars > current.char_limit || new_tokens > current.token_limit {
            return Err(CognitiveMemoryError::BlockCapacityExceeded {
                label: id.0.clone(),
                actual_chars: new_chars,
                max_chars: current.char_limit,
                actual_tokens: new_tokens,
                max_tokens: current.token_limit,
            });
        }

        let other_tokens: usize = self
            .blocks
            .iter()
            .filter(|(k, _)| *k != &id)
            .map(|(_, b)| b.token_count)
            .sum();
        let projected_total = other_tokens.saturating_add(new_tokens);
        if projected_total > self.total_token_budget {
            return Err(CognitiveMemoryError::TotalCoreBudgetExceeded {
                requested_tokens: projected_total,
                budget_tokens: self.total_token_budget,
            });
        }

        let prev_value = current.value.clone();
        let prev_rev = current.revision;
        let next_rev = prev_rev.next();
        let now = current_epoch_ms();
        let unified_diff = compute_unified_line_diff(&prev_value, &candidate);

        let block_mut = self
            .blocks
            .get_mut(&id)
            .ok_or_else(|| CognitiveMemoryError::BlockNotFound(id.0.clone()))?;
        block_mut.value = candidate.clone();
        block_mut.char_count = new_chars;
        block_mut.token_count = new_tokens;
        block_mut.revision = next_rev;
        block_mut.content_digest = ContentDigest::compute_str(&candidate);
        block_mut.updated_at_ms = now;

        let char_limit = block_mut.char_limit;
        let token_limit = block_mut.token_limit;
        let char_ratio = block_mut.char_utilization();
        let token_ratio = block_mut.token_utilization();

        if let Some(j) = journal {
            j.record_edit(CoreEditRecord {
                sequence: 0,
                block_id: id.clone(),
                previous_revision: prev_rev,
                new_revision: next_rev,
                kind,
                previous_value: prev_value,
                new_value: candidate,
                unified_diff: unified_diff.clone(),
                rationale,
                timestamp_ms: now,
            });
        }

        let near_capacity_warning = if char_ratio >= 0.85 || token_ratio >= 0.85 {
            Some(format!(
                "Block '{}' is at {:.0}% char / {:.0}% token capacity ({}/{} chars, {}/{} tokens). Consider calling core_memory_rethink to consolidate redundant lines.",
                id,
                char_ratio * 100.0,
                token_ratio * 100.0,
                new_chars,
                char_limit,
                new_tokens,
                token_limit
            ))
        } else {
            None
        };

        Ok(SelfEditOutcome {
            block_id: id,
            previous_revision: prev_rev,
            new_revision: next_rev,
            char_count: new_chars,
            char_limit,
            token_count: new_tokens,
            token_limit,
            total_core_tokens: projected_total,
            total_core_budget: self.total_token_budget,
            unified_diff,
            near_capacity_warning,
        })
    }

    /// Compiles all pinned Core Memory blocks into an LLM-ready prompt section with live usage meters.
    pub fn compile_prompt(&self, format: CorePromptFormat) -> String {
        let ordered = self.list_blocks_ordered();
        let mut out = String::new();
        match format {
            CorePromptFormat::LettaXml => {
                use std::fmt::Write as _;
                let _ = writeln!(
                    &mut out,
                    "<core_memory total_tokens=\"{}/{}\" block_count=\"{}\">",
                    self.total_used_tokens(),
                    self.total_token_budget,
                    ordered.len()
                );
                for block in ordered {
                    let mode = if block.read_only {
                        "read_only"
                    } else {
                        "read_write"
                    };
                    let _ = writeln!(
                        &mut out,
                        "  <block label=\"{}\" role=\"{}\" mode=\"{}\" chars=\"{}/{}\" tokens=\"{}/{}\" rev=\"{}\" updated=\"{}\">",
                        block.id,
                        block.role.as_tag(),
                        mode,
                        block.char_count,
                        block.char_limit,
                        block.token_count,
                        block.token_limit,
                        block.revision.value(),
                        format_epoch_ms_iso(block.updated_at_ms)
                    );
                    let _ = writeln!(
                        &mut out,
                        "    <description>{}</description>",
                        escape_xml_minimal(&block.description)
                    );
                    let _ = writeln!(&mut out, "    <value>");
                    if !block.value.is_empty() {
                        out.push_str(&block.value);
                        if !block.value.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                    let _ = writeln!(&mut out, "    </value>");
                    let _ = writeln!(&mut out, "  </block>");
                }
                let _ = write!(&mut out, "</core_memory>");
            }
            CorePromptFormat::MarkdownSections => {
                use std::fmt::Write as _;
                let _ = writeln!(
                    &mut out,
                    "## Core Memory ({}/{} tokens used)",
                    self.total_used_tokens(),
                    self.total_token_budget
                );
                for block in ordered {
                    let ro = if block.read_only { " [READ-ONLY]" } else { "" };
                    let _ = writeln!(
                        &mut out,
                        "\n### [{}]{} ({}/{} chars | {}/{} tokens | {})",
                        block.id,
                        ro,
                        block.char_count,
                        block.char_limit,
                        block.token_count,
                        block.token_limit,
                        block.revision
                    );
                    let _ = writeln!(&mut out, "_{}_", block.description);
                    if block.value.is_empty() {
                        let _ = writeln!(&mut out, "(empty)");
                    } else {
                        let _ = writeln!(&mut out, "{}", block.value);
                    }
                }
            }
        }
        out
    }
}

fn normalize_newlines(input: &str) -> String {
    if input.contains("\r\n") {
        input.replace("\r\n", "\n")
    } else {
        input.to_owned()
    }
}

fn escape_xml_minimal(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Produces an actionable diagnostic hint when `core_memory_replace` fails to locate `target`.
fn diagnose_missing_substring(haystack: &str, needle: &str) -> String {
    if haystack.is_empty() {
        return "target block is currently empty".to_owned();
    }
    let lower_hay = haystack.to_lowercase();
    let lower_needle = needle.to_lowercase();
    if lower_hay.contains(&lower_needle) {
        return "a case-insensitive match exists; check capitalization in old_content".to_owned();
    }
    let trimmed_needle = needle.trim();
    if !trimmed_needle.is_empty() && haystack.contains(trimmed_needle) {
        return "trimmed substring matches; check leading or trailing whitespace/newlines"
            .to_owned();
    }
    // Find the line in haystack with highest token overlap with needle
    let needle_first_line = needle.lines().next().unwrap_or(needle).trim();
    let mut best_line: Option<(usize, &str, f64)> = None;
    for (idx, line) in haystack.lines().enumerate() {
        let sim = token_jaccard_similarity(line, needle_first_line);
        if sim >= 0.25
            && best_line
                .as_ref()
                .map(|(_, _, best)| sim > *best)
                .unwrap_or(true)
        {
            best_line = Some((idx + 1, line, sim));
        }
    }
    if let Some((line_no, snippet, sim)) = best_line {
        let preview = TokenEstimator::truncate_chars_safe(snippet.trim(), 72, "...");
        format!(
            "no exact match; closest line {} (similarity {:.0}%): \"{}\"",
            line_no,
            sim * 100.0,
            preview
        )
    } else {
        "no exact or partial line match found in current block value".to_owned()
    }
}

fn token_jaccard_similarity(a: &str, b: &str) -> f64 {
    use std::collections::BTreeSet;
    let set_a: BTreeSet<String> = super::types::tokenize_multilingual(a).into_iter().collect();
    let set_b: BTreeSet<String> = super::types::tokenize_multilingual(b).into_iter().collect();
    if set_a.is_empty() || set_b.is_empty() {
        return 0.0;
    }
    let inter = set_a.intersection(&set_b).count();
    let union = set_a.union(&set_b).count();
    if union == 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}
