//! Ebbinghaus Forgetting Curve & Spaced-Repetition Salience Reinforcement Engine
//! with Desirable-Difficulty Stability Growth, Multi-Factor Salience Scoring, Lifecycle
//! Tier Disposition Classification, and SQLite Persistence.

use std::collections::BTreeMap;

use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::types::CognitiveMemoryError;

const MS_PER_DAY: f64 = 86_400_000.0;

/// Memory hierarchy tier of a tracked item in `EbbinghausSalienceEngine`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SalienceItemTier {
    CoreBlock,
    EpisodicRecall,
    KnowledgeFact,
    SemanticReflection,
    SummaryNode,
}

impl SalienceItemTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CoreBlock => "core_block",
            Self::EpisodicRecall => "episodic_recall",
            Self::KnowledgeFact => "knowledge_fact",
            Self::SemanticReflection => "semantic_reflection",
            Self::SummaryNode => "summary_node",
        }
    }

    pub fn from_tag(tag: &str) -> Self {
        match tag {
            "core_block" => Self::CoreBlock,
            "knowledge_fact" => Self::KnowledgeFact,
            "semantic_reflection" => Self::SemanticReflection,
            "summary_node" => Self::SummaryNode,
            _ => Self::EpisodicRecall,
        }
    }

    pub fn default_initial_stability_days(self) -> f64 {
        match self {
            Self::CoreBlock => 60.0,
            Self::SemanticReflection => 21.0,
            Self::KnowledgeFact => 14.0,
            Self::SummaryNode => 10.0,
            Self::EpisodicRecall => 3.5,
        }
    }
}

/// Strength of a reinforcement event when a memory trace is recalled, cited, or reaffirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReinforcementSignal {
    /// Passive neighborhood scan or weak co-retrieval.
    PassiveMention,
    /// Direct top-k retrieval into active working context.
    ActiveRetrieval,
    /// Explicitly cited in an assistant answer or reflection synthesis.
    AnswerCitation,
    /// Direct user reaffirmation or explicit correction anchoring.
    UserConfirmation,
}

impl ReinforcementSignal {
    pub fn gain_factor(self) -> f64 {
        match self {
            Self::PassiveMention => 0.35,
            Self::ActiveRetrieval => 0.85,
            Self::AnswerCitation => 1.30,
            Self::UserConfirmation => 1.85,
        }
    }

    pub fn difficulty_delta(self) -> f64 {
        match self {
            Self::PassiveMention => 0.0,
            Self::ActiveRetrieval => -0.12,
            Self::AnswerCitation => -0.25,
            Self::UserConfirmation => -0.45,
        }
    }
}

/// Recommended retention/archival action determined during a sleep-cycle decay sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleDisposition {
    /// High composite salience; keep hot in active cache / working index.
    HotResident,
    /// Healthy retention; retain in warm indexed storage.
    WarmIndexed,
    /// Moderate decay; candidate for episodic-to-semantic compression.
    CompressCandidate,
    /// Low retrievability; demote to cold archival storage.
    ColdArchive,
    /// Negligible retrievability & low base importance; safe to prune during garbage collection.
    ForgettablePrune,
}

/// Mathematical forgetting curve law used to evaluate memory retrievability `R(t)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecayCurveLaw {
    /// Classic Ebbinghaus exponential decay `R(t) = exp(-elapsed_days / stability_days)`.
    ExponentialEbbinghaus,
    /// FSRS-style power-law forgetting curve `R(t) = (1 + (19/81) * elapsed_days / stability_days)^(-0.5)`
    /// modeling heavy-tailed human long-term memory retention.
    PowerLawFsrs,
}

/// Hyperparameters for Ebbinghaus decay, spaced-repetition stability growth, and disposition thresholds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SalienceScorerConfig {
    pub curve_law: DecayCurveLaw,
    pub max_stability_days: f64,
    pub min_stability_days: f64,
    pub retrievability_weight: f64,
    pub base_importance_weight: f64,
    pub criticality_weight: f64,
    pub structural_centrality_weight: f64,
    pub hot_threshold: f64,
    pub warm_threshold: f64,
    pub compress_threshold: f64,
    pub prune_retrievability_ceiling: f64,
    pub prune_importance_ceiling: f64,
}

impl Default for SalienceScorerConfig {
    fn default() -> Self {
        Self {
            curve_law: DecayCurveLaw::PowerLawFsrs,
            max_stability_days: 3650.0,
            min_stability_days: 0.25,
            retrievability_weight: 0.42,
            base_importance_weight: 0.25,
            criticality_weight: 0.20,
            structural_centrality_weight: 0.13,
            hot_threshold: 0.74,
            warm_threshold: 0.46,
            compress_threshold: 0.26,
            prune_retrievability_ceiling: 0.12,
            prune_importance_ceiling: 0.30,
        }
    }
}

/// Per-item memory trace tracking Ebbinghaus stability, FSRS difficulty, and reinforcement history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemorySalienceTrace {
    pub item_id: String,
    pub tier: SalienceItemTier,
    pub base_importance: f64,
    pub emotional_valence: f64,
    pub task_criticality: f64,
    pub structural_centrality: f64,
    /// Characteristic memory stability `S` in days (`R(S) = exp(-1)` or `R(S) = 0.9` in FSRS).
    pub stability_days: f64,
    /// Intrinsic complexity/difficulty `D` in `[1.0, 10.0]` (lower `D` grows stability faster).
    pub difficulty: f64,
    pub retrieval_count: u32,
    pub citation_count: u32,
    pub created_at_ms: i64,
    pub last_reinforced_ms: i64,
    pub pinned_exempt: bool,
}

/// Evaluated point-in-time salience snapshot for a single `MemorySalienceTrace`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvaluatedSalience {
    pub item_id: String,
    pub tier: SalienceItemTier,
    pub elapsed_days: f64,
    pub retrievability: f64,
    pub stability_days: f64,
    pub composite_salience: f64,
    pub disposition: LifecycleDisposition,
}

/// Aggregate summary of a sleep-cycle Ebbinghaus decay sweep across all registered memory traces.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DecaySweepReport {
    pub evaluated_count: usize,
    pub hot_count: usize,
    pub warm_count: usize,
    pub compress_candidates: Vec<String>,
    pub cold_archive_candidates: Vec<String>,
    pub prune_candidates: Vec<String>,
    pub mean_retrievability: f64,
    pub mean_composite_salience: f64,
}

/// Stateful Ebbinghaus decay and spaced-repetition reinforcement scorer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EbbinghausSalienceEngine {
    config: SalienceScorerConfig,
    traces: BTreeMap<String, MemorySalienceTrace>,
}

impl Default for EbbinghausSalienceEngine {
    fn default() -> Self {
        Self::new(SalienceScorerConfig::default())
    }
}

impl EbbinghausSalienceEngine {
    pub fn new(config: SalienceScorerConfig) -> Self {
        Self {
            config,
            traces: BTreeMap::new(),
        }
    }

    pub fn config(&self) -> &SalienceScorerConfig {
        &self.config
    }

    pub fn trace_count(&self) -> usize {
        self.traces.len()
    }

    pub fn get_trace(&self, item_id: &str) -> Option<&MemorySalienceTrace> {
        self.traces.get(item_id)
    }

    /// Registers a memory item if not yet tracked, scaling initial stability by importance and criticality.
    #[allow(clippy::too_many_arguments)]
    pub fn register_trace(
        &mut self,
        item_id: impl Into<String>,
        tier: SalienceItemTier,
        base_importance: f64,
        emotional_valence: f64,
        task_criticality: f64,
        created_at_ms: i64,
        pinned_exempt: bool,
    ) -> &MemorySalienceTrace {
        let id = item_id.into();
        let imp = base_importance.clamp(0.0, 1.0);
        let valence = emotional_valence.clamp(0.0, 1.0);
        let crit = task_criticality.clamp(0.0, 1.0);

        let base_s = tier.default_initial_stability_days();
        let boost = 0.65 + 0.75 * imp + 0.45 * crit + 0.25 * valence;
        let initial_s = (base_s * boost)
            .clamp(self.config.min_stability_days, self.config.max_stability_days);
        let initial_d = (6.5 - 2.5 * imp - 1.5 * crit).clamp(1.0, 10.0);

        self.traces
            .entry(id.clone())
            .or_insert_with(|| MemorySalienceTrace {
                item_id: id,
                tier,
                base_importance: imp,
                emotional_valence: valence,
                task_criticality: crit,
                structural_centrality: 0.0,
                stability_days: initial_s,
                difficulty: initial_d,
                retrieval_count: 0,
                citation_count: 0,
                created_at_ms,
                last_reinforced_ms: created_at_ms,
                pinned_exempt,
            })
    }

    /// Updates graph centrality score (`[0.0, 1.0]`, e.g., normalized PageRank or degree) for `item_id`.
    pub fn update_structural_centrality(&mut self, item_id: &str, centrality: f64) -> bool {
        if let Some(trace) = self.traces.get_mut(item_id) {
            trace.structural_centrality = centrality.clamp(0.0, 1.0);
            true
        } else {
            false
        }
    }

    /// Applies spaced-repetition reinforcement to `item_id` at `now_ms`.
    ///
    /// Implements the **desirable-difficulty spacing effect**: recalling a memory after partial
    /// decay (`0.25 <= R < 0.85`) multiplies stability `S` significantly more than massed
    /// back-to-back repetition (`R ~ 1.0`)!
    pub fn reinforce(
        &mut self,
        item_id: &str,
        signal: ReinforcementSignal,
        now_ms: i64,
    ) -> Option<EvaluatedSalience> {
        let curve_law = self.config.curve_law;
        let min_s = self.config.min_stability_days;
        let max_s = self.config.max_stability_days;

        let trace = self.traces.get_mut(item_id)?;
        let elapsed_ms = (now_ms - trace.last_reinforced_ms).max(0);
        let elapsed_days = elapsed_ms as f64 / MS_PER_DAY;
        let r_before = compute_retrievability(elapsed_days, trace.stability_days, curve_law);

        trace.retrieval_count = trace.retrieval_count.saturating_add(1);
        if matches!(
            signal,
            ReinforcementSignal::AnswerCitation | ReinforcementSignal::UserConfirmation
        ) {
            trace.citation_count = trace.citation_count.saturating_add(1);
        }

        // Desirable-difficulty spacing multiplier: peaks when recalled after genuine time gap
        let spacing_factor = ((1.0 - r_before) * 1.15).exp() - 0.82;
        let ease_factor = (11.0 - trace.difficulty) / 9.0;
        let damping = trace.stability_days.max(1.0).powf(-0.18);
        let delta_multiplier =
            1.0 + signal.gain_factor() * ease_factor * damping * spacing_factor.max(0.08);

        trace.stability_days = (trace.stability_days * delta_multiplier).clamp(min_s, max_s);
        trace.difficulty = (trace.difficulty + signal.difficulty_delta()).clamp(1.0, 10.0);
        if signal == ReinforcementSignal::UserConfirmation {
            trace.base_importance = (trace.base_importance + 0.12).min(1.0);
            trace.task_criticality = (trace.task_criticality + 0.10).min(1.0);
        }
        trace.last_reinforced_ms = trace.last_reinforced_ms.max(now_ms);

        self.evaluate_item(item_id, now_ms)
    }

    /// Evaluates the current retrievability, composite salience, and lifecycle disposition of `item_id`.
    pub fn evaluate_item(&self, item_id: &str, now_ms: i64) -> Option<EvaluatedSalience> {
        let trace = self.traces.get(item_id)?;
        Some(self.evaluate_trace(trace, now_ms))
    }

    fn evaluate_trace(&self, trace: &MemorySalienceTrace, now_ms: i64) -> EvaluatedSalience {
        let elapsed_days = ((now_ms - trace.last_reinforced_ms).max(0) as f64) / MS_PER_DAY;
        let retrievability = if trace.pinned_exempt {
            1.0
        } else {
            compute_retrievability(elapsed_days, trace.stability_days, self.config.curve_law)
        };

        let raw_composite = self.config.retrievability_weight * retrievability
            + self.config.base_importance_weight * trace.base_importance
            + self.config.criticality_weight
                * (0.75 * trace.task_criticality + 0.25 * trace.emotional_valence)
            + self.config.structural_centrality_weight * trace.structural_centrality;

        let weight_sum = (self.config.retrievability_weight
            + self.config.base_importance_weight
            + self.config.criticality_weight
            + self.config.structural_centrality_weight)
            .max(1e-9);
        let composite = (raw_composite / weight_sum).clamp(0.0, 1.0);

        let disposition = if trace.pinned_exempt
            || trace.tier == SalienceItemTier::CoreBlock
            || composite >= self.config.hot_threshold
        {
            LifecycleDisposition::HotResident
        } else if composite >= self.config.warm_threshold {
            LifecycleDisposition::WarmIndexed
        } else if composite >= self.config.compress_threshold {
            LifecycleDisposition::CompressCandidate
        } else if retrievability <= self.config.prune_retrievability_ceiling
            && trace.base_importance <= self.config.prune_importance_ceiling
            && trace.citation_count == 0
        {
            LifecycleDisposition::ForgettablePrune
        } else {
            LifecycleDisposition::ColdArchive
        };

        EvaluatedSalience {
            item_id: trace.item_id.clone(),
            tier: trace.tier,
            elapsed_days,
            retrievability,
            stability_days: trace.stability_days,
            composite_salience: composite,
            disposition,
        }
    }

    /// Runs a full sleep-cycle Ebbinghaus decay sweep across all registered memory traces at `now_ms`.
    pub fn run_decay_sweep(&self, now_ms: i64) -> (Vec<EvaluatedSalience>, DecaySweepReport) {
        let mut evaluations = Vec::with_capacity(self.traces.len());
        let mut report = DecaySweepReport {
            evaluated_count: self.traces.len(),
            ..DecaySweepReport::default()
        };

        let mut sum_r = 0.0_f64;
        let mut sum_c = 0.0_f64;

        for trace in self.traces.values() {
            let ev = self.evaluate_trace(trace, now_ms);
            sum_r += ev.retrievability;
            sum_c += ev.composite_salience;

            match ev.disposition {
                LifecycleDisposition::HotResident => report.hot_count += 1,
                LifecycleDisposition::WarmIndexed => report.warm_count += 1,
                LifecycleDisposition::CompressCandidate => {
                    report.compress_candidates.push(ev.item_id.clone());
                }
                LifecycleDisposition::ColdArchive => {
                    report.cold_archive_candidates.push(ev.item_id.clone());
                }
                LifecycleDisposition::ForgettablePrune => {
                    report.prune_candidates.push(ev.item_id.clone());
                }
            }
            evaluations.push(ev);
        }

        if !evaluations.is_empty() {
            let n = evaluations.len() as f64;
            report.mean_retrievability = sum_r / n;
            report.mean_composite_salience = sum_c / n;
        }
        evaluations.sort_by(|a, b| {
            b.composite_salience
                .total_cmp(&a.composite_salience)
                .then_with(|| a.item_id.cmp(&b.item_id))
        });
        (evaluations, report)
    }

    pub fn remove_trace(&mut self, item_id: &str) -> Option<MemorySalienceTrace> {
        self.traces.remove(item_id)
    }

    pub fn list_traces(&self) -> Vec<&MemorySalienceTrace> {
        self.traces.values().collect()
    }

    pub fn restore_trace(&mut self, trace: MemorySalienceTrace) {
        self.traces.insert(trace.item_id.clone(), trace);
    }

    /// Persists all `MemorySalienceTrace` records to SQLite (`cm_salience_traces`).
    pub fn save_to_sqlite(&self, conn: &mut Connection) -> Result<(), CognitiveMemoryError> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS cm_salience_traces (
                item_id                 TEXT PRIMARY KEY,
                tier                    TEXT NOT NULL,
                base_importance         REAL NOT NULL,
                emotional_valence       REAL NOT NULL,
                task_criticality        REAL NOT NULL,
                structural_centrality   REAL NOT NULL,
                stability_days          REAL NOT NULL,
                difficulty              REAL NOT NULL,
                retrieval_count         INTEGER NOT NULL,
                citation_count          INTEGER NOT NULL,
                created_at_ms           INTEGER NOT NULL,
                last_reinforced_ms      INTEGER NOT NULL,
                pinned_exempt           INTEGER NOT NULL
            );
            "#,
        )?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM cm_salience_traces", [])?;
        for t in self.traces.values() {
            tx.execute(
                r#"
                INSERT INTO cm_salience_traces (
                    item_id, tier, base_importance, emotional_valence, task_criticality,
                    structural_centrality, stability_days, difficulty, retrieval_count,
                    citation_count, created_at_ms, last_reinforced_ms, pinned_exempt
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                "#,
                params![
                    t.item_id,
                    t.tier.as_str(),
                    t.base_importance,
                    t.emotional_valence,
                    t.task_criticality,
                    t.structural_centrality,
                    t.stability_days,
                    t.difficulty,
                    t.retrieval_count,
                    t.citation_count,
                    t.created_at_ms,
                    t.last_reinforced_ms,
                    i32::from(t.pinned_exempt),
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Loads `EbbinghausSalienceEngine` traces from `cm_salience_traces`.
    pub fn load_from_sqlite(
        conn: &Connection,
        config: SalienceScorerConfig,
    ) -> Result<Self, CognitiveMemoryError> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS cm_salience_traces (
                item_id                 TEXT PRIMARY KEY,
                tier                    TEXT NOT NULL,
                base_importance         REAL NOT NULL,
                emotional_valence       REAL NOT NULL,
                task_criticality        REAL NOT NULL,
                structural_centrality   REAL NOT NULL,
                stability_days          REAL NOT NULL,
                difficulty              REAL NOT NULL,
                retrieval_count         INTEGER NOT NULL,
                citation_count          INTEGER NOT NULL,
                created_at_ms           INTEGER NOT NULL,
                last_reinforced_ms      INTEGER NOT NULL,
                pinned_exempt           INTEGER NOT NULL
            );
            "#,
        )?;
        let mut engine = Self::new(config);
        let mut stmt = conn.prepare(
            r#"
            SELECT item_id, tier, base_importance, emotional_valence, task_criticality,
                   structural_centrality, stability_days, difficulty, retrieval_count,
                   citation_count, created_at_ms, last_reinforced_ms, pinned_exempt
            FROM cm_salience_traces
            "#,
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(MemorySalienceTrace {
                item_id: row.get(0)?,
                tier: SalienceItemTier::from_tag(&row.get::<_, String>(1)?),
                base_importance: row.get(2)?,
                emotional_valence: row.get(3)?,
                task_criticality: row.get(4)?,
                structural_centrality: row.get(5)?,
                stability_days: row.get(6)?,
                difficulty: row.get(7)?,
                retrieval_count: row.get(8)?,
                citation_count: row.get(9)?,
                created_at_ms: row.get(10)?,
                last_reinforced_ms: row.get(11)?,
                pinned_exempt: row.get::<_, i32>(12)? != 0,
            })
        })?;
        for r in rows {
            engine.restore_trace(r?);
        }
        Ok(engine)
    }
}

/// Evaluates memory retrievability `R(t) ∈ (0.0, 1.0]` given `elapsed_days` and `stability_days`.
pub fn compute_retrievability(
    elapsed_days: f64,
    stability_days: f64,
    law: DecayCurveLaw,
) -> f64 {
    if elapsed_days <= 0.0 {
        return 1.0;
    }
    let s = stability_days.max(1e-4);
    match law {
        DecayCurveLaw::ExponentialEbbinghaus => (-elapsed_days / s).exp().clamp(0.0, 1.0),
        DecayCurveLaw::PowerLawFsrs => {
            // Factor 19/81 ensures R(t = S) = 0.90 under exponent -0.5, matching FSRS-4.5
            let factor = 19.0 / 81.0;
            (1.0 + factor * (elapsed_days / s))
                .powf(-0.5)
                .clamp(0.0, 1.0)
        }
    }
}
