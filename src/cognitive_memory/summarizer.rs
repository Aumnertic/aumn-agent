//! Hierarchical Episodic Summarization Engine with pure-Rust multilingual TextRank sentence
//! centrality, tool-trace & decision preservation, and multi-level summary compaction cascades.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::recall_log::{RecallEntry, RecallRole};
use super::types::{
    CognitiveMemoryError, ContentDigest, PageId, RecallEntryId, SessionId, SummaryNodeId,
    TimeWindow, TokenEstimator, current_epoch_ms, format_epoch_ms_iso, tokenize_multilingual,
};

/// Hierarchy depth of a summary node inside `HierarchicalSummaryBuffer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SummaryLevel(pub u8);

impl SummaryLevel {
    /// Direct summary of one or more newly evicted Virtual Pages.
    pub const PAGE_CLUSTER: Self = Self(0);
    /// Rollup synthesis of multiple Level-0 page summaries.
    pub const SESSION_SEGMENT: Self = Self(1);
    /// High-level macro digest of multiple Level-1 segment summaries.
    pub const MACRO_ARCHIVE: Self = Self(2);
}

/// Immutable node in the hierarchical episodic summary DAG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryNode {
    pub id: SummaryNodeId,
    pub session_id: Option<SessionId>,
    pub level: SummaryLevel,
    pub summary_text: String,
    pub token_count: usize,
    pub extracted_keywords: Vec<String>,
    pub tool_outcomes: Vec<String>,
    pub source_page_ids: Vec<PageId>,
    pub source_entry_ids: Vec<RecallEntryId>,
    pub child_summary_ids: Vec<SummaryNodeId>,
    pub superseded_by: Option<SummaryNodeId>,
    pub active_in_buffer: bool,
    pub time_window: TimeWindow,
    pub content_digest: ContentDigest,
    pub created_at_ms: i64,
}

/// Pluggable summarization strategy allowing deterministic offline TextRank or external LLM hooks.
pub trait SummarizerBackend: Send + Sync {
    fn summarize_entries(
        &self,
        entries: &[&RecallEntry],
        max_tokens: usize,
    ) -> SummarizationDraft;

    fn rollup_summaries(
        &self,
        children: &[&SummaryNode],
        max_tokens: usize,
    ) -> SummarizationDraft;
}

/// Structured draft returned by a `SummarizerBackend`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummarizationDraft {
    pub summary_text: String,
    pub keywords: Vec<String>,
    pub tool_outcomes: Vec<String>,
}

/// Deterministic pure-Rust multilingual TextRank + structural salience summarizer.
#[derive(Debug, Clone)]
pub struct ExtractiveTextRankSummarizer {
    pub damping_factor: f64,
    pub power_iterations: usize,
    pub max_keywords: usize,
}

impl Default for ExtractiveTextRankSummarizer {
    fn default() -> Self {
        Self {
            damping_factor: 0.85,
            power_iterations: 18,
            max_keywords: 8,
        }
    }
}

#[derive(Debug, Clone)]
struct CandidateSentence {
    chronological_idx: usize,
    role_tag: &'static str,
    text: String,
    term_freqs: BTreeMap<String, usize>,
    structural_prior: f64,
}

impl SummarizerBackend for ExtractiveTextRankSummarizer {
    fn summarize_entries(
        &self,
        entries: &[&RecallEntry],
        max_tokens: usize,
    ) -> SummarizationDraft {
        if entries.is_empty() || max_tokens == 0 {
            return SummarizationDraft {
                summary_text: String::new(),
                keywords: Vec::new(),
                tool_outcomes: Vec::new(),
            };
        }

        let mut sentences = Vec::new();
        let mut tool_outcomes = Vec::new();
        let mut global_tf: BTreeMap<String, usize> = BTreeMap::new();
        let mut doc_freq: BTreeMap<String, usize> = BTreeMap::new();

        for entry in entries {
            if let Some(trace) = &entry.tool_trace {
                let status = if trace.succeeded { "ok" } else { "err" };
                let outcome = format!("{}({})", trace.tool_name, status);
                if !tool_outcomes.contains(&outcome) && tool_outcomes.len() < 8 {
                    tool_outcomes.push(outcome);
                }
            }

            let raw_segments = split_multilingual_sentences(&entry.content);
            for seg in raw_segments {
                let trimmed = seg.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let terms = tokenize_multilingual(trimmed);
                if terms.is_empty() {
                    continue;
                }
                let mut tf = BTreeMap::new();
                for t in terms {
                    *tf.entry(t.clone()).or_insert(0) += 1;
                    if t.chars().count() >= 2 && !is_common_stopword(&t) {
                        *global_tf.entry(t).or_insert(0) += 1;
                    }
                }
                for unique_t in tf.keys() {
                    *doc_freq.entry(unique_t.clone()).or_insert(0) += 1;
                }
                let prior = compute_sentence_prior(entry.role.clone(), trimmed, entry.importance);
                let idx = sentences.len();
                sentences.push(CandidateSentence {
                    chronological_idx: idx,
                    role_tag: entry.role.as_str(),
                    text: trimmed.to_owned(),
                    term_freqs: tf,
                    structural_prior: prior,
                });
            }
        }

        let keywords = top_keywords(&global_tf, &doc_freq, sentences.len(), self.max_keywords);
        if sentences.is_empty() {
            let fallback = if !tool_outcomes.is_empty() {
                format!("Tool events: {}", tool_outcomes.join(", "))
            } else {
                "(no textual turn content)".to_owned()
            };
            return SummarizationDraft {
                summary_text: TokenEstimator::truncate_to_token_budget(&fallback, max_tokens),
                keywords,
                tool_outcomes,
            };
        }

        let ranked_indices = self.rank_sentences(&sentences, &doc_freq);
        let summary_text =
            assemble_budgeted_summary(&sentences, &ranked_indices, &tool_outcomes, max_tokens);

        SummarizationDraft {
            summary_text,
            keywords,
            tool_outcomes,
        }
    }

    fn rollup_summaries(
        &self,
        children: &[&SummaryNode],
        max_tokens: usize,
    ) -> SummarizationDraft {
        if children.is_empty() || max_tokens == 0 {
            return SummarizationDraft {
                summary_text: String::new(),
                keywords: Vec::new(),
                tool_outcomes: Vec::new(),
            };
        }

        let mut sentences = Vec::new();
        let mut combined_keywords: BTreeMap<String, usize> = BTreeMap::new();
        let mut doc_freq: BTreeMap<String, usize> = BTreeMap::new();
        let mut tool_outcomes = Vec::new();

        for child in children {
            for kw in &child.extracted_keywords {
                *combined_keywords.entry(kw.clone()).or_insert(0) += 2;
            }
            for outcome in &child.tool_outcomes {
                if !tool_outcomes.contains(outcome) && tool_outcomes.len() < 10 {
                    tool_outcomes.push(outcome.clone());
                }
            }
            for seg in split_multilingual_sentences(&child.summary_text) {
                let trimmed = seg.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let terms = tokenize_multilingual(trimmed);
                if terms.is_empty() {
                    continue;
                }
                let mut tf = BTreeMap::new();
                for t in terms {
                    *tf.entry(t.clone()).or_insert(0) += 1;
                    if t.chars().count() >= 2 && !is_common_stopword(&t) {
                        *combined_keywords.entry(t).or_insert(0) += 1;
                    }
                }
                for unique_t in tf.keys() {
                    *doc_freq.entry(unique_t.clone()).or_insert(0) += 1;
                }
                let idx = sentences.len();
                sentences.push(CandidateSentence {
                    chronological_idx: idx,
                    role_tag: "rollup",
                    text: trimmed.to_owned(),
                    term_freqs: tf,
                    structural_prior: 1.0,
                });
            }
        }

        let keywords = top_keywords(
            &combined_keywords,
            &doc_freq,
            sentences.len().max(1),
            self.max_keywords,
        );
        let ranked_indices = self.rank_sentences(&sentences, &doc_freq);
        let summary_text =
            assemble_budgeted_summary(&sentences, &ranked_indices, &tool_outcomes, max_tokens);

        SummarizationDraft {
            summary_text,
            keywords,
            tool_outcomes,
        }
    }
}

impl ExtractiveTextRankSummarizer {
    fn rank_sentences(
        &self,
        sentences: &[CandidateSentence],
        doc_freq: &BTreeMap<String, usize>,
    ) -> Vec<usize> {
        let n = sentences.len();
        if n <= 1 {
            return (0..n).collect();
        }
        let n_f = n as f64;

        // Precompute L2 norms of TF-IDF vectors
        let mut tfidf_vecs: Vec<BTreeMap<&str, f64>> = Vec::with_capacity(n);
        let mut norms: Vec<f64> = Vec::with_capacity(n);
        for sent in sentences {
            let mut vec_map = BTreeMap::new();
            let mut sq_sum = 0.0_f64;
            for (term, &tf) in &sent.term_freqs {
                let df = *doc_freq.get(term).unwrap_or(&1) as f64;
                let idf = ((n_f + 1.0) / (df + 0.5)).ln() + 1.0;
                let w = (tf as f64) * idf;
                sq_sum += w * w;
                vec_map.insert(term.as_str(), w);
            }
            tfidf_vecs.push(vec_map);
            norms.push(sq_sum.sqrt().max(1e-9));
        }

        // Build row-normalized cosine similarity adjacency matrix
        let mut adj = vec![0.0_f64; n * n];
        let mut row_sums = vec![0.0_f64; n];
        for i in 0..n {
            for j in (i + 1)..n {
                let mut dot = 0.0_f64;
                let (smaller, larger) = if tfidf_vecs[i].len() <= tfidf_vecs[j].len() {
                    (&tfidf_vecs[i], &tfidf_vecs[j])
                } else {
                    (&tfidf_vecs[j], &tfidf_vecs[i])
                };
                for (term, &w_a) in smaller {
                    if let Some(&w_b) = larger.get(term) {
                        dot += w_a * w_b;
                    }
                }
                let sim = (dot / (norms[i] * norms[j])).clamp(0.0, 1.0);
                if sim > 0.03 {
                    adj[i * n + j] = sim;
                    adj[j * n + i] = sim;
                    row_sums[i] += sim;
                    row_sums[j] += sim;
                }
            }
        }

        // Personalized prior normalization
        let prior_sum: f64 = sentences
            .iter()
            .map(|s| s.structural_prior)
            .sum::<f64>()
            .max(1e-9);
        let priors: Vec<f64> = sentences
            .iter()
            .map(|s| s.structural_prior / prior_sum)
            .collect();

        let mut scores = priors.clone();
        let mut next_scores = vec![0.0_f64; n];
        let d = self.damping_factor;

        for _ in 0..self.power_iterations {
            let mut dangling_mass = 0.0_f64;
            for i in 0..n {
                if row_sums[i] <= 1e-12 {
                    dangling_mass += scores[i];
                }
            }
            for i in 0..n {
                let mut inbound = 0.0_f64;
                for j in 0..n {
                    if row_sums[j] > 1e-12 {
                        inbound += (adj[j * n + i] / row_sums[j]) * scores[j];
                    }
                }
                next_scores[i] =
                    (1.0 - d) * priors[i] + d * (inbound + dangling_mass * priors[i]);
            }
            scores.copy_from_slice(&next_scores);
        }

        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by(|&a, &b| {
            scores[b]
                .total_cmp(&scores[a])
                .then_with(|| a.cmp(&b))
        });
        order
    }
}

/// Manages active and historical `SummaryNode`s inside the prompt's summary budget zone,
/// automatically running multi-level rollup compaction cascades when over budget.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HierarchicalSummaryBuffer {
    budget_tokens: usize,
    node_max_tokens: usize,
    rollup_fan_in: usize,
    nodes: BTreeMap<SummaryNodeId, SummaryNode>,
    active_ids_chronological: Vec<SummaryNodeId>,
}

impl HierarchicalSummaryBuffer {
    pub fn new(budget_tokens: usize, node_max_tokens: usize) -> Self {
        Self {
            budget_tokens: budget_tokens.max(64),
            node_max_tokens: node_max_tokens.max(32),
            rollup_fan_in: 3,
            nodes: BTreeMap::new(),
            active_ids_chronological: Vec::new(),
        }
    }

    pub fn budget_tokens(&self) -> usize {
        self.budget_tokens
    }

    pub fn active_tokens(&self) -> usize {
        self.active_ids_chronological
            .iter()
            .filter_map(|id| self.nodes.get(id))
            .map(|n| n.token_count)
            .sum()
    }

    pub fn total_nodes(&self) -> usize {
        self.nodes.len()
    }

    pub fn active_nodes(&self) -> Vec<&SummaryNode> {
        self.active_ids_chronological
            .iter()
            .filter_map(|id| self.nodes.get(id))
            .collect()
    }

    pub fn get_node(&self, id: &SummaryNodeId) -> Option<&SummaryNode> {
        self.nodes.get(id)
    }

    pub fn all_nodes(&self) -> Vec<&SummaryNode> {
        self.nodes.values().collect()
    }

    pub fn restore_node(&mut self, node: SummaryNode) {
        let is_active = node.active_in_buffer;
        let id = node.id.clone();
        self.nodes.insert(id.clone(), node);
        if is_active && !self.active_ids_chronological.contains(&id) {
            self.active_ids_chronological.push(id);
            self.sort_active_chronologically();
        }
    }

    fn sort_active_chronologically(&mut self) {
        self.active_ids_chronological.sort_by(|a, b| {
            let start_a = self
                .nodes
                .get(a)
                .and_then(|n| n.time_window.start_ms)
                .unwrap_or(0);
            let start_b = self
                .nodes
                .get(b)
                .and_then(|n| n.time_window.start_ms)
                .unwrap_or(0);
            start_a.cmp(&start_b).then_with(|| a.cmp(b))
        });
    }

    /// Creates a Level-0 `SummaryNode` over a batch of evicted pages and their constituent entries,
    /// then triggers a rollup compaction cascade if active summary tokens exceed `budget_tokens`.
    pub fn summarize_evicted_pages(
        &mut self,
        session_id: Option<SessionId>,
        source_page_ids: Vec<PageId>,
        entries: &[&RecallEntry],
        backend: &dyn SummarizerBackend,
    ) -> SummaryNode {
        let draft = backend.summarize_entries(entries, self.node_max_tokens);
        let min_ts = entries.iter().map(|e| e.timestamp_ms).min();
        let max_ts = entries.iter().map(|e| e.timestamp_ms).max();
        let source_entry_ids: Vec<RecallEntryId> = entries.iter().map(|e| e.id.clone()).collect();
        let token_count = TokenEstimator::estimate_tokens(&draft.summary_text);
        let digest = ContentDigest::compute_str(&draft.summary_text);
        let id = SummaryNodeId::generate();

        let node = SummaryNode {
            id: id.clone(),
            session_id,
            level: SummaryLevel::PAGE_CLUSTER,
            summary_text: draft.summary_text,
            token_count,
            extracted_keywords: draft.keywords,
            tool_outcomes: draft.tool_outcomes,
            source_page_ids,
            source_entry_ids,
            child_summary_ids: Vec::new(),
            superseded_by: None,
            active_in_buffer: true,
            time_window: TimeWindow {
                start_ms: min_ts,
                end_ms: max_ts,
            },
            content_digest: digest,
            created_at_ms: current_epoch_ms(),
        };

        self.nodes.insert(id.clone(), node.clone());
        self.active_ids_chronological.push(id);
        self.sort_active_chronologically();
        let _ = self.compact_if_over_budget(backend);
        node
    }

    /// Recursively rolls up the oldest active sibling summaries (`L0 -> L1 -> L2`) until
    /// `active_tokens() <= budget_tokens` or no further compaction group exists.
    pub fn compact_if_over_budget(
        &mut self,
        backend: &dyn SummarizerBackend,
    ) -> Vec<SummaryNodeId> {
        let mut created_rollups = Vec::new();
        let mut guard = 0usize;

        while self.active_tokens() > self.budget_tokens
            && self.active_ids_chronological.len() >= 2
            && guard < 16
        {
            guard += 1;
            let batch_len = self
                .rollup_fan_in
                .min(self.active_ids_chronological.len());
            let victim_ids: Vec<SummaryNodeId> =
                self.active_ids_chronological[..batch_len].to_vec();

            let mut max_child_level = 0u8;
            let mut source_pages = Vec::new();
            let mut source_entries = Vec::new();
            let mut min_start: Option<i64> = None;
            let mut max_end: Option<i64> = None;
            let mut common_session: Option<SessionId> = None;
            let mut first = true;

            let child_refs: Vec<&SummaryNode> = victim_ids
                .iter()
                .filter_map(|id| self.nodes.get(id))
                .collect();
            if child_refs.len() < 2 {
                break;
            }

            for child in &child_refs {
                max_child_level = max_child_level.max(child.level.0);
                for pid in &child.source_page_ids {
                    if !source_pages.contains(pid) {
                        source_pages.push(pid.clone());
                    }
                }
                for eid in &child.source_entry_ids {
                    if !source_entries.contains(eid) {
                        source_entries.push(eid.clone());
                    }
                }
                if let Some(s) = child.time_window.start_ms {
                    min_start = Some(min_start.map_or(s, |cur| cur.min(s)));
                }
                if let Some(e) = child.time_window.end_ms {
                    max_end = Some(max_end.map_or(e, |cur| cur.max(e)));
                }
                if first {
                    common_session = child.session_id.clone();
                    first = false;
                } else if common_session != child.session_id {
                    common_session = None;
                }
            }

            let draft = backend.rollup_summaries(&child_refs, self.node_max_tokens);
            let rollup_id = SummaryNodeId::generate();
            let next_level = SummaryLevel((max_child_level + 1).min(SummaryLevel::MACRO_ARCHIVE.0));
            let token_count = TokenEstimator::estimate_tokens(&draft.summary_text);
            let digest = ContentDigest::compute_str(&draft.summary_text);

            let rollup_node = SummaryNode {
                id: rollup_id.clone(),
                session_id: common_session,
                level: next_level,
                summary_text: draft.summary_text,
                token_count,
                extracted_keywords: draft.keywords,
                tool_outcomes: draft.tool_outcomes,
                source_page_ids: source_pages,
                source_entry_ids: source_entries,
                child_summary_ids: victim_ids.clone(),
                superseded_by: None,
                active_in_buffer: true,
                time_window: TimeWindow {
                    start_ms: min_start,
                    end_ms: max_end,
                },
                content_digest: digest,
                created_at_ms: current_epoch_ms(),
            };

            for vid in &victim_ids {
                if let Some(child_mut) = self.nodes.get_mut(vid) {
                    child_mut.active_in_buffer = false;
                    child_mut.superseded_by = Some(rollup_id.clone());
                }
            }
            self.active_ids_chronological
                .retain(|id| !victim_ids.contains(id));
            self.nodes.insert(rollup_id.clone(), rollup_node);
            self.active_ids_chronological.insert(0, rollup_id.clone());
            self.sort_active_chronologically();
            created_rollups.push(rollup_id);
        }

        created_rollups
    }

    /// Resolves all leaf `PageId`s and `RecallEntryId`s summarized directly or transitively by `summary_id`,
    /// enabling `expand_summary` page-in drilldown.
    pub fn resolve_provenance_leaves(
        &self,
        summary_id: &SummaryNodeId,
    ) -> Result<(Vec<PageId>, Vec<RecallEntryId>), CognitiveMemoryError> {
        let root = self
            .nodes
            .get(summary_id)
            .ok_or_else(|| CognitiveMemoryError::SummaryNotFound(summary_id.0.clone()))?;
        Ok((
            root.source_page_ids.clone(),
            root.source_entry_ids.clone(),
        ))
    }

    /// Renders active hierarchical summaries as an XML/Markdown context block with drilldown IDs.
    pub fn compile_summary_prompt(&self) -> String {
        if self.active_ids_chronological.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        use std::fmt::Write as _;
        let _ = writeln!(
            &mut out,
            "<episodic_memory_summaries tokens=\"{}/{}\" count=\"{}\">",
            self.active_tokens(),
            self.budget_tokens,
            self.active_ids_chronological.len()
        );
        for id in &self.active_ids_chronological {
            if let Some(node) = self.nodes.get(id) {
                let start_iso = node
                    .time_window
                    .start_ms
                    .map(format_epoch_ms_iso)
                    .unwrap_or_else(|| "unknown".to_owned());
                let end_iso = node
                    .time_window
                    .end_ms
                    .map(format_epoch_ms_iso)
                    .unwrap_or_else(|| "unknown".to_owned());
                let _ = writeln!(
                    &mut out,
                    "  <summary id=\"{}\" level=\"L{}\" window=\"{}..{}\" source_pages=\"{}\" source_entries=\"{}\">",
                    node.id,
                    node.level.0,
                    start_iso,
                    end_iso,
                    node.source_page_ids.len(),
                    node.source_entry_ids.len()
                );
                if !node.extracted_keywords.is_empty() {
                    let _ = writeln!(
                        &mut out,
                        "    <keywords>{}</keywords>",
                        node.extracted_keywords.join(", ")
                    );
                }
                let _ = writeln!(&mut out, "    {}", node.summary_text);
                let _ = writeln!(&mut out, "  </summary>");
            }
        }
        let _ = write!(&mut out, "</episodic_memory_summaries>");
        out
    }
}

fn split_multilingual_sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch == '\n' {
            if !current.trim().is_empty() {
                out.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
            continue;
        }
        current.push(ch);
        if matches!(ch, '.' | '!' | '?' | '。' | '！' | '？' | '；')
            && current.chars().count() >= 10
        {
            out.push(std::mem::take(&mut current));
        }
    }
    if !current.trim().is_empty() {
        out.push(current);
    }
    out
}

fn compute_sentence_prior(role: RecallRole, sentence: &str, entry_importance: f64) -> f64 {
    let mut prior = 0.5 + 0.5 * entry_importance;
    match role {
        RecallRole::User | RecallRole::System => prior += 0.25,
        RecallRole::Assistant => prior += 0.15,
        RecallRole::ToolReturn | RecallRole::SummaryStub => prior += 0.20,
        RecallRole::ToolCall => prior += 0.10,
        RecallRole::Heartbeat => prior -= 0.15,
    }
    let lower = sentence.to_lowercase();
    for signal in [
        "decided",
        "must",
        "prefer",
        "important",
        "error",
        "fixed",
        "configured",
        "deadline",
        "关键",
        "决定",
        "偏好",
        "必须",
        "修复",
    ] {
        if lower.contains(signal) {
            prior += 0.20;
            break;
        }
    }
    if sentence.chars().any(|c| c.is_ascii_digit()) {
        prior += 0.08;
    }
    prior.max(0.1)
}

fn top_keywords(
    global_tf: &BTreeMap<String, usize>,
    doc_freq: &BTreeMap<String, usize>,
    n_sents: usize,
    limit: usize,
) -> Vec<String> {
    let n_f = n_sents.max(1) as f64;
    let mut scored: Vec<(&String, f64)> = global_tf
        .iter()
        .map(|(term, &tf)| {
            let df = *doc_freq.get(term).unwrap_or(&1) as f64;
            let idf = ((n_f + 1.0) / (df + 0.5)).ln() + 1.0;
            (term, (tf as f64) * idf)
        })
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    scored
        .into_iter()
        .take(limit)
        .map(|(t, _)| t.clone())
        .collect()
}

fn assemble_budgeted_summary(
    sentences: &[CandidateSentence],
    ranked_indices: &[usize],
    tool_outcomes: &[String],
    max_tokens: usize,
) -> String {
    let tool_prefix = if !tool_outcomes.is_empty() {
        format!("[Tools: {}] ", tool_outcomes.join(", "))
    } else {
        String::new()
    };
    let prefix_tokens = TokenEstimator::estimate_tokens(&tool_prefix);
    let remaining_budget = max_tokens.saturating_sub(prefix_tokens).max(16);

    let mut chosen_set = BTreeSet::new();
    let mut used_tokens = 0usize;

    for &idx in ranked_indices {
        let sent = &sentences[idx];
        let formatted = if sent.role_tag == "rollup" {
            sent.text.clone()
        } else {
            format!("{}: {}", sent.role_tag, sent.text)
        };
        let t_cost = TokenEstimator::estimate_tokens(&formatted).saturating_add(1);
        if used_tokens + t_cost <= remaining_budget || chosen_set.is_empty() {
            chosen_set.insert(idx);
            used_tokens += t_cost;
            if used_tokens >= remaining_budget {
                break;
            }
        }
    }

    // Re-emit chosen sentences in original chronological order
    let mut parts = Vec::with_capacity(chosen_set.len());
    for idx in chosen_set {
        let sent = &sentences[idx];
        let _ = sent.chronological_idx;
        if sent.role_tag == "rollup" {
            parts.push(sent.text.clone());
        } else {
            parts.push(format!("{}: {}", sent.role_tag, sent.text));
        }
    }

    let combined = format!("{}{}", tool_prefix, parts.join(" | "));
    TokenEstimator::truncate_to_token_budget(&combined, max_tokens)
}

fn is_common_stopword(word: &str) -> bool {
    matches!(
        word,
        "the"
            | "and"
            | "for"
            | "that"
            | "this"
            | "with"
            | "from"
            | "are"
            | "was"
            | "were"
            | "have"
            | "has"
            | "had"
            | "not"
            | "but"
            | "you"
            | "your"
            | "can"
            | "will"
            | "into"
            | "的"
            | "了"
            | "是"
            | "在"
            | "和"
            | "我们"
            | "一个"
    )
}
