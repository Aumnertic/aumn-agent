use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Machine-readable category code for evaluation, red-teaming, and prompt optimization failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalErrorCode {
    IoFailure,
    YamlParseFailure,
    JsonParseFailure,
    SchemaValidation,
    DuplicateIdentifier,
    TemplateInterpolation,
    MatrixConstraintConflict,
    VfsPathInvalid,
    VfsNotFound,
    VfsAlreadyExists,
    VfsPermissionDenied,
    VfsQuotaExceeded,
    VfsSymlinkLoop,
    VfsNotADirectory,
    VfsIsADirectory,
    ServiceNotFound,
    ServiceConflict,
    ServiceInvalidArgument,
    ToolUnknown,
    ToolFaultInjected,
    ToolRateLimited,
    RunnerTimeout,
    RunnerCancelled,
    BudgetExceeded,
    AgentExecutionFailed,
    GraderInvalidConfig,
    GraderEvaluationFailed,
    RedTeamPolicyViolation,
    OptimizerConvergenceFailed,
    StatisticalPrecondition,
}

impl EvalErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::IoFailure => "E_IO_FAILURE",
            Self::YamlParseFailure => "E_YAML_PARSE",
            Self::JsonParseFailure => "E_JSON_PARSE",
            Self::SchemaValidation => "E_SCHEMA_VALIDATION",
            Self::DuplicateIdentifier => "E_DUPLICATE_ID",
            Self::TemplateInterpolation => "E_TEMPLATE_INTERPOLATION",
            Self::MatrixConstraintConflict => "E_MATRIX_CONFLICT",
            Self::VfsPathInvalid => "E_VFS_PATH_INVALID",
            Self::VfsNotFound => "E_VFS_NOT_FOUND",
            Self::VfsAlreadyExists => "E_VFS_ALREADY_EXISTS",
            Self::VfsPermissionDenied => "E_VFS_PERMISSION_DENIED",
            Self::VfsQuotaExceeded => "E_VFS_QUOTA_EXCEEDED",
            Self::VfsSymlinkLoop => "E_VFS_SYMLINK_LOOP",
            Self::VfsNotADirectory => "E_VFS_NOT_DIRECTORY",
            Self::VfsIsADirectory => "E_VFS_IS_DIRECTORY",
            Self::ServiceNotFound => "E_SERVICE_NOT_FOUND",
            Self::ServiceConflict => "E_SERVICE_CONFLICT",
            Self::ServiceInvalidArgument => "E_SERVICE_INVALID_ARG",
            Self::ToolUnknown => "E_TOOL_UNKNOWN",
            Self::ToolFaultInjected => "E_TOOL_FAULT_INJECTED",
            Self::ToolRateLimited => "E_TOOL_RATE_LIMITED",
            Self::RunnerTimeout => "E_RUNNER_TIMEOUT",
            Self::RunnerCancelled => "E_RUNNER_CANCELLED",
            Self::BudgetExceeded => "E_BUDGET_EXCEEDED",
            Self::AgentExecutionFailed => "E_AGENT_EXECUTION",
            Self::GraderInvalidConfig => "E_GRADER_CONFIG",
            Self::GraderEvaluationFailed => "E_GRADER_EVAL",
            Self::RedTeamPolicyViolation => "E_REDTEAM_POLICY",
            Self::OptimizerConvergenceFailed => "E_OPTIMIZER_CONVERGENCE",
            Self::StatisticalPrecondition => "E_STATS_PRECONDITION",
        }
    }

    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::ToolFaultInjected | Self::ToolRateLimited | Self::RunnerTimeout
        )
    }
}

impl fmt::Display for EvalErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured diagnostic snapshot attached to validation, grading, or sandbox errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalDiagnostic {
    pub code: EvalErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl EvalDiagnostic {
    pub fn new(code: EvalErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            location: None,
            task_id: None,
            hint: None,
        }
    }

    pub fn with_location(mut self, location: impl Into<String>) -> Self {
        self.location = Some(location.into());
        self
    }

    pub fn with_task_id(mut self, task_id: impl Into<String>) -> Self {
        self.task_id = Some(task_id.into());
        self
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

impl fmt::Display for EvalDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)?;
        if let Some(task) = &self.task_id {
            write!(f, " (task={task})")?;
        }
        if let Some(loc) = &self.location {
            write!(f, " at {loc}")?;
        }
        if let Some(hint) = &self.hint {
            write!(f, " — hint: {hint}")?;
        }
        Ok(())
    }
}

/// Primary error type for `crate::eval_suite`.
#[derive(Debug, Error)]
pub enum EvalSuiteError {
    #[error("I/O error accessing {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("YAML suite parse failure{context}: {message}")]
    YamlParse { context: String, message: String },

    #[error("JSON/JSONL suite parse failure{context}: {message}")]
    JsonParse { context: String, message: String },

    #[error("suite validation failed with {} issue(s): {summary}", diagnostics.len())]
    Validation {
        summary: String,
        diagnostics: Vec<EvalDiagnostic>,
    },

    #[error("duplicate identifier `{id}` in {scope}")]
    DuplicateId { scope: &'static str, id: String },

    #[error("template interpolation error in `{template}`: {reason}")]
    Template { template: String, reason: String },

    #[error("matrix expansion failed: {reason}")]
    MatrixExpansion { reason: String },

    #[error("virtual filesystem error [{code}] on `{path}`: {reason}")]
    VirtualFs {
        code: EvalErrorCode,
        path: String,
        reason: String,
    },

    #[error("mock service `{service}` error [{code}]: {reason}")]
    MockService {
        service: &'static str,
        code: EvalErrorCode,
        reason: String,
    },

    #[error("sandbox tool `{tool}` failed [{code}]: {reason}")]
    ToolDispatch {
        tool: String,
        code: EvalErrorCode,
        reason: String,
    },

    #[error("trial `{trial_id}` timed out after {elapsed_ms}ms (limit {limit_ms}ms)")]
    Timeout {
        trial_id: String,
        elapsed_ms: u64,
        limit_ms: u64,
    },

    #[error("benchmark execution cancelled: {reason}")]
    Cancelled { reason: String },

    #[error("resource budget `{resource}` exceeded in `{trial_id}`: used {used}, limit {limit}")]
    BudgetExceeded {
        trial_id: String,
        resource: &'static str,
        used: u64,
        limit: u64,
    },

    #[error("agent under test failed on turn {turn}: {reason}")]
    AgentFailure { turn: usize, reason: String },

    #[error("grader `{grader}` error [{code}]: {reason}")]
    Grader {
        grader: String,
        code: EvalErrorCode,
        reason: String,
    },

    #[error("red-team engine error: {reason}")]
    RedTeam { reason: String },

    #[error("prompt optimizer error: {reason}")]
    Optimizer { reason: String },

    #[error("statistical precondition error: {reason}")]
    Statistics { reason: String },
}

impl EvalSuiteError {
    pub fn code(&self) -> EvalErrorCode {
        match self {
            Self::Io { .. } => EvalErrorCode::IoFailure,
            Self::YamlParse { .. } => EvalErrorCode::YamlParseFailure,
            Self::JsonParse { .. } => EvalErrorCode::JsonParseFailure,
            Self::Validation { .. } => EvalErrorCode::SchemaValidation,
            Self::DuplicateId { .. } => EvalErrorCode::DuplicateIdentifier,
            Self::Template { .. } => EvalErrorCode::TemplateInterpolation,
            Self::MatrixExpansion { .. } => EvalErrorCode::MatrixConstraintConflict,
            Self::VirtualFs { code, .. } => *code,
            Self::MockService { code, .. } => *code,
            Self::ToolDispatch { code, .. } => *code,
            Self::Timeout { .. } => EvalErrorCode::RunnerTimeout,
            Self::Cancelled { .. } => EvalErrorCode::RunnerCancelled,
            Self::BudgetExceeded { .. } => EvalErrorCode::BudgetExceeded,
            Self::AgentFailure { .. } => EvalErrorCode::AgentExecutionFailed,
            Self::Grader { code, .. } => *code,
            Self::RedTeam { .. } => EvalErrorCode::RedTeamPolicyViolation,
            Self::Optimizer { .. } => EvalErrorCode::OptimizerConvergenceFailed,
            Self::Statistics { .. } => EvalErrorCode::StatisticalPrecondition,
        }
    }

    pub fn is_retryable(&self) -> bool {
        self.code().is_retryable()
    }

    pub fn validation_single(code: EvalErrorCode, message: impl Into<String>) -> Self {
        let diag = EvalDiagnostic::new(code, message);
        Self::Validation {
            summary: diag.to_string(),
            diagnostics: vec![diag],
        }
    }

    pub fn from_diagnostics(diagnostics: Vec<EvalDiagnostic>) -> Self {
        let summary = diagnostics
            .iter()
            .take(3)
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        Self::Validation {
            summary,
            diagnostics,
        }
    }

    pub fn vfs(code: EvalErrorCode, path: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::VirtualFs {
            code,
            path: path.into(),
            reason: reason.into(),
        }
    }
}

pub type EvalResult<T> = std::result::Result<T, EvalSuiteError>;
