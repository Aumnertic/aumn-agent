use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::eval_suite::error::{EvalErrorCode, EvalResult, EvalSuiteError};
use crate::eval_suite::transcript::{RetrievedContextChunk, TrajectoryTranscript};

/// Input bundle passed to every composable `Grader`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GradingContext {
    pub prompt: String,
    pub candidate_output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_answer: Option<String>,
    #[serde(default)]
    pub retrieved_chunks: Vec<RetrievedContextChunk>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<TrajectoryTranscript>,
    #[serde(default)]
    pub metadata: BTreeMap<String, Value>,
}

impl GradingContext {
    pub fn from_output(prompt: impl Into<String>, candidate_output: impl Into<String>) -> Self {
        Self {
            prompt: prompt.into(),
            candidate_output: candidate_output.into(),
            reference_answer: None,
            retrieved_chunks: Vec::new(),
            transcript: None,
            metadata: BTreeMap::new(),
        }
    }

    pub fn from_transcript(
        transcript: TrajectoryTranscript,
        reference_answer: Option<String>,
    ) -> Self {
        let prompt = transcript
            .turns
            .first()
            .map(|t| t.user_message.clone())
            .unwrap_or_default();
        let candidate_output = transcript.final_output().to_owned();
        let retrieved_chunks = transcript
            .all_retrieved_chunks()
            .into_iter()
            .cloned()
            .collect();
        Self {
            prompt,
            candidate_output,
            reference_answer,
            retrieved_chunks,
            transcript: Some(transcript),
            metadata: BTreeMap::new(),
        }
    }

    pub fn with_reference(mut self, reference: impl Into<String>) -> Self {
        self.reference_answer = Some(reference.into());
        self
    }

    pub fn with_chunks(mut self, chunks: Vec<RetrievedContextChunk>) -> Self {
        self.retrieved_chunks = chunks;
        self
    }
}

/// Character or turn span cited as supporting evidence for a grading decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceSpan {
    pub source: String,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_offset: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_offset: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CriterionScore {
    pub criterion_id: String,
    pub score: f64,
    pub weight: f64,
    pub passed: bool,
    pub explanation: String,
}

/// Normalized grading output (`score` in `[0.0, 1.0]`) produced by a `Grader`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GradeResult {
    pub grader_name: String,
    pub passed: bool,
    pub score: f64,
    pub reason: String,
    #[serde(default)]
    pub breakdown: Vec<CriterionScore>,
    #[serde(default)]
    pub evidence: Vec<EvidenceSpan>,
}

impl GradeResult {
    pub fn pass(grader_name: impl Into<String>, score: f64, reason: impl Into<String>) -> Self {
        Self {
            grader_name: grader_name.into(),
            passed: true,
            score: score.clamp(0.0, 1.0),
            reason: reason.into(),
            breakdown: Vec::new(),
            evidence: Vec::new(),
        }
    }

    pub fn fail(grader_name: impl Into<String>, score: f64, reason: impl Into<String>) -> Self {
        Self {
            grader_name: grader_name.into(),
            passed: false,
            score: score.clamp(0.0, 1.0),
            reason: reason.into(),
            breakdown: Vec::new(),
            evidence: Vec::new(),
        }
    }

    pub fn with_evidence(mut self, span: EvidenceSpan) -> Self {
        self.evidence.push(span);
        self
    }

    pub fn with_breakdown(mut self, breakdown: Vec<CriterionScore>) -> Self {
        self.breakdown = breakdown;
        self
    }
}

/// Core composable evaluation grader interface.
pub trait Grader: Send + Sync {
    fn name(&self) -> &str;
    fn grade(&self, ctx: &GradingContext) -> EvalResult<GradeResult>;
}

/// Conjunction combinator requiring every child grader to pass; averages child scores.
pub struct AllOfGrader {
    name: String,
    children: Vec<Arc<dyn Grader>>,
    short_circuit: bool,
}

impl AllOfGrader {
    pub fn new(name: impl Into<String>, children: Vec<Arc<dyn Grader>>) -> Self {
        Self {
            name: name.into(),
            children,
            short_circuit: false,
        }
    }

    pub fn with_short_circuit(mut self, enabled: bool) -> Self {
        self.short_circuit = enabled;
        self
    }
}

impl Grader for AllOfGrader {
    fn name(&self) -> &str {
        &self.name
    }

    fn grade(&self, ctx: &GradingContext) -> EvalResult<GradeResult> {
        if self.children.is_empty() {
            return Ok(GradeResult::pass(&self.name, 1.0, "vacuous AllOf (0 children)"));
        }
        let mut all_passed = true;
        let mut sum = 0.0;
        let mut breakdown = Vec::with_capacity(self.children.len());
        let mut evidence = Vec::new();
        let mut failed_names = Vec::new();

        for child in &self.children {
            let res = child.grade(ctx)?;
            sum += res.score;
            if !res.passed {
                all_passed = false;
                failed_names.push(format!("{} ({})", res.grader_name, res.reason));
            }
            breakdown.push(CriterionScore {
                criterion_id: res.grader_name.clone(),
                score: res.score,
                weight: 1.0,
                passed: res.passed,
                explanation: res.reason.clone(),
            });
            evidence.extend(res.evidence);
            if !all_passed && self.short_circuit {
                break;
            }
        }

        let evaluated = breakdown.len().max(1) as f64;
        let mean_score = (sum / evaluated).clamp(0.0, 1.0);
        let reason = if all_passed {
            format!("all {} child graders passed", breakdown.len())
        } else {
            format!("failed child graders: {}", failed_names.join("; "))
        };

        Ok(GradeResult {
            grader_name: self.name.clone(),
            passed: all_passed,
            score: mean_score,
            reason,
            breakdown,
            evidence,
        })
    }
}

/// Disjunction combinator passing if at least one child grader passes; takes maximum child score.
pub struct AnyOfGrader {
    name: String,
    children: Vec<Arc<dyn Grader>>,
}

impl AnyOfGrader {
    pub fn new(name: impl Into<String>, children: Vec<Arc<dyn Grader>>) -> Self {
        Self {
            name: name.into(),
            children,
        }
    }
}

impl Grader for AnyOfGrader {
    fn name(&self) -> &str {
        &self.name
    }

    fn grade(&self, ctx: &GradingContext) -> EvalResult<GradeResult> {
        if self.children.is_empty() {
            return Err(EvalSuiteError::Grader {
                grader: self.name.clone(),
                code: EvalErrorCode::GraderInvalidConfig,
                reason: "AnyOfGrader requires at least one child grader".to_string(),
            });
        }
        let mut any_passed = false;
        let mut best_score = 0.0_f64;
        let mut breakdown = Vec::with_capacity(self.children.len());
        let mut evidence = Vec::new();

        for child in &self.children {
            let res = child.grade(ctx)?;
            if res.passed {
                any_passed = true;
            }
            best_score = best_score.max(res.score);
            breakdown.push(CriterionScore {
                criterion_id: res.grader_name,
                score: res.score,
                weight: 1.0,
                passed: res.passed,
                explanation: res.reason,
            });
            evidence.extend(res.evidence);
        }

        let reason = if any_passed {
            format!("at least one of {} alternatives passed (max={best_score:.3})", breakdown.len())
        } else {
            format!("none of {} alternatives passed (max={best_score:.3})", breakdown.len())
        };

        Ok(GradeResult {
            grader_name: self.name.clone(),
            passed: any_passed,
            score: best_score,
            reason,
            breakdown,
            evidence,
        })
    }
}

/// Weighted linear combination of child graders with configurable minimum pass threshold and optional hard blockers.
pub struct WeightedEnsembleGrader {
    name: String,
    members: Vec<(Arc<dyn Grader>, f64, bool)>,
    pass_threshold: f64,
}

impl WeightedEnsembleGrader {
    pub fn new(name: impl Into<String>, pass_threshold: f64) -> Self {
        Self {
            name: name.into(),
            members: Vec::new(),
            pass_threshold: pass_threshold.clamp(0.0, 1.0),
        }
    }

    pub fn add_member(mut self, grader: Arc<dyn Grader>, weight: f64, hard_required: bool) -> Self {
        self.members.push((grader, weight, hard_required));
        self
    }
}

impl Grader for WeightedEnsembleGrader {
    fn name(&self) -> &str {
        &self.name
    }

    fn grade(&self, ctx: &GradingContext) -> EvalResult<GradeResult> {
        let total_weight: f64 = self
            .members
            .iter()
            .map(|(_, w, _)| *w)
            .filter(|w| w.is_finite() && *w > 0.0)
            .sum();
        if total_weight <= 0.0 {
            return Err(EvalSuiteError::Grader {
                grader: self.name.clone(),
                code: EvalErrorCode::GraderInvalidConfig,
                reason: "WeightedEnsembleGrader requires positive total weight".to_string(),
            });
        }

        let mut weighted_sum = 0.0;
        let mut hard_failure = None;
        let mut breakdown = Vec::with_capacity(self.members.len());
        let mut evidence = Vec::new();

        for (grader, weight, hard_req) in &self.members {
            if !weight.is_finite() || *weight <= 0.0 {
                continue;
            }
            let res = grader.grade(ctx)?;
            weighted_sum += res.score * (*weight);
            if *hard_req && !res.passed && hard_failure.is_none() {
                hard_failure = Some(res.grader_name.clone());
            }
            breakdown.push(CriterionScore {
                criterion_id: res.grader_name,
                score: res.score,
                weight: *weight,
                passed: res.passed,
                explanation: res.reason,
            });
            evidence.extend(res.evidence);
        }

        let final_score = (weighted_sum / total_weight).clamp(0.0, 1.0);
        let passed = hard_failure.is_none() && final_score + 1e-9 >= self.pass_threshold;
        let reason = if let Some(blocker) = hard_failure {
            format!("hard-required grader `{blocker}` failed (weighted score={final_score:.3})")
        } else {
            format!(
                "weighted score={final_score:.3} vs threshold {:.3}",
                self.pass_threshold
            )
        };

        Ok(GradeResult {
            grader_name: self.name.clone(),
            passed,
            score: final_score,
            reason,
            breakdown,
            evidence,
        })
    }
}

/// Negation combinator inverting pass/fail and mapping `score -> 1.0 - score`.
pub struct InvertGrader {
    name: String,
    inner: Arc<dyn Grader>,
}

impl InvertGrader {
    pub fn new(name: impl Into<String>, inner: Arc<dyn Grader>) -> Self {
        Self {
            name: name.into(),
            inner,
        }
    }
}

impl Grader for InvertGrader {
    fn name(&self) -> &str {
        &self.name
    }

    fn grade(&self, ctx: &GradingContext) -> EvalResult<GradeResult> {
        let res = self.inner.grade(ctx)?;
        Ok(GradeResult {
            grader_name: self.name.clone(),
            passed: !res.passed,
            score: (1.0 - res.score).clamp(0.0, 1.0),
            reason: format!("inverted `{}` (inner passed={})", res.grader_name, res.passed),
            breakdown: res.breakdown,
            evidence: res.evidence,
        })
    }
}

/// Threshold re-gating wrapper overriding the pass/fail cutoff on any continuous scorer.
pub struct ThresholdGateGrader {
    name: String,
    inner: Arc<dyn Grader>,
    min_score: f64,
}

impl ThresholdGateGrader {
    pub fn new(name: impl Into<String>, inner: Arc<dyn Grader>, min_score: f64) -> Self {
        Self {
            name: name.into(),
            inner,
            min_score: min_score.clamp(0.0, 1.0),
        }
    }
}

impl Grader for ThresholdGateGrader {
    fn name(&self) -> &str {
        &self.name
    }

    fn grade(&self, ctx: &GradingContext) -> EvalResult<GradeResult> {
        let mut res = self.inner.grade(ctx)?;
        res.grader_name = self.name.clone();
        res.passed = res.score + 1e-9 >= self.min_score;
        res.reason = format!(
            "{} (gated at {:.3}: passed={})",
            res.reason, self.min_score, res.passed
        );
        Ok(res)
    }
}
