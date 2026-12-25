use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::eval_suite::dspy_module::{
    CompiledProgramArtifact, LanguageModelBackend, PredictorState, PromptProgram,
};
use crate::eval_suite::dspy_signature::{PromptAdapterKind, PromptExample};
use crate::eval_suite::error::{EvalResult, EvalSuiteError};
use crate::eval_suite::grader::{Grader, GradingContext};
use crate::eval_suite::mipro_proposer::{
    DatasetProfile, MiproInstructionProposer, ScoredInstructionRecord,
};

/// Multi-objective evaluation vector maximizing `accuracy` while minimizing `cost_usd` and `latency_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ObjectivePoint {
    pub accuracy: f64,
    pub cost_usd: f64,
    pub latency_ms: f64,
}

impl ObjectivePoint {
    /// Returns `true` iff `self` is at least as good on all 3 objectives and strictly better on at least one.
    pub fn dominates(&self, other: &Self) -> bool {
        let no_worse = self.accuracy + 1e-12 >= other.accuracy
            && self.cost_usd <= other.cost_usd + 1e-12
            && self.latency_ms <= other.latency_ms + 1e-12;
        let strictly_better = self.accuracy > other.accuracy + 1e-9
            || self.cost_usd + 1e-9 < other.cost_usd
            || self.latency_ms + 1e-9 < other.latency_ms;
        no_worse && strictly_better
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluatedPromptCandidate {
    pub candidate_id: String,
    pub objectives: ObjectivePoint,
    pub pareto_rank: usize,
    pub crowding_distance: f64,
    pub avg_tokens: f64,
    pub artifact: CompiledProgramArtifact,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct OperatingBudgetConstraint {
    pub min_accuracy: f64,
    pub max_cost_usd: f64,
    pub max_latency_ms: f64,
    pub accuracy_weight: f64,
    pub cost_weight: f64,
    pub latency_weight: f64,
}

impl Default for OperatingBudgetConstraint {
    fn default() -> Self {
        Self {
            min_accuracy: 0.0,
            max_cost_usd: f64::INFINITY,
            max_latency_ms: f64::INFINITY,
            accuracy_weight: 0.70,
            cost_weight: 0.15,
            latency_weight: 0.15,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParetoOptimizerConfig {
    pub generations: usize,
    pub candidates_per_generation: usize,
    pub population_cap: usize,
    pub demo_shot_counts: Vec<usize>,
    pub prompt_cost_per_1k_usd: f64,
    pub completion_cost_per_1k_usd: f64,
    pub target_output_field: String,
}

impl Default for ParetoOptimizerConfig {
    fn default() -> Self {
        Self {
            generations: 2,
            candidates_per_generation: 4,
            population_cap: 12,
            demo_shot_counts: vec![0, 2],
            prompt_cost_per_1k_usd: 0.003,
            completion_cost_per_1k_usd: 0.015,
            target_output_field: "answer".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParetoOptimizationReport {
    pub total_candidates_evaluated: usize,
    pub pareto_frontier: Vec<EvaluatedPromptCandidate>,
    pub all_ranked_candidates: Vec<EvaluatedPromptCandidate>,
    pub hypervolume_2d_acc_cost: f64,
}

impl ParetoOptimizationReport {
    /// Selects the highest-utility Pareto-optimal candidate satisfying `constraint`.
    pub fn select_operating_point(
        &self,
        constraint: &OperatingBudgetConstraint,
    ) -> Option<&EvaluatedPromptCandidate> {
        let feasible: Vec<&EvaluatedPromptCandidate> = self
            .pareto_frontier
            .iter()
            .filter(|c| {
                c.objectives.accuracy + 1e-9 >= constraint.min_accuracy
                    && c.objectives.cost_usd <= constraint.max_cost_usd + 1e-9
                    && c.objectives.latency_ms <= constraint.max_latency_ms + 1e-9
            })
            .collect();
        if feasible.is_empty() {
            return None;
        }

        let max_cost = feasible
            .iter()
            .map(|c| c.objectives.cost_usd)
            .fold(1e-9_f64, f64::max);
        let max_lat = feasible
            .iter()
            .map(|c| c.objectives.latency_ms)
            .fold(1e-6_f64, f64::max);

        feasible.into_iter().max_by(|a, b| {
            let ua = constraint.accuracy_weight * a.objectives.accuracy
                - constraint.cost_weight * (a.objectives.cost_usd / max_cost)
                - constraint.latency_weight * (a.objectives.latency_ms / max_lat);
            let ub = constraint.accuracy_weight * b.objectives.accuracy
                - constraint.cost_weight * (b.objectives.cost_usd / max_cost)
                - constraint.latency_weight * (b.objectives.latency_ms / max_lat);
            ua.total_cmp(&ub)
        })
    }
}

/// NSGA-II multi-objective prompt compiler optimizing `(accuracy, -cost_usd, -latency_ms)` across instructions & k-shot demos.
pub struct ParetoPromptOptimizer {
    pub config: ParetoOptimizerConfig,
}

impl ParetoPromptOptimizer {
    pub fn new(config: ParetoOptimizerConfig) -> Self {
        Self { config }
    }

    pub async fn optimize(
        &self,
        base_program: Arc<dyn PromptProgram>,
        lm: &dyn LanguageModelBackend,
        trainset: &[PromptExample],
        valset: &[PromptExample],
        metric: &dyn Grader,
    ) -> EvalResult<ParetoOptimizationReport> {
        let eval_set = if valset.is_empty() { trainset } else { valset };
        if eval_set.is_empty() {
            return Err(EvalSuiteError::Optimizer {
                reason: "ParetoPromptOptimizer requires non-empty trainset or valset".to_string(),
            });
        }

        let base_predictors = base_program.named_predictors();
        if base_predictors.is_empty() {
            return Err(EvalSuiteError::Optimizer {
                reason: "base_program contains zero named predictors".to_string(),
            });
        }

        let profile = DatasetProfile::analyze(trainset);
        let mut proposer = MiproInstructionProposer::new();
        let mut evaluated_pool: Vec<EvaluatedPromptCandidate> = Vec::new();
        let mut seq_id = 0usize;

        // Evaluate baseline configuration first.
        let (base_cand, base_failures) = self
            .evaluate_predictor_map(
                "cand-baseline".to_string(),
                base_program.as_ref(),
                &base_predictors
                    .iter()
                    .map(|p| (p.predictor_id.clone(), p.clone()))
                    .collect(),
                lm,
                eval_set,
                metric,
            )
            .await?;
        proposer.record_evaluated(ScoredInstructionRecord {
            instruction: base_predictors[0].instructions.clone(),
            validation_score: base_cand.objectives.accuracy,
            avg_tokens: base_cand.avg_tokens,
            dominant_failure_reason: base_failures.first().cloned(),
        });
        let mut failure_notes = base_failures;
        evaluated_pool.push(base_cand);

        let shot_options = if self.config.demo_shot_counts.is_empty() {
            vec![0]
        } else {
            self.config.demo_shot_counts.clone()
        };

        for _gen_idx in 0..self.config.generations.max(1) {
            let proposals = proposer.propose_candidates(
                &base_predictors[0].signature,
                &profile,
                &failure_notes,
                self.config.candidates_per_generation.max(1),
            );

            let mut latest_failures = Vec::new();
            for prop in proposals {
                for &shots in &shot_options {
                    seq_id += 1;
                    let adapter = if shots == 0 && prop.instruction_text.to_lowercase().contains("json") {
                        PromptAdapterKind::JsonStructured
                    } else {
                        PromptAdapterKind::ChatDelimiter
                    };

                    let mut pred_map = BTreeMap::new();
                    for p in &base_predictors {
                        let mut next = p.clone();
                        next.instructions = prop.instruction_text.clone();
                        next.adapter = adapter;
                        next.demonstrations = build_labeled_demos_for_predictor(p, trainset, shots);
                        pred_map.insert(p.predictor_id.clone(), next);
                    }

                    let cid = format!("cand-{seq_id:03}-{shots}shot");
                    let (cand, fails) = self
                        .evaluate_predictor_map(
                            cid,
                            base_program.as_ref(),
                            &pred_map,
                            lm,
                            eval_set,
                            metric,
                        )
                        .await?;
                    proposer.record_evaluated(ScoredInstructionRecord {
                        instruction: prop.instruction_text.clone(),
                        validation_score: cand.objectives.accuracy,
                        avg_tokens: cand.avg_tokens,
                        dominant_failure_reason: fails.first().cloned(),
                    });
                    if !fails.is_empty() {
                        latest_failures = fails;
                    }
                    evaluated_pool.push(cand);
                }
            }

            if !latest_failures.is_empty() {
                failure_notes = latest_failures;
            }
            rank_and_crowd_population(&mut evaluated_pool);
            if evaluated_pool.len() > self.config.population_cap.max(4) {
                evaluated_pool.truncate(self.config.population_cap.max(4));
            }
        }

        rank_and_crowd_population(&mut evaluated_pool);
        let frontier: Vec<EvaluatedPromptCandidate> = evaluated_pool
            .iter()
            .filter(|c| c.pareto_rank == 0)
            .cloned()
            .collect();
        let max_obs_cost = evaluated_pool
            .iter()
            .map(|c| c.objectives.cost_usd)
            .fold(0.01_f64, f64::max)
            * 1.1;
        let hv = compute_accuracy_cost_hypervolume(&frontier, 0.0, max_obs_cost);

        Ok(ParetoOptimizationReport {
            total_candidates_evaluated: seq_id + 1,
            pareto_frontier: frontier,
            all_ranked_candidates: evaluated_pool,
            hypervolume_2d_acc_cost: hv,
        })
    }

    async fn evaluate_predictor_map(
        &self,
        candidate_id: String,
        base_program: &dyn PromptProgram,
        pred_map: &BTreeMap<String, PredictorState>,
        lm: &dyn LanguageModelBackend,
        eval_set: &[PromptExample],
        metric: &dyn Grader,
    ) -> EvalResult<(EvaluatedPromptCandidate, Vec<String>)> {
        let prog = base_program.with_updated_predictors(pred_map)?;
        let mut acc_sum = 0.0;
        let mut cost_sum = 0.0;
        let mut lat_sum = 0.0;
        let mut tok_sum = 0.0;
        let mut failures = Vec::new();

        for ex in eval_set {
            let prompt_repr = ex
                .inputs
                .values()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            match prog.forward_traced(lm, &ex.inputs).await {
                Ok(trace) => {
                    let out = trace
                        .final_prediction
                        .get(&self.config.target_output_field)
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| trace.final_prediction.raw_completion.clone());
                    let mut ctx = GradingContext::from_output(prompt_repr, out);
                    if let Some(r) = ex.labels.get(&self.config.target_output_field) {
                        ctx = ctx.with_reference(r.clone());
                    }
                    let grade = metric.grade(&ctx)?;
                    if !grade.passed && failures.len() < 4 {
                        failures.push(grade.reason);
                    }
                    acc_sum += grade.score;
                    cost_sum += trace.total_usage.estimated_cost_usd(
                        self.config.prompt_cost_per_1k_usd,
                        self.config.completion_cost_per_1k_usd,
                    );
                    lat_sum += trace.total_latency_ms;
                    tok_sum += trace.total_usage.total_tokens() as f64;
                }
                Err(err) => {
                    if failures.len() < 4 {
                        failures.push(err.to_string());
                    }
                }
            }
        }

        let n = eval_set.len() as f64;
        let accuracy = acc_sum / n;
        let artifact = CompiledProgramArtifact {
            program_name: base_program.program_name().to_owned(),
            compiler_strategy: "NSGA2-Pareto-MIPRO".to_string(),
            validation_score: accuracy,
            predictors: pred_map.clone(),
        };

        Ok((
            EvaluatedPromptCandidate {
                candidate_id,
                objectives: ObjectivePoint {
                    accuracy,
                    cost_usd: cost_sum / n,
                    latency_ms: lat_sum / n,
                },
                pareto_rank: 0,
                crowding_distance: 0.0,
                avg_tokens: tok_sum / n,
                artifact,
            },
            failures,
        ))
    }
}

fn build_labeled_demos_for_predictor(
    pred: &PredictorState,
    trainset: &[PromptExample],
    k: usize,
) -> Vec<PromptExample> {
    if k == 0 {
        return Vec::new();
    }
    let mut demos = Vec::with_capacity(k);
    for ex in trainset.iter().take(k) {
        let mut labels = ex.labels.clone();
        if pred.signature.outputs.iter().any(|f| f.name == "reasoning")
            && !labels.contains_key("reasoning")
        {
            labels.insert(
                "reasoning".to_string(),
                "Verified step by step against input fields.".to_string(),
            );
        }
        demos.push(PromptExample {
            example_id: ex.example_id.clone(),
            inputs: ex.inputs.clone(),
            labels,
            tags: ex.tags.clone(),
        });
    }
    demos
}

/// NSGA-II fast non-dominated sorting + crowding distance assignment + elitist `(rank ASC, crowding DESC)` sort.
pub fn rank_and_crowd_population(pop: &mut [EvaluatedPromptCandidate]) {
    let n = pop.len();
    if n == 0 {
        return;
    }

    let mut dominates_list: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut dom_count = vec![0usize; n];
    let mut fronts: Vec<Vec<usize>> = Vec::new();
    let mut first_front = Vec::new();

    for p in 0..n {
        for q in 0..n {
            if p == q {
                continue;
            }
            if pop[p].objectives.dominates(&pop[q].objectives) {
                dominates_list[p].push(q);
            } else if pop[q].objectives.dominates(&pop[p].objectives) {
                dom_count[p] += 1;
            }
        }
        if dom_count[p] == 0 {
            pop[p].pareto_rank = 0;
            first_front.push(p);
        }
    }
    fronts.push(first_front);

    let mut f_idx = 0usize;
    while f_idx < fronts.len() && !fronts[f_idx].is_empty() {
        let mut next_front = Vec::new();
        for &p in &fronts[f_idx] {
            for &q in &dominates_list[p] {
                dom_count[q] -= 1;
                if dom_count[q] == 0 {
                    pop[q].pareto_rank = f_idx + 1;
                    next_front.push(q);
                }
            }
        }
        if !next_front.is_empty() {
            fronts.push(next_front);
        }
        f_idx += 1;
    }

    for front in &fronts {
        assign_crowding_distance(pop, front);
    }

    pop.sort_by(|a, b| {
        a.pareto_rank
            .cmp(&b.pareto_rank)
            .then_with(|| b.crowding_distance.total_cmp(&a.crowding_distance))
            .then_with(|| b.objectives.accuracy.total_cmp(&a.objectives.accuracy))
    });
}

fn assign_crowding_distance(pop: &mut [EvaluatedPromptCandidate], front: &[usize]) {
    if front.is_empty() {
        return;
    }
    for &idx in front {
        pop[idx].crowding_distance = 0.0;
    }
    if front.len() <= 2 {
        for &idx in front {
            pop[idx].crowding_distance = f64::INFINITY;
        }
        return;
    }

    let extractors: [fn(&ObjectivePoint) -> f64; 3] = [
        |o| o.accuracy,
        |o| -o.cost_usd,
        |o| -o.latency_ms,
    ];

    let mut sorted_front = front.to_vec();
    for extract in extractors {
        sorted_front.sort_by(|&a, &b| extract(&pop[a].objectives).total_cmp(&extract(&pop[b].objectives)));
        let min_v = extract(&pop[sorted_front[0]].objectives);
        let max_v = extract(&pop[sorted_front[sorted_front.len() - 1]].objectives);
        pop[sorted_front[0]].crowding_distance = f64::INFINITY;
        pop[sorted_front[sorted_front.len() - 1]].crowding_distance = f64::INFINITY;

        let span = max_v - min_v;
        if span <= 1e-12 {
            continue;
        }
        for k in 1..(sorted_front.len() - 1) {
            let cur = sorted_front[k];
            if pop[cur].crowding_distance.is_finite() {
                let prev_v = extract(&pop[sorted_front[k - 1]].objectives);
                let next_v = extract(&pop[sorted_front[k + 1]].objectives);
                pop[cur].crowding_distance += (next_v - prev_v) / span;
            }
        }
    }
}

/// Computes exact 2D Pareto hypervolume dominated in `(accuracy >= ref_min_acc, cost_usd <= ref_max_cost)`.
pub fn compute_accuracy_cost_hypervolume(
    frontier: &[EvaluatedPromptCandidate],
    ref_min_acc: f64,
    ref_max_cost: f64,
) -> f64 {
    let mut pts: Vec<(f64, f64)> = frontier
        .iter()
        .map(|c| (c.objectives.cost_usd, c.objectives.accuracy))
        .filter(|&(cost, acc)| cost < ref_max_cost && acc > ref_min_acc)
        .collect();
    if pts.is_empty() {
        return 0.0;
    }
    // Sort ascending by cost; sweep right accumulating non-dominated rectangles up to `ref_max_cost`.
    pts.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| b.1.total_cmp(&a.1)));

    let mut sky: Vec<(f64, f64)> = Vec::new();
    let mut best_acc = ref_min_acc;
    for (cost, acc) in pts {
        if acc > best_acc {
            sky.push((cost, acc));
            best_acc = acc;
        }
    }

    let mut area = 0.0;
    for i in 0..sky.len() {
        let (cost_i, acc_i) = sky[i];
        let next_cost = sky.get(i + 1).map(|p| p.0).unwrap_or(ref_max_cost);
        area += (next_cost - cost_i).max(0.0) * (acc_i - ref_min_acc).max(0.0);
    }
    area
}
