//! Classic AI Partitioned `BlackboardWorkspace` with Optimistic Compare-And-Swap (CAS) Versioning,
//! Provenance Lineage Tracking, and Reactive Priority-Agenda `KnowledgeSource` Solving.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::a2a_swarm::error::{A2aError, A2aResult, epoch_ms_now};
use crate::a2a_swarm::topology::AgentId;

/// Standard logical knowledge partitions on a shared blackboard.
pub mod spaces {
    /// Raw problem statements and user constraints.
    pub const PROBLEM: &str = "problem";
    /// Intermediate candidate hypotheses and sub-questions.
    pub const HYPOTHESES: &str = "hypotheses";
    /// Verified observations, tool outputs, and citations.
    pub const EVIDENCE: &str = "evidence";
    /// Action plans and task decompositions.
    pub const PLAN: &str = "plan";
    /// Converged final deliverables.
    pub const SOLUTION: &str = "solution";
}

/// Versioned, provenance-tracked knowledge entry stored inside a [`BlackboardWorkspace`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlackboardEntry {
    /// Unique stable entry UUID.
    pub entry_id: String,
    /// Logical partition space (e.g., `"hypotheses"`, `"evidence"`, `"solution"`).
    pub space: String,
    /// Scoped lookup key within `space`.
    pub key: String,
    /// Structured JSON payload.
    pub value: Value,
    /// Authoring agent or knowledge source ID.
    pub author: AgentId,
    /// Epistemic confidence score in `[0.0, 1.0]`.
    pub confidence: f64,
    /// Monotonically increasing per-(space, key) optimistic concurrency version (`1, 2, ...`).
    pub version: u64,
    /// Workspace-wide monotonic sequence clock stamped on every write.
    pub revision_seq: u64,
    /// Upstream `entry_id`s from which this entry was derived.
    pub derived_from: Vec<String>,
    /// Categorization tags for reactive [`FactPattern`] matching.
    pub tags: BTreeSet<String>,
    /// Last modification timestamp in UNIX epoch milliseconds.
    pub updated_at_ms: i64,
}

/// Declarative query / precondition pattern matching entries on the blackboard.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FactPattern {
    /// Optional exact partition space match.
    pub space: Option<String>,
    /// Optional key prefix filter.
    pub key_prefix: Option<String>,
    /// Tags that MUST all be present on a matching entry.
    pub required_tags: Vec<String>,
    /// Minimum inclusive confidence score.
    pub min_confidence: f64,
    /// Only match entries modified strictly after `min_revision_seq`.
    pub min_revision_seq: u64,
}

impl FactPattern {
    /// Creates a pattern matching all entries in `space`.
    pub fn in_space(space: impl Into<String>) -> Self {
        Self {
            space: Some(space.into()),
            key_prefix: None,
            required_tags: Vec::new(),
            min_confidence: 0.0,
            min_revision_seq: 0,
        }
    }

    /// Adds a required tag constraint.
    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.required_tags.push(tag.into());
        self
    }

    /// Sets a minimum confidence threshold.
    pub fn with_min_confidence(mut self, min_conf: f64) -> Self {
        self.min_confidence = min_conf.clamp(0.0, 1.0);
        self
    }

    /// Tests whether `entry` satisfies every predicate in this pattern.
    pub fn matches(&self, entry: &BlackboardEntry) -> bool {
        if let Some(ref sp) = self.space
            && &entry.space != sp
        {
            return false;
        }
        if let Some(ref pref) = self.key_prefix
            && !entry.key.starts_with(pref)
        {
            return false;
        }
        if entry.confidence < self.min_confidence || entry.revision_seq <= self.min_revision_seq {
            return false;
        }
        self.required_tags.iter().all(|t| entry.tags.contains(t))
    }
}

/// Write request submitted when creating or updating an entry on the [`BlackboardWorkspace`].
#[derive(Debug, Clone)]
pub struct BlackboardWrite {
    /// Partition space name.
    pub space: String,
    /// Logical key inside `space`.
    pub key: String,
    /// JSON payload.
    pub value: Value,
    /// Authoring agent ID.
    pub author: AgentId,
    /// Confidence in `[0.0, 1.0]`.
    pub confidence: f64,
    /// Provenance parent `entry_id`s.
    pub derived_from: Vec<String>,
    /// Categorization tags.
    pub tags: Vec<String>,
    /// Optional CAS concurrency guard: `Some(0)` requires key not to exist; `Some(v)` requires
    /// current entry version to equal `v`; `None` performs an unconditional upsert.
    pub expected_version: Option<u64>,
}

impl BlackboardWrite {
    /// Creates an unconditional upsert request.
    pub fn upsert(
        space: impl Into<String>,
        key: impl Into<String>,
        value: Value,
        author: impl Into<String>,
        confidence: f64,
    ) -> Self {
        Self {
            space: space.into(),
            key: key.into(),
            value,
            author: author.into(),
            confidence: confidence.clamp(0.0, 1.0),
            derived_from: Vec::new(),
            tags: Vec::new(),
            expected_version: None,
        }
    }

    /// Attaches optimistic Compare-And-Swap version enforcement (`0` = create-only).
    pub fn with_expected_version(mut self, version: u64) -> Self {
        self.expected_version = Some(version);
        self
    }

    /// Attaches provenance parent `entry_id`s.
    pub fn with_provenance<I, S>(mut self, parents: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.derived_from = parents.into_iter().map(Into::into).collect();
        self
    }

    /// Attaches searchable tags.
    pub fn with_tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tags = tags.into_iter().map(Into::into).collect();
        self
    }
}

#[derive(Debug, Default)]
struct WorkspaceInner {
    revision_clock: u64,
    by_space_key: BTreeMap<(String, String), BlackboardEntry>,
    by_id: HashMap<String, (String, String)>,
}

/// Thread-safe partitioned shared workspace with CAS concurrency and provenance lineage queries.
#[derive(Debug, Clone, Default)]
pub struct BlackboardWorkspace {
    inner: Arc<RwLock<WorkspaceInner>>,
}

impl BlackboardWorkspace {
    /// Creates a new empty [`BlackboardWorkspace`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Current monotonic workspace revision sequence number.
    pub fn current_revision(&self) -> u64 {
        self.inner.read().map_or(0, |g| g.revision_clock)
    }

    /// Atomically writes or CAS-updates an entry on the blackboard.
    pub fn write(&self, req: BlackboardWrite) -> A2aResult<BlackboardEntry> {
        if req.space.trim().is_empty() || req.key.trim().is_empty() {
            return Err(A2aError::Orchestration(
                "blackboard write requires non-empty `space` and `key`".to_owned(),
            ));
        }
        let mut guard = self
            .inner
            .write()
            .map_err(|_| A2aError::Storage("blackboard RwLock poisoned".to_owned()))?;

        let composite = (req.space.clone(), req.key.clone());
        let existing = guard.by_space_key.get(&composite);

        if let Some(expected) = req.expected_version {
            let actual = existing.map_or(0, |e| e.version);
            if actual != expected {
                return Err(A2aError::Orchestration(format!(
                    "blackboard CAS conflict on `{}/{}`: expected version {expected}, found {actual}",
                    req.space, req.key
                )));
            }
        }

        let (entry_id, next_version) = match existing {
            Some(prev) => (prev.entry_id.clone(), prev.version + 1),
            None => (Uuid::new_v4().to_string(), 1),
        };

        guard.revision_clock += 1;
        let rev = guard.revision_clock;
        let entry = BlackboardEntry {
            entry_id: entry_id.clone(),
            space: req.space,
            key: req.key,
            value: req.value,
            author: req.author,
            confidence: req.confidence.clamp(0.0, 1.0),
            version: next_version,
            revision_seq: rev,
            derived_from: req.derived_from,
            tags: req.tags.into_iter().collect(),
            updated_at_ms: epoch_ms_now(),
        };

        guard.by_id.insert(entry_id, composite.clone());
        guard.by_space_key.insert(composite, entry.clone());
        Ok(entry)
    }

    /// Reads an entry by `(space, key)`.
    pub fn get(&self, space: &str, key: &str) -> A2aResult<Option<BlackboardEntry>> {
        let guard = self
            .inner
            .read()
            .map_err(|_| A2aError::Storage("blackboard RwLock poisoned".to_owned()))?;
        Ok(guard
            .by_space_key
            .get(&(space.to_owned(), key.to_owned()))
            .cloned())
    }

    /// Queries all entries matching `pattern`, sorted deterministically by `(revision_seq, space, key)`.
    pub fn query(&self, pattern: &FactPattern) -> A2aResult<Vec<BlackboardEntry>> {
        let guard = self
            .inner
            .read()
            .map_err(|_| A2aError::Storage("blackboard RwLock poisoned".to_owned()))?;
        let mut matched: Vec<BlackboardEntry> = guard
            .by_space_key
            .values()
            .filter(|e| pattern.matches(e))
            .cloned()
            .collect();
        matched.sort_by(|a, b| {
            a.revision_seq
                .cmp(&b.revision_seq)
                .then_with(|| a.space.cmp(&b.space))
                .then_with(|| a.key.cmp(&b.key))
        });
        Ok(matched)
    }

    /// Traces the transitive upstream provenance lineage (`derived_from` DAG) of `entry_id`.
    pub fn provenance_ancestors(&self, entry_id: &str) -> A2aResult<Vec<BlackboardEntry>> {
        let guard = self
            .inner
            .read()
            .map_err(|_| A2aError::Storage("blackboard RwLock poisoned".to_owned()))?;
        let mut visited = BTreeSet::new();
        let mut stack = vec![entry_id.to_owned()];
        let mut ancestors = Vec::new();

        while let Some(curr_id) = stack.pop() {
            let Some(composite) = guard.by_id.get(&curr_id) else {
                continue;
            };
            let Some(entry) = guard.by_space_key.get(composite) else {
                continue;
            };
            if curr_id != entry_id {
                ancestors.push(entry.clone());
            }
            for parent_id in &entry.derived_from {
                if visited.insert(parent_id.clone()) {
                    stack.push(parent_id.clone());
                }
            }
        }
        Ok(ancestors)
    }
}

/// Specialist module ("Knowledge Source" in Hearsay-II / BB1 architecture) triggered opportunistically
/// whenever matching facts appear on the [`BlackboardWorkspace`].
#[async_trait]
pub trait KnowledgeSource: Send + Sync + 'static {
    /// Unique identifier of this knowledge source.
    fn id(&self) -> &str;

    /// Base scheduling priority when multiple knowledge sources activate simultaneously.
    fn priority(&self) -> u32 {
        10
    }

    /// Precondition pattern that activates this knowledge source when new matching facts arrive.
    fn trigger_pattern(&self) -> FactPattern;

    /// Reads `triggering_facts` and writes derived hypotheses, critiques, or solutions back to `board`.
    /// Returns the count of new/updated entries contributed.
    async fn contribute(
        &self,
        board: &BlackboardWorkspace,
        triggering_facts: &[BlackboardEntry],
    ) -> A2aResult<usize>;
}

/// Execution telemetry returned by [`BlackboardController::solve_until_quiescent`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlackboardSolveReport {
    /// Total agenda cycles executed.
    pub cycles_executed: usize,
    /// Per-knowledge-source activation counts.
    pub activations_by_source: BTreeMap<String, usize>,
    /// Whether a configured `goal_pattern` was satisfied before stopping.
    pub goal_satisfied: bool,
    /// Matching goal entries if `goal_satisfied == true`.
    pub solution_entries: Vec<BlackboardEntry>,
    /// Final workspace revision clock.
    pub final_revision: u64,
}

/// BB1-style priority-agenda controller driving registered [`KnowledgeSource`]s to quiescence or goal satisfaction.
pub struct BlackboardController {
    workspace: BlackboardWorkspace,
    sources: Vec<Arc<dyn KnowledgeSource>>,
    max_cycles: usize,
}

impl BlackboardController {
    /// Creates a new [`BlackboardController`] over `workspace`.
    pub fn new(workspace: BlackboardWorkspace, max_cycles: usize) -> Self {
        Self {
            workspace,
            sources: Vec::new(),
            max_cycles: max_cycles.max(1),
        }
    }

    /// Reference to the shared [`BlackboardWorkspace`].
    pub fn workspace(&self) -> &BlackboardWorkspace {
        &self.workspace
    }

    /// Registers a reactive [`KnowledgeSource`].
    pub fn register_source(&mut self, source: Arc<dyn KnowledgeSource>) {
        self.sources.push(source);
    }

    /// Runs the agenda loop: at each cycle, selects the highest-priority [`KnowledgeSource`]
    /// with unseen matching facts, executes it, and stops early as soon as `goal_pattern` matches
    /// or no knowledge source has new work (quiescence).
    pub async fn solve_until_quiescent(
        &self,
        goal_pattern: Option<&FactPattern>,
    ) -> A2aResult<BlackboardSolveReport> {
        let mut watermarks: HashMap<String, u64> = HashMap::new();
        let mut activations_by_source: BTreeMap<String, usize> = BTreeMap::new();
        let mut cycles_executed = 0_usize;

        for _ in 0..self.max_cycles {
            if let Some(goal) = goal_pattern {
                let solutions = self.workspace.query(goal)?;
                if !solutions.is_empty() {
                    return Ok(BlackboardSolveReport {
                        cycles_executed,
                        activations_by_source,
                        goal_satisfied: true,
                        solution_entries: solutions,
                        final_revision: self.workspace.current_revision(),
                    });
                }
            }

            let mut best_activation: Option<(u32, Arc<dyn KnowledgeSource>, Vec<BlackboardEntry>)> =
                None;

            for src in &self.sources {
                let last_seen = watermarks.get(src.id()).copied().unwrap_or(0);
                let mut pat = src.trigger_pattern();
                pat.min_revision_seq = pat.min_revision_seq.max(last_seen);
                let facts = self.workspace.query(&pat)?;
                if facts.is_empty() {
                    continue;
                }
                let prio = src.priority();
                if best_activation
                    .as_ref()
                    .is_none_or(|(best_p, _, _)| prio > *best_p)
                {
                    best_activation = Some((prio, Arc::clone(src), facts));
                }
            }

            let Some((_, chosen_src, facts)) = best_activation else {
                break;
            };

            let max_rev = facts
                .iter()
                .map(|f| f.revision_seq)
                .max()
                .unwrap_or(0);
            watermarks.insert(chosen_src.id().to_owned(), max_rev);
            let _ = chosen_src.contribute(&self.workspace, &facts).await?;
            *activations_by_source
                .entry(chosen_src.id().to_owned())
                .or_insert(0) += 1;
            cycles_executed += 1;
        }

        let solution_entries = match goal_pattern {
            Some(goal) => self.workspace.query(goal)?,
            None => Vec::new(),
        };
        let goal_satisfied = goal_pattern.is_some() && !solution_entries.is_empty();

        Ok(BlackboardSolveReport {
            cycles_executed,
            activations_by_source,
            goal_satisfied,
            solution_entries,
            final_revision: self.workspace.current_revision(),
        })
    }
}
