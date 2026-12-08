pub mod policy;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error as _;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures::future::join_all;
use regex::Regex;
use reqwest::header::{HeaderName, HeaderValue};
use rig_core::completion::ToolAnnotations;
use rig_core::message::ToolName;
use rig_core::tool::{DynamicTool, ToolContext, ToolExecutionError};
use rig_rmcp::{McpConnection, McpTool};
use rmcp::ServiceExt;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::warn;

use crate::config::{McpConfig, McpServerConfig, McpTransport};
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

#[derive(Debug)]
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

pub struct McpManager {
    servers: BTreeMap<String, Server>,
    client: Option<reqwest::Client>,
    models: ModelRegistry,
    mode: McpApprovalMode,
    policy: Arc<dyn McpApprovalPolicy>,
    connect_timeout: Duration,
    call_timeout: Duration,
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
        Self {
            servers,
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .ok(),
            models,
            mode: cfg.approval_mode,
            policy,
            connect_timeout: Duration::from_secs(cfg.connect_timeout_secs),
            call_timeout: Duration::from_secs(cfg.call_timeout_secs),
        }
    }

    pub fn with_approval_policy(mut self, policy: Arc<dyn McpApprovalPolicy>) -> Self {
        self.policy = policy;
        self.mode = McpApprovalMode::RuleBased;
        self
    }

    pub async fn list(&self) -> Vec<McpToolInfo> {
        self.discover(None)
            .await
            .into_iter()
            .map(|tool| tool.info)
            .collect()
    }

    pub async fn dynamic_tools_for(&self, role: &str, task_goal: &str) -> Vec<DynamicTool> {
        let discovered = self.discover(Some(role)).await;
        let policy = if self.mode == McpApprovalMode::LlmJudge && !discovered.is_empty() {
            Arc::new(LlmJudgeApprover {
                models: self.models.clone(),
                task_goal: task_goal.to_owned(),
            })
        } else {
            Arc::clone(&self.policy)
        };
        discovered
            .into_iter()
            .map(|tool| tool.guard(role, &policy, self.call_timeout))
            .collect()
    }

    async fn discover(&self, role: Option<&str>) -> Vec<DiscoveredTool> {
        let lists = join_all(
            self.servers
                .values()
                .filter(|server| {
                    if role == Some("main") && is_disallowed_main_mcp(&server.cfg) {
                        warn!(
                            server = %server.cfg.name,
                            "blocking aumn-hub/aumn-cal MCP attachment on MainAgent; using native compile-time tools to protect prefix cache"
                        );
                        return false;
                    }
                    role.is_none_or(|r| server.cfg.allowed_roles.iter().any(|allowed| allowed == r))
                })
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
        let result = tokio::time::timeout(self.connect_timeout, async {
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
        .await;
        let discovery = match result {
            Ok(Ok(entry)) => entry,
            Ok(Err(err)) => {
                warn!(server = server.cfg.name, %err, "skipping unavailable MCP server");
                return Vec::new();
            }
            Err(_) => {
                warn!(server = server.cfg.name, "MCP discovery timed out");
                return Vec::new();
            }
        };

        discovery
            .native_tools
            .iter()
            .filter_map(|tool| {
                let raw = tool.name();
                let cfg = &server.cfg;
                if (!cfg.include_tools.is_empty()
                    && !cfg.include_tools.iter().any(|name| name == raw))
                    || cfg.exclude_tools.iter().any(|name| name == raw)
                {
                    return None;
                }
                let alias = format!("mcp__{}__{raw}", cfg.name);
                let name = ToolName::new(alias.clone()).ok()?;
                let native = DynamicTool::try_from(
                    tool.clone().with_name(name).with_timeout(self.call_timeout),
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
                    discovery: Arc::clone(&discovery),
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
                let command = Command::new(&cfg.command).configure(|cmd| {
                    cmd.args(&cfg.args).env_clear();
                    for key in ["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "SystemRoot"] {
                        if let Some(value) = std::env::var_os(key) {
                            cmd.env(key, value);
                        }
                    }
                    cmd.envs(env);
                    if let Some(cwd) = &cfg.cwd {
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
                let transport = StreamableHttpClientTransport::with_client(
                    self.client.clone().context("MCP HTTP client unavailable")?,
                    config,
                );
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
                let call = McpCallContext {
                    caller_role: role.clone(),
                    server_name: self.info.server_name.clone(),
                    raw_tool_name: self.info.raw_tool_name.clone(),
                    arguments: args,
                    annotations: annotations.clone(),
                };
                Box::pin(async move {
                    if !call.arguments.is_null() && !call.arguments.is_object() {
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
        .with_liveness(move || live.is_live())
    }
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
