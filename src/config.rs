use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::mcp::policy::{McpApprovalMode, McpApprovalRule};

mod coder_tool;
pub mod home;
pub mod manager;
pub mod secrets_env;
pub mod term;
pub mod tui;
pub mod wizard;
pub(crate) use coder_tool::CoderTool;
use home::agent_home;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    #[serde(skip)]
    pub settings_path: Option<PathBuf>,
    pub timezone: String,
    pub db_path: PathBuf,
    pub prompts_dir: PathBuf,
    pub style_guide_path: Option<PathBuf>,
    pub identity: IdentityConfig,
    pub hub: HubConfig,
    pub cal: CalConfig,
    pub models: ModelsConfig,
    pub patrol: PatrolConfig,
    pub scheduler: SchedulerConfig,
    pub channels: ChannelsConfig,
    pub skills: SkillsConfig,
    pub mcp: McpConfig,
    pub memory: MemoryConfig,
    pub inspect: InspectConfig,
    pub workspace: WorkspaceToolsConfig,
    pub hooks: HooksConfig,
    pub tracking: TrackingConfig,
    pub research: ProactiveResearchConfig,
    pub tavily: TavilyConfig,
    pub browser: BrowserConfig,
    pub isolation: IsolationConfig,
    #[serde(skip)]
    pub runtime_isolated_homes: std::sync::Arc<[PathBuf]>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            settings_path: None,
            timezone: "Asia/Shanghai".to_string(),
            db_path: agent_home().join("data/agent.db"),
            prompts_dir: agent_home().join("prompts"),
            style_guide_path: Some(agent_home().join("AUMNERTIC_STYLE.md")),
            identity: IdentityConfig::default(),
            hub: HubConfig::default(),
            cal: CalConfig::default(),
            models: ModelsConfig::default(),
            patrol: PatrolConfig::default(),
            scheduler: SchedulerConfig::default(),
            channels: ChannelsConfig::default(),
            skills: SkillsConfig::default(),
            mcp: McpConfig::default(),
            memory: MemoryConfig::default(),
            inspect: InspectConfig::default(),
            workspace: WorkspaceToolsConfig::default(),
            hooks: HooksConfig::default(),
            tracking: TrackingConfig::default(),
            research: ProactiveResearchConfig::default(),
            tavily: TavilyConfig::default(),
            browser: BrowserConfig::default(),
            isolation: IsolationConfig::default(),
            runtime_isolated_homes: std::sync::Arc::from([]),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackingCheckStrategy {
    PerEvent,
    PeriodicBatch,
    ItemDueCheck,
    #[default]
    DebouncedBatchAndDue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackingConfig {
    pub enabled: bool,
    pub context_max_items: usize,
    pub default_strategy: TrackingCheckStrategy,
    pub debounce_ms: i64,
    pub max_coalesce_ms: i64,
}

impl Default for TrackingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            context_max_items: 5,
            default_strategy: TrackingCheckStrategy::default(),
            debounce_ms: 3_000,
            max_coalesce_ms: 15_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProactiveResearchConfig {
    pub enabled: bool,
    pub interval_secs: u64,
    pub respect_quiet_hours: bool,
    pub base_cooldown_secs: u64,
    pub max_cooldown_secs: u64,
    pub max_daily_runs: usize,
    pub max_daily_runs_per_item: usize,
    pub include_cal_goals: bool,
    pub auto_schedule_followup: bool,
    pub default_bind_tracking: bool,
    pub prompt_file: String,
}

impl Default for ProactiveResearchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: 900,
            respect_quiet_hours: true,
            base_cooldown_secs: 1_800,
            max_cooldown_secs: 21_600,
            max_daily_runs: 24,
            max_daily_runs_per_item: 6,
            include_cal_goals: true,
            auto_schedule_followup: true,
            default_bind_tracking: true,
            prompt_file: "proactive_research.md".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TavilyConfig {
    pub enabled: bool,
    pub api_base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    pub timeout_secs: u64,
    pub max_results: usize,
}

impl Default for TavilyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            api_base_url: "https://api.tavily.com".to_string(),
            api_key: None,
            timeout_secs: 20,
            max_results: 5,
        }
    }
}

impl TavilyConfig {
    pub fn resolved_api_key(&self) -> Option<String> {
        self.api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    pub fn is_configured(&self) -> bool {
        self.enabled && self.resolved_api_key().is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserConfig {
    pub enabled: bool,
    pub ego_browser_bin: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    pub timeout_secs: u64,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ego_browser_bin: "ego-browser".to_string(),
            server_name: None,
            timeout_secs: 45,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillsConfig {
    pub enabled: bool,
    pub dir: PathBuf,
    pub max_read_bytes: usize,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dir: agent_home().join("skills"),
            max_read_bytes: 64 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    pub enabled: bool,
    pub repo_path: PathBuf,
    pub auto_git_commit: bool,
    pub preamble_max_bytes: usize,
    pub archivist_idle_secs: u64,
    pub archivist_cron_time: String,
    pub search_top_k: usize,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            repo_path: agent_home().join("memory"),
            auto_git_commit: true,
            preamble_max_bytes: 6144,
            archivist_idle_secs: 600,
            archivist_cron_time: "23:15".into(),
            search_top_k: 8,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceToolsConfig {
    pub allowed_roots: Vec<PathBuf>,
    pub shell_timeout_secs: u64,
    pub max_shell_timeout_secs: u64,
    pub max_output_bytes: usize,
    pub main_mode: MainMode,
    pub pty_enabled: bool,
    pub max_pty_sessions: usize,
    pub pty_idle_timeout_secs: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MainMode {
    WorkspaceWrite,
    #[default]
    FullAccess,
}

impl MainMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorkspaceWrite => "workspace-write",
            Self::FullAccess => "full-access",
        }
    }
}

impl Default for WorkspaceToolsConfig {
    fn default() -> Self {
        Self {
            allowed_roots: Vec::new(),
            shell_timeout_secs: 30,
            max_shell_timeout_secs: 120,
            max_output_bytes: 32 * 1024,
            main_mode: MainMode::default(),
            pty_enabled: true,
            max_pty_sessions: 8,
            pty_idle_timeout_secs: 1800,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HooksConfig {
    pub enabled: bool,
    pub state_dir: PathBuf,
    pub script_timeout_secs: u64,
    pub max_consecutive_failures: i64,
    pub seed_builtins: bool,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            state_dir: agent_home().join("data/hooks"),
            script_timeout_secs: 15,
            max_consecutive_failures: 3,
            seed_builtins: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IsolationConfig {
    pub group: String,
    pub extra_private_roots: Vec<PathBuf>,
    pub root_equivalent_groups: Vec<String>,
}

impl Default for IsolationConfig {
    fn default() -> Self {
        Self {
            group: "aumn-agents".to_string(),
            extra_private_roots: Vec::new(),
            root_equivalent_groups: vec![
                "docker".to_string(),
                "lxd".to_string(),
                "incus".to_string(),
                "libvirt".to_string(),
                "disk".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct InspectConfig {
    pub allowed_roots: Vec<PathBuf>,
    pub max_output_bytes: usize,
    pub git_timeout_ms: u64,
}

impl Default for InspectConfig {
    fn default() -> Self {
        Self {
            allowed_roots: Vec::new(),
            max_output_bytes: 16 * 1024,
            git_timeout_ms: 2000,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpExposureMode {
    #[default]
    Direct,
    Namespace,
    Search,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    pub enabled: bool,
    pub exposure_mode: McpExposureMode,
    pub approval_mode: McpApprovalMode,
    pub connect_timeout_secs: u64,
    pub call_timeout_secs: u64,
    pub servers: Vec<McpServerConfig>,
    pub rules: Vec<McpApprovalRule>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            exposure_mode: McpExposureMode::default(),
            approval_mode: McpApprovalMode::AllowAll,
            connect_timeout_secs: 15,
            call_timeout_secs: 60,
            servers: Vec::new(),
            rules: Vec::new(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    #[default]
    Stdio,
    StreamableHttp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    pub name: String,
    pub enabled: bool,
    pub transport: McpTransport,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<PathBuf>,
    pub allowed_roles: Vec<String>,
    pub include_tools: Vec<String>,
    pub exclude_tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resident_tools: Vec<String>,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            enabled: true,
            transport: McpTransport::default(),
            url: String::new(),
            headers: BTreeMap::new(),
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            allowed_roles: vec!["assistant_worker".into()],
            include_tools: Vec::new(),
            exclude_tools: Vec::new(),
            resident_tools: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IdentityConfig {
    pub owner_name: String,
    pub mention_keywords: Vec<String>,
    pub vip_senders: Vec<String>,
    pub urgent_keywords: Vec<String>,
    pub break_glass_debounce_ms: u64,
}

impl Default for IdentityConfig {
    fn default() -> Self {
        Self {
            owner_name: "aumn".to_string(),
            mention_keywords: vec![
                "@aumn".to_string(),
                "@所有人".to_string(),
                "@全体成员".to_string(),
            ],
            vip_senders: Vec::new(),
            urgent_keywords: vec![
                "紧急".to_string(),
                "急事".to_string(),
                "服务器挂了".to_string(),
                "线上故障".to_string(),
                "立刻".to_string(),
                "马上交".to_string(),
                "截止提前".to_string(),
            ],
            break_glass_debounce_ms: 3000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HubConfig {
    pub enabled: bool,
    pub uds_path: Option<PathBuf>,
    pub http_base_url: String,
    pub consumer_id: String,
    pub stream_batch_size: usize,
    pub token: Option<String>,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            uds_path: Some(PathBuf::from("/run/aumn-hub/hubd.sock")),
            http_base_url: "http://127.0.0.1:18080".to_string(),
            consumer_id: "aumn-agent-patrol".to_string(),
            stream_batch_size: 50,
            token: None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CalConfig {
    pub enabled: bool,
    pub uds_path: Option<PathBuf>,
    pub http_base_url: String,
    pub reminder_hook: Option<PathBuf>,
    #[serde(skip)]
    pub token: Option<String>,
}

impl std::fmt::Debug for CalConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CalConfig")
            .field("enabled", &self.enabled)
            .field("uds_path", &self.uds_path)
            .field("http_base_url", &self.http_base_url)
            .field("reminder_hook", &self.reminder_hook)
            .finish_non_exhaustive()
    }
}

impl Default for CalConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            uds_path: Some("/run/aumn-cal/cald.sock".into()),
            http_base_url: "http://127.0.0.1:18082".into(),
            reminder_hook: None,
            token: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, from = "RawModelsConfig")]
pub struct ModelsConfig {
    pub main: ModelRouteConfig,
    pub main_fallback: Option<ModelRouteConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advisor: Option<ModelRouteConfig>,
    #[serde(skip)]
    raw_advisor: Option<RawModelRouteConfig>,
    pub aliases: BTreeMap<String, ModelRouteConfig>,
    pub worker: WorkerModelConfig,
    pub patrol: PatrolModelConfig,
    pub research: ResearchModelConfig,
    pub acp_coder: AcpCoderConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct RawModelsConfig {
    main: ModelRouteConfig,
    main_fallback: Option<ModelRouteConfig>,
    advisor: Option<RawModelRouteConfig>,
    aliases: BTreeMap<String, ModelRouteConfig>,
    worker: WorkerModelConfig,
    patrol: PatrolModelConfig,
    research: ResearchModelConfig,
    acp_coder: AcpCoderConfig,
}

impl From<RawModelsConfig> for ModelsConfig {
    fn from(raw: RawModelsConfig) -> Self {
        let advisor = raw.advisor.clone().map(|r| r.into_route(true));
        Self {
            main: raw.main,
            main_fallback: raw.main_fallback,
            advisor,
            raw_advisor: raw.advisor,
            aliases: raw.aliases,
            worker: raw.worker,
            patrol: raw.patrol,
            research: raw.research,
            acp_coder: raw.acp_coder,
        }
    }
}

impl ModelsConfig {
    pub fn deepseek_fallback_route(model: Option<&str>) -> ModelRouteConfig {
        ModelRouteConfig {
            provider: "deepseek".to_string(),
            api_base_url: "https://api.deepseek.com".to_string(),
            api_key: None,
            model: model.unwrap_or("deepseek-chat").to_string(),
            temperature: 0.4,
            reasoning_effort: None,
            ..ModelRouteConfig::default()
        }
    }

    pub fn default_advisor_route() -> ModelRouteConfig {
        ModelRouteConfig {
            provider: "codex_oauth".to_string(),
            api_base_url: String::new(),
            api_key: None,
            model: "gpt-6.2-astra".to_string(),
            temperature: 0.2,
            reasoning_effort: Some("high".to_string()),
            ..ModelRouteConfig::default()
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelRouteConfig {
    pub provider: String,
    pub api_base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub temperature: f64,
    pub max_history_messages: usize,
    pub max_tool_turns: usize,
    pub session_idle_rotation_secs: u64,
    pub reasoning_effort: Option<String>,
    pub transport: String,
    pub gemini_live_ws_url: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct RawModelRouteConfig {
    provider: Option<String>,
    api_base_url: Option<String>,
    api_key: Option<String>,
    model: Option<String>,
    temperature: Option<f64>,
    max_history_messages: Option<usize>,
    max_tool_turns: Option<usize>,
    session_idle_rotation_secs: Option<u64>,
    reasoning_effort: Option<String>,
    transport: Option<String>,
    gemini_live_ws_url: Option<String>,
}

impl RawModelRouteConfig {
    fn into_route(self, is_advisor: bool) -> ModelRouteConfig {
        use crate::subagents::providers::{ProviderKind, classify_provider};

        let base = ModelRouteConfig::default();
        let has_explicit_endpoint_or_key = self
            .api_key
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || self
                .api_base_url
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        let provider = self.provider.unwrap_or_else(|| {
            if is_advisor {
                if has_explicit_endpoint_or_key {
                    "openai".to_string()
                } else {
                    "codex_oauth".to_string()
                }
            } else {
                base.provider.clone()
            }
        });
        let kind = classify_provider(&provider);
        let api_base_url = self
            .api_base_url
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| match kind {
                ProviderKind::DeepSeek => "https://api.deepseek.com".to_string(),
                _ => String::new(),
            });
        let model = self.model.unwrap_or_else(|| match kind {
            ProviderKind::Gemini => {
                if is_advisor {
                    "gemini-3.8-pro".to_string()
                } else {
                    base.model.clone()
                }
            }
            ProviderKind::DeepSeek => {
                if is_advisor {
                    "deepseek-reasoner".to_string()
                } else {
                    "deepseek-chat".to_string()
                }
            }
            ProviderKind::CodexOAuth => {
                if is_advisor {
                    "gpt-6.2-astra".to_string()
                } else {
                    "gpt-6.2-sol".to_string()
                }
            }
            ProviderKind::OpenAi if is_advisor => "gpt-6.2-astra".to_string(),
            _ => String::new(),
        });
        let temperature = self
            .temperature
            .unwrap_or(if is_advisor { 0.2 } else { base.temperature });
        let reasoning_effort = match self.reasoning_effort {
            Some(effort) if effort.trim().is_empty() => None,
            Some(effort) => Some(effort),
            None => match kind {
                ProviderKind::Gemini => {
                    if is_advisor {
                        Some("high".to_string())
                    } else {
                        base.reasoning_effort.clone()
                    }
                }
                ProviderKind::CodexOAuth if is_advisor => Some("high".to_string()),
                _ => None,
            },
        };
        ModelRouteConfig {
            provider,
            api_base_url,
            api_key: self.api_key,
            model,
            temperature,
            max_history_messages: self
                .max_history_messages
                .unwrap_or(base.max_history_messages),
            max_tool_turns: self.max_tool_turns.unwrap_or(base.max_tool_turns),
            session_idle_rotation_secs: self
                .session_idle_rotation_secs
                .unwrap_or(base.session_idle_rotation_secs),
            reasoning_effort,
            transport: self.transport.unwrap_or(base.transport),
            gemini_live_ws_url: self.gemini_live_ws_url.or(base.gemini_live_ws_url),
        }
    }
}

impl<'de> Deserialize<'de> for ModelRouteConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        RawModelRouteConfig::deserialize(deserializer).map(|raw| raw.into_route(false))
    }
}

impl Default for ModelRouteConfig {
    fn default() -> Self {
        Self {
            provider: "gemini".to_string(),
            api_base_url: "https://generativelanguage.googleapis.com".to_string(),
            api_key: None,
            model: "gemini-3.8-flash".to_string(),
            temperature: 0.4,
            max_history_messages: 32,
            max_tool_turns: 16,
            session_idle_rotation_secs: 14_400,
            reasoning_effort: Some("low".into()),
            transport: "rest".into(),
            gemini_live_ws_url: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerModelConfig {
    pub provider: String,
    pub model: String,
    pub codex_auth_path: PathBuf,
    pub codex_endpoint: String,
    pub oauth_token_url: String,
    pub oauth_client_id: String,
    pub allow_token_refresh: bool,
    pub max_tool_turns: usize,
}

impl Default for WorkerModelConfig {
    fn default() -> Self {
        Self {
            provider: "codex_oauth".to_string(),
            model: "gpt-6.2-sol".to_string(),
            // Isolated from interactive ~/.codex/auth.json so single-use refresh tokens never race!
            codex_auth_path: agent_home().join("codex_auth.json"),
            codex_endpoint: "https://chatgpt.com/backend-api/codex/responses".to_string(),
            oauth_token_url: "https://auth.openai.com/oauth/token".to_string(),
            oauth_client_id: "app_EMoamEEZ73f0CkXaXp7hrann".to_string(),
            allow_token_refresh: true,
            max_tool_turns: 10,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PatrolModelConfig {
    pub provider: String,
    pub model: String,
    pub max_tool_turns: usize,
}

impl Default for PatrolModelConfig {
    fn default() -> Self {
        Self {
            provider: "codex_oauth".to_string(),
            model: "gpt-6.2-sol".to_string(),
            max_tool_turns: 4,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ResearchModelConfig {
    pub provider: String,
    pub model: String,
    pub api_base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    pub temperature: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    pub max_tool_turns: usize,
}

impl Default for ResearchModelConfig {
    fn default() -> Self {
        Self {
            provider: "inherit".to_string(),
            model: String::new(),
            api_base_url: String::new(),
            api_key: None,
            temperature: 0.3,
            reasoning_effort: None,
            max_tool_turns: 8,
        }
    }
}

impl ResearchModelConfig {
    pub fn is_inherit(&self) -> bool {
        let p = self.provider.trim();
        p.is_empty() || p.eq_ignore_ascii_case("inherit") || p.eq_ignore_ascii_case("auto")
    }

    pub fn is_disabled(&self) -> bool {
        let p = self.provider.trim();
        p.eq_ignore_ascii_case("disabled")
            || p.eq_ignore_ascii_case("none")
            || p.eq_ignore_ascii_case("off")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AcpCoderConfig {
    pub enabled: bool,
    /// Default for a dispatch that omits `backend`.
    pub backend: AcpCoderBackend,
    /// Legacy profiles only enable the configured default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled_backends: Option<Vec<AcpCoderBackend>>,
    pub codex_bin: String,
    /// Prefer this ACP adapter if installed. An empty string explicitly selects exec.
    pub codex_acp_bin: String,
    pub agy_bin: String,
    pub model: String,
    pub service_tier: Option<String>,
    pub reasoning_effort: String,
    pub default_workspace: PathBuf,
    pub allowed_roots: Vec<PathBuf>,
    pub allow_outside_workspace: bool,
    pub sandbox_mode: String,
    pub use_worktree: bool,
    pub timeout_secs: u64,
}

impl Default for AcpCoderConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            backend: AcpCoderBackend::Codex,
            enabled_backends: None,
            codex_bin: "codex".to_string(),
            codex_acp_bin: "codex-acp".to_string(),
            agy_bin: "agy".to_string(),
            model: "gpt-6.2-sol".to_string(),
            service_tier: None,
            reasoning_effort: "max".to_string(),
            default_workspace: agent_home().join("workspace"),
            allowed_roots: Vec::new(),
            allow_outside_workspace: false,
            sandbox_mode: "danger-full-access".to_string(),
            use_worktree: true,
            timeout_secs: 900,
        }
    }
}

impl AcpCoderConfig {
    pub fn enabled_backends(&self) -> &[AcpCoderBackend] {
        self.enabled_backends
            .as_deref()
            .unwrap_or_else(|| std::slice::from_ref(&self.backend))
    }

    pub(crate) fn for_backend(&self, backend: AcpCoderBackend) -> Result<Self> {
        anyhow::ensure!(self.enabled, "models.acp_coder.enabled is false");
        self.validate_backend()?;
        anyhow::ensure!(
            self.enabled_backends().contains(&backend),
            "acp_coder backend `{}` is not enabled in models.acp_coder.enabled_backends",
            backend.as_str()
        );
        Ok(Self {
            backend,
            ..self.clone()
        })
    }

    pub(crate) fn allows_workspace(&self, canonical: &Path) -> bool {
        let roots = if self.allowed_roots.is_empty() {
            std::slice::from_ref(&self.default_workspace)
        } else {
            &self.allowed_roots
        };
        self.allow_outside_workspace
            || roots.iter().any(|root| {
                expand_tilde(root)
                    .canonicalize()
                    .is_ok_and(|root| canonical.starts_with(root))
            })
    }

    pub(crate) fn codex_service_tier(&self) -> Option<&str> {
        match (self.service_tier.as_deref(), self.model.as_str()) {
            (Some("standard"), _) => Some("default"),
            (Some(tier), _) => Some(tier),
            (None, "gpt-6.2-sol") => Some("ultrafast"),
            (None, "gpt-6.2-astra") => Some("fast"),
            (None, _) => None,
        }
    }

    pub(crate) fn validate_backend(&self) -> Result<()> {
        let enabled = self.enabled_backends();
        anyhow::ensure!(
            enabled.contains(&self.backend),
            "models.acp_coder.enabled_backends must include default backend `{}`",
            self.backend.as_str()
        );
        for (i, &backend) in enabled.iter().enumerate() {
            anyhow::ensure!(
                !enabled[..i].contains(&backend),
                "duplicate backend `{}` in models.acp_coder.enabled_backends",
                backend.as_str()
            );
            self.validate_one_backend(backend)?;
        }
        Ok(())
    }

    fn validate_one_backend(&self, backend: AcpCoderBackend) -> Result<()> {
        match (backend, self.sandbox_mode.as_str()) {
            (AcpCoderBackend::Codex, "danger-full-access" | "workspace-write" | "read-only") => {
                anyhow::ensure!(
                    !self.model.trim().is_empty()
                        && !self.reasoning_effort.trim().is_empty()
                        && self
                            .service_tier
                            .as_deref()
                            .is_none_or(|tier| !tier.trim().is_empty()),
                    "Codex model, reasoning_effort and an explicit service_tier must be nonempty"
                );
                Ok(())
            }
            (AcpCoderBackend::Agy, "danger-full-access" | "workspace-write") => Ok(()),
            (AcpCoderBackend::Agy, _) => anyhow::bail!(
                "agy uses its own terminal sandbox; models.acp_coder.sandbox_mode must be workspace-write or danger-full-access"
            ),
            (AcpCoderBackend::Codex, _) => anyhow::bail!(
                "models.acp_coder.sandbox_mode must be danger-full-access, workspace-write or read-only"
            ),
        }
    }
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AcpCoderBackend {
    #[default]
    Codex,
    Agy,
}

impl AcpCoderBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PatrolConfig {
    pub enabled: bool,
    pub interval_secs: u64,
    pub quiet_hours_start: String,
    pub quiet_hours_end: String,
    pub lookahead_days: i64,
    pub max_batch_events: usize,
}

impl Default for PatrolConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: 1500,
            quiet_hours_start: "01:00".to_string(),
            quiet_hours_end: "08:00".to_string(),
            lookahead_days: 14,
            max_batch_events: 120,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SchedulerConfig {
    pub enabled: bool,
    pub cron_tool: bool,
    pub tick_secs: u64,
    pub morning_briefing_time: String,
    pub evening_briefing_time: String,
    pub default_reminder_lead_mins: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cron_tasks: Vec<CronTaskConfig>,
}

#[derive(Deserialize)]
#[serde(default)]
struct RawSchedulerConfig {
    enabled: bool,
    cron_tool: Option<bool>,
    schedule_tool: Option<bool>,
    tick_secs: u64,
    morning_briefing_time: String,
    evening_briefing_time: String,
    default_reminder_lead_mins: Vec<i64>,
    cron_tasks: Vec<CronTaskConfig>,
}

impl Default for RawSchedulerConfig {
    fn default() -> Self {
        let base = SchedulerConfig::default();
        Self {
            enabled: base.enabled,
            cron_tool: None,
            schedule_tool: None,
            tick_secs: base.tick_secs,
            morning_briefing_time: base.morning_briefing_time,
            evening_briefing_time: base.evening_briefing_time,
            default_reminder_lead_mins: base.default_reminder_lead_mins,
            cron_tasks: base.cron_tasks,
        }
    }
}

impl<'de> Deserialize<'de> for SchedulerConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawSchedulerConfig::deserialize(deserializer)?;
        let default_cron_tool = Self::default().cron_tool;
        Ok(Self {
            enabled: raw.enabled,
            cron_tool: raw
                .cron_tool
                .or(raw.schedule_tool)
                .unwrap_or(default_cron_tool),
            tick_secs: raw.tick_secs,
            morning_briefing_time: raw.morning_briefing_time,
            evening_briefing_time: raw.evening_briefing_time,
            default_reminder_lead_mins: raw.default_reminder_lead_mins,
            cron_tasks: raw.cron_tasks,
        })
    }
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cron_tool: true,
            tick_secs: 30,
            morning_briefing_time: "08:30".to_string(),
            evening_briefing_time: "21:30".to_string(),
            default_reminder_lead_mins: vec![15],
            cron_tasks: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CronTaskConfig {
    pub id: String,
    pub cron: String,
    pub timezone: String,
    pub prompt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ChannelsConfig {
    pub telegram: TelegramConfig,
    pub onebot: OneBotConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TelegramConfig {
    pub enabled: bool,
    pub api_base_url: String,
    pub bot_token: Option<String>,
    pub allowed_user_ids: Vec<i64>,
    pub default_chat_id: String,
    pub poll_timeout_secs: u64,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            api_base_url: "https://api.telegram.org".to_string(),
            bot_token: None,
            allowed_user_ids: Vec::new(),
            default_chat_id: String::new(),
            poll_timeout_secs: 25,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OneBotConfig {
    pub enabled: bool,
    pub ws_url: String,
    pub access_token: Option<String>,
    pub allowed_user_ids: Vec<String>,
}

impl Default for OneBotConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ws_url: "ws://127.0.0.1:3001".to_string(),
            access_token: None,
            allowed_user_ids: Vec::new(),
        }
    }
}

impl AgentConfig {
    /// Only seed new profiles with these defaults. Missing keys in existing
    /// installations must keep their original service and model choices.
    pub fn standalone() -> Self {
        let mut cfg = Self::default();
        cfg.hub.enabled = false;
        cfg.cal.enabled = false;
        cfg.models.acp_coder.enabled = false;
        cfg.models.worker.provider = "main".into();
        cfg.models.patrol.provider = "main".into();
        cfg.workspace.main_mode = MainMode::WorkspaceWrite;
        cfg.research.enabled = false;
        cfg.scheduler.morning_briefing_time.clear();
        cfg.scheduler.evening_briefing_time.clear();
        cfg.identity.owner_name = "用户".into();
        cfg.identity.mention_keywords.retain(|kw| kw != "@aumn");
        cfg
    }

    pub fn config_path(explicit: Option<&Path>) -> PathBuf {
        explicit.map_or_else(|| agent_home().join("agent.toml"), expand_tilde)
    }

    pub fn load(config_path: Option<&Path>) -> Result<Self> {
        let path = Self::config_path(config_path);
        let standard = home::is_profile_config(&path);
        let mut settings = match read_settings::<toml::Table>(&path)? {
            Some(settings) => settings,
            None if standard => toml::Table::try_from(Self::standalone())?,
            None => toml::Table::new(),
        };
        if !standard {
            external_path_defaults(&mut settings);
        }
        anyhow::ensure!(
            settings
                .get("workspace")
                .and_then(|w| w.get("allow_unrestricted_shell"))
                .is_none(),
            "workspace.allow_unrestricted_shell 已废弃，请运行 aumn-agent config migrate（自定义配置请带 --config）"
        );
        let mut cfg: Self = settings
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid settings in {}", path.display()))?;
        crate::scheduler::cron::compile_tasks(&cfg.scheduler.cron_tasks)
            .with_context(|| format!("invalid scheduler.cron_tasks in {}", path.display()))?;
        cfg.settings_path = Some(std::path::absolute(&path)?);
        if standard {
            let mcp_dir = agent_home().join("mcp");
            if let Some(mut mcp) = read_settings::<McpConfig>(&mcp_dir.join("config.toml"))? {
                for server in &mut mcp.servers {
                    if matches!(server.transport, McpTransport::Stdio) {
                        server.cwd = Some(match &server.cwd {
                            Some(cwd) => mcp_dir.join(expand_tilde(cwd)),
                            None => mcp_dir.clone(),
                        });
                    }
                }
                cfg.mcp = mcp;
            }
        }
        cfg.apply_env_overrides();
        cfg.resolve_paths(standard.then(agent_home).as_deref());
        Ok(cfg)
    }

    pub fn apply_env_overrides(&mut self) {
        self.apply_env_overrides_with(|key| std::env::var(key).ok());
        if let Some(dir) = std::env::var_os("AUMN_SKILLS_DIR").filter(|dir| !dir.is_empty()) {
            self.skills.dir = PathBuf::from(dir);
        }
        if let Some(path) = std::env::var_os("AUMN_MEMORY_PATH").filter(|path| !path.is_empty()) {
            self.memory.repo_path = PathBuf::from(path);
        }
        if let Some(path) = std::env::var_os("AUMN_CAL_SOCKET").filter(|s| !s.is_empty()) {
            self.cal.uds_path = Some(path.into());
        }
    }

    pub(crate) fn apply_env_overrides_with(&mut self, lookup: impl Fn(&str) -> Option<String>) {
        if let Some(dir) = lookup("AUMN_SKILLS_DIR").filter(|dir| !dir.is_empty()) {
            self.skills.dir = PathBuf::from(dir);
        }
        if let Some(path) = lookup("AUMN_MEMORY_PATH").filter(|path| !path.is_empty()) {
            self.memory.repo_path = PathBuf::from(path);
        }
        if let Some(token) = lookup("AUMN_HUB_TOKEN").filter(|token| !token.trim().is_empty()) {
            self.hub.token = Some(token);
        }
        if let Some(url) = lookup("AUMN_HUB_URL").filter(|url| !url.trim().is_empty()) {
            self.hub.http_base_url = url;
        }
        if let Some(uds) = lookup("AUMN_HUB_UDS")
            .or_else(|| lookup("AUMN_HUB_SOCKET"))
            .filter(|uds| !uds.trim().is_empty())
        {
            self.hub.uds_path = Some(PathBuf::from(uds));
        }
        if let Some(token) = lookup("AUMN_CAL_AGENT_TOKEN")
            .or_else(|| lookup("AUMN_CAL_TOKEN"))
            .filter(|s| !s.is_empty())
        {
            self.cal.token = Some(token);
        }
        if let Some(path) = lookup("AUMN_CAL_SOCKET").filter(|s| !s.is_empty()) {
            self.cal.uds_path = Some(path.into());
        }
        if let Some(url) = lookup("AUMN_CAL_URL").filter(|url| !url.trim().is_empty()) {
            self.cal.http_base_url = url;
        }
        use crate::subagents::providers::{ProviderKind, classify_provider};

        let env_nonempty = |key: &str| {
            lookup(key)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };

        match classify_provider(&self.models.main.provider) {
            ProviderKind::Gemini => {
                if let Some(gemini_key) = lookup("GEMINI_API_KEY")
                    .or_else(|| lookup("GOOGLE_API_KEY"))
                    .filter(|k| !k.trim().is_empty())
                {
                    self.models.main.api_key = Some(gemini_key);
                }
                if let Some(gemini_base) =
                    lookup("GEMINI_BASE_URL").filter(|b| !b.trim().is_empty())
                {
                    self.models.main.api_base_url = gemini_base;
                }
            }
            ProviderKind::DeepSeek => {
                if self
                    .models
                    .main
                    .api_key
                    .as_deref()
                    .is_none_or(|k| k.trim().is_empty())
                    && let Some(ds_key) =
                        lookup("DEEPSEEK_API_KEY").filter(|k| !k.trim().is_empty())
                {
                    self.models.main.api_key = Some(ds_key);
                }
                if let Some(ds_base) =
                    lookup("DEEPSEEK_BASE_URL").filter(|b| !b.trim().is_empty())
                {
                    self.models.main.api_base_url = ds_base;
                }
            }
            ProviderKind::OpenAi => {
                if self
                    .models
                    .main
                    .api_key
                    .as_deref()
                    .is_none_or(|k| k.trim().is_empty())
                    && let Some(oa_key) = lookup("OPENAI_API_KEY").filter(|k| !k.trim().is_empty())
                {
                    self.models.main.api_key = Some(oa_key);
                }
                if let Some(oa_base) = lookup("OPENAI_BASE_URL").filter(|b| !b.trim().is_empty()) {
                    self.models.main.api_base_url = oa_base;
                }
            }
            _ => {}
        }
        if self.models.main_fallback.is_none()
            && classify_provider(&self.models.main.provider) != ProviderKind::DeepSeek
            && let Some(key) = lookup("DEEPSEEK_API_KEY").filter(|k| !k.trim().is_empty())
        {
            let ds_model = env_nonempty("DEEPSEEK_MODEL");
            let mut route = ModelsConfig::deepseek_fallback_route(ds_model.as_deref());
            route.api_key = Some(key);
            self.models.main_fallback = Some(route);
        }
        if let Some(fallback) = &mut self.models.main_fallback {
            let fb_kind = classify_provider(&fallback.provider);
            if let Some(key) =
                lookup("AUMN_MAIN_FALLBACK_API_KEY").filter(|k| !k.trim().is_empty())
            {
                fallback.api_key = Some(key);
            } else if fb_kind == ProviderKind::DeepSeek
                && fallback
                    .api_key
                    .as_deref()
                    .is_none_or(|k| k.trim().is_empty())
                && let Some(key) = lookup("DEEPSEEK_API_KEY").filter(|k| !k.trim().is_empty())
            {
                fallback.api_key = Some(key);
            } else if fb_kind == ProviderKind::OpenAi
                && fallback
                    .api_key
                    .as_deref()
                    .is_none_or(|k| k.trim().is_empty())
                && let Some(key) = lookup("OPENAI_API_KEY").filter(|k| !k.trim().is_empty())
            {
                fallback.api_key = Some(key);
            }
            if fb_kind == ProviderKind::DeepSeek
                && (fallback.api_base_url.trim().is_empty()
                    || fallback.api_base_url == "https://api.deepseek.com")
                && let Some(base) = lookup("DEEPSEEK_BASE_URL").filter(|b| !b.trim().is_empty())
            {
                fallback.api_base_url = base;
            } else if fb_kind == ProviderKind::OpenAi
                && fallback.api_base_url.trim().is_empty()
                && let Some(base) = lookup("OPENAI_BASE_URL").filter(|b| !b.trim().is_empty())
            {
                fallback.api_base_url = base;
            }
        }
        let adv_provider = env_nonempty("AUMN_ADVISOR_PROVIDER");
        let adv_key = lookup("AUMN_ADVISOR_API_KEY").filter(|s| !s.trim().is_empty());
        let adv_base = env_nonempty("AUMN_ADVISOR_BASE_URL");
        let has_adv_base = adv_base.is_some();
        let adv_model = env_nonempty("AUMN_ADVISOR_MODEL");
        if self.models.advisor.is_none()
            && (adv_provider.is_some()
                || adv_key.is_some()
                || adv_base.is_some()
                || adv_model.is_some())
        {
            let route = RawModelRouteConfig {
                provider: adv_provider,
                api_base_url: adv_base,
                api_key: adv_key,
                model: adv_model,
                ..RawModelRouteConfig::default()
            }
            .into_route(true);
            self.models.advisor = Some(route);
        } else if let Some(advisor) = &mut self.models.advisor {
            let switching_provider = adv_provider
                .as_deref()
                .is_some_and(|next| classify_provider(next) != classify_provider(&advisor.provider));
            let unpinned_toml_provider = self
                .models
                .raw_advisor
                .as_ref()
                .is_some_and(|raw| raw.provider.as_deref().is_none_or(|p| p.trim().is_empty()))
                && (adv_provider.is_some() || adv_key.is_some() || adv_base.is_some());
            if switching_provider {
                *advisor = RawModelRouteConfig {
                    provider: adv_provider,
                    api_base_url: adv_base,
                    api_key: adv_key,
                    model: adv_model,
                    temperature: Some(advisor.temperature),
                    max_history_messages: Some(advisor.max_history_messages),
                    max_tool_turns: Some(advisor.max_tool_turns),
                    session_idle_rotation_secs: Some(advisor.session_idle_rotation_secs),
                    reasoning_effort: None,
                    transport: None,
                    gemini_live_ws_url: None,
                }
                .into_route(true);
            } else if unpinned_toml_provider
                && let Some(raw) = self.models.raw_advisor.clone()
            {
                *advisor = RawModelRouteConfig {
                    provider: adv_provider.or(raw.provider),
                    api_base_url: adv_base.or(raw.api_base_url),
                    api_key: adv_key.or(raw.api_key),
                    model: adv_model.or(raw.model),
                    ..raw
                }
                .into_route(true);
            } else {
                if let Some(provider) = adv_provider {
                    advisor.provider = provider;
                }
                if let Some(key) = adv_key {
                    advisor.api_key = Some(key);
                }
                if let Some(base) = adv_base {
                    advisor.api_base_url = base;
                }
                if let Some(model) = adv_model {
                    advisor.model = model;
                }
            }
        }
        if let Some(advisor) = &mut self.models.advisor {
            match classify_provider(&advisor.provider) {
                ProviderKind::Gemini => {
                    if advisor
                        .api_key
                        .as_deref()
                        .is_none_or(|k| k.trim().is_empty())
                        && let Some(key) = lookup("GEMINI_API_KEY")
                            .or_else(|| lookup("GOOGLE_API_KEY"))
                            .filter(|k| !k.trim().is_empty())
                    {
                        advisor.api_key = Some(key);
                    }
                    if advisor.api_base_url.trim().is_empty()
                        && let Some(base) =
                            lookup("GEMINI_BASE_URL").filter(|b| !b.trim().is_empty())
                    {
                        advisor.api_base_url = base;
                    }
                }
                ProviderKind::DeepSeek => {
                    if advisor
                        .api_key
                        .as_deref()
                        .is_none_or(|k| k.trim().is_empty())
                        && let Some(key) =
                            lookup("DEEPSEEK_API_KEY").filter(|k| !k.trim().is_empty())
                    {
                        advisor.api_key = Some(key);
                    }
                    if !has_adv_base
                        && (advisor.api_base_url.trim().is_empty()
                            || advisor.api_base_url == "https://api.deepseek.com")
                        && let Some(base) =
                            lookup("DEEPSEEK_BASE_URL").filter(|b| !b.trim().is_empty())
                    {
                        advisor.api_base_url = base;
                    }
                }
                ProviderKind::OpenAi => {
                    if advisor
                        .api_key
                        .as_deref()
                        .is_none_or(|k| k.trim().is_empty())
                        && let Some(key) = lookup("OPENAI_API_KEY").filter(|k| !k.trim().is_empty())
                    {
                        advisor.api_key = Some(key);
                    }
                    if advisor.api_base_url.trim().is_empty()
                        && let Some(base) =
                            lookup("OPENAI_BASE_URL").filter(|b| !b.trim().is_empty())
                    {
                        advisor.api_base_url = base;
                    }
                }
                _ => {}
            }
        }
        if let Some(tavily_key) = lookup("TAVILY_API_KEY").filter(|k| !k.trim().is_empty()) {
            self.tavily.api_key = Some(tavily_key);
        }
        if let Some(tavily_base) = lookup("TAVILY_BASE_URL").filter(|b| !b.trim().is_empty()) {
            self.tavily.api_base_url = tavily_base;
        }
        let browser_enabled_override = env_nonempty("AUMN_BROWSER_ENABLED")
            .and_then(|raw| parse_env_bool(&raw))
            .or_else(|| env_nonempty("EGO_BROWSER_ENABLED").and_then(|raw| parse_env_bool(&raw)));
        let browser_bin =
            env_nonempty("AUMN_BROWSER_BIN").or_else(|| env_nonempty("EGO_BROWSER_BIN"));
        let browser_server = env_nonempty("AUMN_BROWSER_SERVER_NAME")
            .or_else(|| env_nonempty("EGO_BROWSER_SERVER_NAME"));
        let browser_timeout = env_nonempty("AUMN_BROWSER_TIMEOUT_SECS")
            .or_else(|| env_nonempty("EGO_BROWSER_TIMEOUT_SECS"))
            .and_then(|raw| raw.parse::<u64>().ok())
            .filter(|&secs| secs > 0);
        let has_browser_detail_env = browser_bin.is_some() || browser_server.is_some();
        if let Some(bin) = browser_bin {
            self.browser.ego_browser_bin = if bin.starts_with('~') {
                expand_tilde(Path::new(&bin)).to_string_lossy().into_owned()
            } else {
                bin
            };
        }
        if let Some(server) = browser_server {
            self.browser.server_name = Some(server);
        }
        if let Some(timeout_secs) = browser_timeout {
            self.browser.timeout_secs = timeout_secs;
        }
        if let Some(enabled) = browser_enabled_override {
            self.browser.enabled = enabled;
        } else if has_browser_detail_env {
            self.browser.enabled = true;
        }
        if let Some(tg_token) = lookup("TELEGRAM_BOT_TOKEN").filter(|t| !t.trim().is_empty()) {
            self.channels.telegram.bot_token = Some(tg_token);
        }
        if let Some(chat_id) =
            lookup("TELEGRAM_DEFAULT_CHAT_ID").filter(|c| !c.trim().is_empty())
        {
            self.channels.telegram.default_chat_id = chat_id;
        }
        if self.channels.telegram.allowed_user_ids.is_empty()
            && let Some(raw_ids) = lookup("TELEGRAM_ALLOWED_USER_IDS")
        {
            self.channels.telegram.allowed_user_ids = raw_ids
                .split(',')
                .filter_map(|s| s.trim().parse::<i64>().ok())
                .collect();
        }
        if let Some(onebot_token) = lookup("ONEBOT_ACCESS_TOKEN")
            .or_else(|| lookup("AUMN_ONEBOT_TOKEN"))
            .filter(|t| !t.trim().is_empty())
        {
            self.channels.onebot.access_token = Some(onebot_token);
        }
        if let Some(auth_path) = lookup("AUMN_CODEX_AUTH_PATH").filter(|p| !p.trim().is_empty()) {
            self.models.worker.codex_auth_path = PathBuf::from(auth_path);
        }
        if let Some(pty_enabled) = lookup("AUMN_PTY_ENABLED")
            .as_deref()
            .and_then(parse_env_bool)
        {
            self.workspace.pty_enabled = pty_enabled;
        }
        if let Some(res_enabled) = lookup("AUMN_RESEARCH_ENABLED")
            .as_deref()
            .and_then(parse_env_bool)
        {
            self.research.enabled = res_enabled;
        }
        if let Some(res_provider) = env_nonempty("AUMN_RESEARCH_PROVIDER") {
            self.models.research.provider = res_provider;
        }
        if let Some(res_model) = env_nonempty("AUMN_RESEARCH_MODEL") {
            self.models.research.model = res_model;
        }
        if let Some(res_base) = env_nonempty("AUMN_RESEARCH_BASE_URL") {
            self.models.research.api_base_url = res_base;
        }
        if let Some(res_key) = lookup("AUMN_RESEARCH_API_KEY").filter(|s| !s.trim().is_empty()) {
            self.models.research.api_key = Some(res_key);
        }
        if !self.models.research.is_inherit() {
            match classify_provider(&self.models.research.provider) {
                ProviderKind::Gemini => {
                    if self
                        .models
                        .research
                        .api_key
                        .as_deref()
                        .is_none_or(|k| k.trim().is_empty())
                        && let Some(key) = lookup("GEMINI_API_KEY")
                            .or_else(|| lookup("GOOGLE_API_KEY"))
                            .filter(|k| !k.trim().is_empty())
                    {
                        self.models.research.api_key = Some(key);
                    }
                    if self.models.research.api_base_url.trim().is_empty()
                        && let Some(base) =
                            lookup("GEMINI_BASE_URL").filter(|b| !b.trim().is_empty())
                    {
                        self.models.research.api_base_url = base;
                    }
                }
                ProviderKind::DeepSeek => {
                    if self
                        .models
                        .research
                        .api_key
                        .as_deref()
                        .is_none_or(|k| k.trim().is_empty())
                        && let Some(key) =
                            lookup("DEEPSEEK_API_KEY").filter(|k| !k.trim().is_empty())
                    {
                        self.models.research.api_key = Some(key);
                    }
                    if self.models.research.api_base_url.trim().is_empty()
                        && let Some(base) =
                            lookup("DEEPSEEK_BASE_URL").filter(|b| !b.trim().is_empty())
                    {
                        self.models.research.api_base_url = base;
                    }
                }
                ProviderKind::OpenAi => {
                    if self
                        .models
                        .research
                        .api_key
                        .as_deref()
                        .is_none_or(|k| k.trim().is_empty())
                        && let Some(key) = lookup("OPENAI_API_KEY").filter(|k| !k.trim().is_empty())
                    {
                        self.models.research.api_key = Some(key);
                    }
                    if self.models.research.api_base_url.trim().is_empty()
                        && let Some(base) =
                            lookup("OPENAI_BASE_URL").filter(|b| !b.trim().is_empty())
                    {
                        self.models.research.api_base_url = base;
                    }
                }
                _ => {}
            }
        }
    }

    pub fn expand_paths(&mut self) {
        self.resolve_paths(None);
    }

    fn resolve_paths(&mut self, base: Option<&Path>) {
        self.map_paths(|p| base.unwrap_or(Path::new("")).join(expand_tilde(p)));
        if self.browser.ego_browser_bin.starts_with('~') {
            self.browser.ego_browser_bin = expand_tilde(Path::new(&self.browser.ego_browser_bin))
                .to_string_lossy()
                .into_owned();
        }
    }

    fn map_paths(&mut self, resolve: impl Fn(&Path) -> PathBuf + Copy) {
        self.db_path = resolve(&self.db_path);
        self.skills.dir = resolve(&self.skills.dir);
        self.memory.repo_path = resolve(&self.memory.repo_path);
        for root in &mut self.inspect.allowed_roots {
            *root = resolve(root);
        }
        for root in &mut self.isolation.extra_private_roots {
            *root = resolve(root);
        }
        for root in &mut self.workspace.allowed_roots {
            *root = resolve(root);
        }
        self.hooks.state_dir = resolve(&self.hooks.state_dir);
        for server in &mut self.mcp.servers {
            server.cwd = server.cwd.as_deref().map(resolve);
        }
        self.prompts_dir = resolve(&self.prompts_dir);
        self.style_guide_path = self.style_guide_path.as_deref().map(resolve);
        self.models.worker.codex_auth_path = resolve(&self.models.worker.codex_auth_path);
        self.models.acp_coder.default_workspace = resolve(&self.models.acp_coder.default_workspace);
        for root in &mut self.models.acp_coder.allowed_roots {
            *root = resolve(root);
        }
        if let Some(uds) = &self.hub.uds_path {
            self.hub.uds_path = Some(resolve(uds));
        }
        self.cal.uds_path = self.cal.uds_path.as_deref().map(resolve);
        self.cal.reminder_hook = self.cal.reminder_hook.as_deref().map(resolve);
    }

    /// Hot-reload prompt file from `prompts_dir`, falling back to built-in default so missing
    /// files never crash the daemon.
    pub fn read_prompt(&self, filename: &str, fallback: &str) -> String {
        let path = self.prompts_dir.join(filename);
        match std::fs::read_to_string(&path) {
            Ok(text) if !text.trim().is_empty() => text,
            _ => fallback.to_string(),
        }
    }

    /// Load a known role template. Only a literal slot in the template opts in to
    /// the shared voice. Never expand files named by messages, memory or skills.
    pub(crate) fn role_prompt(&self, filename: &'static str) -> String {
        let read = |name: &str| {
            let fallback = home::PROMPTS
                .get_file(name)
                .and_then(|file| file.contents_utf8())
                .expect("role prompt must be bundled");
            self.read_prompt(name, fallback)
        };
        let mut prompt = read(filename);
        if prompt.contains("{{SOUL}}") {
            prompt = prompt.replace("{{SOUL}}", read("SOUL.md").trim());
        }
        // Keep existing customized prompts intact. Expand the bundled identity
        // slot after the shared voice has been inserted.
        prompt = prompt.replace("{{OWNER}}", &self.identity.owner_name);
        if filename == "assistant.md" {
            let conventions = self.read_prompt("AGENTS.md", "");
            if !conventions.is_empty() {
                prompt.push_str("\n\n# 本人的工作约定\n\n");
                prompt.push_str(conventions.trim());
            }
        }
        prompt
    }
}

// External configs have historically resolved their implicit paths from the launch directory.
pub(crate) fn external_path_defaults(settings: &mut toml::Table) {
    let paths: &[(&[&str], &str, &str)] = &[
        (&[], "db_path", "./data/agent.db"),
        (&[], "prompts_dir", "./config/prompts"),
        (&[], "style_guide_path", "../AUMNERTIC_STYLE.md"),
        (&["skills"], "dir", "./skills"),
        (&["memory"], "repo_path", "../aumn-memory"),
        (&["hooks"], "state_dir", "./data/hooks"),
        (
            &["models", "worker"],
            "codex_auth_path",
            "./data/codex_auth.json",
        ),
        (&["models", "acp_coder"], "default_workspace", "."),
    ];
    'paths: for &(sections, key, path) in paths {
        let mut table = &mut *settings;
        for &section in sections {
            let Some(child) = table
                .entry(section)
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
            else {
                continue 'paths;
            };
            table = child;
        }
        table
            .entry(key)
            .or_insert_with(|| toml::Value::String(path.into()));
    }
}

pub(crate) fn parse_env_bool(raw: &str) -> Option<bool> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("1")
        || trimmed.eq_ignore_ascii_case("true")
        || trimmed.eq_ignore_ascii_case("yes")
        || trimmed.eq_ignore_ascii_case("on")
    {
        Some(true)
    } else if trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("no")
        || trimmed.eq_ignore_ascii_case("off")
    {
        Some(false)
    } else {
        None
    }
}

pub(crate) fn telegram_allowed_user_ids_from_env() -> Vec<i64> {
    std::env::var("TELEGRAM_ALLOWED_USER_IDS")
        .unwrap_or_default()
        .split(',')
        .filter_map(|s| s.trim().parse::<i64>().ok())
        .collect()
}

pub fn expand_tilde(path: &Path) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("~")
        && let Some(home) = std::env::home_dir().filter(|p| p.is_absolute())
    {
        return home.join(rest);
    }
    path.to_path_buf()
}

fn read_settings<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    // TOML's normal error display can quote a line containing a credential.
    toml::from_str(&raw).map(Some).map_err(|err| {
        let line = err.span().map_or(1, |s| {
            raw.as_bytes()[..s.start.min(raw.len())]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
                + 1
        });
        anyhow::anyhow!("invalid settings in {} at line {line}", path.display())
    })
}
