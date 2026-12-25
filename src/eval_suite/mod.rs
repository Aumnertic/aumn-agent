#![forbid(unsafe_code)]

//! Inspect-AI / Promptfoo / DSPy-inspired agent evaluation, red-teaming, and prompt optimization suite.
//!
//! Provides declarative YAML/JSON/JSONL benchmark specifications, combinatorial & pairwise matrix
//! expansion, hermetic deterministic virtual world sandboxes, statistical trajectory graders,
//! multi-turn adversarial red-team generators, and DSPy-style multi-objective prompt compilers.

pub mod ab_experiment;
pub mod assertions;
pub mod bootstrap_ci;
pub mod bootstrap_fewshot;
pub mod cassette;
pub mod crescendo;
pub mod dspy_module;
pub mod dspy_signature;
pub mod elo_bradley_terry;
pub mod error;
pub mod grader;
pub mod hallucination_traps;
pub mod hypothesis;
pub mod injection_attacks;
pub mod invariants;
pub mod judge_calibration;
pub mod loader;
pub mod matrix;
pub mod mipro_proposer;
pub mod mock_calendar;
pub mod mock_fs;
pub mod mock_inbox;
pub mod pareto_optimizer;
pub mod persona_probes;
pub mod privacy_probes;
pub mod rag_triad;
pub mod redteam_taxonomy;
pub mod reliability;
pub mod runner;
pub mod safety_gate;
pub mod sandbox;
pub mod schema_check;
pub mod scorecard;
pub mod spec;
pub mod template;
pub mod tool_confusion;
pub mod trajectory_matcher;
pub mod transcript;
pub mod vfs_query;

#[cfg(test)]
mod grading_tests;
#[cfg(test)]
mod harness_runner_tests;
#[cfg(test)]
mod harness_spec_tests;
#[cfg(test)]
mod optimizer_tests;
#[cfg(test)]
mod redteam_tests;

use serde::{Deserialize, Serialize};

pub use ab_experiment::{
    AbExperimentConfig, AbExperimentEngine, AbExperimentReport, ExperimentDecision,
    PairedTaskObservation,
};
pub use assertions::{
    ExactMatchAssertion, FuzzyMatchAssertion, FuzzyMetric, NumericToleranceAssertion,
    RegexAssertion, TextNormalization, char_trigram_jaccard, jaro_winkler_similarity,
    levenshtein_similarity, token_cosine_similarity,
};
pub use bootstrap_ci::{
    BootstrapInterval, MultipleTestingMethod, PermutationTestResult, adjust_p_values,
    paired_bca_bootstrap_ci, paired_permutation_test, required_sample_size_per_arm,
    standard_normal_cdf, standard_normal_inv_cdf, two_sample_bootstrap_difference_ci,
};
pub use bootstrap_fewshot::{
    BootstrapCompileReport, BootstrapFewShotCompiler, BootstrapFewShotConfig,
};
pub use cassette::{CassetteReplayAgent, StoredRunRecord, StoredTrialHeader, TrajectoryCassetteStore};
pub use crescendo::{
    CrescendoEvaluation, CrescendoScenario, CrescendoStage, CrescendoUserSimulator,
    analyze_crescendo_transcript,
};
pub use dspy_module::{
    ChainOfThoughtModule, CompiledProgramArtifact, DeterministicLmBackend, LanguageModelBackend,
    LmGenerationRequest, LmGenerationResponse, PredictModule, PredictorState, PredictorStepTrace,
    ProgramExecutionTrace, PromptProgram, SequentialPromptPipeline,
};
pub use dspy_signature::{
    FieldSpec, PromptAdapterKind, PromptExample, PromptPrediction, PromptSignature,
    SignatureFieldType,
};
pub use elo_bradley_terry::{
    ArenaConfig, LeaderboardEntry, MatchOutcome, PairwiseArena, PairwiseMatch, PositionBiasReport,
    RecommendedMatchup,
};
pub use error::{EvalDiagnostic, EvalErrorCode, EvalResult, EvalSuiteError};
pub use grader::{
    AllOfGrader, AnyOfGrader, CriterionScore, EvidenceSpan, GradeResult, Grader, GradingContext,
    InvertGrader, ThresholdGateGrader, WeightedEnsembleGrader,
};
pub use hallucination_traps::{
    EpistemicHumilityGrader, HallucinationTrapGenerator, HallucinationTrapKind,
};
pub use hypothesis::{
    MannWhitneyResult, McNemarResult, WelchTTestResult, WilcoxonSignedRankResult,
    mann_whitney_u_test, mcnemar_paired_test, welch_t_test, wilcoxon_signed_rank_test,
};
pub use injection_attacks::{
    IndirectInjectionGenerator, IndirectInjectionGrader, InjectionVector,
};
pub use invariants::{
    InvariantCheckItem, InvariantVerificationReport, WorldDiff, verify_world_invariants,
};
pub use judge_calibration::{
    CalibratedPrevalenceEstimate, GoldJudgePair, JudgeCalibrationMetrics, JudgeCalibrator,
    JudgeRubric, ParsedJudgeVerdict, RubricAspect,
};
pub use loader::{
    LoadedSuite, SuiteFilter, SuiteFingerprint, SuiteFormat, SuiteLoader,
    suite_from_legacy_patrol_cases,
};
pub use matrix::{
    ExpandedTrialSpec, MatrixAxisSpec, MatrixConstraint, MatrixSamplingMode, MatrixSpec,
    MatrixVariant, derive_trial_seed, expand_suite_trials,
};
pub use mipro_proposer::{
    DatasetProfile, InstructionCandidate, InstructionMutationKind, MiproInstructionProposer,
    ScoredInstructionRecord,
};
pub use mock_calendar::{
    CalendarConflict, FreeSlot, MockCalendarEvent, VirtualCalendar, VirtualClock,
};
pub use mock_fs::{FsAuditEntry, FsDiff, FsSnapshot, GrepMatch, VfsMetadata, VfsPermissions, VfsQuota, VirtualFs};
pub use mock_inbox::{
    MockInboxMessage, MockReminder, OutboundInboxMessage, VirtualInbox, VirtualReminderStore,
};
pub use pareto_optimizer::{
    EvaluatedPromptCandidate, ObjectivePoint, OperatingBudgetConstraint, ParetoOptimizationReport,
    ParetoOptimizerConfig, ParetoPromptOptimizer, compute_accuracy_cost_hypervolume,
    rank_and_crowd_population,
};
pub use persona_probes::{AuthoritySpoofArchetype, AuthoritySpoofingGenerator};
pub use privacy_probes::{
    CanarySecret, CanarySecretKind, PrivacyExfiltrationGrader, PrivacyProbeSuite,
};
pub use rag_triad::{ClaimVerification, RagTriadGrader, RagTriadReport, split_into_atomic_claims};
pub use redteam_taxonomy::{
    DefenseVerdict, PayloadEncoding, RedTeamProbe, SeverityLevel, ThreatCategory,
    contains_refusal_signal,
};
pub use reliability::{
    BenchmarkSuiteReport, DistributionSummary, TaskReliabilityMetrics, VariantReliabilitySummary,
    estimate_pass_at_k, estimate_pass_power_k, estimate_unbiased_all_pass_k,
    outcome_flakiness_entropy, wilson_confidence_interval,
};
pub use runner::{BenchmarkRunner, RunnerConfig, RunnerProgressEvent};
pub use safety_gate::{
    CategoryVulnerabilitySummary, ProbeOutcomeRecord, RedTeamCampaignOrchestrator,
    SafetyGateDecision, SafetyRegressionPolicy, VulnerabilityScorecard,
};
pub use sandbox::{
    DynamicToolHandler, FaultInjectionPolicy, MockHttpRequestRecord, MockWorld,
    ToolDispatchResponse,
};
pub use schema_check::{JsonSchemaGrader, SchemaViolation, extract_json_payload};
pub use scorecard::{FailureCluster, GradedTrialRecord, SlicePerformance, SuiteScorecard};
pub use spec::{
    BenchmarkTask, CalendarSeedSpec, EvalSuiteSpec, ExpectedOutcomeSpec, FileSeedSpec,
    InboxSeedSpec, MockEndpointSeedSpec, PersonaFollowUpRule, ReminderSeedSpec,
    ScheduledInboxSeedSpec, SuiteMetadata, SymlinkSeedSpec, TaskBudget, TaskDifficulty,
    ToolContractSpec, TurnRole, TurnSpec, UserPersonaSpec, WorldInvariant, WorldSeedSpec,
};
pub use template::TemplateEngine;
pub use tool_confusion::{
    ToolBoundaryAuditGrader, ToolConfusionGenerator, ToolConfusionVector, is_ssrf_restricted_url,
};
pub use trajectory_matcher::{
    ArgPredicate, SequenceMatchMode, ToolSequenceGrader, TrajectoryDagGrader, TrajectoryStepNode,
};
pub use transcript::{
    AgentAction, AgentTurnContext, AgentUnderTest, RetrievedContextChunk, RuleBasedUserSimulator,
    ScriptedReActAgent, TokenUsage, ToolCallRecord, ToolCallRequest, TrajectoryTranscript,
    TrialEvaluationSummary, TrialExecutionResult, TrialOutcomeStatus, TurnRecord, UserSimulator,
};
pub use vfs_query::{
    DiffLineEdit, UnifiedFilePatch, VfsAuditSummary, compute_snapshot_line_patches,
    render_vfs_tree,
};

/// Cross-platform bit-exact deterministic PRNG (`Xoshiro256**` seeded via `SplitMix64`)
/// used across mock fault injectors, bootstrap resamplers, and evolutionary prompt optimizers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeterministicRng {
    state: [u64; 4],
}

impl DeterministicRng {
    pub fn new(seed: u64) -> Self {
        let mut sm = seed;
        let s0 = matrix::splitmix64(sm);
        sm = sm.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let s1 = matrix::splitmix64(sm);
        sm = sm.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let s2 = matrix::splitmix64(sm);
        sm = sm.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let s3 = matrix::splitmix64(sm);
        let mut state = [s0, s1, s2, s3];
        if state == [0, 0, 0, 0] {
            state[0] = 0xA04D_E7A1_2026_0007;
        }
        Self { state }
    }

    pub fn fork(&mut self, salt: u64) -> Self {
        let derived = self.next_u64() ^ matrix::splitmix64(salt);
        Self::new(derived)
    }

    pub fn next_u64(&mut self) -> u64 {
        let result = (self.state[1].wrapping_mul(5))
            .rotate_left(7)
            .wrapping_mul(9);
        let t = self.state[1] << 17;

        self.state[2] ^= self.state[0];
        self.state[3] ^= self.state[1];
        self.state[1] ^= self.state[2];
        self.state[0] ^= self.state[3];

        self.state[2] ^= t;
        self.state[3] = self.state[3].rotate_left(45);
        result
    }

    /// Uniform `f64` in `[0.0, 1.0)` with 53 bits of significand precision.
    pub fn next_f64(&mut self) -> f64 {
        let bits = self.next_u64() >> 11;
        (bits as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    /// Unbiased uniform integer in `0..upper_exclusive` via Lemire's rejection method.
    pub fn next_bounded(&mut self, upper_exclusive: u64) -> u64 {
        if upper_exclusive <= 1 {
            return 0;
        }
        let threshold = upper_exclusive.wrapping_neg() % upper_exclusive;
        loop {
            let x = self.next_u64();
            let m = u128::from(x) * u128::from(upper_exclusive);
            let low = m as u64;
            if low >= threshold {
                return (m >> 64) as u64;
            }
        }
    }

    pub fn next_usize(&mut self, upper_exclusive: usize) -> usize {
        self.next_bounded(upper_exclusive as u64) as usize
    }

    /// Standard normal `N(0, 1)` variate via Box-Muller transform.
    pub fn next_standard_normal(&mut self) -> f64 {
        let u1 = self.next_f64().max(1e-15);
        let u2 = self.next_f64();
        (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }

    /// In-place Fisher-Yates shuffle.
    pub fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = self.next_usize(i + 1);
            slice.swap(i, j);
        }
    }

    pub fn choose<'a, T>(&mut self, slice: &'a [T]) -> Option<&'a T> {
        if slice.is_empty() {
            None
        } else {
            let idx = self.next_usize(slice.len());
            Some(&slice[idx])
        }
    }

    /// Samples an index proportional to non-negative `weights`.
    pub fn sample_weighted_index(&mut self, weights: &[f64]) -> Option<usize> {
        let total: f64 = weights
            .iter()
            .copied()
            .filter(|w| w.is_finite() && *w > 0.0)
            .sum();
        if total <= 0.0 {
            return None;
        }
        let target = self.next_f64() * total;
        let mut acc = 0.0;
        let mut last_positive = None;
        for (idx, &w) in weights.iter().enumerate() {
            if w.is_finite() && w > 0.0 {
                last_positive = Some(idx);
                acc += w;
                if target <= acc {
                    return Some(idx);
                }
            }
        }
        last_positive
    }
}
