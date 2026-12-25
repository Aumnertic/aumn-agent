//! Hierarchical Research Question Tree Decomposer & Epistemic Roll-Up Graph.
//!
//! Decomposes complex, multi-faceted research prompts into a structured tree of
//! atomic sub-questions with explicit epistemic intents, facet perspectives,
//! bottom-up confidence roll-ups, and dynamic gap/contradiction child spawning.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{
    KnowledgeOpsError, KnowledgeOpsResult, deterministic_digest_hex, jaccard_token_similarity,
    tokenize_content_terms,
};

pub type QuestionNodeId = String;

/// Epistemic intent classifying what kind of evidence answers a sub-question.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum QuestionIntent {
    /// Core taxonomy, scope, architecture, or baseline definition.
    Definitional,
    /// Quantitative metrics, benchmarks, pricing, throughput, or rates.
    Quantitative,
    /// Side-by-side trade-off or entity comparison across shared axes.
    Comparative,
    /// Mechanism, root cause, or driver-outcome relationship.
    Causal,
    /// Historical evolution, timeline, recency update, or forecast horizon.
    Temporal,
    /// Failure modes, security/operational risks, caveats, and edge cases.
    RiskVerification,
    /// Falsification check probing counter-evidence or competing hypotheses.
    CounterEvidence,
    /// Practical deployment, operational constraints, or implementation steps.
    Implementation,
}

impl QuestionIntent {
    pub fn base_importance_weight(self) -> f64 {
        match self {
            Self::Definitional => 0.90,
            Self::Quantitative => 1.00,
            Self::Comparative => 0.95,
            Self::Causal => 0.92,
            Self::Temporal => 0.82,
            Self::RiskVerification => 0.88,
            Self::CounterEvidence => 0.94,
            Self::Implementation => 0.80,
        }
    }

    pub fn requires_multi_source_corroboration(self) -> bool {
        matches!(
            self,
            Self::Quantitative | Self::Comparative | Self::Causal | Self::CounterEvidence
        )
    }
}

/// Lifecycle state of a question node in the iterative research tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuestionStatus {
    Pending,
    Active,
    PartiallyAnswered,
    Answered,
    Disputed,
    Pruned,
}

impl QuestionStatus {
    pub fn is_open_for_exploration(self) -> bool {
        matches!(
            self,
            Self::Pending | Self::Active | Self::PartiallyAnswered | Self::Disputed
        )
    }
}

/// Origin reason explaining why a node was added to the tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DecompositionOrigin {
    RootPrompt,
    InitialFacetBreadth { facet: String },
    EntityComparisonAxis { entity_a: String, entity_b: String },
    DepthFollowUp { trigger_claim_id: String },
    ContradictionAdjudication { conflict_id: String },
    SingleSourceTriangulation { source_domain: String },
}

/// Single node in the hierarchical research question tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionNode {
    pub id: QuestionNodeId,
    pub parent_id: Option<QuestionNodeId>,
    pub children_ids: Vec<QuestionNodeId>,
    pub depth: usize,
    pub prompt: String,
    pub intent: QuestionIntent,
    pub status: QuestionStatus,
    pub origin: DecompositionOrigin,
    /// Relative priority weight in `(0.0, 2.0]`.
    pub importance_weight: f64,
    /// Posterior answer confidence in `[0.0, 1.0]`.
    pub confidence: f64,
    /// Epistemic uncertainty (Shannon entropy proxy in `[0.0, 1.0]`).
    pub epistemic_uncertainty: f64,
    /// Number of retrieval rounds spent targeting this node.
    pub visits: usize,
    /// Distinct independent root domains supporting claims attached to this node.
    pub corroborating_domains: BTreeSet<String>,
    /// Attached claim identifiers extracted for this node.
    pub claim_ids: Vec<String>,
    /// Active unresolved contradiction count affecting this node.
    pub unresolved_contradictions: usize,
    /// Extracted focus entities / keywords guiding query generation.
    pub focus_terms: Vec<String>,
}

impl QuestionNode {
    pub fn marginal_gap_score(&self, target_confidence: f64) -> f64 {
        if matches!(self.status, QuestionStatus::Answered | QuestionStatus::Pruned) {
            return 0.0;
        }
        let conf_deficit = (target_confidence - self.confidence).max(0.0);
        let domain_deficit = if self.intent.requires_multi_source_corroboration()
            && self.corroborating_domains.len() < 2
        {
            0.25
        } else {
            0.0
        };
        let conflict_boost = (self.unresolved_contradictions as f64 * 0.22).min(0.60);
        (conf_deficit + domain_deficit + conflict_boost) * self.importance_weight
    }
}

/// Tunable configuration governing question tree decomposition and depth limits.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecomposerConfig {
    pub max_depth: usize,
    pub max_initial_breadth: usize,
    pub max_total_nodes: usize,
    pub duplicate_similarity_threshold: f64,
    pub answer_confidence_threshold: f64,
    pub min_corroborating_domains: usize,
    pub always_include_counter_evidence_branch: bool,
}

impl Default for DecomposerConfig {
    fn default() -> Self {
        Self {
            max_depth: 4,
            max_initial_breadth: 6,
            max_total_nodes: 48,
            duplicate_similarity_threshold: 0.72,
            answer_confidence_threshold: 0.78,
            min_corroborating_domains: 2,
            always_include_counter_evidence_branch: true,
        }
    }
}

/// Extracted structural signals from a raw user research objective.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PromptAnalysis {
    pub normalized_objective: String,
    pub named_entities: Vec<String>,
    pub explicit_subclauses: Vec<String>,
    pub temporal_anchors: Vec<String>,
    pub is_comparative: bool,
    pub asks_for_quantification: bool,
    pub asks_for_causal_mechanism: bool,
    pub asks_for_implementation: bool,
}

/// Hierarchical Research Question Tree managing decomposition and bottom-up roll-up.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionTree {
    pub root_id: QuestionNodeId,
    pub config: DecomposerConfig,
    pub analysis: PromptAnalysis,
    nodes: BTreeMap<QuestionNodeId, QuestionNode>,
    insertion_order: Vec<QuestionNodeId>,
}

impl QuestionTree {
    /// Decomposes a root research objective into an initial multi-facet question tree.
    pub fn decompose(root_prompt: &str, config: DecomposerConfig) -> KnowledgeOpsResult<Self> {
        let trimmed = root_prompt.trim();
        if trimmed.is_empty() {
            return Err(KnowledgeOpsError::InvalidConfig {
                field: "root_prompt",
                reason: "research prompt must not be empty".to_string(),
            });
        }
        if config.max_depth == 0 || config.max_total_nodes < 2 {
            return Err(KnowledgeOpsError::InvalidConfig {
                field: "max_depth / max_total_nodes",
                reason: "max_depth >= 1 and max_total_nodes >= 2 required".to_string(),
            });
        }

        let analysis = analyze_research_prompt(trimmed);
        let root_id = format!("q-root-{}", deterministic_digest_hex(trimmed, 8));
        let root_intent = infer_primary_intent(&analysis);
        let root_node = QuestionNode {
            id: root_id.clone(),
            parent_id: None,
            children_ids: Vec::new(),
            depth: 0,
            prompt: trimmed.to_string(),
            intent: root_intent,
            status: QuestionStatus::Active,
            origin: DecompositionOrigin::RootPrompt,
            importance_weight: 1.25,
            confidence: 0.0,
            epistemic_uncertainty: 1.0,
            visits: 0,
            corroborating_domains: BTreeSet::new(),
            claim_ids: Vec::new(),
            unresolved_contradictions: 0,
            focus_terms: extract_top_focus_terms(trimmed, 8),
        };

        let mut nodes = BTreeMap::new();
        nodes.insert(root_id.clone(), root_node);
        let mut tree = Self {
            root_id: root_id.clone(),
            config,
            analysis: analysis.clone(),
            nodes,
            insertion_order: vec![root_id.clone()],
        };

        let facet_specs = synthesize_initial_facets(trimmed, &analysis, &tree.config);
        for (prompt, intent, origin, weight) in facet_specs {
            if tree.nodes.len() - 1 >= tree.config.max_initial_breadth {
                break;
            }
            let _ = tree.spawn_child(&root_id, &prompt, intent, origin, weight);
        }

        Ok(tree)
    }

    pub fn get(&self, id: &str) -> Option<&QuestionNode> {
        self.nodes.get(id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut QuestionNode> {
        self.nodes.get_mut(id)
    }

    pub fn root(&self) -> &QuestionNode {
        &self.nodes[&self.root_id]
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn ordered_nodes(&self) -> Vec<&QuestionNode> {
        self.insertion_order
            .iter()
            .filter_map(|id| self.nodes.get(id))
            .collect()
    }

    pub fn open_frontier_nodes(&self) -> Vec<&QuestionNode> {
        self.ordered_nodes()
            .into_iter()
            .filter(|n| n.id != self.root_id && n.status.is_open_for_exploration())
            .collect()
    }

    /// Spawns a deduplicated child sub-question beneath `parent_id` if depth and node caps allow.
    pub fn spawn_child(
        &mut self,
        parent_id: &str,
        prompt: &str,
        intent: QuestionIntent,
        origin: DecompositionOrigin,
        importance_weight: f64,
    ) -> KnowledgeOpsResult<Option<QuestionNodeId>> {
        if self.nodes.len() >= self.config.max_total_nodes {
            return Ok(None);
        }
        let clean = prompt.trim();
        if clean.is_empty() {
            return Ok(None);
        }

        let parent_depth = self
            .nodes
            .get(parent_id)
            .ok_or_else(|| KnowledgeOpsError::NotFound {
                kind: "QuestionNode",
                id: parent_id.to_string(),
            })?
            .depth;

        let child_depth = parent_depth + 1;
        if child_depth > self.config.max_depth {
            return Ok(None);
        }

        for existing in self.nodes.values() {
            let sim = jaccard_token_similarity(&existing.prompt, clean);
            if sim >= self.config.duplicate_similarity_threshold && existing.intent == intent {
                return Ok(None);
            }
        }

        let child_id = format!(
            "q-d{}-{}",
            child_depth,
            deterministic_digest_hex(&format!("{parent_id}:{intent:?}:{clean}"), 8)
        );
        if self.nodes.contains_key(&child_id) {
            return Ok(None);
        }

        let weight = importance_weight.clamp(0.15, 2.0);
        let child = QuestionNode {
            id: child_id.clone(),
            parent_id: Some(parent_id.to_string()),
            children_ids: Vec::new(),
            depth: child_depth,
            prompt: clean.to_string(),
            intent,
            status: QuestionStatus::Pending,
            origin,
            importance_weight: weight,
            confidence: 0.0,
            epistemic_uncertainty: 1.0,
            visits: 0,
            corroborating_domains: BTreeSet::new(),
            claim_ids: Vec::new(),
            unresolved_contradictions: 0,
            focus_terms: extract_top_focus_terms(clean, 6),
        };

        self.nodes.insert(child_id.clone(), child);
        self.insertion_order.push(child_id.clone());
        if let Some(parent) = self.nodes.get_mut(parent_id) {
            parent.children_ids.push(child_id.clone());
        }
        Ok(Some(child_id))
    }

    /// Records new evidence support on `node_id` and updates local node epistemic metrics.
    pub fn record_node_evidence(
        &mut self,
        node_id: &str,
        claim_ids: &[String],
        domains: &[String],
        local_posterior_confidence: f64,
        unresolved_contradictions: usize,
    ) -> KnowledgeOpsResult<()> {
        let answer_thresh = self.config.answer_confidence_threshold;
        let min_domains = self.config.min_corroborating_domains;

        let node = self
            .nodes
            .get_mut(node_id)
            .ok_or_else(|| KnowledgeOpsError::NotFound {
                kind: "QuestionNode",
                id: node_id.to_string(),
            })?;

        node.visits += 1;
        for cid in claim_ids {
            if !node.claim_ids.contains(cid) {
                node.claim_ids.push(cid.clone());
            }
        }
        for dom in domains {
            if !dom.is_empty() {
                node.corroborating_domains.insert(dom.clone());
            }
        }

        node.confidence = local_posterior_confidence.clamp(0.0, 1.0);
        node.unresolved_contradictions = unresolved_contradictions;
        node.epistemic_uncertainty = binary_entropy_normalized(node.confidence)
            .max(if unresolved_contradictions > 0 { 0.65 } else { 0.0 });

        let enough_domains = !node.intent.requires_multi_source_corroboration()
            || node.corroborating_domains.len() >= min_domains;

        node.status = if unresolved_contradictions > 0 {
            QuestionStatus::Disputed
        } else if node.confidence >= answer_thresh && enough_domains {
            QuestionStatus::Answered
        } else if !node.claim_ids.is_empty() {
            QuestionStatus::PartiallyAnswered
        } else {
            QuestionStatus::Active
        };

        self.rollup_confidence_bottom_up();
        Ok(())
    }

    /// Propagates leaf/child confidences, domain coverage, and conflict counts up to the root.
    pub fn rollup_confidence_bottom_up(&mut self) {
        let mut by_depth: Vec<(usize, QuestionNodeId)> = self
            .nodes
            .values()
            .map(|n| (n.depth, n.id.clone()))
            .collect();
        by_depth.sort_by(|a, b| b.0.cmp(&a.0));

        let answer_thresh = self.config.answer_confidence_threshold;

        for (_, node_id) in by_depth {
            let children_ids = match self.nodes.get(&node_id) {
                Some(n) if !n.children_ids.is_empty() => n.children_ids.clone(),
                _ => continue,
            };

            let mut weighted_conf_sum = 0.0;
            let mut weight_sum = 0.0;
            let mut min_child_conf: f64 = 1.0;
            let mut total_conflicts = 0usize;
            let mut union_domains = BTreeSet::new();
            let mut all_answered = true;
            let mut any_evidence = false;

            for cid in &children_ids {
                if let Some(child) = self.nodes.get(cid) {
                    if child.status == QuestionStatus::Pruned {
                        continue;
                    }
                    weighted_conf_sum += child.confidence * child.importance_weight;
                    weight_sum += child.importance_weight;
                    min_child_conf = min_child_conf.min(child.confidence);
                    total_conflicts += child.unresolved_contradictions;
                    for d in &child.corroborating_domains {
                        union_domains.insert(d.clone());
                    }
                    if child.status != QuestionStatus::Answered {
                        all_answered = false;
                    }
                    if !child.claim_ids.is_empty() || child.confidence > 0.0 {
                        any_evidence = true;
                    }
                }
            }

            if let Some(parent) = self.nodes.get_mut(&node_id) {
                if weight_sum > 0.0 {
                    let weighted_mean = weighted_conf_sum / weight_sum;
                    // Blend weighted arithmetic mean with weakest-link penalty so glaring blind spots suppress overconfidence.
                    let blended = 0.75 * weighted_mean + 0.25 * min_child_conf;
                    parent.confidence = if parent.claim_ids.is_empty() {
                        blended
                    } else {
                        0.65 * blended + 0.35 * parent.confidence
                    }
                    .clamp(0.0, 1.0);
                }
                for d in union_domains {
                    parent.corroborating_domains.insert(d);
                }
                parent.unresolved_contradictions = total_conflicts;
                parent.epistemic_uncertainty = binary_entropy_normalized(parent.confidence)
                    .max(if total_conflicts > 0 { 0.60 } else { 0.0 });
                parent.status = if total_conflicts > 0 {
                    QuestionStatus::Disputed
                } else if all_answered && parent.confidence >= answer_thresh {
                    QuestionStatus::Answered
                } else if any_evidence {
                    QuestionStatus::PartiallyAnswered
                } else {
                    QuestionStatus::Active
                };
            }
        }
    }

    /// Computes aggregate completion ratio across non-root, non-pruned sub-questions.
    pub fn subquestion_completion_ratio(&self) -> f64 {
        let relevant: Vec<&QuestionNode> = self
            .nodes
            .values()
            .filter(|n| n.id != self.root_id && n.status != QuestionStatus::Pruned)
            .collect();
        if relevant.is_empty() {
            return self.root().confidence;
        }
        let answered = relevant
            .iter()
            .filter(|n| n.status == QuestionStatus::Answered)
            .count() as f64;
        answered / (relevant.len() as f64)
    }

    /// Lists unanswered or under-corroborated nodes sorted by marginal gap score descending.
    pub fn prioritized_knowledge_gaps(&self) -> Vec<&QuestionNode> {
        let target = self.config.answer_confidence_threshold;
        let mut gaps: Vec<&QuestionNode> = self
            .open_frontier_nodes()
            .into_iter()
            .filter(|n| n.marginal_gap_score(target) > 0.05)
            .collect();
        gaps.sort_by(|a, b| {
            b.marginal_gap_score(target)
                .partial_cmp(&a.marginal_gap_score(target))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        gaps
    }
}

/// Normalized binary Shannon entropy `H(p) / ln(2)` in `[0.0, 1.0]`, peaking at `p = 0.5`.
/// Note: for `p < 0.5`, epistemic ignorance remains high, so we keep uncertainty monotonic below `0.35`.
pub fn binary_entropy_normalized(p: f64) -> f64 {
    let clamped = p.clamp(0.0, 1.0);
    if clamped <= 0.35 {
        return 1.0 - 0.40 * (clamped / 0.35);
    }
    if clamped >= 0.999_999 {
        return 0.0;
    }
    let q = 1.0 - clamped;
    let h = -(clamped * clamped.ln() + q * q.ln()) / std::f64::consts::LN_2;
    h.clamp(0.0, 1.0)
}

/// Analyzes structural cues, named entities, temporal anchors, and sub-clauses in a research prompt.
pub fn analyze_research_prompt(prompt: &str) -> PromptAnalysis {
    let lower = prompt.to_lowercase();
    let is_comparative = [" vs ", " versus ", "compare", "comparison", "difference between", "trade-off", "tradeoff"]
        .iter()
        .any(|kw| lower.contains(kw));
    let asks_for_quantification = [
        "how much",
        "how many",
        "benchmark",
        "latency",
        "throughput",
        "cost",
        "market share",
        "rate",
        "percentage",
        "metric",
        "performance",
    ]
    .iter()
    .any(|kw| lower.contains(kw));
    let asks_for_causal_mechanism = ["why", "cause", "impact", "effect", "driver", "mechanism", "lead to"]
        .iter()
        .any(|kw| lower.contains(kw));
    let asks_for_implementation = [
        "how to",
        "deploy",
        "implement",
        "architecture",
        "migration",
        "production",
        "best practice",
    ]
    .iter()
    .any(|kw| lower.contains(kw));

    // Extract capitalized multi-token or technical entities (e.g. PostgreSQL, FSRS-5, Raft, etc.)
    let mut named_entities = Vec::new();
    for raw_word in prompt.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '?' | ':')) {
        let trimmed = raw_word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_');
        if trimmed.chars().count() < 2 {
            continue;
        }
        let has_upper_after_first = trimmed.chars().skip(1).any(|c| c.is_uppercase());
        let starts_upper = trimmed.chars().next().is_some_and(|c| c.is_uppercase());
        let has_digit = trimmed.chars().any(|c| c.is_ascii_digit());
        if (has_upper_after_first || (starts_upper && !is_sentence_starter_stopword(trimmed)) || (starts_upper && has_digit))
            && !named_entities.iter().any(|e: &String| e.eq_ignore_ascii_case(trimmed))
        {
            named_entities.push(trimmed.to_string());
        }
    }

    // Extract explicit 4-digit year anchors (1990..=2039)
    let mut temporal_anchors = Vec::new();
    for token in prompt.split(|c: char| !c.is_ascii_digit()) {
        if token.len() == 4
            && let Ok(yr) = token.parse::<u16>()
            && (1990..=2039).contains(&yr)
            && !temporal_anchors.contains(&token.to_string())
        {
            temporal_anchors.push(token.to_string());
        }
    }

    // Extract explicit subclauses separated by `?`, `;`, or ` and `
    let mut explicit_subclauses = Vec::new();
    for part in prompt.split(['?', ';']) {
        let p = part.trim();
        if p.split_whitespace().count() >= 4 {
            explicit_subclauses.push(p.to_string());
        }
    }

    PromptAnalysis {
        normalized_objective: prompt.split_whitespace().collect::<Vec<_>>().join(" "),
        named_entities,
        explicit_subclauses,
        temporal_anchors,
        is_comparative,
        asks_for_quantification,
        asks_for_causal_mechanism,
        asks_for_implementation,
    }
}

fn is_sentence_starter_stopword(word: &str) -> bool {
    matches!(
        word.to_lowercase().as_str(),
        "what"
            | "why"
            | "how"
            | "when"
            | "where"
            | "which"
            | "who"
            | "compare"
            | "analyze"
            | "evaluate"
            | "explain"
            | "investigate"
            | "research"
            | "assess"
            | "the"
            | "in"
            | "on"
            | "for"
            | "across"
    )
}

fn infer_primary_intent(analysis: &PromptAnalysis) -> QuestionIntent {
    if analysis.is_comparative {
        QuestionIntent::Comparative
    } else if analysis.asks_for_quantification {
        QuestionIntent::Quantitative
    } else if analysis.asks_for_causal_mechanism {
        QuestionIntent::Causal
    } else if analysis.asks_for_implementation {
        QuestionIntent::Implementation
    } else {
        QuestionIntent::Definitional
    }
}

fn extract_top_focus_terms(text: &str, limit: usize) -> Vec<String> {
    let mut seen = Vec::new();
    for tok in tokenize_content_terms(text) {
        if !seen.contains(&tok) {
            seen.push(tok);
            if seen.len() >= limit {
                break;
            }
        }
    }
    seen
}

fn synthesize_initial_facets(
    root_prompt: &str,
    analysis: &PromptAnalysis,
    config: &DecomposerConfig,
) -> Vec<(String, QuestionIntent, DecompositionOrigin, f64)> {
    let subject = if analysis.named_entities.is_empty() {
        extract_top_focus_terms(root_prompt, 4).join(" ")
    } else {
        analysis
            .named_entities
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(" / ")
    };

    let mut facets = Vec::new();

    // 1. Baseline definitional & architectural mechanics
    facets.push((
        format!("What are the core architectural mechanisms, scope, and baseline definitions of {subject}?"),
        QuestionIntent::Definitional,
        DecompositionOrigin::InitialFacetBreadth {
            facet: "architecture_and_scope".to_string(),
        },
        QuestionIntent::Definitional.base_importance_weight(),
    ));

    // 2. Quantitative benchmarks & empirical measurements
    facets.push((
        format!("What empirical quantitative metrics, benchmarks, costs, or performance bounds are reported for {subject}?"),
        QuestionIntent::Quantitative,
        DecompositionOrigin::InitialFacetBreadth {
            facet: "quantitative_evidence".to_string(),
        },
        if analysis.asks_for_quantification { 1.15 } else { 0.95 },
    ));

    // 3. Entity comparison branch if comparative or >= 2 named entities
    if analysis.is_comparative || analysis.named_entities.len() >= 2 {
        let (ent_a, ent_b) = if analysis.named_entities.len() >= 2 {
            (
                analysis.named_entities[0].clone(),
                analysis.named_entities[1].clone(),
            )
        } else {
            (subject.clone(), "alternative approaches".to_string())
        };
        facets.push((
            format!("How do {ent_a} and {ent_b} compare across performance, reliability, operational complexity, and cost?"),
            QuestionIntent::Comparative,
            DecompositionOrigin::EntityComparisonAxis {
                entity_a: ent_a,
                entity_b: ent_b,
            },
            1.10,
        ));
    }

    // 4. Causal drivers or temporal trajectory
    if analysis.asks_for_causal_mechanism {
        facets.push((
            format!("What are the primary causal drivers and underlying mechanisms explaining outcomes in {subject}?"),
            QuestionIntent::Causal,
            DecompositionOrigin::InitialFacetBreadth {
                facet: "causal_drivers".to_string(),
            },
            1.05,
        ));
    } else {
        let horizon = if analysis.temporal_anchors.is_empty() {
            "recent developments".to_string()
        } else {
            analysis.temporal_anchors.join("-")
        };
        facets.push((
            format!("How has {subject} evolved over {horizon}, and what recent updates supersede older assumptions?"),
            QuestionIntent::Temporal,
            DecompositionOrigin::InitialFacetBreadth {
                facet: "temporal_evolution".to_string(),
            },
            QuestionIntent::Temporal.base_importance_weight(),
        ));
    }

    // 5. Risks, failure modes, and operational constraints
    facets.push((
        format!("What are the documented failure modes, edge-case limitations, and operational risks of {subject}?"),
        QuestionIntent::RiskVerification,
        DecompositionOrigin::InitialFacetBreadth {
            facet: "risks_and_limitations".to_string(),
        },
        QuestionIntent::RiskVerification.base_importance_weight(),
    ));

    // 6. Explicit falsification / counter-evidence probe to prevent confirmation bias
    if config.always_include_counter_evidence_branch {
        facets.push((
            format!("What counter-evidence, critical evaluations, or conflicting empirical findings challenge claims about {subject}?"),
            QuestionIntent::CounterEvidence,
            DecompositionOrigin::InitialFacetBreadth {
                facet: "counter_evidence_falsification".to_string(),
            },
            QuestionIntent::CounterEvidence.base_importance_weight(),
        ));
    }

    // 7. Explicit subclauses if multiple questions were asked in one prompt
    if analysis.explicit_subclauses.len() > 1 {
        for sub in analysis.explicit_subclauses.iter().take(2) {
            facets.push((
                sub.clone(),
                QuestionIntent::Implementation,
                DecompositionOrigin::InitialFacetBreadth {
                    facet: "explicit_subclause".to_string(),
                },
                0.92,
            ));
        }
    }

    facets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decomposes_comparative_prompt_and_rolls_up_confidence() {
        let cfg = DecomposerConfig::default();
        let mut tree = QuestionTree::decompose(
            "Compare Raft vs Paxos consensus latency and failure recovery in 2025 geo-distributed clusters",
            cfg,
        )
        .expect("valid decomposition");

        assert!(tree.analysis.is_comparative);
        assert!(tree.analysis.asks_for_quantification);
        assert!(tree.analysis.named_entities.iter().any(|e| e == "Raft"));
        assert!(tree.analysis.named_entities.iter().any(|e| e == "Paxos"));
        assert!(tree.len() >= 5);

        let frontier: Vec<String> = tree
            .open_frontier_nodes()
            .into_iter()
            .map(|n| n.id.clone())
            .collect();
        for nid in &frontier {
            tree.record_node_evidence(
                nid,
                &[format!("claim-{nid}")],
                &["acm.org".to_string(), "usenix.org".to_string()],
                0.86,
                0,
            )
            .expect("evidence update");
        }

        assert_eq!(tree.root().status, QuestionStatus::Answered);
        assert!(tree.root().confidence >= 0.80);
        assert!((tree.subquestion_completion_ratio() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn deduplicates_near_identical_child_questions() {
        let mut tree = QuestionTree::decompose(
            "Evaluate SQLite WAL concurrency limits",
            DecomposerConfig::default(),
        )
        .expect("tree");
        let root_id = tree.root_id.clone();

        let first = tree
            .spawn_child(
                &root_id,
                "What write throughput bottleneck occurs in SQLite WAL checkpointing?",
                QuestionIntent::Quantitative,
                DecompositionOrigin::DepthFollowUp {
                    trigger_claim_id: "c1".into(),
                },
                1.0,
            )
            .expect("spawn 1");
        assert!(first.is_some());

        let dup = tree
            .spawn_child(
                &root_id,
                "What write throughput bottlenecks occur in SQLite WAL checkpointing?",
                QuestionIntent::Quantitative,
                DecompositionOrigin::DepthFollowUp {
                    trigger_claim_id: "c2".into(),
                },
                1.0,
            )
            .expect("spawn dup");
        assert!(dup.is_none());
    }
}
