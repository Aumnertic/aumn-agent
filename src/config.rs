use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::mcp::policy::{McpApprovalMode, McpApprovalRule};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    pub timezone: String,
    pub db_path: PathBuf,
    pub prompts_dir: PathBuf,
    pub style_guide_path: Option<PathBuf>,
    pub identity: IdentityConfig,
    pub hub: HubConfig,
    pub models: ModelsConfig,
    pub patrol: PatrolConfig,
    pub scheduler: SchedulerConfig,
    pub channels: ChannelsConfig,
    pub skills: SkillsConfig,
    pub mcp: McpConfig,
    pub memory: MemoryConfig,
    pub inspect: InspectConfig,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            timezone: "Asia/Shanghai".to_string(),
            db_path: PathBuf::from("./data/agent.db"),
            prompts_dir: PathBuf::from("./config/prompts"),
            style_guide_path: Some(PathBuf::from("../AUMNERTIC_STYLE.md")),
            identity: IdentityConfig::default(),
            hub: HubConfig::default(),
            models: ModelsConfig::default(),
            patrol: PatrolConfig::default(),
            scheduler: SchedulerConfig::default(),
            channels: ChannelsConfig::default(),
            skills: SkillsConfig::default(),
            mcp: McpConfig::default(),
            memory: MemoryConfig::default(),
            inspect: InspectConfig::default(),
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
            dir: PathBuf::from("./skills"),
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
            repo_path: PathBuf::from("../aumn-memory"),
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    pub enabled: bool,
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
            approval_mode: McpApprovalMode::AllowAll,
            connect_timeout_secs: 15,
            call_timeout_secs: 60,
            servers: Vec::new(),
            rules: Vec::new(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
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
    pub uds_path: Option<PathBuf>,
    pub http_base_url: String,
    pub consumer_id: String,
    pub stream_batch_size: usize,
    pub token: Option<String>,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            uds_path: Some(PathBuf::from("/run/aumn-hub/hubd.sock")),
            http_base_url: "http://127.0.0.1:18081".to_string(),
            consumer_id: "aumn-agent-patrol".to_string(),
            stream_batch_size: 50,
            token: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelsConfig {
    pub main: ModelRouteConfig,
    pub worker: WorkerModelConfig,
    pub patrol: PatrolModelConfig,
    pub acp_coder: AcpCoderConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelRouteConfig {
    pub provider: String,
    pub api_base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub temperature: f64,
    pub max_history_messages: usize,
    pub max_tool_turns: usize,
    pub reasoning_effort: Option<String>,
    pub transport: String,
    pub gemini_live_ws_url: Option<String>,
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
            max_tool_turns: 5,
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
            codex_auth_path: PathBuf::from("./data/codex_auth.json"),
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
pub struct AcpCoderConfig {
    pub codex_bin: String,
    pub default_workspace: PathBuf,
    pub allowed_roots: Vec<PathBuf>,
    pub sandbox_mode: String,
    pub use_worktree: bool,
    pub timeout_secs: u64,
}

impl Default for AcpCoderConfig {
    fn default() -> Self {
        Self {
            codex_bin: "codex".to_string(),
            default_workspace: PathBuf::from("."),
            allowed_roots: Vec::new(),
            sandbox_mode: "workspace-write".to_string(),
            use_worktree: true,
            timeout_secs: 900,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SchedulerConfig {
    pub enabled: bool,
    pub tick_secs: u64,
    pub morning_briefing_time: String,
    pub evening_briefing_time: String,
    pub default_reminder_lead_mins: Vec<i64>,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            tick_secs: 30,
            morning_briefing_time: "08:30".to_string(),
            evening_briefing_time: "21:30".to_string(),
            default_reminder_lead_mins: vec![15],
        }
    }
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
    pub fn load(config_path: Option<&Path>) -> Result<Self> {
        let mut cfg = if let Some(path) = config_path {
            if path.exists() {
                let raw = std::fs::read_to_string(path)
                    .with_context(|| format!("failed to read config {}", path.display()))?;
                toml::from_str::<AgentConfig>(&raw)
                    .with_context(|| format!("failed to parse TOML {}", path.display()))?
            } else {
                Self::default()
            }
        } else {
            let default_local = Path::new("./config/agent.toml");
            let default_etc = Path::new("/etc/aumn-agent/agent.toml");
            if default_local.exists() {
                let raw = std::fs::read_to_string(default_local)?;
                toml::from_str::<AgentConfig>(&raw)?
            } else if default_etc.exists() {
                let raw = std::fs::read_to_string(default_etc)?;
                toml::from_str::<AgentConfig>(&raw)?
            } else {
                Self::default()
            }
        };

        cfg.apply_env_overrides();
        cfg.expand_paths();
        Ok(cfg)
    }

    pub fn apply_env_overrides(&mut self) {
        if let Some(dir) = std::env::var_os("AUMN_SKILLS_DIR").filter(|dir| !dir.is_empty()) {
            self.skills.dir = PathBuf::from(dir);
        }
        if let Some(path) = std::env::var_os("AUMN_MEMORY_PATH").filter(|path| !path.is_empty()) {
            self.memory.repo_path = PathBuf::from(path);
        }
        if let Ok(token) = std::env::var("AUMN_HUB_TOKEN")
            && !token.trim().is_empty()
        {
            self.hub.token = Some(token);
        }
        if let Ok(url) = std::env::var("AUMN_HUB_URL")
            && !url.trim().is_empty()
        {
            self.hub.http_base_url = url;
        }
        if let Ok(uds) = std::env::var("AUMN_HUB_UDS")
            && !uds.trim().is_empty()
        {
            self.hub.uds_path = Some(PathBuf::from(uds));
        }
        if let Ok(gemini_key) =
            std::env::var("GEMINI_API_KEY").or_else(|_| std::env::var("GOOGLE_API_KEY"))
            && !gemini_key.trim().is_empty()
        {
            self.models.main.api_key = Some(gemini_key);
        }
        if let Ok(gemini_base) = std::env::var("GEMINI_BASE_URL")
            && !gemini_base.trim().is_empty()
        {
            self.models.main.api_base_url = gemini_base;
        }
        if let Ok(tg_token) = std::env::var("TELEGRAM_BOT_TOKEN")
            && !tg_token.trim().is_empty()
        {
            self.channels.telegram.bot_token = Some(tg_token);
        }
        if let Ok(chat_id) = std::env::var("TELEGRAM_DEFAULT_CHAT_ID")
            && !chat_id.trim().is_empty()
        {
            self.channels.telegram.default_chat_id = chat_id;
        }
        if let Ok(uids) = std::env::var("TELEGRAM_ALLOWED_USER_IDS")
            && !uids.trim().is_empty()
            && self.channels.telegram.allowed_user_ids.is_empty()
        {
            self.channels.telegram.allowed_user_ids = uids
                .split(',')
                .filter_map(|s| s.trim().parse::<i64>().ok())
                .collect();
        }
        if let Ok(auth_path) = std::env::var("AUMN_CODEX_AUTH_PATH")
            && !auth_path.trim().is_empty()
        {
            self.models.worker.codex_auth_path = PathBuf::from(auth_path);
        }
    }

    pub fn expand_paths(&mut self) {
        self.db_path = expand_tilde(&self.db_path);
        self.skills.dir = expand_tilde(&self.skills.dir);
        self.memory.repo_path = expand_tilde(&self.memory.repo_path);
        for root in &mut self.inspect.allowed_roots {
            *root = expand_tilde(root);
        }
        for server in &mut self.mcp.servers {
            server.cwd = server.cwd.as_deref().map(expand_tilde);
        }
        self.prompts_dir = expand_tilde(&self.prompts_dir);
        self.style_guide_path = self.style_guide_path.as_ref().map(|p| expand_tilde(p));
        self.models.worker.codex_auth_path = expand_tilde(&self.models.worker.codex_auth_path);
        self.models.acp_coder.default_workspace =
            expand_tilde(&self.models.acp_coder.default_workspace);
        for root in &mut self.models.acp_coder.allowed_roots {
            *root = expand_tilde(root);
        }
        if let Some(uds) = &self.hub.uds_path {
            self.hub.uds_path = Some(expand_tilde(uds));
        }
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
}

pub fn expand_tilde(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    if raw == "~"
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home);
    }
    path.to_path_buf()
}
