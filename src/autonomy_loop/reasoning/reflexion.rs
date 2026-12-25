use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::contracts::ConditionExpr;
use crate::autonomy_loop::reasoning::error_signature::{
    ErrorCategory, ErrorSignature, ErrorSignatureExtractor,
};
use crate::autonomy_loop::reasoning::evaluators::HeuristicValueEvaluator;

/// Structured verbal-reinforcement failure reflection lesson (Shinn et al., Reflexion).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReflexionLesson {
    pub lesson_id: String,
    pub signature: ErrorSignature,
    pub failed_operator: String,
    pub task_context: String,
    pub what_failed: String,
    pub inferred_root_cause: String,
    pub corrective_directive: String,
    pub avoided_antipattern_tag: Option<String>,
    pub preventive_guard: Option<ConditionExpr>,
    pub occurrence_count: u32,
    pub verified_helped_count: u32,
    pub utility_score: f64,
    pub first_seen_ms: u64,
    pub last_seen_ms: u64,
}

impl ReflexionLesson {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        lesson_id: impl Into<String>,
        signature: ErrorSignature,
        failed_operator: impl Into<String>,
        task_context: impl Into<String>,
        what_failed: impl Into<String>,
        inferred_root_cause: impl Into<String>,
        corrective_directive: impl Into<String>,
        now_ms: u64,
    ) -> Self {
        Self {
            lesson_id: lesson_id.into(),
            signature,
            failed_operator: failed_operator.into(),
            task_context: task_context.into(),
            what_failed: what_failed.into(),
            inferred_root_cause: inferred_root_cause.into(),
            corrective_directive: corrective_directive.into(),
            avoided_antipattern_tag: None,
            preventive_guard: None,
            occurrence_count: 1,
            verified_helped_count: 0,
            utility_score: 0.60,
            first_seen_ms: now_ms,
            last_seen_ms: now_ms,
        }
    }

    pub fn with_avoided_tag(mut self, tag: impl Into<String>) -> Self {
        self.avoided_antipattern_tag = Some(tag.into());
        self
    }

    pub fn with_preventive_guard(mut self, guard: ConditionExpr) -> Self {
        self.preventive_guard = Some(guard);
        self
    }
}

/// Ranked retrieval hit returned when querying `ReflexionMemory` for past similar mistakes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReflexionMatch {
    pub lesson_id: String,
    pub exact_signature_hit: bool,
    pub signature_similarity: f64,
    pub relevance_score: f64,
    pub lesson: ReflexionLesson,
}

/// Policy configuration governing `ReflexionMemory` capacity, fuzzy similarity threshold, and decay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReflexionConfig {
    pub max_lessons: usize,
    pub min_fuzzy_similarity: f64,
    pub recency_half_life_ms: f64,
}

impl Default for ReflexionConfig {
    fn default() -> Self {
        Self {
            max_lessons: 512,
            min_fuzzy_similarity: 0.42,
            recency_half_life_ms: 86_400_000.0, // 24 hours
        }
    }
}

/// Episodic Verbal-Reinforcement Failure Memory indexing past errors by canonical `ErrorSignature`,
/// category, and failed HTN operator, preventing repeated autonomous mistakes.
#[derive(Debug, Clone)]
pub struct ReflexionMemory {
    pub config: ReflexionConfig,
    extractor: ErrorSignatureExtractor,
    lessons: BTreeMap<String, ReflexionLesson>,
    by_signature_hash: BTreeMap<String, String>,
    by_category: BTreeMap<ErrorCategory, BTreeSet<String>>,
    by_operator: BTreeMap<String, BTreeSet<String>>,
    next_seq: usize,
}

impl Default for ReflexionMemory {
    fn default() -> Self {
        Self::new(ReflexionConfig::default())
    }
}

impl ReflexionMemory {
    pub fn new(config: ReflexionConfig) -> Self {
        Self {
            config,
            extractor: ErrorSignatureExtractor::new(),
            lessons: BTreeMap::new(),
            by_signature_hash: BTreeMap::new(),
            by_category: BTreeMap::new(),
            by_operator: BTreeMap::new(),
            next_seq: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.lessons.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lessons.is_empty()
    }

    pub fn get_lesson(&self, lesson_id: &str) -> Option<&ReflexionLesson> {
        self.lessons.get(lesson_id)
    }

    pub fn lessons(&self) -> &BTreeMap<String, ReflexionLesson> {
        &self.lessons
    }

    pub fn extractor(&self) -> &ErrorSignatureExtractor {
        &self.extractor
    }

    /// Extracts a canonical `ErrorSignature` from `raw_error` and either merges into an existing
    /// exact-signature lesson or stores a new episodic reflection lesson.
    #[allow(clippy::too_many_arguments)]
    pub fn record_failure_reflection(
        &mut self,
        raw_error: &str,
        failed_operator: impl Into<String>,
        task_context: impl Into<String>,
        inferred_root_cause: impl Into<String>,
        corrective_directive: impl Into<String>,
        avoided_tag: Option<String>,
        preventive_guard: Option<ConditionExpr>,
        now_ms: u64,
    ) -> String {
        let sig = self.extractor.extract(raw_error);
        let op_name = failed_operator.into();

        if let Some(existing_id) = self.by_signature_hash.get(&sig.signature_hash).cloned()
            && let Some(existing) = self.lessons.get_mut(&existing_id)
        {
            existing.occurrence_count += 1;
            existing.last_seen_ms = now_ms.max(existing.last_seen_ms);
            existing.utility_score = (existing.utility_score + 0.08).clamp(0.0, 1.0);
            let new_directive = corrective_directive.into();
            if !new_directive.is_empty() {
                existing.corrective_directive = new_directive;
            }
            if avoided_tag.is_some() {
                existing.avoided_antipattern_tag = avoided_tag;
            }
            if preventive_guard.is_some() {
                existing.preventive_guard = preventive_guard;
            }
            self.by_operator
                .entry(op_name)
                .or_default()
                .insert(existing_id.clone());
            return existing_id;
        }

        if self.lessons.len() >= self.config.max_lessons {
            self.evict_lowest_utility_lesson();
        }

        self.next_seq += 1;
        let lesson_id = format!("refl_{:04}", self.next_seq);
        let mut lesson = ReflexionLesson::new(
            lesson_id.clone(),
            sig,
            op_name,
            task_context,
            raw_error.lines().next().unwrap_or(raw_error).trim(),
            inferred_root_cause,
            corrective_directive,
            now_ms,
        );
        lesson.avoided_antipattern_tag = avoided_tag;
        lesson.preventive_guard = preventive_guard;

        self.insert_lesson(lesson)
    }

    /// Inserts a pre-built `ReflexionLesson` (e.g., synthesized by `CounterfactualAnalyzer`).
    pub fn insert_lesson(&mut self, lesson: ReflexionLesson) -> String {
        let id = lesson.lesson_id.clone();
        self.by_signature_hash
            .insert(lesson.signature.signature_hash.clone(), id.clone());
        self.by_category
            .entry(lesson.signature.category)
            .or_default()
            .insert(id.clone());
        self.by_operator
            .entry(lesson.failed_operator.clone())
            .or_default()
            .insert(id.clone());
        self.lessons.insert(id.clone(), lesson);
        id
    }

    /// Reinforces or decays a lesson's utility score after testing whether its corrective directive
    /// resolved the failure on a subsequent retry/replan.
    pub fn record_resolution_outcome(&mut self, lesson_id: &str, resolved_failure: bool) {
        if let Some(lesson) = self.lessons.get_mut(lesson_id) {
            if resolved_failure {
                lesson.verified_helped_count += 1;
                lesson.utility_score = (lesson.utility_score + 0.18).clamp(0.05, 1.0);
            } else {
                lesson.utility_score = (lesson.utility_score * 0.80).clamp(0.05, 1.0);
            }
        }
    }

    /// Retrieves up to `top_k` relevant past reflection lessons given a new diagnostic error,
    /// optional `operator_hint`, and `now_ms`.
    pub fn retrieve_relevant(
        &self,
        raw_error: &str,
        operator_hint: Option<&str>,
        now_ms: u64,
        top_k: usize,
    ) -> Vec<ReflexionMatch> {
        if top_k == 0 || self.lessons.is_empty() {
            return Vec::new();
        }
        let query_sig = self.extractor.extract(raw_error);
        let mut matches = Vec::new();

        for lesson in self.lessons.values() {
            let exact = lesson.signature.signature_hash == query_sig.signature_hash;
            let sim = lesson.signature.similarity(&query_sig);
            let op_match = operator_hint.is_some_and(|op| op == lesson.failed_operator);

            if !exact && sim < self.config.min_fuzzy_similarity && !op_match {
                continue;
            }

            let age_ms = now_ms.saturating_sub(lesson.last_seen_ms) as f64;
            let recency = (-std::f64::consts::LN_2 * age_ms
                / self.config.recency_half_life_ms.max(1.0))
            .exp()
            .clamp(0.20, 1.0);

            let op_bonus = if op_match { 0.15 } else { 0.0 };
            let exact_bonus = if exact { 0.25 } else { 0.0 };
            let freq_factor = (1.0 + (lesson.occurrence_count as f64).ln() * 0.10).min(1.35);

            let relevance =
                ((0.55 * sim + 0.30 * lesson.utility_score + op_bonus + exact_bonus) * recency * freq_factor)
                    .clamp(0.0, 1.5);

            matches.push(ReflexionMatch {
                lesson_id: lesson.lesson_id.clone(),
                exact_signature_hit: exact,
                signature_similarity: sim,
                relevance_score: relevance,
                lesson: lesson.clone(),
            });
        }

        matches.sort_by(|a, b| {
            b.exact_signature_hit
                .cmp(&a.exact_signature_hit)
                .then_with(|| {
                    b.relevance_score
                        .partial_cmp(&a.relevance_score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.lesson_id.cmp(&b.lesson_id))
        });
        matches.truncate(top_k);
        matches
    }

    /// Injects all active avoided-antipattern tags and preventive guards from high-utility lessons
    /// directly into `evaluator` so Tree-of-Thoughts and MCTS steer away from known traps!
    pub fn apply_constraints_to_evaluator(
        &self,
        evaluator: &mut HeuristicValueEvaluator,
        min_utility: f64,
    ) -> usize {
        let mut injected = 0usize;
        for lesson in self.lessons.values() {
            if lesson.utility_score < min_utility {
                continue;
            }
            if let Some(tag) = &lesson.avoided_antipattern_tag {
                evaluator.register_avoided_tag(tag.clone());
                injected += 1;
            }
            if let Some(guard) = &lesson.preventive_guard {
                let label = format!("reflexion_guard_{}", lesson.lesson_id);
                if !evaluator.safety_invariants.iter().any(|(l, _)| l == &label) {
                    evaluator.safety_invariants.push((label, guard.clone()));
                    injected += 1;
                }
            }
        }
        injected
    }

    /// Formats a compact verbal-reinforcement briefing block summarizing `matches` for prompt or audit injection.
    pub fn format_verbal_guidance(matches: &[ReflexionMatch]) -> String {
        use std::fmt::Write as _;
        if matches.is_empty() {
            return String::new();
        }
        let mut out = String::from("## Reflexion Failure Memory Guidance\n");
        for m in matches {
            let _ = writeln!(
                &mut out,
                "- [{} | {} | seen {}x] Root cause: {} -> Directive: {}",
                m.lesson_id,
                m.lesson.signature.category,
                m.lesson.occurrence_count,
                m.lesson.inferred_root_cause,
                m.lesson.corrective_directive
            );
        }
        out
    }

    fn evict_lowest_utility_lesson(&mut self) {
        let victim_id = self
            .lessons
            .values()
            .min_by(|a, b| {
                a.utility_score
                    .partial_cmp(&b.utility_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.last_seen_ms.cmp(&b.last_seen_ms))
            })
            .map(|l| l.lesson_id.clone());

        if let Some(vid) = victim_id
            && let Some(removed) = self.lessons.remove(&vid)
        {
            self.by_signature_hash
                .remove(&removed.signature.signature_hash);
            if let Some(set) = self.by_category.get_mut(&removed.signature.category) {
                set.remove(&vid);
            }
            if let Some(set) = self.by_operator.get_mut(&removed.failed_operator) {
                set.remove(&vid);
            }
        }
    }
}
