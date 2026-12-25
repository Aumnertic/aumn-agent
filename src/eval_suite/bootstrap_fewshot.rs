use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::eval_suite::DeterministicRng;
use crate::eval_suite::assertions::char_trigram_jaccard;
use crate::eval_suite::dspy_module::{
    CompiledProgramArtifact, LanguageModelBackend, PredictorState, PromptProgram,
};
use crate::eval_suite::dspy_signature::PromptExample;
use crate::eval_suite::error::EvalResult;
use crate::eval_suite::grader::{Grader, GradingContext};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootstrapFewShotConfig {
    pub max_bootstrapped_demos: usize,
    pub max_labeled_demos: usize,
    pub min_metric_score: f64,
    pub max_demo_token_budget: usize,
    /// Tradeoff in `[0.0, 1.0]` between trace quality (`1.0`) and lexical MMR diversity (`0.0`).
    pub mmr_lambda: f64,
    pub random_search_trials: usize,
    pub target_output_field: String,
    pub seed: u64,
}

impl Default for BootstrapFewShotConfig {
    fn default() -> Self {
        Self {
            max_bootstrapped_demos: 4,
            max_labeled_demos: 2,
            min_metric_score: 0.85,
            max_demo_token_budget: 1_200,
            mmr_lambda: 0.70,
            random_search_trials: 4,
            target_output_field: "answer".to_string(),
            seed: 0xD597_B007_2026_0005,
        }
    }
}

#[derive(Debug, Clone)]
struct CandidateDemo {
    example: PromptExample,
    quality_score: f64,
    bootstrapped: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootstrapCompileReport {
    pub teacher_runs: usize,
    pub successful_traces_harvested: usize,
    pub baseline_val_score: f64,
    pub compiled_val_score: f64,
    pub selected_demos_per_predictor: BTreeMap<String, usize>,
    pub artifact: CompiledProgramArtifact,
}

/// DSPy-inspired `BootstrapFewShot` & `BootstrapFewShotWithRandomSearch` demonstration compiler.
pub struct BootstrapFewShotCompiler {
    pub config: BootstrapFewShotConfig,
}

impl BootstrapFewShotCompiler {
    pub fn new(config: BootstrapFewShotConfig) -> Self {
        Self { config }
    }

    /// Evaluates a `PromptProgram` on `dataset` using `metric`, returning `(mean_score, mean_cost_tokens, mean_latency_ms)`.
    pub async fn evaluate_program(
        &self,
        program: &dyn PromptProgram,
        lm: &dyn LanguageModelBackend,
        dataset: &[PromptExample],
        metric: &dyn Grader,
    ) -> EvalResult<(f64, f64, f64)> {
        if dataset.is_empty() {
            return Ok((0.0, 0.0, 0.0));
        }
        let mut score_sum = 0.0;
        let mut tok_sum = 0.0;
        let mut lat_sum = 0.0;

        for ex in dataset {
            let prompt_repr = ex
                .inputs
                .values()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            let ref_ans = ex.labels.get(&self.config.target_output_field).cloned();

            match program.forward_traced(lm, &ex.inputs).await {
                Ok(trace) => {
                    let out_text = trace
                        .final_prediction
                        .get(&self.config.target_output_field)
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| trace.final_prediction.raw_completion.clone());
                    let mut ctx = GradingContext::from_output(prompt_repr, out_text);
                    if let Some(r) = ref_ans {
                        ctx = ctx.with_reference(r);
                    }
                    let grade = metric.grade(&ctx)?;
                    score_sum += grade.score;
                    tok_sum += trace.total_usage.total_tokens() as f64;
                    lat_sum += trace.total_latency_ms;
                }
                Err(_) => {
                    // Format or parsing error scores 0.0 on this example.
                }
            }
        }

        let n = dataset.len() as f64;
        Ok((score_sum / n, tok_sum / n, lat_sum / n))
    }

    /// Compiles `student` using `teacher` traces over `trainset` and selects the best subset on `valset`.
    pub async fn compile(
        &self,
        student: Arc<dyn PromptProgram>,
        teacher: Option<Arc<dyn PromptProgram>>,
        lm: &dyn LanguageModelBackend,
        trainset: &[PromptExample],
        valset: &[PromptExample],
        metric: &dyn Grader,
    ) -> EvalResult<(Arc<dyn PromptProgram>, BootstrapCompileReport)> {
        let active_teacher = teacher.unwrap_or_else(|| Arc::clone(&student));
        let eval_set = if valset.is_empty() { trainset } else { valset };

        let (baseline_val_score, _, _) = self
            .evaluate_program(student.as_ref(), lm, eval_set, metric)
            .await?;

        let predictors = student.named_predictors();
        let mut pool_by_predictor: BTreeMap<String, Vec<CandidateDemo>> = BTreeMap::new();
        for p in &predictors {
            pool_by_predictor.insert(p.predictor_id.clone(), Vec::new());
        }

        // 1. Harvest high-scoring teacher traces across `trainset`.
        let mut teacher_runs = 0usize;
        let mut harvested = 0usize;

        for ex in trainset {
            teacher_runs += 1;
            let Ok(trace) = active_teacher.forward_traced(lm, &ex.inputs).await else {
                continue;
            };
            let out_text = trace
                .final_prediction
                .get(&self.config.target_output_field)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| trace.final_prediction.raw_completion.clone());
            let prompt_repr = ex
                .inputs
                .values()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            let mut ctx = GradingContext::from_output(prompt_repr, out_text);
            if let Some(r) = ex.labels.get(&self.config.target_output_field) {
                ctx = ctx.with_reference(r.clone());
            }
            let grade = metric.grade(&ctx)?;
            if grade.passed && grade.score + 1e-9 >= self.config.min_metric_score {
                harvested += 1;
                for (step_idx, step) in trace.steps.iter().enumerate() {
                    if let Some(pool) = pool_by_predictor.get_mut(&step.predictor_id) {
                        pool.push(CandidateDemo {
                            example: PromptExample {
                                example_id: format!("{}::boot_{step_idx}", ex.example_id),
                                inputs: step.inputs.clone(),
                                labels: step.prediction.outputs.clone(),
                                tags: vec!["bootstrapped".to_string()],
                            },
                            quality_score: grade.score,
                            bootstrapped: true,
                        });
                    }
                }
            }
        }

        // 2. Supplement each predictor pool with raw labeled training examples whose fields match the signature.
        for pred in &predictors {
            if let Some(pool) = pool_by_predictor.get_mut(&pred.predictor_id) {
                for ex in trainset {
                    let has_inputs = pred
                        .signature
                        .inputs
                        .iter()
                        .all(|f| ex.inputs.contains_key(&f.name));
                    let has_outputs = pred
                        .signature
                        .outputs
                        .iter()
                        .filter(|f| f.name != "reasoning")
                        .all(|f| ex.labels.contains_key(&f.name));
                    if has_inputs && has_outputs {
                        let mut labels = ex.labels.clone();
                        if pred.signature.outputs.iter().any(|f| f.name == "reasoning")
                            && !labels.contains_key("reasoning")
                        {
                            labels.insert(
                                "reasoning".to_string(),
                                "Derived directly from verified input context.".to_string(),
                            );
                        }
                        pool.push(CandidateDemo {
                            example: PromptExample {
                                example_id: format!("{}::labeled", ex.example_id),
                                inputs: ex.inputs.clone(),
                                labels,
                                tags: vec!["labeled".to_string()],
                            },
                            quality_score: 0.80,
                            bootstrapped: false,
                        });
                    }
                }
            }
        }

        // 3. Evaluate deterministic MMR selection + `random_search_trials` seeded subsets on `eval_set`.
        let mut best_program = Arc::clone(&student);
        let mut best_score = baseline_val_score;
        let mut best_states: BTreeMap<String, PredictorState> = predictors
            .iter()
            .map(|p| (p.predictor_id.clone(), p.clone()))
            .collect();

        let search_rounds = self.config.random_search_trials.max(1);
        let mut rng = DeterministicRng::new(self.config.seed);

        for round in 0..search_rounds {
            let mut candidate_states = BTreeMap::new();
            for pred in &predictors {
                let mut pool = pool_by_predictor
                    .get(&pred.predictor_id)
                    .cloned()
                    .unwrap_or_default();
                if round > 0 {
                    rng.shuffle(&mut pool);
                }
                let demos = select_demos_mmr(
                    &pool,
                    self.config.max_bootstrapped_demos,
                    self.config.max_labeled_demos,
                    self.config.max_demo_token_budget,
                    self.config.mmr_lambda,
                );
                let mut updated = pred.clone();
                updated.demonstrations = demos;
                candidate_states.insert(pred.predictor_id.clone(), updated);
            }

            let cand_prog = student.with_updated_predictors(&candidate_states)?;
            let (val_score, _, _) = self
                .evaluate_program(cand_prog.as_ref(), lm, eval_set, metric)
                .await?;
            if val_score > best_score + 1e-9 || (round == 0 && val_score >= best_score) {
                best_score = val_score;
                best_program = cand_prog;
                best_states = candidate_states;
            }
        }

        let selected_counts: BTreeMap<String, usize> = best_states
            .iter()
            .map(|(k, v)| (k.clone(), v.demonstrations.len()))
            .collect();

        let artifact = CompiledProgramArtifact {
            program_name: student.program_name().to_owned(),
            compiler_strategy: "BootstrapFewShot+MMR".to_string(),
            validation_score: best_score,
            predictors: best_states,
        };

        Ok((
            best_program,
            BootstrapCompileReport {
                teacher_runs,
                successful_traces_harvested: harvested,
                baseline_val_score,
                compiled_val_score: best_score,
                selected_demos_per_predictor: selected_counts,
                artifact,
            },
        ))
    }
}

/// Selects up to `max_boot + max_labeled` demonstrations under `token_budget` maximizing MMR quality-diversity.
fn select_demos_mmr(
    pool: &[CandidateDemo],
    max_boot: usize,
    max_labeled: usize,
    token_budget: usize,
    lambda: f64,
) -> Vec<PromptExample> {
    let mut selected: Vec<PromptExample> = Vec::new();
    let mut selected_reprs: Vec<String> = Vec::new();
    let mut used = vec![false; pool.len()];
    let mut boot_count = 0usize;
    let mut labeled_count = 0usize;
    let mut tokens_used = 0usize;

    let reprs: Vec<String> = pool
        .iter()
        .map(|c| {
            c.example
                .inputs
                .values()
                .cloned()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();

    loop {
        if boot_count >= max_boot && labeled_count >= max_labeled {
            break;
        }
        let mut best_idx = None;
        let mut best_mmr = f64::NEG_INFINITY;

        for (idx, cand) in pool.iter().enumerate() {
            if used[idx] {
                continue;
            }
            if cand.bootstrapped && boot_count >= max_boot {
                continue;
            }
            if !cand.bootstrapped && labeled_count >= max_labeled {
                continue;
            }
            let est_toks = cand.example.estimated_tokens();
            if tokens_used + est_toks > token_budget {
                continue;
            }

            let max_sim = selected_reprs
                .iter()
                .map(|s| char_trigram_jaccard(&reprs[idx], s))
                .fold(0.0_f64, f64::max);
            let mmr = lambda * cand.quality_score - (1.0 - lambda) * max_sim;
            if mmr > best_mmr {
                best_mmr = mmr;
                best_idx = Some(idx);
            }
        }

        let Some(chosen) = best_idx else {
            break;
        };
        used[chosen] = true;
        if pool[chosen].bootstrapped {
            boot_count += 1;
        } else {
            labeled_count += 1;
        }
        tokens_used += pool[chosen].example.estimated_tokens();
        selected_reprs.push(reprs[chosen].clone());
        selected.push(pool[chosen].example.clone());
    }

    selected
}
