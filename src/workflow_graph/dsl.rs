use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::workflow_graph::budget::ExecutionBudget;
use crate::workflow_graph::channels::{
    LastValueConflictPolicy, ListDedupPolicy, MapMergePolicy,
};
use crate::workflow_graph::error::{TopologyError, WorkflowError, WorkflowResult};
use crate::workflow_graph::expr_eval::{
    CompiledExpression, CompiledRouteRule, ExpressionRouter,
};
use crate::workflow_graph::graph::{CompiledGraph, StateGraph};
use crate::workflow_graph::registry::{
    NodeExecutionOutput, NodeExecutionRequest, RawNodeHandler, RoutingDirective,
};
use crate::workflow_graph::resilience::{
    BackoffSchedule, NodeRetryPolicy, ResilientNode,
};
use crate::workflow_graph::topology::CyclePolicy;
use crate::workflow_graph::types::{
    ChannelKey, NodeId, NodeMetadata, StatePatch,
};

/// Serialization format accepted and emitted by the declarative workflow DSL compiler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DslFormat {
    Auto,
    Toml,
    Yaml,
    Json,
}

/// Top-level declarative workflow graph specification parseable from TOML, YAML, or JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowDslSpec {
    pub workflow_id: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default = "default_true")]
    pub allow_cycles: bool,
    #[serde(default)]
    pub strict_channels: bool,
    #[serde(default)]
    pub budget: Option<DslBudgetSpec>,
    #[serde(default)]
    pub channels: Vec<DslChannelSpec>,
    #[serde(default)]
    pub nodes: Vec<DslNodeSpec>,
    #[serde(default)]
    pub edges: Vec<DslStaticEdgeSpec>,
    #[serde(default)]
    pub conditional_edges: Vec<DslConditionalEdgeSpec>,
    #[serde(default)]
    pub barrier_edges: Vec<DslBarrierEdgeSpec>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DslBudgetSpec {
    pub max_supersteps: Option<u64>,
    pub max_node_invocations: Option<u64>,
    pub workflow_timeout_ms: Option<u64>,
    pub superstep_timeout_ms: Option<u64>,
    pub default_node_timeout_ms: Option<u64>,
    pub max_tokens: Option<u64>,
    pub max_cost_micros: Option<u64>,
}

impl DslBudgetSpec {
    pub fn into_execution_budget(self) -> ExecutionBudget {
        let mut b = ExecutionBudget::default();
        if let Some(steps) = self.max_supersteps {
            b = b.with_max_supersteps(steps);
        }
        if let Some(inv) = self.max_node_invocations {
            b = b.with_max_node_invocations(inv);
        }
        if let Some(wf_ms) = self.workflow_timeout_ms {
            b = b.with_workflow_timeout(Duration::from_millis(wf_ms));
        }
        if let Some(step_ms) = self.superstep_timeout_ms {
            b = b.with_superstep_timeout(Duration::from_millis(step_ms));
        }
        if let Some(node_ms) = self.default_node_timeout_ms {
            b = b.with_default_node_timeout(Duration::from_millis(node_ms));
        }
        if let Some(toks) = self.max_tokens {
            b = b.with_max_tokens(toks);
        }
        if let Some(cost) = self.max_cost_micros {
            b = b.with_max_cost_micros(cost);
        }
        b
    }
}

/// Declarative state channel definition inside `WorkflowDslSpec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DslChannelSpec {
    LastValue {
        name: String,
        #[serde(default)]
        conflict_policy: LastValueConflictPolicy,
    },
    AppendList {
        name: String,
        #[serde(default)]
        dedup_field: Option<String>,
        #[serde(default)]
        max_items: Option<usize>,
    },
    MergeMap {
        name: String,
        #[serde(default)]
        merge_policy: MapMergePolicy,
    },
    Topic {
        name: String,
        #[serde(default = "default_one_u64")]
        retention_supersteps: u64,
    },
    EphemeralBarrier {
        name: String,
        expected_producers: Vec<String>,
    },
}

fn default_one_u64() -> u64 {
    1
}

/// Declarative retry decorator attached to a DSL node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DslRetrySpec {
    pub max_attempts: u32,
    #[serde(default = "default_backoff_ms")]
    pub initial_backoff_ms: u64,
    #[serde(default)]
    pub exponential: bool,
}

fn default_backoff_ms() -> u64 {
    25
}

/// Declarative conditional human-in-the-loop interrupt attached to a DSL node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DslInterruptGateSpec {
    pub interrupt_id: String,
    pub prompt: String,
    /// Optional boolean expression (`expr_eval`); when omitted, always triggers.
    #[serde(default)]
    pub when_expr: Option<String>,
}

/// Action implementation behavior for a declarative DSL vertex.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DslNodeOperation {
    /// No-op synchronization / pass-through node.
    Passthrough,
    /// Assign static JSON literal values to target channels.
    AssignLiterals {
        values: BTreeMap<String, Value>,
    },
    /// Evaluate safe `expr_eval` formulas against current state and write results into channels.
    ComputeExpressions {
        expressions: BTreeMap<String, String>,
    },
    /// Render `{{channel_name}}` placeholders into `target_channel`.
    RenderTemplate {
        target_channel: String,
        template: String,
    },
    /// Delegate execution to a named host-registered Rust `DslHostHandler`.
    HostCallback {
        handler_name: String,
        #[serde(default)]
        params: Value,
    },
}

/// Declarative node entry in `WorkflowDslSpec`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DslNodeSpec {
    pub id: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub concurrency_group: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub action: DslNodeOperation,
    #[serde(default)]
    pub retry: Option<DslRetrySpec>,
    #[serde(default)]
    pub interrupt_gate: Option<DslInterruptGateSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DslStaticEdgeSpec {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DslRouteRuleSpec {
    pub when: String,
    pub branch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DslConditionalEdgeSpec {
    pub source: String,
    #[serde(default)]
    pub rules: Vec<DslRouteRuleSpec>,
    /// Optional direct expression evaluating to a branch key string (alternative to `rules`).
    #[serde(default)]
    pub branch_expr: Option<String>,
    #[serde(default)]
    pub default_branch: Option<String>,
    pub branches: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DslBarrierEdgeSpec {
    pub sources: Vec<String>,
    pub target: String,
}

/// Host callback interface allowing compiled DSL workflows to invoke native Rust tools/agents.
#[async_trait]
pub trait DslHostHandler: Send + Sync {
    async fn invoke(
        &self,
        request: NodeExecutionRequest,
        params: &Value,
    ) -> WorkflowResult<NodeExecutionOutput>;
}

/// Async closure adapter for `DslHostHandler`.
pub struct ClosureDslHostHandler<F> {
    func: F,
}

impl<F> ClosureDslHostHandler<F> {
    pub fn new(func: F) -> Self {
        Self { func }
    }
}

#[async_trait]
impl<F, Fut> DslHostHandler for ClosureDslHostHandler<F>
where
    F: Fn(NodeExecutionRequest, Value) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = WorkflowResult<NodeExecutionOutput>> + Send + 'static,
{
    async fn invoke(
        &self,
        request: NodeExecutionRequest,
        params: &Value,
    ) -> WorkflowResult<NodeExecutionOutput> {
        (self.func)(request, params.clone()).await
    }
}

/// Registry binding named `HostCallback` identifiers referenced by DSL specifications
/// to concrete Rust `DslHostHandler` implementations.
#[derive(Clone, Default)]
pub struct DslHostRegistry {
    handlers: BTreeMap<String, Arc<dyn DslHostHandler>>,
}

impl DslHostRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<F, Fut>(&mut self, name: impl Into<String>, handler: F) -> &mut Self
    where
        F: Fn(NodeExecutionRequest, Value) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = WorkflowResult<NodeExecutionOutput>> + Send + 'static,
    {
        self.handlers
            .insert(name.into(), Arc::new(ClosureDslHostHandler::new(handler)));
        self
    }

    pub fn register_object(
        &mut self,
        name: impl Into<String>,
        handler: Arc<dyn DslHostHandler>,
    ) -> &mut Self {
        self.handlers.insert(name.into(), handler);
        self
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn DslHostHandler>> {
        self.handlers.get(name).cloned()
    }
}

enum CompiledDslAction {
    Passthrough,
    AssignLiterals(BTreeMap<ChannelKey, Value>),
    ComputeExpressions(Vec<(ChannelKey, CompiledExpression)>),
    RenderTemplate {
        target: ChannelKey,
        template: String,
    },
    HostCallback {
        handler: Arc<dyn DslHostHandler>,
        params: Value,
    },
}

struct CompiledDslInterruptGate {
    interrupt_id: String,
    prompt: String,
    when_expr: Option<CompiledExpression>,
}

struct CompiledDslNodeHandler {
    action: CompiledDslAction,
    interrupt_gate: Option<CompiledDslInterruptGate>,
}

#[async_trait]
impl RawNodeHandler for CompiledDslNodeHandler {
    async fn execute(&self, request: NodeExecutionRequest) -> WorkflowResult<NodeExecutionOutput> {
        let mut out = match &self.action {
            CompiledDslAction::Passthrough => NodeExecutionOutput::empty(),
            CompiledDslAction::AssignLiterals(map) => {
                let mut patch = StatePatch::new();
                for (k, v) in map {
                    patch.insert_raw(k.clone(), v.clone());
                }
                NodeExecutionOutput::from_patch(patch)
            }
            CompiledDslAction::ComputeExpressions(exprs) => {
                let mut patch = StatePatch::new();
                for (target_key, expr) in exprs {
                    let computed = expr.evaluate(&request.state_view)?;
                    patch.insert_raw(target_key.clone(), computed);
                }
                NodeExecutionOutput::from_patch(patch)
            }
            CompiledDslAction::RenderTemplate { target, template } => {
                let rendered = interpolate_template(template, &request.state_view);
                let mut patch = StatePatch::new();
                patch.insert_raw(target.clone(), Value::String(rendered));
                NodeExecutionOutput::from_patch(patch)
            }
            CompiledDslAction::HostCallback { handler, params } => {
                handler.invoke(request.clone(), params).await?
            }
        };

        if let Some(gate) = &self.interrupt_gate
            && matches!(out.directive, RoutingDirective::FollowGraphEdges)
        {
            // Preview post-node state so `when_expr` can inspect freshly computed channels!
            let mut preview_map = request.state_view.raw_channels().clone();
            for (k, v) in &out.patch.updates {
                preview_map.insert(k.clone(), v.clone());
            }
            let preview_view = crate::workflow_graph::state_store::GraphStateView::new(
                request.state_view.version().next(),
                request.superstep,
                preview_map,
                request.state_view.ready_barriers().clone(),
            );

            let should_pause = match &gate.when_expr {
                Some(cond) => cond.evaluate_bool(&preview_view)?,
                None => true,
            };
            if should_pause {
                out.directive = RoutingDirective::RequestInterrupt {
                    interrupt_id: gate.interrupt_id.clone(),
                    prompt: gate.prompt.clone(),
                    payload: serde_json::to_value(&out.patch.updates)?,
                };
            }
        }

        Ok(out)
    }
}

fn interpolate_template(
    template: &str,
    view: &crate::workflow_graph::state_store::GraphStateView,
) -> String {
    let mut rendered = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open_idx) = rest.find("{{") {
        rendered.push_str(&rest[..open_idx]);
        let after_open = &rest[open_idx + 2..];
        if let Some(close_idx) = after_open.find("}}") {
            let expr_str = after_open[..close_idx].trim();
            if let Ok(compiled) = CompiledExpression::compile(expr_str)
                && let Ok(val) = compiled.evaluate(view)
            {
                match val {
                    Value::String(s) => rendered.push_str(&s),
                    Value::Null => {}
                    other => rendered.push_str(&other.to_string()),
                }
            }
            rest = &after_open[close_idx + 2..];
        } else {
            rendered.push_str(&rest[open_idx..]);
            rest = "";
            break;
        }
    }
    rendered.push_str(rest);
    rendered
}

/// Multi-format declarative TOML / YAML / JSON parser and compiler targeting `CompiledGraph<Value>`.
pub struct WorkflowDslCompiler;

impl WorkflowDslCompiler {
    /// Parses a `WorkflowDslSpec` from TOML, YAML, or JSON text.
    pub fn parse_spec(source: &str, format: DslFormat) -> WorkflowResult<WorkflowDslSpec> {
        let trimmed = source.trim();
        let resolved_fmt = match format {
            DslFormat::Auto => detect_dsl_format(trimmed),
            explicit => explicit,
        };

        match resolved_fmt {
            DslFormat::Json => serde_json::from_str::<WorkflowDslSpec>(trimmed).map_err(|e| {
                WorkflowError::topology(TopologyError::InvalidIdentifier {
                    kind: "json_dsl".to_owned(),
                    value: "<document>".to_owned(),
                    reason: e.to_string(),
                })
            }),
            DslFormat::Toml => toml::from_str::<WorkflowDslSpec>(trimmed).map_err(|e| {
                WorkflowError::topology(TopologyError::InvalidIdentifier {
                    kind: "toml_dsl".to_owned(),
                    value: "<document>".to_owned(),
                    reason: e.to_string(),
                })
            }),
            DslFormat::Yaml | DslFormat::Auto => {
                serde_yaml_ng::from_str::<WorkflowDslSpec>(trimmed).map_err(|e| {
                    WorkflowError::topology(TopologyError::InvalidIdentifier {
                        kind: "yaml_dsl".to_owned(),
                        value: "<document>".to_owned(),
                        reason: e.to_string(),
                    })
                })
            }
        }
    }

    pub fn serialize_spec(spec: &WorkflowDslSpec, format: DslFormat) -> WorkflowResult<String> {
        match format {
            DslFormat::Json | DslFormat::Auto => {
                serde_json::to_string_pretty(spec).map_err(Into::into)
            }
            DslFormat::Toml => toml::to_string_pretty(spec).map_err(|e| {
                WorkflowError::persistence(format!("TOML DSL serialization failed: {e}"))
            }),
            DslFormat::Yaml => serde_yaml_ng::to_string(spec).map_err(|e| {
                WorkflowError::persistence(format!("YAML DSL serialization failed: {e}"))
            }),
        }
    }

    /// Parses and compiles a TOML/YAML/JSON workflow document directly into an executable `CompiledGraph<Value>`.
    pub fn compile_str(
        source: &str,
        format: DslFormat,
        host_registry: &DslHostRegistry,
    ) -> WorkflowResult<CompiledGraph<Value>> {
        let spec = Self::parse_spec(source, format)?;
        Self::compile_spec(spec, host_registry)
    }

    /// Compiles a validated `WorkflowDslSpec` into a `CompiledGraph<Value>`.
    pub fn compile_spec(
        spec: WorkflowDslSpec,
        host_registry: &DslHostRegistry,
    ) -> WorkflowResult<CompiledGraph<Value>> {
        let cycle_policy = if spec.allow_cycles {
            CyclePolicy::default()
        } else {
            CyclePolicy::AcyclicOnly
        };

        let mut graph = StateGraph::<Value>::new(spec.workflow_id)?
            .with_cycle_policy(cycle_policy)
            .with_strict_channels(spec.strict_channels);

        if let Some(budget_spec) = spec.budget {
            graph = graph.with_default_budget(budget_spec.into_execution_budget());
        }

        // 1. Register typed channels & reducers
        for ch_spec in spec.channels {
            match ch_spec {
                DslChannelSpec::LastValue {
                    name,
                    conflict_policy,
                } => {
                    graph.add_last_value_channel(name, conflict_policy)?;
                }
                DslChannelSpec::AppendList {
                    name,
                    dedup_field,
                    max_items,
                } => {
                    let dedup = match dedup_field {
                        Some(f) => ListDedupPolicy::ByObjectField(f),
                        None => ListDedupPolicy::None,
                    };
                    graph.add_append_list_channel(name, dedup, max_items)?;
                }
                DslChannelSpec::MergeMap { name, merge_policy } => {
                    graph.add_merge_map_channel(name, merge_policy)?;
                }
                DslChannelSpec::Topic {
                    name,
                    retention_supersteps,
                } => {
                    graph.add_topic_channel(name, retention_supersteps)?;
                }
                DslChannelSpec::EphemeralBarrier {
                    name,
                    expected_producers,
                } => {
                    graph.add_ephemeral_barrier_channel(name, expected_producers)?;
                }
            }
        }

        // 2. Compile nodes (actions + optional interrupt gate + optional retry wrapper)
        for node_spec in spec.nodes {
            let mut meta = NodeMetadata::new().with_priority(node_spec.priority);
            if let Some(desc) = node_spec.description {
                meta = meta.with_description(desc);
            }
            if let Some(cg) = node_spec.concurrency_group {
                meta = meta.with_concurrency_group(cg);
            }
            for tag in node_spec.tags {
                meta = meta.with_tag(tag);
            }

            let compiled_action = match node_spec.action {
                DslNodeOperation::Passthrough => CompiledDslAction::Passthrough,
                DslNodeOperation::AssignLiterals { values } => {
                    let mut map = BTreeMap::new();
                    for (k, v) in values {
                        map.insert(ChannelKey::new(k)?, v);
                    }
                    CompiledDslAction::AssignLiterals(map)
                }
                DslNodeOperation::ComputeExpressions { expressions } => {
                    let mut list = Vec::with_capacity(expressions.len());
                    for (target_ch, expr_src) in expressions {
                        list.push((
                            ChannelKey::new(target_ch)?,
                            CompiledExpression::compile(expr_src)?,
                        ));
                    }
                    CompiledDslAction::ComputeExpressions(list)
                }
                DslNodeOperation::RenderTemplate {
                    target_channel,
                    template,
                } => CompiledDslAction::RenderTemplate {
                    target: ChannelKey::new(target_channel)?,
                    template,
                },
                DslNodeOperation::HostCallback {
                    handler_name,
                    params,
                } => {
                    let handler = host_registry.get(&handler_name).ok_or_else(|| {
                        TopologyError::UnknownNodeReference {
                            endpoint: "dsl host_callback handler".to_owned(),
                            node_id: handler_name,
                        }
                    })?;
                    CompiledDslAction::HostCallback { handler, params }
                }
            };

            let compiled_gate = match node_spec.interrupt_gate {
                Some(g) => {
                    let when_expr = match g.when_expr {
                        Some(src) => Some(CompiledExpression::compile(src)?),
                        None => None,
                    };
                    Some(CompiledDslInterruptGate {
                        interrupt_id: g.interrupt_id,
                        prompt: g.prompt,
                        when_expr,
                    })
                }
                None => None,
            };

            let base_handler: Arc<dyn RawNodeHandler> = Arc::new(CompiledDslNodeHandler {
                action: compiled_action,
                interrupt_gate: compiled_gate,
            });

            let final_handler: Arc<dyn RawNodeHandler> = match node_spec.retry {
                Some(retry_spec) => {
                    let backoff = if retry_spec.exponential {
                        BackoffSchedule::Exponential {
                            initial: Duration::from_millis(retry_spec.initial_backoff_ms),
                            multiplier_pct: 200,
                            max_delay: Duration::from_secs(5),
                        }
                    } else {
                        BackoffSchedule::Constant {
                            delay: Duration::from_millis(retry_spec.initial_backoff_ms),
                        }
                    };
                    let policy = NodeRetryPolicy::default()
                        .with_max_attempts(retry_spec.max_attempts)
                        .with_backoff(backoff);
                    Arc::new(ResilientNode::new(base_handler).with_retry_policy(policy))
                }
                None => base_handler,
            };

            graph.add_handler_node(node_spec.id, meta, final_handler)?;
        }

        // 3. Static edges
        for edge in spec.edges {
            graph.add_edge(edge.from, edge.to)?;
        }

        // 4. Safe expression conditional edges
        for cond in spec.conditional_edges {
            let mut branches = BTreeMap::new();
            for (k, target) in cond.branches {
                branches.insert(k, NodeId::endpoint(target)?);
            }

            let router = if let Some(direct_src) = cond.branch_expr {
                let expr = CompiledExpression::compile(direct_src)?;
                Arc::new(ExpressionRouter::from_direct_expression(
                    expr,
                    cond.default_branch.clone(),
                ))
            } else {
                let mut rules = Vec::with_capacity(cond.rules.len());
                for r in cond.rules {
                    rules.push(CompiledRouteRule {
                        condition: CompiledExpression::compile(r.when)?,
                        branch_key: r.branch,
                    });
                }
                Arc::new(ExpressionRouter::from_rules(
                    rules,
                    cond.default_branch.clone(),
                ))
            };

            graph.add_router_object(cond.source, router, branches, cond.default_branch)?;
        }

        // 5. Barrier edges
        for barrier in spec.barrier_edges {
            graph.add_barrier_edge(barrier.sources, barrier.target)?;
        }

        graph.compile()
    }
}

fn detect_dsl_format(trimmed: &str) -> DslFormat {
    if trimmed.starts_with('{') {
        return DslFormat::Json;
    }
    for line in trimmed.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if l.starts_with("[[") || (l.starts_with('[') && l.ends_with(']')) || l.contains(" = ") {
            return DslFormat::Toml;
        }
        if l.contains(':') {
            return DslFormat::Yaml;
        }
    }
    DslFormat::Yaml
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::types::RunStatus;
    use serde_json::json;

    #[tokio::test]
    async fn declarative_toml_yaml_and_json_dsl_compiles_and_runs_cyclic_expression_workflow() {
        let toml_src = r#"
workflow_id = "declarative_counter_loop"
allow_cycles = true

[[channels]]
kind = "append_list"
name = "history"

[[nodes]]
id = "increment"
[nodes.action]
op = "compute_expressions"
[nodes.action.expressions]
count = "coalesce(count, 0) + 1"
history = "['tick']"

[[nodes]]
id = "summarize"
[nodes.action]
op = "render_template"
target_channel = "summary"
template = "Completed {{count}} ticks (log_len={{len(history)}})"

[[edges]]
from = "__start__"
to = "increment"

[[edges]]
from = "summarize"
to = "__end__"

[[conditional_edges]]
source = "increment"
default_branch = "done"
rules = [
    { when = "count < 3", branch = "again" }
]
[conditional_edges.branches]
again = "increment"
done = "summarize"
"#;

        let hosts = DslHostRegistry::new();
        let spec = WorkflowDslCompiler::parse_spec(toml_src, DslFormat::Auto).unwrap();

        // Roundtrip through YAML and JSON parsers as well!
        let yaml_src = WorkflowDslCompiler::serialize_spec(&spec, DslFormat::Yaml).unwrap();
        let json_src = WorkflowDslCompiler::serialize_spec(&spec, DslFormat::Json).unwrap();
        let from_yaml = WorkflowDslCompiler::parse_spec(&yaml_src, DslFormat::Yaml).unwrap();
        let from_json = WorkflowDslCompiler::parse_spec(&json_src, DslFormat::Json).unwrap();
        assert_eq!(spec.workflow_id, from_yaml.workflow_id);
        assert_eq!(spec.nodes.len(), from_json.nodes.len());

        let graph = WorkflowDslCompiler::compile_spec(from_yaml, &hosts).unwrap();
        let report = graph.run(json!({"count": 0})).await.unwrap();
        assert_eq!(report.status, RunStatus::Completed);
        assert_eq!(report.final_state["count"], json!(3));
        assert_eq!(
            report.final_state["summary"],
            json!("Completed 3 ticks (log_len=3)")
        );
    }
}
