//! KV-Cache-Friendly Tier-1 Micro-Compactor for Stale & Superseded Tool Outputs.
//!
//! Replaces stale high-token `ContentPart::ToolResult` payloads (such as earlier reads of files
//! subsequently re-read or mutated, or verbose build/test logs superseded by newer runs) with
//! compact archive-backed stubs while keeping every `ToolUse <-> ToolResult` `call_id` pair intact.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::context_engine::tokenizer::CalibratedTokenizer;
use crate::context_engine::types::{ContentPart, ContextMessage, ProviderFamily};
use crate::context_engine::Result;

use super::archive_vault::ArchiveVault;

/// Policy controlling Tier-1 micro-compaction over warm history turns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicroCompactConfig {
    /// Number of most recent turns completely immune to micro-compaction.
    pub protected_recent_turns: usize,
    /// Minimum UTF-8 byte length of a `ToolResult` payload before considering micro-compaction.
    pub min_payload_bytes: usize,
    /// Deduplicate older file-read outputs when the same file path is read or edited in a later turn.
    pub deduplicate_superseded_file_reads: bool,
    /// Collapse verbose older shell/build/test outputs superseded by later execution turns.
    pub collapse_stale_exec_outputs: bool,
}

impl Default for MicroCompactConfig {
    fn default() -> Self {
        Self {
            protected_recent_turns: 4,
            min_payload_bytes: 900,
            deduplicate_superseded_file_reads: true,
            collapse_stale_exec_outputs: true,
        }
    }
}

/// Telemetry emitted by a single [`MicroCompactor::compact_in_place`] pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicroCompactStats {
    pub inspected_tool_results: usize,
    pub deduplicated_file_reads: usize,
    pub collapsed_stale_outputs: usize,
    pub estimated_tokens_freed: usize,
    pub created_archive_ids: Vec<String>,
}

/// Tier-1 micro-compactor preserving `call_id` pairing while archiving superseded payloads.
#[derive(Debug, Clone, Default)]
pub struct MicroCompactor {
    config: MicroCompactConfig,
}

impl MicroCompactor {
    /// Creates a new [`MicroCompactor`] with the supplied configuration.
    pub const fn new(config: MicroCompactConfig) -> Self {
        Self { config }
    }

    /// Scans `messages`, archiving superseded or stale large tool results into `vault` and
    /// replacing their inline `content` with lossless recall stubs.
    pub fn compact_in_place(
        &self,
        messages: &mut [ContextMessage],
        vault: &mut ArchiveVault,
        tokenizer: &CalibratedTokenizer,
        provider: ProviderFamily,
        model_id: &str,
        now_unix_ms: u64,
    ) -> Result<MicroCompactStats> {
        let mut stats = MicroCompactStats::default();
        if messages.is_empty() {
            return Ok(stats);
        }

        let max_turn = messages.iter().map(|m| m.turn_index).max().unwrap_or(0);
        let cutoff_turn = max_turn.saturating_sub(self.config.protected_recent_turns);
        let family = crate::context_engine::tokenizer::TokenizerFamily::infer(provider, model_id);

        // Map `call_id -> (tool_name, optional_target_path)` from all `ToolUse` declarations,
        // and find the latest `msg_idx` touching each file path or running build/test commands.
        let mut call_meta: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
        let mut latest_file_touch_msg: BTreeMap<String, usize> = BTreeMap::new();
        let mut latest_exec_msg: Option<usize> = None;

        for (msg_idx, msg) in messages.iter().enumerate() {
            for part in &msg.parts {
                if let ContentPart::ToolUse {
                    call_id,
                    tool_name,
                    arguments,
                } = part
                {
                    let path_opt = extract_tool_path(arguments);
                    if let Some(ref p) = path_opt {
                        latest_file_touch_msg.insert(p.clone(), msg_idx);
                    }
                    if is_exec_or_build_tool(tool_name) {
                        latest_exec_msg = Some(msg_idx);
                    }
                    call_meta.insert(call_id.clone(), (tool_name.clone(), path_opt));
                }
            }
        }

        for msg_idx in 0..messages.len() {
            if messages[msg_idx].pinned || messages[msg_idx].turn_index > cutoff_turn {
                continue;
            }

            let snapshot_msg = messages[msg_idx].clone();
            let turn_index = snapshot_msg.turn_index;

            for part in &mut messages[msg_idx].parts {
                let ContentPart::ToolResult {
                    call_id,
                    tool_name,
                    content,
                    offloaded,
                    ..
                } = part
                else {
                    continue;
                };

                stats.inspected_tool_results += 1;
                if content.len() < self.config.min_payload_bytes
                    || content.starts_with("[MicroCompacted ")
                {
                    continue;
                }

                let meta = call_meta.get(call_id);
                let resolved_tool = tool_name
                    .as_deref()
                    .or_else(|| meta.map(|(t, _)| t.as_str()))
                    .unwrap_or("tool");
                let target_path = meta.and_then(|(_, p)| p.as_deref());

                let superseded_file = self.config.deduplicate_superseded_file_reads
                    && is_read_tool(resolved_tool)
                    && target_path.is_some_and(|p| {
                        latest_file_touch_msg
                            .get(p)
                            .is_some_and(|&latest_idx| latest_idx > msg_idx + 1)
                    });

                let superseded_exec = self.config.collapse_stale_exec_outputs
                    && is_exec_or_build_tool(resolved_tool)
                    && latest_exec_msg.is_some_and(|latest_idx| latest_idx > msg_idx + 1);

                if !superseded_file && !superseded_exec {
                    continue;
                }

                let before_tokens = tokenizer
                    .estimate_text_for_model(family, model_id, content)
                    .calibrated_tokens;
                let reason = if superseded_file {
                    format!(
                        "Superseded read of `{}` at turn {turn_index}",
                        target_path.unwrap_or("file")
                    )
                } else {
                    format!("Superseded `{resolved_tool}` output at turn {turn_index}")
                };

                let pointer = vault.archive_span(
                    std::slice::from_ref(&snapshot_msg),
                    before_tokens,
                    &reason,
                    now_unix_ms,
                )?;

                let first_line = content
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or_default()
                    .trim();
                let preview = crate::context_engine::artifact_outline::truncate_utf8_chars(
                    first_line, 120,
                );
                let stub = format!(
                    "[MicroCompacted archive_id={} reason=\"{reason}\" original_bytes={} original_tokens={before_tokens}]\nFirst line: {preview}",
                    pointer.archive_id,
                    content.len()
                );

                let after_tokens = tokenizer
                    .estimate_text_for_model(family, model_id, &stub)
                    .calibrated_tokens;

                *content = stub;
                *offloaded = None;
                stats.estimated_tokens_freed += before_tokens.saturating_sub(after_tokens);
                stats.created_archive_ids.push(pointer.archive_id);
                if superseded_file {
                    stats.deduplicated_file_reads += 1;
                } else {
                    stats.collapsed_stale_outputs += 1;
                }
            }
        }

        Ok(stats)
    }
}

fn extract_tool_path(args: &serde_json::Value) -> Option<String> {
    let obj = args.as_object()?;
    for key in [
        "path",
        "file_path",
        "TargetFile",
        "AbsolutePath",
        "target_file",
        "uri",
    ] {
        if let Some(val) = obj.get(key).and_then(serde_json::Value::as_str) {
            let cleaned = val.trim().trim_start_matches("./");
            if !cleaned.is_empty() {
                return Some(cleaned.to_owned());
            }
        }
    }
    None
}

fn is_read_tool(tool_name: &str) -> bool {
    let lower = tool_name.to_ascii_lowercase();
    lower.contains("view")
        || lower.contains("read")
        || lower.contains("cat")
        || lower.contains("open")
}

fn is_exec_or_build_tool(tool_name: &str) -> bool {
    let lower = tool_name.to_ascii_lowercase();
    lower.contains("bash")
        || lower.contains("command")
        || lower.contains("cargo")
        || lower.contains("exec")
        || lower.contains("test")
}
