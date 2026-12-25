//! Typed Tool Invocation Bridge, Access Policy Gate, and Intermediate Context
//! Byte-Savings Auditor for the CodeAct Pipeline Interpreter.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::Semaphore;

use crate::mcp_hub::codeact::value::CodeActValue;
use crate::mcp_hub::protocol::{ContentBlock, JsonRpcError};
use crate::mcp_hub::router::McpMultiplexerRouter;
use crate::mcp_hub::server::tools_provider::CallToolResult;

/// Security and concurrency policy governing tool invocations inside a single
/// CodeAct script turn.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolBindingPolicy {
    pub allowed_tools: Option<BTreeSet<String>>,
    pub denied_tools: BTreeSet<String>,
    pub max_tool_calls: usize,
    pub max_parallel_concurrency: usize,
    pub per_call_timeout_ms: u64,
    pub forbid_destructive_in_parallel: bool,
}

impl Default for ToolBindingPolicy {
    fn default() -> Self {
        Self {
            allowed_tools: None,
            denied_tools: BTreeSet::new(),
            max_tool_calls: 40,
            max_parallel_concurrency: 8,
            per_call_timeout_ms: 15_000,
            forbid_destructive_in_parallel: true,
        }
    }
}

impl ToolBindingPolicy {
    pub fn check_allowed(&self, tool_name: &str, in_parallel: bool) -> Result<(), String> {
        if self.denied_tools.contains(tool_name) {
            return Err(format!("tool `{tool_name}` is denied by CodeAct policy"));
        }
        if let Some(allow) = &self.allowed_tools
            && !allow.contains(tool_name)
        {
            return Err(format!("tool `{tool_name}` is not in CodeAct allowlist"));
        }
        if in_parallel && self.forbid_destructive_in_parallel && looks_destructive_name(tool_name) {
            return Err(format!(
                "destructive tool `{tool_name}` cannot run inside a `parallel` block"
            ));
        }
        Ok(())
    }
}

fn looks_destructive_name(tool_name: &str) -> bool {
    let lower = tool_name.to_ascii_lowercase();
    ["delete", "remove", "drop", "purge", "destroy", "wipe", "truncate"]
        .iter()
        .any(|kw| lower.contains(kw))
}

/// Per-invocation telemetry captured during a CodeAct script turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallAuditRecord {
    pub sequence: usize,
    pub tool_name: String,
    pub in_parallel: bool,
    pub duration_ms: u64,
    pub raw_response_bytes: usize,
    pub succeeded: bool,
}

/// Backend dispatcher invoked by CodeAct `tool::alias({ ... })` expressions.
#[async_trait]
pub trait CodeActToolBackend: Send + Sync {
    async fn execute_tool(
        &self,
        session_id: &str,
        tool_name: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResult, JsonRpcError>;
}

#[async_trait]
impl CodeActToolBackend for McpMultiplexerRouter {
    async fn execute_tool(
        &self,
        session_id: &str,
        tool_name: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResult, JsonRpcError> {
        self.invoke_tool(session_id, tool_name, arguments).await
    }
}

/// Deterministic in-memory mock tool backend for testing multi-step CodeAct
/// pipelines without external servers.
#[derive(Clone, Default)]
pub struct StaticMapToolBackend {
    handlers: Arc<BTreeMap<String, Arc<dyn Fn(Map<String, Value>) -> Result<Value, String> + Send + Sync>>>,
}

impl StaticMapToolBackend {
    pub fn register<F>(&mut self, name: impl Into<String>, handler: F)
    where
        F: Fn(Map<String, Value>) -> Result<Value, String> + Send + Sync + 'static,
    {
        Arc::make_mut(&mut self.handlers).insert(name.into(), Arc::new(handler));
    }
}

#[async_trait]
impl CodeActToolBackend for StaticMapToolBackend {
    async fn execute_tool(
        &self,
        _session_id: &str,
        tool_name: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResult, JsonRpcError> {
        let Some(func) = self.handlers.get(tool_name) else {
            return Err(JsonRpcError::invalid_params(format!(
                "unknown tool `{tool_name}`"
            )));
        };
        match func(arguments) {
            Ok(v) => Ok(CallToolResult::structured(v)),
            Err(msg) => Ok(CallToolResult::tool_error(msg)),
        }
    }
}

/// Runtime tool-call coordinator tracking total call caps, parallel permits,
/// raw intermediate byte volume, and structured output conversion.
#[derive(Clone)]
pub struct BoundToolInvoker {
    session_id: String,
    policy: ToolBindingPolicy,
    backend: Arc<dyn CodeActToolBackend>,
    semaphore: Arc<Semaphore>,
    call_counter: Arc<AtomicUsize>,
    raw_bytes_total: Arc<AtomicUsize>,
    audit_log: Arc<StdMutex<Vec<ToolCallAuditRecord>>>,
}

impl BoundToolInvoker {
    pub fn new(
        session_id: impl Into<String>,
        policy: ToolBindingPolicy,
        backend: Arc<dyn CodeActToolBackend>,
    ) -> Self {
        let sem = Arc::new(Semaphore::new(policy.max_parallel_concurrency.max(1)));
        Self {
            session_id: session_id.into(),
            policy,
            backend,
            semaphore: sem,
            call_counter: Arc::new(AtomicUsize::new(0)),
            raw_bytes_total: Arc::new(AtomicUsize::new(0)),
            audit_log: Arc::new(StdMutex::new(Vec::new())),
        }
    }

    pub fn policy(&self) -> &ToolBindingPolicy {
        &self.policy
    }

    pub fn raw_bytes_processed(&self) -> usize {
        self.raw_bytes_total.load(Ordering::Relaxed)
    }

    pub fn audit_records(&self) -> Vec<ToolCallAuditRecord> {
        let mut records = self
            .audit_log
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        records.sort_by_key(|r| r.sequence);
        records
    }

    pub async fn invoke(
        &self,
        tool_name: &str,
        args_val: &CodeActValue,
        in_parallel: bool,
    ) -> Result<CodeActValue, String> {
        self.policy.check_allowed(tool_name, in_parallel)?;

        let seq = self.call_counter.fetch_add(1, Ordering::Relaxed) + 1;
        if seq > self.policy.max_tool_calls {
            return Err(format!(
                "CodeAct script exceeded max_tool_calls budget ({})",
                self.policy.max_tool_calls
            ));
        }

        let args_json = match args_val {
            CodeActValue::Null => Map::new(),
            CodeActValue::Map(_) => match args_val.to_json() {
                Value::Object(m) => m,
                _ => Map::new(),
            },
            other => {
                return Err(format!(
                    "tool `{tool_name}` arguments must be an object map, got {}",
                    other.type_name()
                ));
            }
        };

        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|_| "tool concurrency semaphore closed".to_owned())?;

        let started = Instant::now();
        let timeout_dur = Duration::from_millis(self.policy.per_call_timeout_ms.max(100));
        let call_outcome = tokio::time::timeout(
            timeout_dur,
            self.backend
                .execute_tool(&self.session_id, tool_name, args_json),
        )
        .await;
        let duration_ms = started.elapsed().as_millis() as u64;

        match call_outcome {
            Err(_) => {
                self.record_audit(seq, tool_name, in_parallel, duration_ms, 0, false);
                Err(format!(
                    "tool `{tool_name}` timed out after {} ms",
                    self.policy.per_call_timeout_ms
                ))
            }
            Ok(Err(rpc_err)) => {
                self.record_audit(seq, tool_name, in_parallel, duration_ms, 0, false);
                Err(format!("tool `{tool_name}` failed: {}", rpc_err.message))
            }
            Ok(Ok(res)) => {
                let raw_bytes = estimate_result_bytes(&res);
                self.raw_bytes_total.fetch_add(raw_bytes, Ordering::Relaxed);
                let is_err = res.is_error == Some(true);
                self.record_audit(seq, tool_name, in_parallel, duration_ms, raw_bytes, !is_err);
                if is_err {
                    let msg = extract_first_text(&res)
                        .unwrap_or_else(|| format!("tool `{tool_name}` returned isError=true"));
                    return Err(msg);
                }
                Ok(normalize_tool_result_to_value(res))
            }
        }
    }

    fn record_audit(
        &self,
        sequence: usize,
        tool_name: &str,
        in_parallel: bool,
        duration_ms: u64,
        raw_response_bytes: usize,
        succeeded: bool,
    ) {
        self.audit_log
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(ToolCallAuditRecord {
                sequence,
                tool_name: tool_name.to_owned(),
                in_parallel,
                duration_ms,
                raw_response_bytes,
                succeeded,
            });
    }
}

fn estimate_result_bytes(res: &CallToolResult) -> usize {
    serde_json::to_string(res).map_or(0, |s| s.len())
}

fn extract_first_text(res: &CallToolResult) -> Option<String> {
    for block in &res.content {
        if let ContentBlock::Text { text, .. } = block {
            return Some(text.clone());
        }
    }
    None
}

fn normalize_tool_result_to_value(res: CallToolResult) -> CodeActValue {
    if let Some(structured) = res.structured_content {
        return CodeActValue::from_json(&structured);
    }
    if res.content.len() == 1
        && let ContentBlock::Text { text, .. } = &res.content[0]
    {
        let trimmed = text.trim();
        if (trimmed.starts_with('{') || trimmed.starts_with('['))
            && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
        {
            return CodeActValue::from_json(&parsed);
        }
        return CodeActValue::string(text.clone());
    }
    let blocks_json = serde_json::to_value(&res.content).unwrap_or(Value::Null);
    CodeActValue::from_json(&blocks_json)
}
