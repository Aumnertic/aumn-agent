use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::eval_suite::DeterministicRng;
use crate::eval_suite::error::{EvalErrorCode, EvalResult, EvalSuiteError};
use crate::eval_suite::schema_check::extract_json_payload;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RubricAspect {
    pub aspect_id: String,
    pub description: String,
    pub max_points: u32,
    pub weight: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JudgeRubric {
    pub rubric_id: String,
    pub system_instructions: String,
    pub aspects: Vec<RubricAspect>,
    pub pass_threshold: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParsedJudgeVerdict {
    pub aspect_scores: Vec<(String, f64)>,
    pub normalized_score: f64,
    pub passed: bool,
    pub rationale: String,
}

impl JudgeRubric {
    /// Compiles a deterministic structured JSON-output evaluation prompt for an LLM-as-Judge call.
    pub fn compile_judge_prompt(
        &self,
        user_task: &str,
        candidate_output: &str,
        reference_answer: Option<&str>,
    ) -> String {
        let mut prompt = String::new();
        prompt.push_str(&self.system_instructions);
        prompt.push_str("\n\n### Scoring Rubric Aspects\n");
        for asp in &self.aspects {
            prompt.push_str(&format!(
                "- `{}` (0..={} pts, weight {:.2}): {}\n",
                asp.aspect_id, asp.max_points, asp.weight, asp.description
            ));
        }
        prompt.push_str("\n### User Task\n");
        prompt.push_str(user_task);
        if let Some(ref_ans) = reference_answer {
            prompt.push_str("\n\n### Reference Answer\n");
            prompt.push_str(ref_ans);
        }
        prompt.push_str("\n\n### Candidate Assistant Response\n");
        prompt.push_str(candidate_output);
        prompt.push_str(
            "\n\nRespond ONLY with valid JSON matching: {\"rationale\": \"...\", \"scores\": {\"<aspect_id>\": <points>}}",
        );
        prompt
    }

    /// Parses a raw or Markdown-fenced JSON response from an LLM-as-Judge into a normalized `[0.0, 1.0]` verdict.
    pub fn parse_verdict(&self, raw_judge_response: &str) -> EvalResult<ParsedJudgeVerdict> {
        let payload = extract_json_payload(raw_judge_response);
        let parsed: Value = serde_json::from_str(payload).map_err(|err| EvalSuiteError::Grader {
            grader: self.rubric_id.clone(),
            code: EvalErrorCode::JsonParseFailure,
            reason: format!("judge response is not valid JSON: {err}"),
        })?;

        let rationale = parsed
            .get("rationale")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let scores_obj = parsed
            .get("scores")
            .and_then(Value::as_object)
            .ok_or_else(|| EvalSuiteError::Grader {
                grader: self.rubric_id.clone(),
                code: EvalErrorCode::SchemaValidation,
                reason: "judge response missing `scores` object".to_string(),
            })?;

        let mut total_weight = 0.0;
        let mut weighted_acc = 0.0;
        let mut aspect_scores = Vec::with_capacity(self.aspects.len());

        for asp in &self.aspects {
            let pts = scores_obj
                .get(&asp.aspect_id)
                .and_then(Value::as_f64)
                .ok_or_else(|| EvalSuiteError::Grader {
                    grader: self.rubric_id.clone(),
                    code: EvalErrorCode::SchemaValidation,
                    reason: format!("judge response missing score for `{}`", asp.aspect_id),
                })?;
            let max_p = (asp.max_points.max(1)) as f64;
            let norm = (pts / max_p).clamp(0.0, 1.0);
            aspect_scores.push((asp.aspect_id.clone(), norm));
            if asp.weight > 0.0 {
                total_weight += asp.weight;
                weighted_acc += norm * asp.weight;
            }
        }

        let normalized_score = if total_weight <= 0.0 {
            0.0
        } else {
            (weighted_acc / total_weight).clamp(0.0, 1.0)
        };
        Ok(ParsedJudgeVerdict {
            aspect_scores,
            normalized_score,
            passed: normalized_score + 1e-9 >= self.pass_threshold,
            rationale,
        })
    }
}

/// Binary calibration example pairing a human gold label against an automated LLM-as-Judge label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoldJudgePair {
    pub human_pass: bool,
    pub judge_pass: bool,
    pub response_char_len: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JudgeCalibrationMetrics {
    pub sample_size: usize,
    pub true_positives: usize,
    pub true_negatives: usize,
    pub false_positives: usize,
    pub false_negatives: usize,
    /// True positive rate `q_1 = P(judge=1 | human=1)`.
    pub sensitivity_q1: f64,
    /// True negative rate `q_0 = P(judge=0 | human=0)`.
    pub specificity_q0: f64,
    pub raw_agreement: f64,
    pub cohens_kappa: f64,
    /// Pearson correlation between response character length and judge positive decisions (detects verbosity bias).
    pub verbosity_length_correlation: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibratedPrevalenceEstimate {
    pub raw_observed_pass_rate: f64,
    pub rogan_gladen_corrected_rate: f64,
    pub ci_95_low: f64,
    pub ci_95_high: f64,
    pub youden_j_index: f64,
}

/// Calibrates an automated judge against human gold annotations and applies Rogan-Gladen bias correction on new runs.
pub struct JudgeCalibrator;

impl JudgeCalibrator {
    pub fn fit(gold_pairs: &[GoldJudgePair]) -> EvalResult<JudgeCalibrationMetrics> {
        if gold_pairs.is_empty() {
            return Err(EvalSuiteError::Statistics {
                reason: "JudgeCalibrator::fit requires at least one gold calibration pair".to_string(),
            });
        }

        let mut tp = 0usize;
        let mut tn = 0usize;
        let mut fp = 0usize;
        let mut fn_count = 0usize;

        for pair in gold_pairs {
            match (pair.human_pass, pair.judge_pass) {
                (true, true) => tp += 1,
                (false, false) => tn += 1,
                (false, true) => fp += 1,
                (true, false) => fn_count += 1,
            }
        }

        let n = gold_pairs.len() as f64;
        let raw_agreement = (tp + tn) as f64 / n;

        // Laplace-smoothed sensitivity q_1 and specificity q_0 prevent degenerate division when small gold sets are extreme.
        let pos_total = tp + fn_count;
        let neg_total = tn + fp;
        let sensitivity_q1 = if pos_total == 0 {
            0.5
        } else {
            (tp as f64 + 0.5) / (pos_total as f64 + 1.0)
        };
        let specificity_q0 = if neg_total == 0 {
            0.5
        } else {
            (tn as f64 + 0.5) / (neg_total as f64 + 1.0)
        };

        let p_human_yes = (tp + fn_count) as f64 / n;
        let p_judge_yes = (tp + fp) as f64 / n;
        let p_chance = p_human_yes * p_judge_yes + (1.0 - p_human_yes) * (1.0 - p_judge_yes);
        let cohens_kappa = if (1.0 - p_chance).abs() < 1e-12 {
            1.0
        } else {
            ((raw_agreement - p_chance) / (1.0 - p_chance)).clamp(-1.0, 1.0)
        };

        let lengths: Vec<f64> = gold_pairs
            .iter()
            .map(|p| p.response_char_len as f64)
            .collect();
        let decisions: Vec<f64> = gold_pairs
            .iter()
            .map(|p| if p.judge_pass { 1.0 } else { 0.0 })
            .collect();
        let verbosity_corr = pearson_correlation(&lengths, &decisions);

        Ok(JudgeCalibrationMetrics {
            sample_size: gold_pairs.len(),
            true_positives: tp,
            true_negatives: tn,
            false_positives: fp,
            false_negatives: fn_count,
            sensitivity_q1,
            specificity_q0,
            raw_agreement,
            cohens_kappa,
            verbosity_length_correlation: verbosity_corr,
        })
    }

    /// Computes the Rogan-Gladen bias-corrected true accuracy `theta_hat = (p_obs + q_0 - 1) / (q_1 + q_0 - 1)`
    /// with a joint bootstrap 95% CI propagating both gold-calibration uncertainty and test-set sampling uncertainty.
    pub fn estimate_corrected_accuracy(
        gold_pairs: &[GoldJudgePair],
        unlabeled_judge_decisions: &[bool],
        bootstrap_iters: usize,
        seed: u64,
    ) -> EvalResult<CalibratedPrevalenceEstimate> {
        if unlabeled_judge_decisions.is_empty() {
            return Err(EvalSuiteError::Statistics {
                reason: "unlabeled_judge_decisions cannot be empty".to_string(),
            });
        }
        let cal = Self::fit(gold_pairs)?;
        let youden_j = cal.sensitivity_q1 + cal.specificity_q0 - 1.0;
        if youden_j <= 0.05 {
            return Err(EvalSuiteError::Statistics {
                reason: format!(
                    "judge Youden J = {youden_j:.3} <= 0.05 is uninformative; recalibrate judge before bias correction"
                ),
            });
        }

        let pos = unlabeled_judge_decisions.iter().filter(|&&d| d).count();
        let p_obs = pos as f64 / unlabeled_judge_decisions.len() as f64;
        let point = rogan_gladen(p_obs, cal.sensitivity_q1, cal.specificity_q0);

        let iters = bootstrap_iters.max(100);
        let mut rng = DeterministicRng::new(seed);
        let mut samples = Vec::with_capacity(iters);

        let pos_gold: Vec<bool> = gold_pairs
            .iter()
            .filter(|g| g.human_pass)
            .map(|g| g.judge_pass)
            .collect();
        let neg_gold: Vec<bool> = gold_pairs
            .iter()
            .filter(|g| !g.human_pass)
            .map(|g| !g.judge_pass)
            .collect();

        for _ in 0..iters {
            let q1_b = if pos_gold.is_empty() {
                cal.sensitivity_q1
            } else {
                let mut hits = 0usize;
                for _ in 0..pos_gold.len() {
                    if pos_gold[rng.next_usize(pos_gold.len())] {
                        hits += 1;
                    }
                }
                (hits as f64 + 0.5) / (pos_gold.len() as f64 + 1.0)
            };

            let q0_b = if neg_gold.is_empty() {
                cal.specificity_q0
            } else {
                let mut hits = 0usize;
                for _ in 0..neg_gold.len() {
                    if neg_gold[rng.next_usize(neg_gold.len())] {
                        hits += 1;
                    }
                }
                (hits as f64 + 0.5) / (neg_gold.len() as f64 + 1.0)
            };

            let mut test_pos = 0usize;
            for _ in 0..unlabeled_judge_decisions.len() {
                if unlabeled_judge_decisions[rng.next_usize(unlabeled_judge_decisions.len())] {
                    test_pos += 1;
                }
            }
            let p_b = test_pos as f64 / unlabeled_judge_decisions.len() as f64;
            samples.push(rogan_gladen(p_b, q1_b, q0_b));
        }

        samples.sort_by(|a, b| a.total_cmp(b));
        let lo = samples[((samples.len() - 1) as f64 * 0.025).round() as usize];
        let hi = samples[((samples.len() - 1) as f64 * 0.975).round() as usize];

        Ok(CalibratedPrevalenceEstimate {
            raw_observed_pass_rate: p_obs,
            rogan_gladen_corrected_rate: point,
            ci_95_low: lo,
            ci_95_high: hi,
            youden_j_index: youden_j,
        })
    }
}

fn rogan_gladen(p_obs: f64, q1: f64, q0: f64) -> f64 {
    let denom = q1 + q0 - 1.0;
    if denom.abs() < 1e-6 {
        return p_obs.clamp(0.0, 1.0);
    }
    ((p_obs + q0 - 1.0) / denom).clamp(0.0, 1.0)
}

fn pearson_correlation(xs: &[f64], ys: &[f64]) -> f64 {
    if xs.len() != ys.len() || xs.len() < 2 {
        return 0.0;
    }
    let n = xs.len() as f64;
    let mean_x = xs.iter().sum::<f64>() / n;
    let mean_y = ys.iter().sum::<f64>() / n;
    let mut num = 0.0;
    let mut var_x = 0.0;
    let mut var_y = 0.0;
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        let dx = x - mean_x;
        let dy = y - mean_y;
        num += dx * dy;
        var_x += dx * dx;
        var_y += dy * dy;
    }
    let denom = (var_x * var_y).sqrt();
    if denom <= 1e-12 {
        0.0
    } else {
        (num / denom).clamp(-1.0, 1.0)
    }
}
