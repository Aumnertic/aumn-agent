pub mod policy;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error as _;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures::future::join_all;
use regex::Regex;
use reqwest::header::{HeaderName, HeaderValue};
use rig_agent::tool::server::ToolServerHandle;
use rig_core::completion::ToolAnnotations;
use rig_core::message::ToolName;
use rig_core::tool::{DynamicTool, ToolContext, ToolExecutionError, ToolOutput};
use rig_rmcp::{McpConnection, McpTool};
use rmcp::ServiceExt;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::warn;

use crate::config::{McpConfig, McpExposureMode, McpServerConfig, McpTransport};
use crate::store::{Store, UnlockedSkillTool};
use crate::subagents::providers::ModelRegistry;

use self::policy::{
    ApprovalDecision, HintPolicy, LlmJudgeApprover, McpApprovalMode, McpApprovalPolicy,
    McpCallContext, RuleBasedApprover, authorize,
};

struct Server {
    cfg: McpServerConfig,
    discovery: Mutex<Option<Arc<Discovery>>>,
}

struct Discovery {
    connection: McpConnection,
    native_tools: Vec<McpTool>,
    needs_reconnect: AtomicBool,
}

#[derive(Debug, Clone)]
pub struct McpToolInfo {
    pub server_name: String,
    pub raw_tool_name: String,
    pub alias: String,
    pub annotations: ToolAnnotations,
}

struct DiscoveredTool {
    info: McpToolInfo,
    native: DynamicTool,
    discovery: Arc<Discovery>,
}

pub const MCP_NAMESPACE_SENTINEL: &str = "__mcp_ns__";
pub const MCP_NAMESPACE_KEY_PREFIX: &str = "mcp_ns:";

pub fn encode_mcp_namespace_unlock_key(ns: &str) -> String {
    format!("{MCP_NAMESPACE_KEY_PREFIX}{ns}")
}

pub fn normalize_mcp_namespace_unlock_key(raw: &str) -> &str {
    raw.strip_prefix(MCP_NAMESPACE_KEY_PREFIX).unwrap_or(raw)
}

#[derive(Clone)]
struct McpSessionPersistence {
    store: Store,
    logical_session_key: String,
    active_session_key: String,
}

#[derive(Clone)]
pub struct McpNamespaceUnlockSink {
    persistence: Option<McpSessionPersistence>,
    unlocked: Arc<StdMutex<BTreeSet<String>>>,
    pub handle: Arc<StdMutex<Option<ToolServerHandle>>>,
}

impl McpNamespaceUnlockSink {
    pub fn for_session(
        store: Store,
        logical_session_key: String,
        active_session_key: String,
        initial_unlocked: &[String],
        handle: Arc<StdMutex<Option<ToolServerHandle>>>,
    ) -> Self {
        Self {
            persistence: Some(McpSessionPersistence {
                store,
                logical_session_key,
                active_session_key,
            }),
            unlocked: Arc::new(StdMutex::new(initial_unlocked.iter().cloned().collect())),
            handle,
        }
    }

    pub fn ephemeral(handle: Arc<StdMutex<Option<ToolServerHandle>>>) -> Self {
        Self {
            persistence: None,
            unlocked: Arc::new(StdMutex::new(BTreeSet::new())),
            handle,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExposureModeMetrics {
    pub mode: String,
    pub initial_schema_bytes: usize,
    pub first_call_model_turns: usize,
    pub repeat_call_model_turns: usize,
    pub wrong_tool_or_arg_count: usize,
}

#[derive(Clone)]
pub struct McpManager {
    inner: Arc<McpManagerInner>,
}

pub struct McpManagerInner {
    servers: BTreeMap<String, Server>,
    exposure_mode: McpExposureMode,
    client: Option<reqwest::Client>,
    loopback_client: Option<reqwest::Client>,
    models: ModelRegistry,
    mode: McpApprovalMode,
    policy: Arc<dyn McpApprovalPolicy>,
    connect_timeout: Duration,
    call_timeout: Duration,
    supervisor: crate::reliability::TransportSupervisor,
}

impl std::ops::Deref for McpManager {
    type Target = McpManagerInner;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl McpManager {
    pub fn new(cfg: &McpConfig, models: ModelRegistry) -> Self {
        let mut servers = BTreeMap::new();
        if cfg.enabled {
            for server in cfg.servers.iter().filter(|s| s.enabled) {
                if server.name.is_empty()
                    || !server
                        .name
                        .bytes()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
                {
                    warn!(server = server.name, "ignoring invalid MCP server name");
                    continue;
                }
                if servers.contains_key(&server.name) {
                    warn!(server = server.name, "ignoring duplicate MCP server name");
                    continue;
                }
                servers.insert(
                    server.name.clone(),
                    Server {
                        cfg: server.clone(),
                        discovery: Mutex::default(),
                    },
                );
            }
        }
        let policy: Arc<dyn McpApprovalPolicy> = match cfg.approval_mode {
            McpApprovalMode::RuleBased => match RuleBasedApprover::new(&cfg.rules) {
                Ok(rules) => Arc::new(rules),
                Err(err) => {
                    warn!(%err, "invalid MCP approval rules");
                    Arc::new(HintPolicy(McpApprovalMode::RuleBased))
                }
            },
            mode => Arc::new(HintPolicy(mode)),
        };
        let connect_timeout = Duration::from_secs(cfg.connect_timeout_secs.max(1));
        let call_timeout = Duration::from_secs(cfg.call_timeout_secs.max(1));
        let client = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .ok();
        let loopback_client = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .ok();
        Self {
            inner: Arc::new(McpManagerInner {
                servers,
                exposure_mode: cfg.exposure_mode,
                client,
                loopback_client,
                models,
                mode: cfg.approval_mode,
                policy,
                connect_timeout,
                call_timeout,
                supervisor: crate::reliability::TransportSupervisor::default(),
            }),
        }
    }

    pub fn exposure_mode(&self) -> McpExposureMode {
        self.exposure_mode
    }

    pub fn permitted_namespaces(&self, role: &str) -> Vec<String> {
        self.servers
            .values()
            .filter(|s| server_permitted_for_role(&s.cfg, Some(role)))
            .map(|s| s.cfg.name.clone())
            .collect()
    }

    pub fn with_approval_policy(self, policy: Arc<dyn McpApprovalPolicy>) -> Self {
        let mut inner = Arc::try_unwrap(self.inner).unwrap_or_else(|arc| {
            panic!(
                "with_approval_policy must be called before sharing McpManager (refs={})",
                Arc::strong_count(&arc)
            )
        });
        inner.policy = policy;
        inner.mode = McpApprovalMode::RuleBased;
        Self {
            inner: Arc::new(inner),
        }
    }

    pub async fn list(&self) -> Vec<McpToolInfo> {
        self.discover(None)
            .await
            .into_iter()
            .map(|tool| tool.info)
            .collect()
    }

    pub async fn dynamic_tools_for(&self, role: &str, task_goal: &str) -> Vec<DynamicTool> {
        self.dynamic_tools_for_session(role, task_goal, &[], None)
            .await
    }

    pub async fn read_only_tools_for(&self, role: &str, task_goal: &str) -> Vec<DynamicTool> {
        self.guarded_tools_with_info_for(role, task_goal, None)
            .await
            .into_iter()
            .filter(|(info, _)| {
                info.annotations.read_only_hint == Some(true)
                    && info.annotations.destructive_hint != Some(true)
            })
            .map(|(_, tool)| tool)
            .collect()
    }

    pub async fn dynamic_tools_for_session(
        &self,
        role: &str,
        task_goal: &str,
        unlocked_namespaces: &[String],
        unlock_sink: Option<McpNamespaceUnlockSink>,
    ) -> Vec<DynamicTool> {
        match self.exposure_mode {
            McpExposureMode::Direct => self.guarded_tools_for(role, task_goal, None).await,
            McpExposureMode::Namespace => {
                let namespaces = self.permitted_namespaces(role);
                if namespaces.is_empty() {
                    return Vec::new();
                }
                let mut tools = vec![self.build_load_namespace_tool(
                    role,
                    task_goal,
                    &namespaces,
                    unlock_sink,
                )];
                let unlocked_set: BTreeSet<&str> =
                    unlocked_namespaces.iter().map(String::as_str).collect();
                for ns in &namespaces {
                    if unlocked_set.contains(ns.as_str()) {
                        tools.extend(self.guarded_tools_for(role, task_goal, Some(ns)).await);
                    } else if let Some(server) = self.servers.get(ns)
                        && !server.cfg.resident_tools.is_empty()
                    {
                        let guarded = self.guarded_tools_for(role, task_goal, Some(ns)).await;
                        tools.extend(guarded.into_iter().filter(|tool| {
                            self.is_resident_in_namespace(ns, tool.name().as_str())
                        }));
                    }
                }
                tools
            }
            McpExposureMode::Search => {
                let namespaces = self.permitted_namespaces(role);
                if namespaces.is_empty() {
                    return Vec::new();
                }
                vec![
                    self.build_tool_search_tool(role, task_goal),
                    self.build_tool_describe_tool(role, task_goal),
                    self.build_tool_call_tool(role, task_goal),
                ]
            }
        }
    }

    fn is_resident_in_namespace(&self, namespace: &str, tool_alias: &str) -> bool {
        let Some(server) = self.servers.get(namespace) else {
            return false;
        };
        let prefix = format!("mcp__{namespace}__");
        let raw = tool_alias.strip_prefix(&prefix).unwrap_or(tool_alias);
        server
            .cfg
            .resident_tools
            .iter()
            .any(|name| name == raw || name == tool_alias)
    }

    async fn guarded_tools_with_info_for(
        &self,
        role: &str,
        task_goal: &str,
        only_namespace: Option<&str>,
    ) -> Vec<(McpToolInfo, DynamicTool)> {
        let mut discovered = match only_namespace {
            Some(ns) => match self.servers.get(ns) {
                Some(server) if server_permitted_for_role(&server.cfg, Some(role)) => {
                    self.discover_server(server).await
                }
                _ => Vec::new(),
            },
            None => self.discover(Some(role)).await,
        };
        if let Some(ns) = only_namespace {
            discovered.retain(|t| t.info.server_name == ns);
        }
        let policy = if matches!(
            self.mode,
            McpApprovalMode::LlmJudge | McpApprovalMode::DestructiveAuto
        ) && !discovered.is_empty()
        {
            Arc::new(LlmJudgeApprover {
                models: self.models.clone(),
                task_goal: task_goal.to_owned(),
            })
        } else {
            Arc::clone(&self.policy)
        };
        discovered
            .into_iter()
            .map(|tool| {
                let info = tool.info.clone();
                (info, tool.guard(role, &policy, self.call_timeout))
            })
            .collect()
    }

    async fn guarded_tools_for(
        &self,
        role: &str,
        task_goal: &str,
        only_namespace: Option<&str>,
    ) -> Vec<DynamicTool> {
        self.guarded_tools_with_info_for(role, task_goal, only_namespace)
            .await
            .into_iter()
            .map(|(_, tool)| tool)
            .collect()
    }

    fn build_load_namespace_tool(
        &self,
        role: &str,
        task_goal: &str,
        namespaces: &[String],
        unlock_sink: Option<McpNamespaceUnlockSink>,
    ) -> DynamicTool {
        let manager = self.clone();
        let role_owned = role.to_owned();
        let goal_owned = task_goal.to_owned();
        let ns_list = namespaces.join(", ");
        let name = ToolName::new("load_tool_namespace").expect("valid tool name");
        let description = format!(
            "Expand and unlock all external MCP tools in a namespace for the current session. Available namespaces: [{ns_list}]."
        );
        let parameters = json!({
            "type": "object",
            "properties": {
                "namespace": {
                    "type": "string",
                    "description": "MCP server namespace name to load."
                }
            },
            "required": ["namespace"],
            "additionalProperties": false
        });
        DynamicTool::new_with_context(name, description, parameters, move |_ctx, args| {
            let manager = manager.clone();
            let role = role_owned.clone();
            let goal = goal_owned.clone();
            let sink = unlock_sink.clone();
            Box::pin(async move {
                let ns = args
                    .get("namespace")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ToolExecutionError::invalid_args("`namespace` must be a non-empty string")
                    })?
                    .to_owned();
                let permitted = manager.permitted_namespaces(&role);
                if !permitted.iter().any(|p| p == &ns) {
                    return Err(ToolExecutionError::refused(format!(
                        "namespace `{ns}` is unknown or not permitted for role `{role}`"
                    )));
                }
                let guarded = manager.guarded_tools_for(&role, &goal, Some(&ns)).await;
                if guarded.is_empty() {
                    return Err(ToolExecutionError::refused(format!(
                        "namespace `{ns}` is currently unreachable or exposes zero permitted tools"
                    )));
                }
                let mut loaded = Vec::with_capacity(guarded.len());
                if let Some(sink) = &sink {
                    sink.unlocked
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(ns.clone());
                    if let Some(p) = &sink.persistence {
                        let _ = p.store.append_session_unlocked_tools(
                            &p.logical_session_key,
                            &p.active_session_key,
                            &[UnlockedSkillTool {
                                skill_name: MCP_NAMESPACE_SENTINEL.into(),
                                tool_name: encode_mcp_namespace_unlock_key(&ns),
                            }],
                        );
                    }
                    let handle_opt = sink
                        .handle
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if let Some(handle) = handle_opt {
                        for tool in &guarded {
                            handle.add_dynamic_tool(tool.clone());
                        }
                    }
                }
                for tool in &guarded {
                    let def = tool.definition();
                    loaded.push(json!({
                        "name": def.name.as_str(),
                        "description": def.description,
                        "parameters": def.parameters,
                        "read_only_hint": def.annotations.read_only_hint,
                        "destructive_hint": def.annotations.destructive_hint,
                    }));
                }
                Ok(ToolOutput::json(json!({
                    "namespace": ns,
                    "loaded_count": loaded.len(),
                    "tools": loaded,
                })))
            })
        })
    }

    fn build_tool_search_tool(&self, role: &str, task_goal: &str) -> DynamicTool {
        let manager = self.clone();
        let role_owned = role.to_owned();
        let goal_owned = task_goal.to_owned();
        let name = ToolName::new("tool_search").expect("valid tool name");
        let description = "Search deferred external MCP tools by keyword or server name. Use `tool_describe` next to inspect parameter schema, then `tool_call` to invoke.".to_string();
        let parameters = json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search keyword (empty string lists all permitted tools)."
                }
            },
            "required": ["query"],
            "additionalProperties": false
        });
        DynamicTool::new_with_context(name, description, parameters, move |_ctx, args| {
            let manager = manager.clone();
            let role = role_owned.clone();
            let goal = goal_owned.clone();
            Box::pin(async move {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ToolExecutionError::invalid_args("`query` must be a string"))?
                    .trim()
                    .to_lowercase();
                let tools = manager.guarded_tools_for(&role, &goal, None).await;
                let matches: Vec<Value> = tools
                    .into_iter()
                    .filter_map(|t| {
                        let def = t.definition();
                        let alias = def.name.as_str();
                        let hay = format!("{alias} {}", def.description).to_lowercase();
                        if query.is_empty() || query == "*" || hay.contains(&query) {
                            Some(json!({
                                "tool": alias,
                                "description": def.description,
                                "read_only_hint": def.annotations.read_only_hint,
                                "destructive_hint": def.annotations.destructive_hint,
                            }))
                        } else {
                            None
                        }
                    })
                    .collect();
                Ok(ToolOutput::json(json!({
                    "count": matches.len(),
                    "matches": matches,
                })))
            })
        })
    }

    fn build_tool_describe_tool(&self, role: &str, task_goal: &str) -> DynamicTool {
        let manager = self.clone();
        let role_owned = role.to_owned();
        let goal_owned = task_goal.to_owned();
        let name = ToolName::new("tool_describe").expect("valid tool name");
        let description =
            "Fetch the full JSON parameter schema and safety annotations for a tool found via `tool_search`."
                .to_string();
        let parameters = json!({
            "type": "object",
            "properties": {
                "tool": {
                    "type": "string",
                    "description": "Exact tool alias (`mcp__<server>__<tool>`) or unique raw tool name."
                }
            },
            "required": ["tool"],
            "additionalProperties": false
        });
        DynamicTool::new_with_context(name, description, parameters, move |_ctx, args| {
            let manager = manager.clone();
            let role = role_owned.clone();
            let goal = goal_owned.clone();
            Box::pin(async move {
                let requested = args
                    .get("tool")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ToolExecutionError::invalid_args("`tool` must be a non-empty string")
                    })?;
                let tools = manager.guarded_tools_with_info_for(&role, &goal, None).await;
                let resolved = resolve_tool_by_name(&tools, requested)?;
                let def = resolved.definition();
                Ok(ToolOutput::json(json!({
                    "tool": def.name.as_str(),
                    "description": def.description,
                    "parameters": def.parameters,
                    "annotations": {
                        "read_only_hint": def.annotations.read_only_hint,
                        "destructive_hint": def.annotations.destructive_hint,
                    }
                })))
            })
        })
    }

    fn build_tool_call_tool(&self, role: &str, task_goal: &str) -> DynamicTool {
        let manager = self.clone();
        let role_owned = role.to_owned();
        let goal_owned = task_goal.to_owned();
        let name = ToolName::new("tool_call").expect("valid tool name");
        let description =
            "Validate arguments and invoke an external MCP tool discovered via `tool_search` / `tool_describe`, enforcing role & approval policies."
                .to_string();
        let parameters = json!({
            "type": "object",
            "properties": {
                "tool": {
                    "type": "string",
                    "description": "Exact tool alias (`mcp__<server>__<tool>`) or unique raw tool name."
                },
                "arguments": {
                    "type": "object",
                    "description": "JSON object of arguments matching `tool_describe` schema."
                }
            },
            "required": ["tool", "arguments"],
            "additionalProperties": false
        });
        DynamicTool::new_with_context(name, description, parameters, move |context, args| {
            let manager = manager.clone();
            let role = role_owned.clone();
            let goal = goal_owned.clone();
            let call_args = args.clone();
            Box::pin(async move {
                let requested = call_args
                    .get("tool")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ToolExecutionError::invalid_args("`tool` must be a non-empty string")
                    })?
                    .to_owned();
                let inner_args = match call_args.get("arguments").cloned() {
                    None | Some(Value::Null) => json!({}),
                    Some(other) => other,
                };
                if !inner_args.is_object() {
                    return Err(ToolExecutionError::invalid_args(
                        "`arguments` must be a JSON object",
                    ));
                }
                let tools = manager.guarded_tools_with_info_for(&role, &goal, None).await;
                let resolved = resolve_tool_by_name(&tools, &requested)?.clone();
                let schema = resolved.definition().parameters;
                validate_args_against_schema(&schema, &inner_args)?;
                resolved.run_with(context, inner_args).await
            })
        })
    }

    async fn discover(&self, role: Option<&str>) -> Vec<DiscoveredTool> {
        let lists = join_all(
            self.servers
                .values()
                .filter(|server| server_permitted_for_role(&server.cfg, role))
                .map(|server| self.discover_server(server)),
        )
        .await;
        let mut aliases = BTreeSet::new();
        lists
            .into_iter()
            .flatten()
            .filter(|tool| {
                if aliases.insert(tool.info.alias.clone()) {
                    true
                } else {
                    warn!(
                        alias = tool.info.alias,
                        "ignoring conflicting MCP tool alias"
                    );
                    false
                }
            })
            .collect()
    }

    async fn discover_server(&self, server: &Server) -> Vec<DiscoveredTool> {
        {
            let cached = server.discovery.lock().await;
            if let Some(entry) = cached.as_ref()
                && !entry.connection.is_closed()
                && !entry.needs_reconnect.load(Ordering::Relaxed)
            {
                return Self::build_discovered_tools(&server.cfg, entry, self.call_timeout);
            }
        }
        if let Err(rem) = self.supervisor.check_handshake_allowed(&server.cfg.name) {
            warn!(
                server = server.cfg.name,
                retry_after_ms = rem.as_millis() as u64,
                "skipping MCP server during circuit-breaker failure cooldown"
            );
            return Vec::new();
        }
        let handshake = self
            .supervisor
            .run_single_flight_handshake(
                &server.cfg.name,
                || None,
                || async {
                    tokio::time::timeout(self.connect_timeout, async {
                        let mut cached = server.discovery.lock().await;
                        if let Some(entry) = cached.as_ref()
                            && !entry.connection.is_closed()
                            && !entry.needs_reconnect.load(Ordering::Relaxed)
                        {
                            return Ok(Arc::clone(entry));
                        }
                        *cached = None;
                        let connection = self.connect(&server.cfg).await?;
                        let mut native_tools: Vec<_> = connection
                            .list_tools(self.connect_timeout)
                            .await
                            .map_err(|_| anyhow::anyhow!("MCP tools/list request failed"))?
                            .into_iter()
                            .map(|definition| McpTool::new(definition, &connection))
                            .collect();
                        native_tools.sort_by(|a, b| a.name().cmp(b.name()));
                        let entry = Arc::new(Discovery {
                            connection,
                            native_tools,
                            needs_reconnect: AtomicBool::new(false),
                        });
                        *cached = Some(Arc::clone(&entry));
                        Ok::<_, anyhow::Error>(entry)
                    })
                    .await
                    .map_err(|_| anyhow::anyhow!("MCP discovery timed out"))?
                },
            )
            .await;
        let discovery = match handshake {
            Ok(entry) => entry,
            Err(err) => {
                warn!(server = server.cfg.name, %err, "skipping unavailable MCP server");
                return Vec::new();
            }
        };

        Self::build_discovered_tools(&server.cfg, &discovery, self.call_timeout)
    }

    fn build_discovered_tools(
        cfg: &McpServerConfig,
        discovery: &Arc<Discovery>,
        call_timeout: Duration,
    ) -> Vec<DiscoveredTool> {
        discovery
            .native_tools
            .iter()
            .filter_map(|tool| {
                let raw = tool.name();
                if (!cfg.include_tools.is_empty()
                    && !cfg.include_tools.iter().any(|name| name == raw))
                    || cfg.exclude_tools.iter().any(|name| name == raw)
                {
                    return None;
                }
                let alias = format!("mcp__{}__{raw}", cfg.name);
                let name = ToolName::new(alias.clone()).ok()?;
                let native = DynamicTool::try_from(
                    tool.clone().with_name(name).with_timeout(call_timeout),
                )
                .ok()?;
                let info = McpToolInfo {
                    server_name: cfg.name.clone(),
                    raw_tool_name: raw.into(),
                    alias,
                    annotations: native.definition().annotations,
                };
                Some(DiscoveredTool {
                    info,
                    native,
                    discovery: Arc::clone(discovery),
                })
            })
            .collect()
    }

    async fn connect(&self, cfg: &McpServerConfig) -> Result<McpConnection> {
        let client = rig_rmcp::client_config("aumn-agent", env!("CARGO_PKG_VERSION"));
        let service = match cfg.transport {
            McpTransport::Stdio => {
                ensure!(!cfg.command.trim().is_empty(), "missing MCP stdio command");
                let env = cfg
                    .env
                    .iter()
                    .map(|(key, value)| Ok((key, expand_env(value)?)))
                    .collect::<Result<Vec<_>>>()?;
                let expanded_cwd = cfg
                    .cwd
                    .as_deref()
                    .map(|p| crate::config::expand_tilde(std::path::Path::new(p)));
                let command = Command::new(&cfg.command).configure(|cmd| {
                    cmd.args(&cfg.args).env_clear();
                    for key in ["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "SystemRoot"] {
                        if let Some(value) = std::env::var_os(key) {
                            cmd.env(key, value);
                        }
                    }
                    cmd.envs(env);
                    if let Some(cwd) = &expanded_cwd {
                        cmd.current_dir(cwd);
                    }
                });
                let (transport, _) = TokioChildProcess::builder(command)
                    .stderr(Stdio::null())
                    .spawn()
                    .context("could not start MCP stdio process")?;
                client.serve(transport).await
            }
            McpTransport::StreamableHttp => {
                let url = reqwest::Url::parse(&cfg.url).context("invalid MCP HTTP URL")?;
                ensure!(
                    matches!(url.scheme(), "http" | "https")
                        && url.username().is_empty()
                        && url.password().is_none(),
                    "MCP HTTP URL must use HTTP(S) with credentials in request headers"
                );
                let headers = cfg
                    .headers
                    .iter()
                    .map(|(key, value)| {
                        let name = HeaderName::from_bytes(key.as_bytes())
                            .context("invalid MCP header name")?;
                        let mut value = HeaderValue::from_str(&expand_env(value)?)
                            .context("invalid MCP header value")?;
                        value.set_sensitive(true);
                        Ok((name, value))
                    })
                    .collect::<Result<_>>()?;
                let config = StreamableHttpClientTransportConfig::with_uri(url.as_str())
                    .custom_headers(headers);
                let http_client = if crate::subagents::providers::is_loopback_endpoint(&cfg.url) {
                    self.loopback_client.clone()
                } else {
                    self.client.clone()
                }
                .context("MCP HTTP client unavailable")?;
                let transport = StreamableHttpClientTransport::with_client(http_client, config);
                client.serve(transport).await
            }
        }
        .map_err(|_| anyhow::anyhow!("MCP initialization handshake failed"))?;
        Ok(McpConnection::new(service))
    }
}

impl DiscoveredTool {
    fn guard(
        self,
        role: &str,
        policy: &Arc<dyn McpApprovalPolicy>,
        timeout: Duration,
    ) -> DynamicTool {
        let definition = self.native.definition();
        let live = self.native.clone();
        let liveness_discovery = Arc::clone(&self.discovery);
        let role = role.to_owned();
        let policy = Arc::clone(policy);
        let annotations = definition.annotations.clone();
        DynamicTool::new_with_context(
            definition.name,
            definition.description,
            definition.parameters,
            move |context: &mut ToolContext, args| {
                let policy = Arc::clone(&policy);
                let native = self.native.clone();
                let discovery = Arc::clone(&self.discovery);
                let normalized_args = if args.is_null() { json!({}) } else { args };
                let call = McpCallContext {
                    caller_role: role.clone(),
                    server_name: self.info.server_name.clone(),
                    raw_tool_name: self.info.raw_tool_name.clone(),
                    arguments: normalized_args,
                    annotations: annotations.clone(),
                };
                Box::pin(async move {
                    if !call.arguments.is_object() {
                        return Err(ToolExecutionError::invalid_args(
                            "MCP tool arguments must be an object or null",
                        ));
                    }
                    let decision = tokio::time::timeout(timeout, authorize(policy.as_ref(), &call))
                        .await
                        .map_err(|_| ToolExecutionError::refused("MCP approval timed out"))?;
                    if let ApprovalDecision::Deny { reason } = decision {
                        return Err(ToolExecutionError::refused(reason));
                    }
                    let result = native.run_with(context, call.arguments).await;
                    if let Err(err) = &result
                        && matches!(
                            err.source()
                                .and_then(|source| source.downcast_ref::<rmcp::ServiceError>()),
                            Some(
                                rmcp::ServiceError::TransportClosed
                                    | rmcp::ServiceError::TransportSend(_)
                            )
                        )
                    {
                        discovery.needs_reconnect.store(true, Ordering::Relaxed);
                    }
                    result
                })
            },
        )
        .with_annotations(definition.annotations)
        .with_liveness(move || {
            live.is_live() && !liveness_discovery.needs_reconnect.load(Ordering::Relaxed)
        })
    }
}

fn server_permitted_for_role(cfg: &McpServerConfig, role: Option<&str>) -> bool {
    if role == Some("main") && is_disallowed_main_mcp(cfg) {
        warn!(
            server = %cfg.name,
            "blocking aumn-hub/aumn-cal MCP attachment on MainAgent; using native compile-time tools to protect prefix cache"
        );
        return false;
    }
    role.is_none_or(|r| cfg.allowed_roles.iter().any(|allowed| allowed == r))
}

fn resolve_tool_by_name<'a>(
    tools: &'a [(McpToolInfo, DynamicTool)],
    requested: &str,
) -> std::result::Result<&'a DynamicTool, ToolExecutionError> {
    if let Some((_, exact)) = tools.iter().find(|(info, _)| info.alias == requested) {
        return Ok(exact);
    }
    let candidates: Vec<&(McpToolInfo, DynamicTool)> = tools
        .iter()
        .filter(|(info, _)| info.raw_tool_name == requested)
        .collect();
    match candidates.as_slice() {
        [(_, single)] => Ok(single),
        [] => Err(ToolExecutionError::invalid_args(format!(
            "unknown or unpermitted MCP tool `{requested}`"
        ))),
        many => {
            let names: Vec<_> = many.iter().map(|(info, _)| info.alias.clone()).collect();
            Err(ToolExecutionError::invalid_args(format!(
                "ambiguous raw tool name `{requested}`; specify full alias from: {}",
                names.join(", ")
            )))
        }
    }
}

fn json_value_matches_schema_type(expected: &str, val: &Value) -> bool {
    match expected {
        "string" => val.is_string(),
        "integer" => {
            val.is_i64()
                || val.is_u64()
                || val
                    .as_f64()
                    .is_some_and(|n| n.is_finite() && n.fract() == 0.0)
        }
        "number" => val.is_number(),
        "boolean" => val.is_boolean(),
        "array" => val.is_array(),
        "object" => val.is_object(),
        "null" => val.is_null(),
        _ => true,
    }
}

fn resolve_local_json_pointer<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    if reference == "#" {
        return Some(root);
    }
    let ptr = reference.strip_prefix("#/")?;
    let mut cur = root;
    for raw_seg in ptr.split('/') {
        let seg = raw_seg.replace("~1", "/").replace("~0", "~");
        cur = match cur {
            Value::Object(map) => map.get(&seg)?,
            Value::Array(arr) => arr.get(seg.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn validate_schema_node(
    root: &Value,
    schema: &Value,
    val: &Value,
    path: &str,
    depth: usize,
) -> std::result::Result<(), ToolExecutionError> {
    if depth > 32 {
        return Ok(());
    }
    match schema {
        Value::Bool(true) => return Ok(()),
        Value::Bool(false) => {
            return Err(ToolExecutionError::invalid_args(format!(
                "argument `{path}` is disallowed by schema"
            )));
        }
        Value::Object(_) => {}
        _ => return Ok(()),
    }

    if let Some(ref_str) = schema.get("$ref").and_then(Value::as_str)
        && let Some(target) = resolve_local_json_pointer(root, ref_str)
    {
        validate_schema_node(root, target, val, path, depth + 1)?;
    }

    if let Some(all_of) = schema.get("allOf").and_then(Value::as_array) {
        for sub in all_of {
            validate_schema_node(root, sub, val, path, depth + 1)?;
        }
    }
    if let Some(any_of) = schema.get("anyOf").and_then(Value::as_array)
        && !any_of.is_empty()
        && !any_of
            .iter()
            .any(|sub| validate_schema_node(root, sub, val, path, depth + 1).is_ok())
    {
        return Err(ToolExecutionError::invalid_args(format!(
            "argument `{path}` does not satisfy any `anyOf` schema variant"
        )));
    }
    if let Some(one_of) = schema.get("oneOf").and_then(Value::as_array)
        && !one_of.is_empty()
    {
        let matched_count = one_of
            .iter()
            .filter(|sub| validate_schema_node(root, sub, val, path, depth + 1).is_ok())
            .count();
        if matched_count != 1 {
            return Err(ToolExecutionError::invalid_args(format!(
                "argument `{path}` matched {matched_count} `oneOf` variants (expected 1)"
            )));
        }
    }
    if let Some(not_schema) = schema.get("not")
        && validate_schema_node(root, not_schema, val, path, depth + 1).is_ok()
    {
        return Err(ToolExecutionError::invalid_args(format!(
            "argument `{path}` matched forbidden `not` schema"
        )));
    }

    if let Some(const_val) = schema.get("const")
        && val != const_val
    {
        return Err(ToolExecutionError::invalid_args(format!(
            "argument `{path}` must equal {const_val}"
        )));
    }
    if let Some(enum_vals) = schema.get("enum").and_then(Value::as_array)
        && !enum_vals.contains(val)
    {
        return Err(ToolExecutionError::invalid_args(format!(
            "argument `{path}` does not match allowed enum values"
        )));
    }
    if let Some(type_val) = schema.get("type") {
        let matched = match type_val {
            Value::String(expected) => json_value_matches_schema_type(expected, val),
            Value::Array(types) => types
                .iter()
                .filter_map(Value::as_str)
                .any(|t| json_value_matches_schema_type(t, val)),
            _ => true,
        };
        if !matched {
            return Err(ToolExecutionError::invalid_args(format!(
                "argument `{path}` has invalid type (expected {type_val})"
            )));
        }
    }

    if let Some(obj) = val.as_object() {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for req in required.iter().filter_map(Value::as_str) {
                if !obj.contains_key(req) {
                    let missing = if path.is_empty() {
                        req.to_owned()
                    } else {
                        format!("{path}.{req}")
                    };
                    return Err(ToolExecutionError::invalid_args(format!(
                        "missing required argument `{missing}`"
                    )));
                }
            }
        }
        if let Some(min_props) = schema.get("minProperties").and_then(Value::as_u64)
            && (obj.len() as u64) < min_props
        {
            return Err(ToolExecutionError::invalid_args(format!(
                "object `{path}` has fewer than {min_props} properties"
            )));
        }
        if let Some(max_props) = schema.get("maxProperties").and_then(Value::as_u64)
            && (obj.len() as u64) > max_props
        {
            return Err(ToolExecutionError::invalid_args(format!(
                "object `{path}` exceeds {max_props} properties"
            )));
        }

        let props = schema.get("properties").and_then(Value::as_object);
        let pattern_props = schema.get("patternProperties").and_then(Value::as_object);
        let additional = schema.get("additionalProperties");

        let compiled_patterns: Vec<(Option<Regex>, &Value)> = pattern_props
            .map(|pp| {
                pp.iter()
                    .map(|(pat, sub)| (Regex::new(pat).ok(), sub))
                    .collect()
            })
            .unwrap_or_default();

        for (key, prop_val) in obj {
            let child_path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            let mut matched = false;
            if let Some(prop_schema) = props.and_then(|p| p.get(key)) {
                matched = true;
                validate_schema_node(root, prop_schema, prop_val, &child_path, depth + 1)?;
            }
            for (re_opt, pat_schema) in &compiled_patterns {
                match re_opt {
                    Some(re) if re.is_match(key) => {
                        matched = true;
                        validate_schema_node(root, pat_schema, prop_val, &child_path, depth + 1)?;
                    }
                    None => {
                        // Unsupported regex dialect in server schema: do not falsely reject key.
                        matched = true;
                    }
                    _ => {}
                }
            }
            if !matched {
                match additional {
                    Some(Value::Bool(false)) => {
                        return Err(ToolExecutionError::invalid_args(format!(
                            "unknown argument `{child_path}`"
                        )));
                    }
                    Some(ap_schema @ Value::Object(_)) => {
                        validate_schema_node(root, ap_schema, prop_val, &child_path, depth + 1)?;
                    }
                    _ => {}
                }
            }
        }
    }

    if let Some(arr) = val.as_array() {
        if let Some(min_items) = schema.get("minItems").and_then(Value::as_u64)
            && (arr.len() as u64) < min_items
        {
            return Err(ToolExecutionError::invalid_args(format!(
                "argument `{path}` requires at least {min_items} items"
            )));
        }
        if let Some(max_items) = schema.get("maxItems").and_then(Value::as_u64)
            && (arr.len() as u64) > max_items
        {
            return Err(ToolExecutionError::invalid_args(format!(
                "argument `{path}` allows at most {max_items} items"
            )));
        }
        if let Some(prefix_items) = schema.get("prefixItems").and_then(Value::as_array) {
            for (idx, elem) in arr.iter().enumerate() {
                let elem_path = format!("{path}[{idx}]");
                if let Some(pos_schema) = prefix_items.get(idx) {
                    validate_schema_node(root, pos_schema, elem, &elem_path, depth + 1)?;
                } else if let Some(rest_schema) = schema.get("items") {
                    validate_schema_node(root, rest_schema, elem, &elem_path, depth + 1)?;
                }
            }
        } else if let Some(items_schema) = schema.get("items") {
            match items_schema {
                Value::Array(tuple_schemas) => {
                    for (idx, elem) in arr.iter().enumerate() {
                        let elem_path = format!("{path}[{idx}]");
                        if let Some(pos_schema) = tuple_schemas.get(idx) {
                            validate_schema_node(root, pos_schema, elem, &elem_path, depth + 1)?;
                        } else if let Some(extra_schema) = schema.get("additionalItems") {
                            validate_schema_node(root, extra_schema, elem, &elem_path, depth + 1)?;
                        }
                    }
                }
                single_schema => {
                    for (idx, elem) in arr.iter().enumerate() {
                        let elem_path = format!("{path}[{idx}]");
                        validate_schema_node(root, single_schema, elem, &elem_path, depth + 1)?;
                    }
                }
            }
        }
    }

    Ok(())
}

fn validate_args_against_schema(
    schema: &Value,
    args: &Value,
) -> std::result::Result<(), ToolExecutionError> {
    if !args.is_object() {
        if schema.get("type").and_then(Value::as_str) == Some("object") {
            return Err(ToolExecutionError::invalid_args(
                "tool arguments must be a JSON object",
            ));
        }
        return validate_schema_node(schema, schema, args, "arguments", 0);
    }
    validate_schema_node(schema, schema, args, "", 0)
}

pub fn serialized_tool_defs_bytes(tools: &[DynamicTool]) -> usize {
    let defs: Vec<_> = tools.iter().map(|t| t.definition()).collect();
    serde_json::to_vec(&defs).map_or(0, |b| b.len())
}

fn is_disallowed_main_mcp(cfg: &McpServerConfig) -> bool {
    let name = cfg.name.to_ascii_lowercase();
    if matches!(
        name.as_str(),
        "aumn-hub" | "aumn_hub" | "aumn-cal" | "aumn_cal"
    ) {
        return true;
    }
    let url = cfg.url.to_ascii_lowercase();
    if url.contains("hub.aumnertic.top") || url.contains("cal.aumnertic.top") {
        return true;
    }
    let bin = std::path::Path::new(&cfg.command)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    matches!(bin.as_str(), "aumn-hub" | "aumn-cal")
}

pub(crate) fn expand_env(input: &str) -> Result<String> {
    static ENV_VAR: OnceLock<Regex> = OnceLock::new();
    let pattern = ENV_VAR.get_or_init(|| {
        Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").expect("valid environment pattern")
    });
    let mut expanded = String::new();
    let mut previous = 0;
    for capture in pattern.captures_iter(input) {
        let matched = capture.get(0).expect("matched environment placeholder");
        expanded.push_str(&input[previous..matched.start()]);
        let key = &capture[1];
        let value = std::env::var(key)
            .with_context(|| format!("missing or invalid MCP environment variable {key}"))?;
        expanded.push_str(&value);
        previous = matched.end();
    }
    expanded.push_str(&input[previous..]);
    Ok(expanded)
}
