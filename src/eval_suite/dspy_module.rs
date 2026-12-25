use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::eval_suite::dspy_signature::{
    PromptAdapterKind, PromptExample, PromptPrediction, PromptSignature,
};
use crate::eval_suite::error::{EvalResult, EvalSuiteError};
use crate::eval_suite::transcript::TokenUsage;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LmGenerationRequest {
    pub predictor_id: String,
    pub prompt: String,
    pub temperature: f64,
    pub sample_index: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LmGenerationResponse {
    pub completion: String,
    pub usage: TokenUsage,
    pub simulated_latency_ms: f64,
}

/// Abstract language model completion backend powering DSPy modules and optimizers.
#[async_trait]
pub trait LanguageModelBackend: Send + Sync {
    async fn complete(&self, req: &LmGenerationRequest) -> EvalResult<LmGenerationResponse>;
}

type MockLmFn =
    dyn Fn(&LmGenerationRequest) -> EvalResult<LmGenerationResponse> + Send + Sync;

/// Deterministic closure-backed LM backend for offline compilation, optimization tests, and surrogate simulation.
#[derive(Clone)]
pub struct DeterministicLmBackend {
    handler: Arc<MockLmFn>,
}

impl DeterministicLmBackend {
    pub fn new<F>(handler: F) -> Self
    where
        F: Fn(&LmGenerationRequest) -> EvalResult<LmGenerationResponse> + Send + Sync + 'static,
    {
        Self {
            handler: Arc::new(handler),
        }
    }
}

#[async_trait]
impl LanguageModelBackend for DeterministicLmBackend {
    async fn complete(&self, req: &LmGenerationRequest) -> EvalResult<LmGenerationResponse> {
        (self.handler)(req)
    }
}

/// Serializable state of a single learnable DSPy predictor (`instructions` + `demonstrations` + `adapter`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PredictorState {
    pub predictor_id: String,
    pub signature: PromptSignature,
    pub instructions: String,
    pub demonstrations: Vec<PromptExample>,
    pub adapter: PromptAdapterKind,
    pub temperature: f64,
}

impl PredictorState {
    pub fn new(predictor_id: impl Into<String>, signature: PromptSignature) -> Self {
        let instructions = signature.instructions.clone();
        Self {
            predictor_id: predictor_id.into(),
            signature,
            instructions,
            demonstrations: Vec::new(),
            adapter: PromptAdapterKind::ChatDelimiter,
            temperature: 0.0,
        }
    }

    pub fn with_adapter(mut self, adapter: PromptAdapterKind) -> Self {
        self.adapter = adapter;
        self
    }

    pub fn with_temperature(mut self, temperature: f64) -> Self {
        self.temperature = temperature.clamp(0.0, 2.0);
        self
    }

    pub fn render_prompt(&self, inputs: &BTreeMap<String, String>) -> String {
        self.adapter.format_prompt(
            &self.signature,
            Some(&self.instructions),
            &self.demonstrations,
            inputs,
        )
    }

    pub async fn forward_step(
        &self,
        lm: &dyn LanguageModelBackend,
        inputs: &BTreeMap<String, String>,
        sample_index: usize,
    ) -> EvalResult<PromptPrediction> {
        let prompt = self.render_prompt(inputs);
        let started = Instant::now();
        let resp = lm
            .complete(&LmGenerationRequest {
                predictor_id: self.predictor_id.clone(),
                prompt,
                temperature: self.temperature,
                sample_index,
            })
            .await?;
        let wall_ms = started.elapsed().as_secs_f64() * 1000.0;
        let latency_ms = if resp.simulated_latency_ms > 0.0 {
            resp.simulated_latency_ms
        } else {
            wall_ms
        };
        let outputs = self
            .adapter
            .parse_completion(&self.signature, &resp.completion)?;
        Ok(PromptPrediction {
            outputs,
            raw_completion: resp.completion,
            usage: resp.usage,
            latency_ms,
        })
    }
}

/// Trace of a single sub-predictor invocation inside a multi-stage DSPy program.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PredictorStepTrace {
    pub predictor_id: String,
    pub inputs: BTreeMap<String, String>,
    pub prediction: PromptPrediction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgramExecutionTrace {
    pub final_prediction: PromptPrediction,
    pub steps: Vec<PredictorStepTrace>,
    pub total_usage: TokenUsage,
    pub total_latency_ms: f64,
}

/// Portable JSON-serializable compiled prompt artifact analogous to `dspy.Module.save()`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledProgramArtifact {
    pub program_name: String,
    pub compiler_strategy: String,
    pub validation_score: f64,
    pub predictors: BTreeMap<String, PredictorState>,
}

impl CompiledProgramArtifact {
    pub fn to_pretty_json(&self) -> EvalResult<String> {
        serde_json::to_string_pretty(self).map_err(|err| EvalSuiteError::JsonParse {
            context: " serializing CompiledProgramArtifact".to_string(),
            message: err.to_string(),
        })
    }

    pub fn from_json_str(raw: &str) -> EvalResult<Self> {
        serde_json::from_str(raw).map_err(|err| EvalSuiteError::JsonParse {
            context: " deserializing CompiledProgramArtifact".to_string(),
            message: err.to_string(),
        })
    }
}

/// Composable DSPy program trait supporting parameter introspection, state loading, and traced execution.
#[async_trait]
pub trait PromptProgram: Send + Sync {
    fn program_name(&self) -> &str;
    fn named_predictors(&self) -> Vec<PredictorState>;
    fn with_updated_predictors(
        &self,
        updates: &BTreeMap<String, PredictorState>,
    ) -> EvalResult<Arc<dyn PromptProgram>>;
    async fn forward_traced(
        &self,
        lm: &dyn LanguageModelBackend,
        inputs: &BTreeMap<String, String>,
    ) -> EvalResult<ProgramExecutionTrace>;
}

/// Direct single-step `dspy.Predict` module.
#[derive(Debug, Clone)]
pub struct PredictModule {
    state: PredictorState,
}

impl PredictModule {
    pub fn new(predictor_id: impl Into<String>, signature: PromptSignature) -> Self {
        Self {
            state: PredictorState::new(predictor_id, signature),
        }
    }

    pub fn from_state(state: PredictorState) -> Self {
        Self { state }
    }

    pub fn state(&self) -> &PredictorState {
        &self.state
    }
}

#[async_trait]
impl PromptProgram for PredictModule {
    fn program_name(&self) -> &str {
        &self.state.predictor_id
    }

    fn named_predictors(&self) -> Vec<PredictorState> {
        vec![self.state.clone()]
    }

    fn with_updated_predictors(
        &self,
        updates: &BTreeMap<String, PredictorState>,
    ) -> EvalResult<Arc<dyn PromptProgram>> {
        let next = updates
            .get(&self.state.predictor_id)
            .cloned()
            .unwrap_or_else(|| self.state.clone());
        Ok(Arc::new(Self { state: next }))
    }

    async fn forward_traced(
        &self,
        lm: &dyn LanguageModelBackend,
        inputs: &BTreeMap<String, String>,
    ) -> EvalResult<ProgramExecutionTrace> {
        let pred = self.state.forward_step(lm, inputs, 0).await?;
        let usage = pred.usage;
        let latency = pred.latency_ms;
        let step = PredictorStepTrace {
            predictor_id: self.state.predictor_id.clone(),
            inputs: inputs.clone(),
            prediction: pred.clone(),
        };
        Ok(ProgramExecutionTrace {
            final_prediction: pred,
            steps: vec![step],
            total_usage: usage,
            total_latency_ms: latency,
        })
    }
}

/// `dspy.ChainOfThought` module automatically augmenting a signature with intermediate `reasoning`.
#[derive(Debug, Clone)]
pub struct ChainOfThoughtModule {
    state: PredictorState,
}

impl ChainOfThoughtModule {
    pub fn new(predictor_id: impl Into<String>, base_signature: &PromptSignature) -> Self {
        let cot_sig = base_signature.with_prepended_reasoning();
        let mut state = PredictorState::new(predictor_id, cot_sig);
        if !state.instructions.contains("step") {
            state.instructions = format!(
                "{} Think step by step in `reasoning` before producing the final output.",
                state.instructions.trim()
            );
        }
        Self { state }
    }

    pub fn state(&self) -> &PredictorState {
        &self.state
    }
}

#[async_trait]
impl PromptProgram for ChainOfThoughtModule {
    fn program_name(&self) -> &str {
        &self.state.predictor_id
    }

    fn named_predictors(&self) -> Vec<PredictorState> {
        vec![self.state.clone()]
    }

    fn with_updated_predictors(
        &self,
        updates: &BTreeMap<String, PredictorState>,
    ) -> EvalResult<Arc<dyn PromptProgram>> {
        let next = updates
            .get(&self.state.predictor_id)
            .cloned()
            .unwrap_or_else(|| self.state.clone());
        Ok(Arc::new(Self { state: next }))
    }

    async fn forward_traced(
        &self,
        lm: &dyn LanguageModelBackend,
        inputs: &BTreeMap<String, String>,
    ) -> EvalResult<ProgramExecutionTrace> {
        let pred = self.state.forward_step(lm, inputs, 0).await?;
        let usage = pred.usage;
        let latency = pred.latency_ms;
        Ok(ProgramExecutionTrace {
            final_prediction: pred.clone(),
            steps: vec![PredictorStepTrace {
                predictor_id: self.state.predictor_id.clone(),
                inputs: inputs.clone(),
                prediction: pred,
            }],
            total_usage: usage,
            total_latency_ms: latency,
        })
    }
}

/// Multi-stage sequential pipeline feeding each stage's output fields forward into the working context map.
#[derive(Clone)]
pub struct SequentialPromptPipeline {
    name: String,
    stages: Vec<PredictorState>,
}

impl SequentialPromptPipeline {
    pub fn new(name: impl Into<String>, stages: Vec<PredictorState>) -> EvalResult<Self> {
        if stages.is_empty() {
            return Err(EvalSuiteError::Optimizer {
                reason: "SequentialPromptPipeline requires at least one stage".to_string(),
            });
        }
        Ok(Self {
            name: name.into(),
            stages,
        })
    }
}

#[async_trait]
impl PromptProgram for SequentialPromptPipeline {
    fn program_name(&self) -> &str {
        &self.name
    }

    fn named_predictors(&self) -> Vec<PredictorState> {
        self.stages.clone()
    }

    fn with_updated_predictors(
        &self,
        updates: &BTreeMap<String, PredictorState>,
    ) -> EvalResult<Arc<dyn PromptProgram>> {
        let next_stages = self
            .stages
            .iter()
            .map(|s| {
                updates
                    .get(&s.predictor_id)
                    .cloned()
                    .unwrap_or_else(|| s.clone())
            })
            .collect();
        Ok(Arc::new(Self {
            name: self.name.clone(),
            stages: next_stages,
        }))
    }

    async fn forward_traced(
        &self,
        lm: &dyn LanguageModelBackend,
        inputs: &BTreeMap<String, String>,
    ) -> EvalResult<ProgramExecutionTrace> {
        let mut working = inputs.clone();
        let mut steps = Vec::with_capacity(self.stages.len());
        let mut total_usage = TokenUsage::default();
        let mut total_latency_ms = 0.0;
        let mut last_pred = None;

        for stage in &self.stages {
            let stage_inputs = working.clone();
            let pred = stage.forward_step(lm, &stage_inputs, 0).await?;
            total_usage.accumulate(pred.usage);
            total_latency_ms += pred.latency_ms;
            for (k, v) in &pred.outputs {
                working.insert(k.clone(), v.clone());
            }
            steps.push(PredictorStepTrace {
                predictor_id: stage.predictor_id.clone(),
                inputs: stage_inputs,
                prediction: pred.clone(),
            });
            last_pred = Some(pred);
        }

        Ok(ProgramExecutionTrace {
            final_prediction: last_pred.expect("stages non-empty"),
            steps,
            total_usage,
            total_latency_ms,
        })
    }
}
