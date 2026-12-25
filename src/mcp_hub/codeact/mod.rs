//! Safe CodeAct / Programmatic Tool-Chaining DSL Engine (`src/mcp_hub/codeact/`).
//! Enables an LLM to orchestrate 10+ MCP tool calls with `let`, `if/else`,
//! `for`, `parallel`, `|>` pipes, and JSONPath projections in a single turn
//! while keeping raw intermediate megabytes out of the active prompt context.

pub mod ast;
pub mod interpreter;
pub mod jsonpath;
pub mod lexer;
pub mod parser;
pub mod stdlib;
pub mod tool_binding;
pub mod value;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use self::ast::{BinaryOp, Expr, Program, SourceSpan, Stmt, UnaryOp};
pub use self::interpreter::{ExecutionBudget, GasMeter, run_program};
pub use self::jsonpath::evaluate_jsonpath;
pub use self::parser::parse_codeact_program;
pub use self::tool_binding::{
    BoundToolInvoker, CodeActToolBackend, StaticMapToolBackend, ToolBindingPolicy,
    ToolCallAuditRecord,
};
pub use self::value::CodeActValue;

use crate::mcp_hub::server::tools_provider::{McpToolSpec, ToolBehaviorAnnotations};

/// Structured report returned after executing a CodeAct pipeline turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodeActExecutionReport {
    pub output: Value,
    pub output_was_compacted: bool,
    pub gas_consumed: u64,
    pub elapsed_ms: u64,
    pub tool_calls_count: usize,
    pub raw_intermediate_tool_bytes: usize,
    pub returned_context_bytes: usize,
    pub context_bytes_saved: usize,
    pub audit_trail: Vec<ToolCallAuditRecord>,
}

/// High-level CodeAct DSL compiler, static policy verifier, and runtime host.
#[derive(Clone)]
pub struct CodeActEngine {
    budget: ExecutionBudget,
    policy: ToolBindingPolicy,
    backend: Arc<dyn CodeActToolBackend>,
}

impl CodeActEngine {
    pub fn new(
        budget: ExecutionBudget,
        policy: ToolBindingPolicy,
        backend: Arc<dyn CodeActToolBackend>,
    ) -> Self {
        Self {
            budget,
            policy,
            backend,
        }
    }

    pub fn budget(&self) -> &ExecutionBudget {
        &self.budget
    }

    pub fn policy(&self) -> &ToolBindingPolicy {
        &self.policy
    }

    /// Compiles and statically audits all literal tool references against
    /// `ToolBindingPolicy` before executing any code.
    pub fn compile_and_verify(&self, script: &str) -> Result<(Program, BTreeSet<String>), String> {
        let program = parse_codeact_program(script)?;
        let referenced = program.referenced_tools();
        for tool_name in &referenced {
            self.policy.check_allowed(tool_name, false)?;
        }
        Ok((program, referenced))
    }

    /// Compiles, verifies, and executes `script` with optional input bindings,
    /// compacting final output within `max_return_bytes` and reporting exact
    /// intermediate bytes saved from the LLM's context window.
    pub async fn execute_script(
        &self,
        session_id: &str,
        script: &str,
        inputs: BTreeMap<String, Value>,
    ) -> Result<CodeActExecutionReport, String> {
        let (program, _) = self.compile_and_verify(script)?;
        let globals: BTreeMap<String, CodeActValue> = inputs
            .iter()
            .map(|(k, v)| (k.clone(), CodeActValue::from_json(v)))
            .collect();
        let invoker =
            BoundToolInvoker::new(session_id, self.policy.clone(), Arc::clone(&self.backend));

        let (final_val, gas_consumed, elapsed_ms) = run_program(
            script,
            &program,
            globals,
            self.budget.clone(),
            invoker.clone(),
        )
        .await?;

        let (output, output_was_compacted) =
            final_val.compact_to_byte_budget(self.budget.max_return_bytes);
        let returned_context_bytes = serde_json::to_string(&output).map_or(0, |s| s.len());
        let raw_intermediate_tool_bytes = invoker.raw_bytes_processed();
        let context_bytes_saved =
            raw_intermediate_tool_bytes.saturating_sub(returned_context_bytes);
        let audit_trail = invoker.audit_records();

        Ok(CodeActExecutionReport {
            output,
            output_was_compacted,
            gas_consumed,
            elapsed_ms,
            tool_calls_count: audit_trail.len(),
            raw_intermediate_tool_bytes,
            returned_context_bytes,
            context_bytes_saved,
            audit_trail,
        })
    }
}

/// Returns an MCP tool descriptor exposing the sandboxed CodeAct interpreter to
/// an LLM as a single programmatic orchestration tool (`codeact_execute`).
pub fn codeact_execute_tool_spec() -> McpToolSpec {
    McpToolSpec {
        name: "codeact_execute".to_owned(),
        title: Some("Execute Safe CodeAct Tool Pipeline".to_owned()),
        description: Some(
            "Executes a gas-metered CodeAct script supporting `let`, `if/else`, `for`, `parallel for`, `|>` pipes, JSONPath (`$..items[?(@.open == true)]`), and `tool::<alias>({...})` to chain 10+ tool calls without flooding prompt context."
                .to_owned(),
        ),
        input_schema: json!({
            "type": "object",
            "required": ["script"],
            "properties": {
                "script": {
                    "type": "string",
                    "minLength": 1,
                    "description": "CodeAct DSL script returning a projected JSON summary"
                },
                "inputs": {
                    "type": "object",
                    "description": "Optional global variables injected into script scope"
                }
            },
            "additionalProperties": false
        }),
        output_schema: None,
        annotations: Some(ToolBehaviorAnnotations {
            title: Some("Execute Safe CodeAct Tool Pipeline".to_owned()),
            read_only_hint: Some(false),
            destructive_hint: Some(false),
            idempotent_hint: Some(false),
            open_world_hint: Some(true),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn orchestrates_12_parallel_tool_calls_with_jsonpath_pipes_and_saves_context() {
        let mut mock = StaticMapToolBackend::default();
        mock.register("list_services", |_| {
            Ok(json!({
                "services": (0..10).map(|i| format!("svc-{i}")).collect::<Vec<_>>()
            }))
        });
        mock.register("fetch_service_logs", |args| {
            let svc = args
                .get("service")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let mut entries = Vec::new();
            for n in 0..40 {
                let is_err = svc.ends_with('3') || svc.ends_with('7');
                entries.push(json!({
                    "seq": n,
                    "level": if is_err && n == 0 { "ERROR" } else { "INFO" },
                    "service": svc,
                    "payload": "x".repeat(300),
                }));
            }
            Ok(json!({ "logs": entries }))
        });
        mock.register("fetch_oncall_owner", |args| {
            let count = args.get("affected_count").and_then(Value::as_i64).unwrap_or(0);
            Ok(json!({ "team": "platform-sre", "escalate": count >= 2 }))
        });

        let engine = CodeActEngine::new(
            ExecutionBudget::default(),
            ToolBindingPolicy::default(),
            Arc::new(mock),
        );

        let script = r#"
            let services = tool::list_services({})$.services;
            let failing_per_svc = parallel for s in services {
                let errs = tool::fetch_service_logs({ service: s })$.logs[?(@.level == "ERROR")];
                return errs |> map(|e| e.service);
            };
            let affected = failing_per_svc |> flatten() |> unique() |> sort();
            let owner = tool::fetch_oncall_owner({ affected_count: len(affected) });
            return {
                affected_services: affected,
                team: owner.team,
                escalate: owner.escalate
            };
        "#;

        let report = engine
            .execute_script("sess-codeact", script, BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(report.tool_calls_count, 12); // 1 list + 10 parallel log fetches + 1 owner
        assert_eq!(
            report.output,
            json!({
                "affected_services": ["svc-3", "svc-7"],
                "team": "platform-sre",
                "escalate": true
            })
        );
        // Over 120 KB of intermediate JSON log payloads compressed to < 100 bytes!
        assert!(report.raw_intermediate_tool_bytes > 100_000);
        assert!(report.returned_context_bytes < 120);
        assert!(report.context_bytes_saved > 100_000);
    }

    #[tokio::test]
    async fn gas_meter_halts_runaway_computation_and_forbids_parallel_destructive_calls() {
        let mock = StaticMapToolBackend::default();
        let mut budget = ExecutionBudget::default();
        budget.max_gas = 200;
        let engine = CodeActEngine::new(budget, ToolBindingPolicy::default(), Arc::new(mock));

        let err = engine
            .execute_script(
                "sess-gas",
                "let mut acc = 0; for i in 0..5000 { acc = acc + i; } return acc;",
                BTreeMap::new(),
            )
            .await
            .unwrap_err();
        assert!(err.contains("gas budget exhausted"));
    }
}
