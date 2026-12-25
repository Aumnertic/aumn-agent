#![forbid(unsafe_code)]

//! Autonomous Goal Planner, Deliberative MCTS/ToT Reasoning, Voyager Skill Crystallizer,
//! and Long-Horizon Overnight `/goal` Supervisor.

pub mod crystallizer;
pub mod htn;
pub mod reasoning;
pub mod supervisor;

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use crystallizer::{
    ConcreteSkillStepCall, CrystallizationCycleReport, CurriculumGeneratorConfig,
    CurriculumRegistry, CurriculumTaskProposal, DriftMigrationHints, EnvironmentDriftKind,
    ExecutionTrajectory, FindingSeverity, MinedWorkflowMotif, MinerConfig, MotifInstance,
    NormalizedTrajectory, ParameterizedStep, ParameterizedWorkflow, PromotionVerdict,
    RegisteredSkillVersion, ReplayCheckResult, SandboxGateConfig, SecurityFinding,
    SkillDomainSyncReport, SkillDriftRepairEngine, SkillFrontmatter, SkillGapDescriptor,
    SkillHealthSnapshot, SkillHtnAdapter, SkillInvocationEvent, SkillLifecycleState,
    SkillMarkdownSynthesizer, SkillParamType, SkillParameterSpec, SkillRepairOutcome,
    SkillRetrievalHit, SkillSandboxGate, SkillTelemetryTracker, StepArgBinding, StepDataFlowEdge,
    SynthesizedSkillArtifact, TelemetryConfig, TrajectoryNormalizer, TrajectoryPatternMiner,
    TrajectoryStep, VoyagerCurriculumGenerator, VoyagerSkillCrystallizer, WorkflowParameterizer,
};
pub use htn::{
    AcceptanceCriterion, AcceptanceSuite, BottleneckNode, CausalLink, CausalThreat, ComparisonOp,
    CompoundTask, ConditionExpr, ContractEvalReport, ContractViolation, CriticalPathReport,
    CriticalPathScheduler, DagNode, DagNodeStatus, DecomposerConfig, DecompositionMethod,
    DecompositionNode, DecompositionNodeKind, DecompositionStepTrace, DecompositionTree,
    DiscrepancyKind, DispatchBatch, DynamicReplanner, DynamicTaskDag, EffectOp, EvidenceItem,
    FluentKey, HtnDecomposer, HtnDomain, HtnGoalPlanner, HtnPlanInspector, HtnPlannerEngine,
    ObservationDiscrepancy, OrderingConstraint, PlanInspectionReport, PlannerSnapshot,
    PrimitiveOperator, ReplanAuditEntry, ReplanConfig, ReplanDecision, RepairStrategy,
    ResourceKind, ResourceQuota, StateDiff, StateSnapshot, StateValue, SubtaskSpec, TaskContract,
    TaskScheduleMetrics, TaskSignature, Term, ThreatResolution, TodoItem, TodoLedger, TodoPriority,
    TodoRollupStats, TodoState, TodoTransitionEvent, VariableBindings, WorldState,
};
pub use reasoning::{
    BeamSearchConfig, CandidateExpansion, CandidateExperiment, ConsensusVoteEvaluator,
    CounterfactualAnalyzer, DeliberationBackend, DeliberationOutcome, DeliberativeReasoner,
    DepthFrontierProfile, DivergenceAnalysis, DomainRolloutSimulator, ErrorCategory,
    ErrorSignature, ErrorSignatureExtractor, EvaluatorWeights, EvidenceRecord, ExperimentDesigner,
    ExperimentUtilityScore, HeuristicValueEvaluator, HtnReasoningBridge, Hypothesis,
    HypothesisConvergenceReport, HypothesisLedger, HypothesisStatus, MctsActionVisit,
    MctsBackpropMode, MctsConfig, MctsEngine, MctsSearchResult, MctsSelectionRule,
    PlanIntervention, PredictionPolarity, PuctPolicy, ReasoningActionProposal,
    ReasoningBridgeConfig, ReflexionConfig, ReflexionLesson, ReflexionMatch, ReflexionMemory,
    RolloutConfig, RolloutOutcome, RolloutStep, SearchDiagnosticsReport, SelectionPolicyConfig,
    StepAttribution, TestablePrediction, ThoughtNode, ThoughtNodeId, ThoughtScoreCard,
    ThoughtSearchProfiler, ThoughtStatus, ThoughtTree, ThoughtTreeStats, ToTSearchMode,
    ToTSearchResult, TranspositionEntry, TreeOfThoughtsExplorer,
};
pub use supervisor::{
    ActionObservationTrace, AdaptiveAsyncPoller, AsyncPollerConfig, BudgetConsumption,
    BudgetVerdict, BurnRateForecast, CheckpointRecord, DefinitionOfDoneGate, DigestDeltaSummary,
    DigestSeverity, DigestThrottleConfig, DodCheckCategory, DodCheckItem, DodGateConfig,
    DodRejectionDirective, DodVerificationReport, DurableCheckpointStore, DurableSessionHeader,
    EscalationTicket, EscalationUrgency, ExternalJobState, HumanActionQuestion,
    IdempotencyReceipt, LoopBreakerConfig, LoopIntervention, MilestoneDigestReporter,
    MilestoneEvent, MorningHandoffPackage, OpenHandsLoopBreaker, OperatorCommand,
    OvernightBudgetGuard, OvernightBudgetLimits, OvernightEscalationRouter,
    OvernightGoalSupervisor, PollScheduleDecision, SessionHeartbeatLease, StructuredDigestPayload,
    StuckPatternKind, SupervisorPhase, SupervisorStepOutcome, TrackedAsyncJob,
};

/// Result alias used across the autonomous planning and execution stack.
pub type AutonomyResult<T> = Result<T, AutonomyError>;

/// Structured domain errors across planning, deliberative search, skill synthesis, and supervision.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum AutonomyError {
    #[error("invalid domain specification: {0}")]
    InvalidDomain(String),

    #[error("unbound variable `{variable}` in context `{context}`")]
    UnboundVariable { variable: String, context: String },

    #[error("contract precondition failed for `{target}`: {details}")]
    ContractFailed { target: String, details: String },

    #[error("HTN decomposition exhausted search budget ({reason})")]
    DecompositionExhausted { reason: String },

    #[error("no applicable HTN decomposition method for compound task `{task}`")]
    NoApplicableMethod { task: String },

    #[error("cycle detected in task dependency graph involving `{node}`")]
    DagCycleDetected { node: String },

    #[error("task node `{0}` not found")]
    NodeNotFound(String),

    #[error("unresolved causal link threat between `{producer}` -> `{consumer}` by `{clobberer}`")]
    UnresolvedCausalThreat {
        producer: String,
        consumer: String,
        clobberer: String,
    },

    #[error("invalid todo-ledger transition for `{item_id}` from {from} to {to}: {reason}")]
    InvalidTodoTransition {
        item_id: String,
        from: String,
        to: String,
        reason: String,
    },

    #[error("replanning budget exceeded after {attempts} attempts (limit {max_attempts})")]
    ReplanBudgetExceeded {
        attempts: usize,
        max_attempts: usize,
    },

    #[error("markdown parse failure at line {line}: {message}")]
    MarkdownParse { line: usize, message: String },

    #[error("serialization or persistence error: {0}")]
    Persistence(String),

    #[error("resource capacity constraint violated for `{resource}`: requested {requested}, cap {capacity}")]
    ResourceCapacityExceeded {
        resource: String,
        requested: u64,
        capacity: u64,
    },
}

/// Top-level specification of an autonomous long-horizon goal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoalSpec {
    pub goal_id: String,
    pub title: String,
    pub objective: String,
    pub root_task: TaskSignature,
    pub deadline_ms: Option<u64>,
    pub priority_weight: u32,
    pub metadata: BTreeMap<String, String>,
}

impl GoalSpec {
    pub fn new(
        goal_id: impl Into<String>,
        title: impl Into<String>,
        objective: impl Into<String>,
        root_task: TaskSignature,
    ) -> Self {
        Self {
            goal_id: goal_id.into(),
            title: title.into(),
            objective: objective.into(),
            root_task,
            deadline_ms: None,
            priority_weight: 100,
            metadata: BTreeMap::new(),
        }
    }

    pub fn with_deadline_ms(mut self, deadline_ms: u64) -> Self {
        self.deadline_ms = Some(deadline_ms);
        self
    }

    pub fn with_priority(mut self, priority_weight: u32) -> Self {
        self.priority_weight = priority_weight;
        self
    }

    pub fn with_meta(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }
}

/// Outcome category reported after executing a primitive operator against the real environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    Succeeded,
    SoftFailure,
    HardFailure,
    TimedOut,
    Cancelled,
}

impl fmt::Display for ExecutionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Succeeded => "succeeded",
            Self::SoftFailure => "soft_failure",
            Self::HardFailure => "hard_failure",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
        };
        f.write_str(label)
    }
}

/// Environment observation captured when a primitive step completes or encounters unexpected drift.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnvironmentFeedback {
    pub node_id: String,
    pub status: ExecutionStatus,
    pub observed_facts: BTreeMap<String, StateValue>,
    pub cleared_facts: Vec<String>,
    pub duration_ms: u64,
    pub diagnostic_summary: String,
    pub artifact_uris: Vec<String>,
    pub timestamp_ms: u64,
}

impl EnvironmentFeedback {
    pub fn success(node_id: impl Into<String>, duration_ms: u64, timestamp_ms: u64) -> Self {
        Self {
            node_id: node_id.into(),
            status: ExecutionStatus::Succeeded,
            observed_facts: BTreeMap::new(),
            cleared_facts: Vec::new(),
            duration_ms,
            diagnostic_summary: String::new(),
            artifact_uris: Vec::new(),
            timestamp_ms,
        }
    }

    pub fn failure(
        node_id: impl Into<String>,
        status: ExecutionStatus,
        diagnostic_summary: impl Into<String>,
        duration_ms: u64,
        timestamp_ms: u64,
    ) -> Self {
        Self {
            node_id: node_id.into(),
            status,
            observed_facts: BTreeMap::new(),
            cleared_facts: Vec::new(),
            duration_ms,
            diagnostic_summary: diagnostic_summary.into(),
            artifact_uris: Vec::new(),
            timestamp_ms,
        }
    }

    pub fn with_observed_fact(
        mut self,
        key: impl Into<String>,
        value: impl Into<StateValue>,
    ) -> Self {
        self.observed_facts.insert(key.into(), value.into());
        self
    }

    pub fn with_cleared_fact(mut self, key: impl Into<String>) -> Self {
        self.cleared_facts.push(key.into());
        self
    }

    pub fn with_artifact(mut self, uri: impl Into<String>) -> Self {
        self.artifact_uris.push(uri.into());
        self
    }
}
