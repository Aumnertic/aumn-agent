//! Claude-Code-Style Structured Session State Extractor.
//!
//! Incrementally distills conversation transcripts, tool arguments, and build/test outcomes
//! into a durable [`StructuredSessionState`] ledger preserving:
//! - Active user goals and sub-task status (`Pending`, `InProgress`, `Completed`, `Blocked`)
//! - Modified & inspected workspace file ledger (`Created`, `Edited`, `Deleted`, `Inspected`)
//! - Key architectural & implementation decisions
//! - Unresolved compiler/test/runtime errors (automatically cleared when subsequent builds pass!)
//! - Explicit user constraints & prohibitions (`Do NOT touch...`, `MUST...`, `NEVER...`)

use std::collections::BTreeMap;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::context_engine::artifact_outline::truncate_utf8_chars;
use crate::context_engine::types::{ContentPart, ContextMessage, ContextRole};

/// Lifecycle state of an extracted user or agent goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Pending,
    InProgress,
    Completed,
    Blocked,
}

/// Tracked user objective or implementation milestone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalEntry {
    pub goal_id: String,
    pub description: String,
    pub status: GoalStatus,
    pub first_seen_turn: usize,
    pub last_updated_turn: usize,
}

/// Type of filesystem interaction observed across tool invocations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileOpKind {
    Inspected,
    Created,
    Edited,
    Deleted,
}

impl FileOpKind {
    /// Returns true when the operation mutated on-disk file state.
    pub const fn is_mutation(self) -> bool {
        !matches!(self, Self::Inspected)
    }

    /// Merges a newer file operation into an existing record without downgrading mutations to reads.
    pub const fn merge_newer(self, newer: Self) -> Self {
        match (self, newer) {
            (_, Self::Deleted) => Self::Deleted,
            (Self::Created, Self::Edited | Self::Inspected) => Self::Created,
            (Self::Edited, Self::Inspected) => Self::Edited,
            (_, other) => other,
        }
    }
}

/// Per-file tracking entry inside [`StructuredSessionState::modified_files`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModifiedFileEntry {
    pub path: String,
    pub operation: FileOpKind,
    pub mutation_count: usize,
    pub read_count: usize,
    pub first_turn: usize,
    pub last_turn: usize,
    pub notes: Vec<String>,
}

/// Architectural or implementation decision recorded during execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionRecord {
    pub turn_index: usize,
    pub summary: String,
}

/// Active unresolved error extracted from a failed tool call or compiler/test diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnresolvedErrorRecord {
    pub error_id: String,
    pub turn_index: usize,
    pub tool_name: Option<String>,
    pub diagnostic: String,
    pub file_hint: Option<String>,
}

/// Explicit user rule, boundary, or requirement that must survive indefinite compactions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserConstraintRecord {
    pub turn_index: usize,
    pub constraint_text: String,
    pub is_prohibition: bool,
}

/// Complete structured session ledger preserved across multi-tier context compactions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredSessionState {
    pub active_goals: Vec<GoalEntry>,
    pub modified_files: BTreeMap<String, ModifiedFileEntry>,
    pub key_decisions: Vec<DecisionRecord>,
    pub unresolved_errors: Vec<UnresolvedErrorRecord>,
    pub resolved_errors_count: usize,
    pub user_constraints: Vec<UserConstraintRecord>,
    pub last_processed_turn: usize,
}

impl StructuredSessionState {
    /// Returns sorted paths of all files actually mutated (`Created`, `Edited`, or `Deleted`).
    pub fn mutated_file_paths(&self) -> Vec<String> {
        self.modified_files
            .values()
            .filter(|e| e.operation.is_mutation())
            .map(|e| e.path.clone())
            .collect()
    }

    /// Renders a deterministic Claude-Code-style XML/Markdown structured state block.
    pub fn render_xml_ledger(&self) -> String {
        let mut out = String::with_capacity(2048);
        out.push_str("<structured_session_state>\n");

        if !self.user_constraints.is_empty() {
            out.push_str("  <user_constraints>\n");
            for c in &self.user_constraints {
                let tag = if c.is_prohibition { "PROHIBITION" } else { "REQUIREMENT" };
                out.push_str(&format!(
                    "    - [{tag} turn={}] {}\n",
                    c.turn_index, c.constraint_text
                ));
            }
            out.push_str("  </user_constraints>\n");
        }

        if !self.active_goals.is_empty() {
            out.push_str("  <active_goals>\n");
            for g in &self.active_goals {
                out.push_str(&format!(
                    "    - [{:?} turn={}] {}\n",
                    g.status, g.last_updated_turn, g.description
                ));
            }
            out.push_str("  </active_goals>\n");
        }

        if !self.modified_files.is_empty() {
            out.push_str("  <file_working_set>\n");
            for f in self.modified_files.values() {
                out.push_str(&format!(
                    "    - {} ({:?}, edits={}, reads={}, turns={}..={})\n",
                    f.path, f.operation, f.mutation_count, f.read_count, f.first_turn, f.last_turn
                ));
            }
            out.push_str("  </file_working_set>\n");
        }

        if !self.key_decisions.is_empty() {
            out.push_str("  <key_decisions>\n");
            for d in &self.key_decisions {
                out.push_str(&format!("    - [turn={}] {}\n", d.turn_index, d.summary));
            }
            out.push_str("  </key_decisions>\n");
        }

        if !self.unresolved_errors.is_empty() {
            out.push_str("  <unresolved_errors>\n");
            for e in &self.unresolved_errors {
                let tool = e.tool_name.as_deref().unwrap_or("tool");
                out.push_str(&format!(
                    "    - [turn={} src={tool}] {}\n",
                    e.turn_index, e.diagnostic
                ));
            }
            out.push_str("  </unresolved_errors>\n");
        }

        out.push_str("</structured_session_state>");
        out
    }
}

/// Deterministic parser distilling [`StructuredSessionState`] from conversation turns.
#[derive(Debug, Clone)]
pub struct SessionStateExtractor {
    constraint_re: Regex,
    prohibition_re: Regex,
    decision_re: Regex,
    error_line_re: Regex,
    build_pass_re: Regex,
    file_path_re: Regex,
    max_decisions: usize,
    max_unresolved_errors: usize,
}

impl Default for SessionStateExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionStateExtractor {
    /// Initializes a [`SessionStateExtractor`] with pre-compiled semantic pattern matchers.
    pub fn new() -> Self {
        Self {
            constraint_re: Regex::new(
                r"(?i)\b(?:do not|don't|never|must not|must|always|strictly|only touch|only modify|forbidden|required to)\b",
            )
            .expect("valid constraint_re"),
            prohibition_re: Regex::new(r"(?i)\b(?:do not|don't|never|must not|forbidden)\b")
                .expect("valid prohibition_re"),
            decision_re: Regex::new(
                r"(?i)\b(?:decided to|decision:|we will use|architecture:|chosen approach:|switching to|implemented via)\b",
            )
            .expect("valid decision_re"),
            error_line_re: Regex::new(
                r"(?i)(?:error(?:\[E\d+\]|:)\s+.+|panicked at .+|FAILED\b.*|Traceback \(most recent.+)",
            )
            .expect("valid error_line_re"),
            build_pass_re: Regex::new(
                r"(?i)(?:test result: ok\.|Finished `(?:dev|test|release)` profile|0 errors|BUILD SUCCESSFUL|All tests passed)",
            )
            .expect("valid build_pass_re"),
            file_path_re: Regex::new(
                r"(?:[A-Za-z0-9_.-]+/)+[A-Za-z0-9_.-]+\.(?:rs|toml|json|yaml|yml|md|py|ts|tsx|js|sh|sql)",
            )
            .expect("valid file_path_re"),
            max_decisions: 24,
            max_unresolved_errors: 16,
        }
    }

    /// Extracts and merges state from `messages` on top of an optional `prior` snapshot.
    pub fn extract(
        &self,
        prior: Option<&StructuredSessionState>,
        messages: &[ContextMessage],
    ) -> StructuredSessionState {
        let mut state = prior.cloned().unwrap_or_default();

        for msg in messages {
            state.last_processed_turn = state.last_processed_turn.max(msg.turn_index);
            match msg.role {
                ContextRole::User | ContextRole::System | ContextRole::Developer => {
                    self.extract_user_goals_and_constraints(&mut state, msg);
                }
                ContextRole::Assistant => {
                    self.extract_assistant_decisions_and_tools(&mut state, msg);
                }
                ContextRole::Tool => {}
            }
            self.extract_tool_results(&mut state, msg);
        }

        state
    }

    fn extract_user_goals_and_constraints(
        &self,
        state: &mut StructuredSessionState,
        msg: &ContextMessage,
    ) {
        for part in &msg.parts {
            let ContentPart::Text { text } = part else {
                continue;
            };
            let non_empty_lines: Vec<&str> = text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('<'))
                .collect();

            // Capture primary prompt goal from user messages when meaningful.
            if msg.role == ContextRole::User {
                if let Some(&first_line) = non_empty_lines.first() {
                    if first_line.len() >= 12 {
                        let summary = truncate_utf8_chars(first_line, 160);
                        let already_tracked = state
                            .active_goals
                            .iter()
                            .any(|g| g.description == summary);
                        if !already_tracked && state.active_goals.len() < 16 {
                            // Mark earlier InProgress goal as Completed if user moves on cleanly, or keep InProgress.
                            state.active_goals.push(GoalEntry {
                                goal_id: format!("goal_{}", state.active_goals.len() + 1),
                                description: summary,
                                status: GoalStatus::InProgress,
                                first_seen_turn: msg.turn_index,
                                last_updated_turn: msg.turn_index,
                            });
                        }
                    }
                }
            }

            // Capture explicit constraints & prohibitions sentence-by-sentence.
            for line in non_empty_lines {
                let cleaned = line.trim_start_matches(['-', '*', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '.', ' ']);
                if cleaned.len() >= 10 && self.constraint_re.is_match(cleaned) {
                    let normalized = truncate_utf8_chars(cleaned, 200);
                    let dup = state
                        .user_constraints
                        .iter()
                        .any(|c| c.constraint_text.eq_ignore_ascii_case(&normalized));
                    if !dup && state.user_constraints.len() < 32 {
                        state.user_constraints.push(UserConstraintRecord {
                            turn_index: msg.turn_index,
                            is_prohibition: self.prohibition_re.is_match(cleaned),
                            constraint_text: normalized,
                        });
                    }
                }
            }
        }
    }

    fn extract_assistant_decisions_and_tools(
        &self,
        state: &mut StructuredSessionState,
        msg: &ContextMessage,
    ) {
        for part in &msg.parts {
            match part {
                ContentPart::Text { text } => {
                    for line in text.lines().map(str::trim) {
                        if line.len() >= 16 && self.decision_re.is_match(line) {
                            let summary = truncate_utf8_chars(line, 180);
                            if !state.key_decisions.iter().any(|d| d.summary == summary) {
                                if state.key_decisions.len() >= self.max_decisions {
                                    state.key_decisions.remove(0);
                                }
                                state.key_decisions.push(DecisionRecord {
                                    turn_index: msg.turn_index,
                                    summary,
                                });
                            }
                        }
                    }
                }
                ContentPart::ToolUse {
                    tool_name,
                    arguments,
                    ..
                } => {
                    self.record_file_op_from_tool_call(
                        state,
                        msg.turn_index,
                        tool_name,
                        arguments,
                    );
                }
                _ => {}
            }
        }
    }

    fn record_file_op_from_tool_call(
        &self,
        state: &mut StructuredSessionState,
        turn_index: usize,
        tool_name: &str,
        arguments: &Value,
    ) {
        let lower_tool = tool_name.to_ascii_lowercase();
        let op = if lower_tool.contains("create") || lower_tool.contains("write") {
            FileOpKind::Created
        } else if lower_tool.contains("delete") || lower_tool.contains("remove") {
            FileOpKind::Deleted
        } else if lower_tool.contains("edit")
            || lower_tool.contains("replace")
            || lower_tool.contains("patch")
        {
            FileOpKind::Edited
        } else {
            FileOpKind::Inspected
        };

        let candidate_path = extract_path_field(arguments).or_else(|| {
            let s = serde_json::to_string(arguments).unwrap_or_default();
            self.file_path_re.find(&s).map(|m| m.as_str().to_owned())
        });

        let Some(raw_path) = candidate_path else {
            return;
        };
        let norm_path = raw_path.trim_start_matches("./").to_owned();
        if norm_path.is_empty() {
            return;
        }

        let entry = state
            .modified_files
            .entry(norm_path.clone())
            .or_insert_with(|| ModifiedFileEntry {
                path: norm_path,
                operation: op,
                mutation_count: 0,
                read_count: 0,
                first_turn: turn_index,
                last_turn: turn_index,
                notes: Vec::new(),
            });
        entry.operation = entry.operation.merge_newer(op);
        entry.last_turn = entry.last_turn.max(turn_index);
        if op.is_mutation() {
            entry.mutation_count += 1;
        } else {
            entry.read_count += 1;
        }
    }

    fn extract_tool_results(&self, state: &mut StructuredSessionState, msg: &ContextMessage) {
        for part in &msg.parts {
            let ContentPart::ToolResult {
                call_id,
                tool_name,
                content,
                is_error,
                offloaded,
            } = part
            else {
                continue;
            };

            let body = offloaded
                .as_ref()
                .map_or(content.as_str(), |h| h.preview_text.as_str());

            // Auto-resolve earlier build/test errors when a subsequent build/test run succeeds!
            if !*is_error && self.build_pass_re.is_match(body) && !state.unresolved_errors.is_empty()
            {
                state.resolved_errors_count += state.unresolved_errors.len();
                state.unresolved_errors.clear();
                for goal in &mut state.active_goals {
                    if goal.status == GoalStatus::Blocked {
                        goal.status = GoalStatus::InProgress;
                        goal.last_updated_turn = msg.turn_index;
                    }
                }
                continue;
            }

            if *is_error || self.error_line_re.is_match(body) {
                let snippet = self
                    .error_line_re
                    .find(body)
                    .map(|m| m.as_str())
                    .or_else(|| body.lines().find(|l| !l.trim().is_empty()))
                    .unwrap_or("tool execution failed");
                let file_hint = self.file_path_re.find(body).map(|m| m.as_str().to_owned());
                let diag = truncate_utf8_chars(snippet.trim(), 180);

                if !state.unresolved_errors.iter().any(|e| e.diagnostic == diag) {
                    if state.unresolved_errors.len() >= self.max_unresolved_errors {
                        state.unresolved_errors.remove(0);
                    }
                    state.unresolved_errors.push(UnresolvedErrorRecord {
                        error_id: format!("err_{call_id}"),
                        turn_index: msg.turn_index,
                        tool_name: tool_name.clone(),
                        diagnostic: diag,
                        file_hint,
                    });
                }
            }
        }
    }
}

fn extract_path_field(args: &Value) -> Option<String> {
    let obj = args.as_object()?;
    for key in [
        "path",
        "file_path",
        "target_file",
        "TargetFile",
        "AbsolutePath",
        "filename",
        "uri",
    ] {
        if let Some(s) = obj.get(key).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return Some(s.trim().to_owned());
            }
        }
    }
    None
}
