use std::collections::BTreeMap;
use std::fmt::{self, Write as _};

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::dag::{DagNodeStatus, DynamicTaskDag};
use crate::autonomy_loop::{AutonomyError, AutonomyResult};

/// Lifecycle state of an item in the structured progress `TodoLedger`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoState {
    Pending,
    Ready,
    InProgress,
    Blocked,
    Verifying,
    Completed,
    Skipped,
    Failed,
}

impl TodoState {
    pub fn checkbox_marker(self) -> &'static str {
        match self {
            Self::Pending => "[ ]",
            Self::Ready => "[.]",
            Self::InProgress => "[/]",
            Self::Blocked => "[!]",
            Self::Verifying => "[?]",
            Self::Completed => "[x]",
            Self::Skipped => "[-]",
            Self::Failed => "[F]",
        }
    }

    pub fn from_checkbox_marker(marker: &str) -> Option<Self> {
        match marker {
            "[ ]" => Some(Self::Pending),
            "[.]" => Some(Self::Ready),
            "[/]" => Some(Self::InProgress),
            "[!]" => Some(Self::Blocked),
            "[?]" => Some(Self::Verifying),
            "[x]" | "[X]" => Some(Self::Completed),
            "[-]" => Some(Self::Skipped),
            "[F]" | "[f]" => Some(Self::Failed),
            _ => None,
        }
    }

    pub fn is_resolved(self) -> bool {
        matches!(self, Self::Completed | Self::Skipped)
    }

    /// Enforces the legal state-machine transition graph for Todo-ledger items.
    pub fn can_transition_to(self, next: Self) -> bool {
        if self == next {
            return true;
        }
        match self {
            Self::Pending => matches!(
                next,
                Self::Ready | Self::InProgress | Self::Blocked | Self::Skipped
            ),
            Self::Ready => matches!(
                next,
                Self::Pending | Self::InProgress | Self::Blocked | Self::Skipped
            ),
            Self::InProgress => matches!(
                next,
                Self::Blocked
                    | Self::Verifying
                    | Self::Completed
                    | Self::Failed
                    | Self::Skipped
            ),
            Self::Blocked => matches!(
                next,
                Self::Pending | Self::Ready | Self::InProgress | Self::Skipped | Self::Failed
            ),
            Self::Verifying => matches!(
                next,
                Self::Completed | Self::InProgress | Self::Failed | Self::Blocked
            ),
            Self::Failed => matches!(next, Self::Ready | Self::InProgress | Self::Skipped),
            Self::Completed => matches!(next, Self::InProgress | Self::Verifying),
            Self::Skipped => matches!(next, Self::Pending | Self::Ready),
        }
    }
}

impl fmt::Display for TodoState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Pending => "pending",
            Self::Ready => "ready",
            Self::InProgress => "in_progress",
            Self::Blocked => "blocked",
            Self::Verifying => "verifying",
            Self::Completed => "completed",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        };
        f.write_str(label)
    }
}

/// Priority tier governing weighted progress computation and Definition-of-Done gating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoPriority {
    Low,
    Medium,
    High,
    Critical,
}

impl TodoPriority {
    pub fn weight(self) -> u32 {
        match self {
            Self::Low => 1,
            Self::Medium => 3,
            Self::High => 6,
            Self::Critical => 10,
        }
    }

    pub fn tag(self) -> &'static str {
        match self {
            Self::Low => "P3",
            Self::Medium => "P2",
            Self::High => "P1",
            Self::Critical => "P0",
        }
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "P3" => Some(Self::Low),
            "P2" => Some(Self::Medium),
            "P1" => Some(Self::High),
            "P0" => Some(Self::Critical),
            _ => None,
        }
    }
}

/// Concrete verification artifact attached to a `TodoItem` (test output, commit SHA, diff URI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceItem {
    pub kind: String,
    pub reference: String,
    pub summary: String,
    pub recorded_at_ms: u64,
}

impl EvidenceItem {
    pub fn new(
        kind: impl Into<String>,
        reference: impl Into<String>,
        summary: impl Into<String>,
        recorded_at_ms: u64,
    ) -> Self {
        Self {
            kind: kind.into(),
            reference: reference.into(),
            summary: summary.into(),
            recorded_at_ms,
        }
    }
}

/// Structured checklist entry inside a `TodoLedger`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: String,
    pub parent_id: Option<String>,
    pub linked_dag_node_id: Option<String>,
    pub title: String,
    pub acceptance_note: String,
    pub state: TodoState,
    pub priority: TodoPriority,
    pub requires_evidence: bool,
    pub blocker_reason: Option<String>,
    pub evidence: Vec<EvidenceItem>,
    pub children_ids: Vec<String>,
    pub updated_at_ms: u64,
}

impl TodoItem {
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        priority: TodoPriority,
        now_ms: u64,
    ) -> Self {
        Self {
            id: id.into(),
            parent_id: None,
            linked_dag_node_id: None,
            title: title.into(),
            acceptance_note: String::new(),
            state: TodoState::Pending,
            priority,
            requires_evidence: false,
            blocker_reason: None,
            evidence: Vec::new(),
            children_ids: Vec::new(),
            updated_at_ms: now_ms,
        }
    }

    pub fn with_parent(mut self, parent_id: impl Into<String>) -> Self {
        self.parent_id = Some(parent_id.into());
        self
    }

    pub fn with_dag_node(mut self, dag_node_id: impl Into<String>) -> Self {
        self.linked_dag_node_id = Some(dag_node_id.into());
        self
    }

    pub fn with_acceptance_note(mut self, note: impl Into<String>) -> Self {
        self.acceptance_note = note.into();
        self
    }

    pub fn requiring_evidence(mut self) -> Self {
        self.requires_evidence = true;
        self
    }
}

/// Immutable transition audit record stored by `TodoLedger`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoTransitionEvent {
    pub sequence: usize,
    pub item_id: String,
    pub from_state: TodoState,
    pub to_state: TodoState,
    pub note: String,
    pub timestamp_ms: u64,
}

/// Aggregated completion and health metrics across a `TodoLedger`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TodoRollupStats {
    pub total_items: usize,
    pub pending_or_ready: usize,
    pub in_progress: usize,
    pub verifying: usize,
    pub blocked: usize,
    pub failed: usize,
    pub completed: usize,
    pub skipped: usize,
    pub weighted_progress_pct: f64,
    pub all_critical_resolved: bool,
}

/// Devin-style hierarchical Todo-Ledger state machine with DAG synchronization and Markdown round-trip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TodoLedger {
    pub goal_id: String,
    pub title: String,
    items: BTreeMap<String, TodoItem>,
    root_order: Vec<String>,
    dag_to_todo: BTreeMap<String, String>,
    history: Vec<TodoTransitionEvent>,
}

impl TodoLedger {
    pub fn new(goal_id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            goal_id: goal_id.into(),
            title: title.into(),
            items: BTreeMap::new(),
            root_order: Vec::new(),
            dag_to_todo: BTreeMap::new(),
            history: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn get(&self, item_id: &str) -> Option<&TodoItem> {
        self.items.get(item_id)
    }

    pub fn items(&self) -> &BTreeMap<String, TodoItem> {
        &self.items
    }

    pub fn history(&self) -> &[TodoTransitionEvent] {
        &self.history
    }

    pub fn add_item(&mut self, item: TodoItem) -> AutonomyResult<()> {
        let id = item.id.clone();
        if self.items.contains_key(&id) {
            return Err(AutonomyError::InvalidDomain(format!(
                "duplicate todo item `{id}`"
            )));
        }
        if let Some(parent_id) = &item.parent_id {
            let parent = self
                .items
                .get_mut(parent_id)
                .ok_or_else(|| AutonomyError::NodeNotFound(parent_id.clone()))?;
            parent.children_ids.push(id.clone());
        } else {
            self.root_order.push(id.clone());
        }
        if let Some(dag_id) = &item.linked_dag_node_id {
            self.dag_to_todo.insert(dag_id.clone(), id.clone());
        }
        self.items.insert(id, item);
        Ok(())
    }

    pub fn attach_evidence(
        &mut self,
        item_id: &str,
        evidence: EvidenceItem,
    ) -> AutonomyResult<()> {
        let item = self
            .items
            .get_mut(item_id)
            .ok_or_else(|| AutonomyError::NodeNotFound(item_id.to_string()))?;
        item.updated_at_ms = evidence.recorded_at_ms.max(item.updated_at_ms);
        item.evidence.push(evidence);
        Ok(())
    }

    /// Validates and executes a state transition on `item_id`, cascading rollups to ancestors.
    pub fn transition(
        &mut self,
        item_id: &str,
        next_state: TodoState,
        note: impl Into<String>,
        now_ms: u64,
    ) -> AutonomyResult<()> {
        let note_str = note.into();
        let (prev_state, parent_id) = {
            let item = self
                .items
                .get(item_id)
                .ok_or_else(|| AutonomyError::NodeNotFound(item_id.to_string()))?;

            if !item.state.can_transition_to(next_state) {
                return Err(AutonomyError::InvalidTodoTransition {
                    item_id: item_id.to_string(),
                    from: item.state.to_string(),
                    to: next_state.to_string(),
                    reason: "disallowed by state transition matrix".to_string(),
                });
            }

            if next_state == TodoState::Completed {
                if item.requires_evidence && item.evidence.is_empty() {
                    return Err(AutonomyError::InvalidTodoTransition {
                        item_id: item_id.to_string(),
                        from: item.state.to_string(),
                        to: next_state.to_string(),
                        reason: "item requires verification evidence before completion".to_string(),
                    });
                }
                let unresolved_child = item.children_ids.iter().find(|cid| {
                    self.items
                        .get(*cid)
                        .is_some_and(|c| !c.state.is_resolved())
                });
                if let Some(cid) = unresolved_child {
                    return Err(AutonomyError::InvalidTodoTransition {
                        item_id: item_id.to_string(),
                        from: item.state.to_string(),
                        to: next_state.to_string(),
                        reason: format!("child item `{cid}` is not yet resolved"),
                    });
                }
            }

            (item.state, item.parent_id.clone())
        };

        if prev_state != next_state {
            if let Some(item_mut) = self.items.get_mut(item_id) {
                item_mut.state = next_state;
                item_mut.updated_at_ms = now_ms;
                if next_state == TodoState::Blocked {
                    item_mut.blocker_reason = Some(note_str.clone());
                } else if next_state.is_resolved() || next_state == TodoState::InProgress {
                    item_mut.blocker_reason = None;
                }
            }
            let seq = self.history.len() + 1;
            self.history.push(TodoTransitionEvent {
                sequence: seq,
                item_id: item_id.to_string(),
                from_state: prev_state,
                to_state: next_state,
                note: note_str,
                timestamp_ms: now_ms,
            });
        }

        if let Some(pid) = parent_id {
            self.rollup_parent(&pid, now_ms);
        }
        Ok(())
    }

    fn rollup_parent(&mut self, parent_id: &str, now_ms: u64) {
        let Some(parent) = self.items.get(parent_id).cloned() else {
            return;
        };
        if parent.children_ids.is_empty() {
            return;
        }
        let child_states: Vec<TodoState> = parent
            .children_ids
            .iter()
            .filter_map(|cid| self.items.get(cid).map(|c| c.state))
            .collect();

        let target_parent_state = if child_states.iter().all(|s| s.is_resolved()) {
            if parent.requires_evidence && parent.evidence.is_empty() {
                TodoState::Verifying
            } else {
                TodoState::Completed
            }
        } else if child_states
            .iter()
            .any(|s| matches!(s, TodoState::Blocked | TodoState::Failed))
        {
            TodoState::Blocked
        } else if child_states
            .iter()
            .any(|s| matches!(s, TodoState::InProgress | TodoState::Verifying | TodoState::Completed))
        {
            TodoState::InProgress
        } else {
            parent.state
        };

        if target_parent_state != parent.state {
            // Force-set structural parent rollup and record audit event even across multi-hop child jumps.
            if let Some(p_mut) = self.items.get_mut(parent_id) {
                p_mut.state = target_parent_state;
                p_mut.updated_at_ms = now_ms;
            }
            let seq = self.history.len() + 1;
            self.history.push(TodoTransitionEvent {
                sequence: seq,
                item_id: parent_id.to_string(),
                from_state: parent.state,
                to_state: target_parent_state,
                note: "auto-rollup from child state change".to_string(),
                timestamp_ms: now_ms,
            });
            if let Some(grand_parent) = parent.parent_id {
                self.rollup_parent(&grand_parent, now_ms);
            }
        }
    }

    /// Synchronizes items in `self` with live node statuses in `dag` (inserting new spliced nodes
    /// from dynamic replanning and marking cancelled nodes `Skipped`).
    pub fn sync_from_dag(&mut self, dag: &DynamicTaskDag, now_ms: u64) -> AutonomyResult<()> {
        let order = dag.topological_order()?;
        for dag_id in order {
            let Some(node) = dag.get_node(&dag_id) else {
                continue;
            };
            let mapped_state = match node.status {
                DagNodeStatus::Pending => TodoState::Pending,
                DagNodeStatus::Ready => TodoState::Ready,
                DagNodeStatus::Running => TodoState::InProgress,
                DagNodeStatus::Succeeded => TodoState::Completed,
                DagNodeStatus::Failed => TodoState::Failed,
                DagNodeStatus::Blocked => TodoState::Blocked,
                DagNodeStatus::Skipped | DagNodeStatus::Cancelled => TodoState::Skipped,
            };

            if let Some(todo_id) = self.dag_to_todo.get(&dag_id).cloned() {
                if let Some(existing) = self.items.get_mut(&todo_id)
                    && existing.state != mapped_state
                {
                    // During DAG sync, bypass intermediate steps if a ready task completed in one tick,
                    // unless `requires_evidence` holds without attached evidence (park at Verifying).
                    let effective_next = if mapped_state == TodoState::Completed
                        && existing.requires_evidence
                        && existing.evidence.is_empty()
                    {
                        TodoState::Verifying
                    } else {
                        mapped_state
                    };
                    let prev = existing.state;
                    existing.state = effective_next;
                    existing.updated_at_ms = now_ms;
                    existing.blocker_reason = node.last_error.clone();
                    let parent_opt = existing.parent_id.clone();
                    let seq = self.history.len() + 1;
                    self.history.push(TodoTransitionEvent {
                        sequence: seq,
                        item_id: todo_id,
                        from_state: prev,
                        to_state: effective_next,
                        note: format!("synced from DAG node `{dag_id}`"),
                        timestamp_ms: now_ms,
                    });
                    if let Some(pid) = parent_opt {
                        self.rollup_parent(&pid, now_ms);
                    }
                }
            } else {
                let todo_id = format!("todo_{dag_id}");
                let priority = if node.optional {
                    TodoPriority::Low
                } else {
                    TodoPriority::High
                };
                let mut item =
                    TodoItem::new(todo_id, node.signature.to_string(), priority, now_ms)
                        .with_dag_node(dag_id);
                item.state = mapped_state;
                self.add_item(item)?;
            }
        }
        Ok(())
    }

    /// Computes live progress and Definition-of-Done readiness statistics across leaf items.
    pub fn rollup_stats(&self) -> TodoRollupStats {
        let mut pending_or_ready = 0usize;
        let mut in_progress = 0usize;
        let mut verifying = 0usize;
        let mut blocked = 0usize;
        let mut failed = 0usize;
        let mut completed = 0usize;
        let mut skipped = 0usize;

        let mut total_weight = 0u64;
        let mut earned_weight = 0u64;
        let mut all_critical_resolved = true;

        for item in self.items.values() {
            match item.state {
                TodoState::Pending | TodoState::Ready => pending_or_ready += 1,
                TodoState::InProgress => in_progress += 1,
                TodoState::Verifying => verifying += 1,
                TodoState::Blocked => blocked += 1,
                TodoState::Failed => failed += 1,
                TodoState::Completed => completed += 1,
                TodoState::Skipped => skipped += 1,
            }

            if item.priority == TodoPriority::Critical && !item.state.is_resolved() {
                all_critical_resolved = false;
            }

            // Weight only leaf items so parent groups aren't double-counted.
            if item.children_ids.is_empty() {
                let w = u64::from(item.priority.weight());
                total_weight += w;
                match item.state {
                    TodoState::Completed | TodoState::Skipped => earned_weight += w,
                    TodoState::Verifying => earned_weight += (w * 8) / 10,
                    TodoState::InProgress => earned_weight += (w * 3) / 10,
                    _ => {}
                }
            }
        }

        let weighted_progress_pct = if total_weight == 0 {
            100.0
        } else {
            (earned_weight as f64 / total_weight as f64) * 100.0
        };

        TodoRollupStats {
            total_items: self.items.len(),
            pending_or_ready,
            in_progress,
            verifying,
            blocked,
            failed,
            completed,
            skipped,
            weighted_progress_pct,
            all_critical_resolved,
        }
    }

    /// Renders a structured Markdown checklist preserving nested indentation, IDs, priorities, and blockers.
    pub fn render_markdown(&self) -> String {
        let stats = self.rollup_stats();
        let mut out = String::new();
        let _ = writeln!(
            &mut out,
            "# Todo Ledger: {} (`{}`)",
            self.title, self.goal_id
        );
        let _ = writeln!(
            &mut out,
            "Progress: {:.1}% ({}/{} resolved)\n",
            stats.weighted_progress_pct,
            stats.completed + stats.skipped,
            stats.total_items
        );
        for root_id in &self.root_order {
            self.render_item_recursive(root_id, 0, &mut out);
        }
        out
    }

    fn render_item_recursive(&self, item_id: &str, indent_depth: usize, out: &mut String) {
        let Some(item) = self.items.get(item_id) else {
            return;
        };
        let pad = "  ".repeat(indent_depth);
        let blocker_suffix = item
            .blocker_reason
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|b| format!(" <!-- blocker: {b} -->"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "{pad}- {} [{}] `{}`: {}{}",
            item.state.checkbox_marker(),
            item.priority.tag(),
            item.id,
            item.title,
            blocker_suffix
        );
        for child_id in &item.children_ids {
            self.render_item_recursive(child_id, indent_depth + 1, out);
        }
    }

    /// Parses a Markdown checklist produced by `render_markdown` back into a `TodoLedger`.
    pub fn parse_markdown(markdown: &str, now_ms: u64) -> AutonomyResult<Self> {
        let mut goal_id = "parsed-goal".to_string();
        let mut title = "Parsed Todo Ledger".to_string();
        let mut items_in_order: Vec<(usize, TodoItem)> = Vec::new();

        for (idx, raw_line) in markdown.lines().enumerate() {
            let line_no = idx + 1;
            let trimmed_end = raw_line.trim_end();
            if let Some(header) = trimmed_end.strip_prefix("# Todo Ledger: ") {
                if let Some((t, rest)) = header.rsplit_once(" (`")
                    && let Some(gid) = rest.strip_suffix("`)")
                {
                    title = t.to_string();
                    goal_id = gid.to_string();
                } else {
                    title = header.to_string();
                }
                continue;
            }

            let leading_spaces = trimmed_end.len() - trimmed_end.trim_start_matches(' ').len();
            let content = trimmed_end.trim_start_matches(' ');
            let Some(after_dash) = content.strip_prefix("- ") else {
                continue;
            };
            if after_dash.len() < 4 {
                return Err(AutonomyError::MarkdownParse {
                    line: line_no,
                    message: "truncated todo list item".to_string(),
                });
            }

            let marker = &after_dash[..3];
            let state = TodoState::from_checkbox_marker(marker).ok_or_else(|| {
                AutonomyError::MarkdownParse {
                    line: line_no,
                    message: format!("unrecognized checkbox marker `{marker}`"),
                }
            })?;

            let rest = after_dash[3..].trim_start();
            let (priority, after_prio) = if rest.starts_with('[')
                && let Some(close_b) = rest.find(']')
            {
                let p_tag = &rest[1..close_b];
                let prio = TodoPriority::from_tag(p_tag).ok_or_else(|| {
                    AutonomyError::MarkdownParse {
                        line: line_no,
                        message: format!("unknown priority tag `{p_tag}`"),
                    }
                })?;
                (prio, rest[close_b + 1..].trim_start())
            } else {
                (TodoPriority::Medium, rest)
            };

            let Some(after_tick) = after_prio.strip_prefix('`') else {
                return Err(AutonomyError::MarkdownParse {
                    line: line_no,
                    message: "missing backtick-quoted item id".to_string(),
                });
            };
            let Some((item_id, after_id)) = after_tick.split_once("`: ") else {
                return Err(AutonomyError::MarkdownParse {
                    line: line_no,
                    message: "expected `` `<id>`: <title> `` syntax".to_string(),
                });
            };

            let (item_title, blocker) =
                if let Some((t_part, b_part)) = after_id.split_once(" <!-- blocker: ") {
                    let clean_b = b_part.strip_suffix(" -->").unwrap_or(b_part).to_string();
                    (t_part.to_string(), Some(clean_b))
                } else {
                    (after_id.to_string(), None)
                };

            let mut item = TodoItem::new(item_id, item_title, priority, now_ms);
            item.state = state;
            item.blocker_reason = blocker;
            items_in_order.push((leading_spaces / 2, item));
        }

        let mut ledger = Self::new(goal_id, title);
        let mut depth_stack: Vec<(usize, String)> = Vec::new();

        for (depth, mut item) in items_in_order {
            while depth_stack.last().is_some_and(|(d, _)| *d >= depth) {
                depth_stack.pop();
            }
            if let Some((_, parent_id)) = depth_stack.last() {
                item.parent_id = Some(parent_id.clone());
            }
            let cur_id = item.id.clone();
            ledger.add_item(item)?;
            depth_stack.push((depth, cur_id));
        }

        Ok(ledger)
    }
}
