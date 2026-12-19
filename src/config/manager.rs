use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use jiff::tz::TimeZone;
use serde::Serialize;
use serde_json::{Value as JsonValue, json};
use toml_edit::{Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, Value as TomlValue};

use crate::mcp::policy::{McpApprovalMode, McpApprovalRule, RuleAction, RuleBasedApprover};
use crate::subagents::providers::{
    ProviderKind, classify_provider, parse_reasoning_effort, valid_model_alias,
    validate_auth_path_isolation,
};

use super::secrets_env::{
    CANONICAL_SECRET_KEYS, MASKED_SECRET, SecretsEnvDoc, atomic_write_0600, is_secret_env_key,
    mask_secret_value, validate_env_key_name,
};
use super::{
    AcpCoderBackend, AgentConfig, CronTaskConfig, MainMode, McpConfig, McpExposureMode,
    McpServerConfig, McpTransport, TrackingCheckStrategy, expand_tilde, external_path_defaults,
    home, parse_env_bool,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ValueSource {
    #[serde(rename = "agent.toml")]
    AgentToml,
    #[serde(rename = "secrets.env")]
    SecretsEnv,
    #[serde(rename = "mcp/config.toml")]
    McpToml,
    #[serde(rename = "env")]
    Env,
    #[serde(rename = "default")]
    Default,
}

impl ValueSource {
    pub fn cli_badge(self) -> &'static str {
        match self {
            Self::AgentToml => "[agent.toml]",
            Self::SecretsEnv => "[secrets.env]",
            Self::McpToml => "[mcp/config.toml]",
            Self::Env => "[env]",
            Self::Default => "[default]",
        }
    }

    pub fn tui_badge(self, dirty: bool) -> &'static str {
        if dirty {
            return "[已修改*]";
        }
        match self {
            Self::AgentToml => "[agent.toml]",
            Self::SecretsEnv => "[secrets.env]",
            Self::McpToml => "[mcp/config.toml]",
            Self::Env => "[环境变量覆盖]",
            Self::Default => "[默认]",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigEntry {
    pub key: String,
    pub value: JsonValue,
    pub source: ValueSource,
    pub secret: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shadowed_file_source: Option<ValueSource>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffKind {
    Added,
    Modified,
    Removed,
}

#[derive(Debug, Clone)]
pub struct DiffLine {
    pub key: String,
    pub kind: DiffKind,
    pub before: String,
    pub after: String,
}

#[derive(Debug, Clone)]
pub struct FileDiffGroup {
    pub label: &'static str,
    pub path: PathBuf,
    pub changes: Vec<DiffLine>,
}

#[derive(Debug, Clone)]
pub struct SetOutcome {
    pub canonical_key: String,
    pub target_file: &'static str,
    pub secret: bool,
    pub routed_from: Option<String>,
    pub shadowed_by_process_env: bool,
}

#[derive(Debug, Clone)]
pub struct UnsetOutcome {
    pub canonical_key: String,
    pub target_file: &'static str,
    pub removed: bool,
}

type CredentialRoute = (String, Option<&'static [&'static str]>);

#[derive(Clone)]
pub struct ConfigWorkspace {
    profile_mode: bool,
    profile_root: Option<PathBuf>,
    agent_toml_path: PathBuf,
    secrets_env_path: PathBuf,
    mcp_toml_path: Option<PathBuf>,

    agent_doc: DocumentMut,
    orig_agent_text: String,
    agent_existed: bool,

    secrets_doc: SecretsEnvDoc,
    orig_secrets_map: BTreeMap<String, String>,

    mcp_doc: Option<DocumentMut>,
    orig_mcp_text: Option<String>,
    mcp_existed: bool,

    process_env: BTreeMap<String, String>,
    modified_keys: BTreeSet<String>,
}

impl ConfigWorkspace {
    pub fn open(config_path: &Path) -> Result<Self> {
        let mut process_env = BTreeMap::new();
        for (k, v) in std::env::vars() {
            process_env.insert(k, v);
        }
        Self::open_with_process_env(config_path, process_env)
    }

    pub fn open_with_process_env(
        config_path: &Path,
        process_env: BTreeMap<String, String>,
    ) -> Result<Self> {
        let profile_mode = home::is_profile_config(config_path);
        if profile_mode {
            if !config_path.try_exists()? {
                home::initialize()?;
            } else {
                home::ensure_runtime_dirs()?;
            }
        }

        let agent_toml_path = config_path.to_path_buf();
        let (profile_root, secrets_env_path, mcp_toml_path) = if profile_mode {
            let root = home::agent_home();
            (
                Some(root.clone()),
                root.join("secrets.env"),
                Some(root.join("mcp/config.toml")),
            )
        } else {
            let parent = config_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            (None, parent.join("secrets.env"), None)
        };

        Self::open_paths(
            profile_mode,
            profile_root,
            agent_toml_path,
            secrets_env_path,
            mcp_toml_path,
            process_env,
        )
    }

    /// Open an arbitrary directory as a 3-file standard profile root (`agent.toml`, `secrets.env`,
    /// `mcp/config.toml`) without mutating process-global `HOME`, enabling deterministic scripted
    /// TUI & Wizard tests against 3-file profile persistence.
    pub fn open_profile_root_with_env(
        profile_root: &Path,
        process_env: BTreeMap<String, String>,
    ) -> Result<Self> {
        fs::create_dir_all(profile_root.join("mcp"))
            .with_context(|| format!("创建 {} 失败", profile_root.display()))?;
        Self::open_paths(
            true,
            Some(profile_root.to_path_buf()),
            profile_root.join("agent.toml"),
            profile_root.join("secrets.env"),
            Some(profile_root.join("mcp/config.toml")),
            process_env,
        )
    }

    fn open_paths(
        profile_mode: bool,
        profile_root: Option<PathBuf>,
        agent_toml_path: PathBuf,
        secrets_env_path: PathBuf,
        mcp_toml_path: Option<PathBuf>,
        process_env: BTreeMap<String, String>,
    ) -> Result<Self> {
        let (orig_agent_text, agent_existed) = read_optional_text(&agent_toml_path)?;
        let agent_doc = parse_toml_doc(&orig_agent_text, &agent_toml_path)?;

        let secrets_doc = SecretsEnvDoc::load(&secrets_env_path)?;
        let orig_secrets_map = secrets_doc.to_map();

        let (mcp_doc, orig_mcp_text, mcp_existed) = match &mcp_toml_path {
            Some(mcp_path) => {
                let (raw, existed) = read_optional_text(mcp_path)?;
                let doc = parse_toml_doc(&raw, mcp_path)?;
                (Some(doc), Some(raw), existed)
            }
            None => (None, None, false),
        };

        Ok(Self {
            profile_mode,
            profile_root,
            agent_toml_path,
            secrets_env_path,
            mcp_toml_path,
            agent_doc,
            orig_agent_text,
            agent_existed,
            secrets_doc,
            orig_secrets_map,
            mcp_doc,
            orig_mcp_text,
            mcp_existed,
            process_env,
            modified_keys: BTreeSet::new(),
        })
    }

    pub fn is_profile_mode(&self) -> bool {
        self.profile_mode
    }

    pub fn clone_for_staging(&self) -> Self {
        self.clone()
    }

    pub fn agent_toml_path(&self) -> &Path {
        &self.agent_toml_path
    }

    pub fn secrets_env_path(&self) -> &Path {
        &self.secrets_env_path
    }

    pub fn mcp_toml_path(&self) -> Option<&Path> {
        self.mcp_toml_path.as_deref()
    }

    pub fn is_dirty(&self) -> bool {
        let agent_changed = self.agent_doc.to_string() != self.orig_agent_text;
        let secrets_changed = self.secrets_doc.to_map() != self.orig_secrets_map;
        let mcp_changed = match (&self.mcp_doc, &self.orig_mcp_text) {
            (Some(doc), Some(orig)) => doc.to_string() != *orig,
            _ => false,
        };
        agent_changed || secrets_changed || mcp_changed
    }

    pub fn is_key_modified(&self, key: &str) -> bool {
        self.modified_keys.contains(key)
            || key
                .strip_prefix("secrets.")
                .is_some_and(|k| self.modified_keys.contains(k))
    }

    pub fn secrets_doc(&self) -> &SecretsEnvDoc {
        &self.secrets_doc
    }

    pub fn process_env_value(&self, key: &str) -> Option<&str> {
        self.process_env
            .get(key)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }

    pub fn resolve_codex_auth_path(&self, cfg: &AgentConfig) -> PathBuf {
        let expanded = expand_tilde(&cfg.models.worker.codex_auth_path);
        if self.profile_mode && expanded.is_relative() {
            let root = self
                .profile_root
                .clone()
                .unwrap_or_else(home::agent_home);
            root.join(expanded)
        } else {
            expanded
        }
    }

    pub fn is_codex_oauth_configured(&self) -> (bool, PathBuf) {
        let cfg = self
            .effective_config()
            .unwrap_or_else(|_| AgentConfig::default());
        let auth_path = self.resolve_codex_auth_path(&cfg);
        let env_token = self
            .effective_env_lookup("CHATGPT_ACCESS_TOKEN")
            .or_else(|| self.effective_env_lookup("CODEX_ACCESS_TOKEN"));
        if env_token.is_some_and(|t| !t.trim().is_empty()) {
            return (true, auth_path);
        }
        let file_ok = fs::read_to_string(&auth_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<JsonValue>(&raw).ok())
            .is_some_and(|doc| {
                let has_str = |path: &[&str]| {
                    let mut cur = &doc;
                    for p in path {
                        let Some(next) = cur.get(*p) else {
                            return false;
                        };
                        cur = next;
                    }
                    cur.as_str().is_some_and(|s| !s.trim().is_empty())
                };
                has_str(&["tokens", "access_token"])
                    || has_str(&["access_token"])
                    || (cfg.models.worker.allow_token_refresh
                        && (has_str(&["tokens", "refresh_token"]) || has_str(&["refresh_token"])))
            });
        (file_ok, auth_path)
    }

    fn effective_env_lookup(&self, key: &str) -> Option<String> {
        if let Some(v) = self.process_env.get(key).filter(|v| !v.is_empty()) {
            return Some(v.clone());
        }
        if self.profile_mode
            && let Some(v) = self.secrets_doc.get(key).filter(|v| !v.is_empty())
        {
            return Some(v.to_string());
        }
        None
    }

    /// Parse raw `AgentConfig` + `McpConfig` from current TOML documents without applying env overrides
    /// or mutating relative paths, preserving clean file-level values.
    pub fn raw_configs(&self) -> Result<(AgentConfig, McpConfig)> {
        let agent_str = self.agent_doc.to_string();
        let mut settings: toml::Table =
            parse_toml_with_sanitized_err(&agent_str, &self.agent_toml_path)?;
        if !self.profile_mode {
            external_path_defaults(&mut settings);
        } else {
            // Standard profile relative defaults (match home::initialize())
            let root = home::agent_home();
            let mut defaults = AgentConfig::default();
            defaults.map_paths(|p| p.strip_prefix(&root).unwrap_or(p).to_owned());
            if !settings.contains_key("db_path") {
                settings.insert(
                    "db_path".into(),
                    toml::Value::String(defaults.db_path.to_string_lossy().into_owned()),
                );
            }
            if !settings.contains_key("prompts_dir") {
                settings.insert(
                    "prompts_dir".into(),
                    toml::Value::String(defaults.prompts_dir.to_string_lossy().into_owned()),
                );
            }
            if !settings.contains_key("style_guide_path")
                && let Some(sg) = defaults.style_guide_path
            {
                settings.insert(
                    "style_guide_path".into(),
                    toml::Value::String(sg.to_string_lossy().into_owned()),
                );
            }
        }
        ensure!(
            settings
                .get("workspace")
                .and_then(|w| w.get("allow_unrestricted_shell"))
                .is_none(),
            "检测到已废弃的 workspace.allow_unrestricted_shell，请先运行 aumn-agent config migrate"
        );
        let mut cfg: AgentConfig = settings
            .try_into()
            .map_err(|_| anyhow!("配置文件 {} 中存在类型或枚举不匹配的设置", self.agent_toml_path.display()))?;

        let mcp_cfg = if let Some(mcp_doc) = &self.mcp_doc {
            let mcp_path = self
                .mcp_toml_path
                .as_deref()
                .unwrap_or(&self.agent_toml_path);
            let mcp_raw = mcp_doc.to_string();
            if mcp_raw.trim().is_empty() {
                McpConfig::default()
            } else {
                parse_toml_with_sanitized_err::<McpConfig>(&mcp_raw, mcp_path)?
            }
        } else {
            cfg.mcp.clone()
        };
        cfg.mcp = mcp_cfg.clone();
        Ok((cfg, mcp_cfg))
    }

    pub fn effective_config(&self) -> Result<AgentConfig> {
        let (mut cfg, _) = self.raw_configs()?;
        cfg.apply_env_overrides_with(|k| self.effective_env_lookup(k));
        // For CalConfig (which skips token during serde), also check explicit secrets.env in `--config` mode
        if !self.profile_mode
            && cfg.cal.token.is_none()
            && let Some(tok) = self
                .secrets_doc
                .get("AUMN_CAL_AGENT_TOKEN")
                .or_else(|| self.secrets_doc.get("AUMN_CAL_TOKEN"))
                .filter(|s| !s.is_empty())
        {
            cfg.cal.token = Some(tok.to_string());
        }
        Ok(cfg)
    }

    /// Full Validation Gate: verifies `agent.toml` + `mcp/config.toml` + `secrets.env` together
    /// before anything is written to disk. Never includes secret values in error messages.
    pub fn validate(&self) -> Result<()> {
        let _ = self
            .secrets_doc
            .to_verified_string()
            .context("secrets.env 校验失败")?;

        if self.profile_mode && self.agent_doc.contains_key("mcp") && self.modified_keys.iter().any(|k| k.starts_with("mcp.")) {
            bail!("标准模式下 MCP 配置必须写入 mcp/config.toml，不能写入 agent.toml");
        }

        let (cfg, mcp) = self.raw_configs()?;

        TimeZone::get(cfg.timezone.trim()).map_err(|_| {
            anyhow!(
                "无效的 IANA 时区 `{}`（示例: Asia/Shanghai、UTC、America/New_York）",
                cfg.timezone
            )
        })?;

        validate_provider_name("models.main.provider", &cfg.models.main.provider, false)?;
        validate_route_fields("models.main", &cfg.models.main)?;

        if let Some(fb) = &cfg.models.main_fallback {
            validate_provider_name("models.main_fallback.provider", &fb.provider, true)?;
            validate_route_fields("models.main_fallback", fb)?;
        }
        if let Some(adv) = &cfg.models.advisor {
            validate_provider_name("models.advisor.provider", &adv.provider, true)?;
            validate_route_fields("models.advisor", adv)?;
        }
        for (alias, route) in &cfg.models.aliases {
            ensure!(
                valid_model_alias(alias),
                "模型别名 `{alias}` 无效：不能为 `default`，且仅允许 ASCII 字母、数字、`-` 和 `_`"
            );
            validate_provider_name(&format!("models.aliases.{alias}.provider"), &route.provider, true)?;
            validate_route_fields(&format!("models.aliases.{alias}"), route)?;
        }
        validate_provider_name("models.worker.provider", &cfg.models.worker.provider, false)?;
        validate_provider_name("models.patrol.provider", &cfg.models.patrol.provider, true)?;
        validate_research_provider_name("models.research.provider", &cfg.models.research.provider)?;
        ensure!(
            cfg.models.research.temperature.is_finite()
                && (0.0..=2.0).contains(&cfg.models.research.temperature),
            "`models.research.temperature` 必须在 0.0 到 2.0 之间"
        );
        if let Some(effort) = cfg
            .models
            .research
            .reasoning_effort
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            ensure!(
                parse_reasoning_effort(effort).is_some(),
                "`models.research.reasoning_effort` 无效（可选值: off, minimal, low, medium, high, xhigh, max）"
            );
        }
        ensure!(
            cfg.research.interval_secs >= 10,
            "`research.interval_secs` 必须大于等于 10 秒"
        );
        ensure!(
            cfg.research.base_cooldown_secs >= 10
                && cfg.research.max_cooldown_secs >= cfg.research.base_cooldown_secs,
            "`research.max_cooldown_secs` 必须大于等于 `research.base_cooldown_secs`（且均 >= 10 秒）"
        );
        ensure!(
            !cfg.research.prompt_file.trim().is_empty()
                && !cfg.research.prompt_file.contains(".."),
            "`research.prompt_file` 必须为合法相对文件名（不能包含 `..`）"
        );

        let codex_auth_path = self.resolve_codex_auth_path(&cfg);
        validate_auth_path_isolation(&codex_auth_path).map_err(|_| {
            anyhow!(
                "`models.worker.codex_auth_path` 必须使用独立凭据文件路径，不能指向交互式 `~/.codex/auth.json`（避免单次刷新 Token 竞争失效）"
            )
        })?;

        validate_service_http_url("hub.http_base_url", &cfg.hub.http_base_url)?;
        validate_service_http_url("cal.http_base_url", &cfg.cal.http_base_url)?;

        cfg.models
            .acp_coder
            .validate_backend()
            .map_err(|e| anyhow!("编码子代理配置校验失败: {e}"))?;
        ensure!(
            parse_reasoning_effort(&cfg.models.acp_coder.reasoning_effort).is_some(),
            "models.acp_coder.reasoning_effort 无效（可选值: off, minimal, low, medium, high, xhigh, max）"
        );

        validate_hhmm_or_empty("patrol.quiet_hours_start", &cfg.patrol.quiet_hours_start, false)?;
        validate_hhmm_or_empty("patrol.quiet_hours_end", &cfg.patrol.quiet_hours_end, false)?;
        validate_hhmm_or_empty(
            "scheduler.morning_briefing_time",
            &cfg.scheduler.morning_briefing_time,
            true,
        )?;
        validate_hhmm_or_empty(
            "scheduler.evening_briefing_time",
            &cfg.scheduler.evening_briefing_time,
            true,
        )?;
        validate_hhmm_or_empty(
            "memory.archivist_cron_time",
            &cfg.memory.archivist_cron_time,
            true,
        )?;

        crate::scheduler::cron::compile_tasks(&cfg.scheduler.cron_tasks)
            .map_err(|e| anyhow!("定时任务 scheduler.cron_tasks 校验失败: {e}"))?;

        RuleBasedApprover::new(&mcp.rules)
            .map_err(|e| anyhow!("MCP 审批规则校验失败: {e}"))?;

        let mut server_names = BTreeSet::new();
        for server in &mcp.servers {
            ensure!(
                !server.name.trim().is_empty(),
                "MCP 服务名称 (mcp.servers[].name) 不能为空"
            );
            ensure!(
                server_names.insert(server.name.clone()),
                "存在重复的 MCP 服务名称 `{}`",
                server.name
            );
        }

        Ok(())
    }

    /// Atomically persist all modified files (and enforce `0600` permissions on existing target files),
    /// gated by `self.validate()` and optimistic compare-on-save against concurrent external edits.
    pub fn save(&mut self) -> Result<()> {
        self.validate()?;

        verify_toml_unchanged_on_disk(
            &self.agent_toml_path,
            &self.orig_agent_text,
            self.agent_existed,
        )?;
        if let (Some(mcp_path), Some(orig_mcp)) = (&self.mcp_toml_path, &self.orig_mcp_text) {
            verify_toml_unchanged_on_disk(mcp_path, orig_mcp, self.mcp_existed)?;
        }
        self.secrets_doc
            .verify_unchanged_on_disk(&self.secrets_env_path)?;

        let new_agent_text = self.agent_doc.to_string();
        let agent_changed = new_agent_text != self.orig_agent_text;
        let agent_needs_chmod = self.agent_existed && !has_mode_0600(&self.agent_toml_path);
        if agent_changed || !self.agent_existed || agent_needs_chmod {
            atomic_write_0600(&self.agent_toml_path, new_agent_text.as_bytes())?;
            self.orig_agent_text = new_agent_text;
            self.agent_existed = true;
        }

        if let (Some(mcp_path), Some(mcp_doc)) = (&self.mcp_toml_path, &self.mcp_doc) {
            let new_mcp_text = mcp_doc.to_string();
            let mcp_changed = self.orig_mcp_text.as_deref() != Some(new_mcp_text.as_str());
            let mcp_needs_chmod = self.mcp_existed && !has_mode_0600(mcp_path);
            if mcp_changed || (self.profile_mode && !self.mcp_existed) || mcp_needs_chmod {
                atomic_write_0600(mcp_path, new_mcp_text.as_bytes())?;
                self.orig_mcp_text = Some(new_mcp_text);
                self.mcp_existed = true;
            }
        }

        let secrets_changed = self.secrets_doc.to_map() != self.orig_secrets_map;
        let secrets_needs_chmod =
            self.secrets_doc.existed_on_disk() && !has_mode_0600(&self.secrets_env_path);
        if secrets_changed
            || (self.profile_mode && !self.secrets_doc.existed_on_disk())
            || secrets_needs_chmod
        {
            self.secrets_doc.save_atomic_0600(&self.secrets_env_path)?;
            self.orig_secrets_map = self.secrets_doc.to_map();
        }

        self.modified_keys.clear();
        Ok(())
    }

    /// Build masked diff summary grouped by target file (`agent.toml`, `secrets.env`, `mcp/config.toml`).
    pub fn masked_diff_groups(&self) -> Result<Vec<FileDiffGroup>> {
        let mut baseline = Self {
            profile_mode: self.profile_mode,
            profile_root: self.profile_root.clone(),
            agent_toml_path: self.agent_toml_path.clone(),
            secrets_env_path: self.secrets_env_path.clone(),
            mcp_toml_path: self.mcp_toml_path.clone(),
            agent_doc: parse_toml_doc(&self.orig_agent_text, &self.agent_toml_path)
                .unwrap_or_default(),
            orig_agent_text: self.orig_agent_text.clone(),
            agent_existed: self.agent_existed,
            secrets_doc: {
                let mut d = SecretsEnvDoc::default();
                for (k, v) in &self.orig_secrets_map {
                    let _ = d.set(k, v);
                }
                d
            },
            orig_secrets_map: self.orig_secrets_map.clone(),
            mcp_doc: match (&self.mcp_toml_path, &self.orig_mcp_text) {
                (Some(p), Some(raw)) => Some(parse_toml_doc(raw, p).unwrap_or_default()),
                (Some(_), None) => Some(DocumentMut::new()),
                _ => None,
            },
            orig_mcp_text: self.orig_mcp_text.clone(),
            mcp_existed: self.mcp_existed,
            process_env: BTreeMap::new(),
            modified_keys: BTreeSet::new(),
        };
        // Strip process env in both snapshots so file diffs reflect pure file changes.
        let mut current_no_proc = Self {
            profile_mode: self.profile_mode,
            profile_root: self.profile_root.clone(),
            agent_toml_path: self.agent_toml_path.clone(),
            secrets_env_path: self.secrets_env_path.clone(),
            mcp_toml_path: self.mcp_toml_path.clone(),
            agent_doc: self.agent_doc.clone(),
            orig_agent_text: self.orig_agent_text.clone(),
            agent_existed: self.agent_existed,
            secrets_doc: self.secrets_doc.clone(),
            orig_secrets_map: self.orig_secrets_map.clone(),
            mcp_doc: self.mcp_doc.clone(),
            orig_mcp_text: self.orig_mcp_text.clone(),
            mcp_existed: self.mcp_existed,
            process_env: BTreeMap::new(),
            modified_keys: BTreeSet::new(),
        };

        let old_agent_entries = baseline.collect_non_secret_file_entries()?;
        let new_agent_entries = current_no_proc.collect_non_secret_file_entries()?;

        let mut agent_changes = Vec::new();
        let mut mcp_changes = Vec::new();

        let all_toml_keys: BTreeSet<String> = old_agent_entries
            .keys()
            .chain(new_agent_entries.keys())
            .cloned()
            .collect();

        for key in all_toml_keys {
            let is_mcp_file = self.profile_mode && key.starts_with("mcp.");
            let target = if is_mcp_file {
                &mut mcp_changes
            } else {
                &mut agent_changes
            };
            let old = old_agent_entries.get(&key);
            let new = new_agent_entries.get(&key);
            match (old, new) {
                (Some((ov, osec)), Some((nv, nsec))) if ov != nv => {
                    let secret = *osec || *nsec;
                    target.push(DiffLine {
                        key: key.clone(),
                        kind: DiffKind::Modified,
                        before: format_json_for_diff_key(&key, ov, secret),
                        after: format_json_for_diff_key(&key, nv, secret),
                    });
                }
                (None, Some((nv, nsec))) => {
                    target.push(DiffLine {
                        key: key.clone(),
                        kind: DiffKind::Added,
                        before: "(默认/未设置)".into(),
                        after: format_json_for_diff_key(&key, nv, *nsec),
                    });
                }
                (Some((ov, osec)), None) => {
                    target.push(DiffLine {
                        key: key.clone(),
                        kind: DiffKind::Removed,
                        before: format_json_for_diff_key(&key, ov, *osec),
                        after: "(恢复默认)".into(),
                    });
                }
                _ => {}
            }
        }

        let mut secret_changes = Vec::new();
        let new_secrets_map = self.secrets_doc.to_map();
        let all_secret_keys: BTreeSet<String> = self
            .orig_secrets_map
            .keys()
            .chain(new_secrets_map.keys())
            .cloned()
            .collect();
        for key in all_secret_keys {
            match (self.orig_secrets_map.get(&key), new_secrets_map.get(&key)) {
                (None, Some(nv)) => {
                    secret_changes.push(DiffLine {
                        key,
                        kind: DiffKind::Added,
                        before: "(未设置)".into(),
                        after: if nv.is_empty() {
                            "\"\"".into()
                        } else {
                            format!("{MASKED_SECRET} (新增)")
                        },
                    });
                }
                (Some(ov), Some(nv)) if ov != nv => {
                    secret_changes.push(DiffLine {
                        key,
                        kind: DiffKind::Modified,
                        before: if ov.is_empty() {
                            "\"\"".into()
                        } else {
                            MASKED_SECRET.into()
                        },
                        after: if nv.is_empty() {
                            "\"\"".into()
                        } else {
                            format!("{MASKED_SECRET} (已更新)")
                        },
                    });
                }
                (Some(ov), None) => {
                    secret_changes.push(DiffLine {
                        key,
                        kind: DiffKind::Removed,
                        before: if ov.is_empty() {
                            "\"\"".into()
                        } else {
                            MASKED_SECRET.into()
                        },
                        after: "(已移除)".into(),
                    });
                }
                _ => {}
            }
        }

        let mut groups = Vec::new();
        if !agent_changes.is_empty() {
            groups.push(FileDiffGroup {
                label: "agent.toml",
                path: self.agent_toml_path.clone(),
                changes: agent_changes,
            });
        }
        if !secret_changes.is_empty() {
            groups.push(FileDiffGroup {
                label: "secrets.env",
                path: self.secrets_env_path.clone(),
                changes: secret_changes,
            });
        }
        if let Some(mcp_path) = &self.mcp_toml_path
            && !mcp_changes.is_empty()
        {
            groups.push(FileDiffGroup {
                label: "mcp/config.toml",
                path: mcp_path.clone(),
                changes: mcp_changes,
            });
        }
        let _ = (&mut baseline, &mut current_no_proc);
        Ok(groups)
    }

    fn collect_non_secret_file_entries(&mut self) -> Result<BTreeMap<String, (JsonValue, bool)>> {
        let entries = self.show_entries(None, true)?;
        let mut map = BTreeMap::new();
        for entry in entries {
            if entry.key.starts_with("secrets.") {
                continue;
            }
            if entry.source == ValueSource::AgentToml || entry.source == ValueSource::McpToml {
                map.insert(entry.key, (entry.value, entry.secret));
            }
        }
        Ok(map)
    }

    /// Compute all configuration entries across `agent.toml`, `mcp/config.toml`, and `secrets.env`
    /// with effective values, value sources, env-shadowing detection, and secret masking.
    pub fn show_entries(
        &self,
        section_filter: Option<&str>,
        reveal_secrets: bool,
    ) -> Result<Vec<ConfigEntry>> {
        let eff = self.effective_config()?;
        let (raw_cfg, raw_mcp) = self.raw_configs()?;
        let mut entries = Vec::new();

        let push = |entries: &mut Vec<ConfigEntry>,
                    key: &str,
                    val: JsonValue,
                    secret: bool,
                    env_keys: &[&str]| {
            let (source, shadowed) = self.resolve_source(key, env_keys);
            let final_val = mask_json_value(val, secret, reveal_secrets);
            entries.push(ConfigEntry {
                key: key.to_string(),
                value: final_val,
                source,
                secret,
                shadowed_file_source: shadowed,
            });
        };

        // Top-level
        push(&mut entries, "timezone", json!(eff.timezone), false, &[]);
        push(
            &mut entries,
            "db_path",
            json!(eff.db_path.to_string_lossy()),
            false,
            &[],
        );
        push(
            &mut entries,
            "prompts_dir",
            json!(eff.prompts_dir.to_string_lossy()),
            false,
            &[],
        );
        push(
            &mut entries,
            "style_guide_path",
            eff.style_guide_path
                .as_ref()
                .map_or(JsonValue::Null, |p| json!(p.to_string_lossy())),
            false,
            &[],
        );

        // Identity
        push(
            &mut entries,
            "identity.owner_name",
            json!(eff.identity.owner_name),
            false,
            &[],
        );
        push(
            &mut entries,
            "identity.mention_keywords",
            json!(eff.identity.mention_keywords),
            false,
            &[],
        );
        push(
            &mut entries,
            "identity.vip_senders",
            json!(eff.identity.vip_senders),
            false,
            &[],
        );
        push(
            &mut entries,
            "identity.urgent_keywords",
            json!(eff.identity.urgent_keywords),
            false,
            &[],
        );
        push(
            &mut entries,
            "identity.break_glass_debounce_ms",
            json!(eff.identity.break_glass_debounce_ms),
            false,
            &[],
        );

        // Models.main
        let raw_main_has_key = raw_cfg
            .models
            .main
            .api_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty());
        let main_key_envs: &[&str] = match classify_provider(&eff.models.main.provider) {
            ProviderKind::Gemini => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
            ProviderKind::DeepSeek if !raw_main_has_key => &["DEEPSEEK_API_KEY"],
            ProviderKind::OpenAi if !raw_main_has_key => &["OPENAI_API_KEY"],
            _ => &[],
        };
        let main_base_envs: &[&str] = match classify_provider(&eff.models.main.provider) {
            ProviderKind::Gemini => &["GEMINI_BASE_URL"],
            ProviderKind::DeepSeek => &["DEEPSEEK_BASE_URL"],
            ProviderKind::OpenAi => &["OPENAI_BASE_URL"],
            _ => &[],
        };
        push_route_entries(
            self,
            &mut entries,
            "models.main",
            &eff.models.main,
            &[],
            main_base_envs,
            main_key_envs,
            &[],
            reveal_secrets,
        );

        if let Some(fb) = &eff.models.main_fallback {
            let raw_fb = raw_cfg.models.main_fallback.as_ref();
            let raw_fb_has_key = raw_fb
                .and_then(|r| r.api_key.as_deref())
                .is_some_and(|k| !k.trim().is_empty());
            let fb_provider_envs: &[&str] = if raw_fb.is_none() {
                &["DEEPSEEK_API_KEY"]
            } else {
                &[]
            };
            let fb_model_envs: &[&str] = if raw_fb.is_none() {
                &["DEEPSEEK_MODEL"]
            } else {
                &[]
            };
            let fb_base_envs: &[&str] = match classify_provider(&fb.provider) {
                ProviderKind::DeepSeek
                    if raw_fb.is_none_or(|r| {
                        r.api_base_url.trim().is_empty()
                            || r.api_base_url == "https://api.deepseek.com"
                    }) =>
                {
                    &["DEEPSEEK_BASE_URL"]
                }
                ProviderKind::OpenAi
                    if raw_fb.is_none_or(|r| r.api_base_url.trim().is_empty()) =>
                {
                    &["OPENAI_BASE_URL"]
                }
                _ => &[],
            };
            let fb_key_envs: &[&str] = match classify_provider(&fb.provider) {
                ProviderKind::DeepSeek if !raw_fb_has_key => {
                    &["AUMN_MAIN_FALLBACK_API_KEY", "DEEPSEEK_API_KEY"]
                }
                ProviderKind::OpenAi if !raw_fb_has_key => {
                    &["AUMN_MAIN_FALLBACK_API_KEY", "OPENAI_API_KEY"]
                }
                _ => &["AUMN_MAIN_FALLBACK_API_KEY"],
            };
            push_route_entries(
                self,
                &mut entries,
                "models.main_fallback",
                fb,
                fb_provider_envs,
                fb_base_envs,
                fb_key_envs,
                fb_model_envs,
                reveal_secrets,
            );
        }

        if let Some(adv) = &eff.models.advisor {
            let raw_adv = raw_cfg.models.advisor.as_ref();
            let raw_adv_has_key = raw_adv
                .and_then(|r| r.api_key.as_deref())
                .is_some_and(|k| !k.trim().is_empty());
            let adv_key_envs: &[&str] = match classify_provider(&adv.provider) {
                ProviderKind::Gemini if !raw_adv_has_key => {
                    &["AUMN_ADVISOR_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY"]
                }
                ProviderKind::DeepSeek if !raw_adv_has_key => {
                    &["AUMN_ADVISOR_API_KEY", "DEEPSEEK_API_KEY"]
                }
                ProviderKind::OpenAi if !raw_adv_has_key => {
                    &["AUMN_ADVISOR_API_KEY", "OPENAI_API_KEY"]
                }
                _ => &["AUMN_ADVISOR_API_KEY"],
            };
            let adv_base_envs: &[&str] = match classify_provider(&adv.provider) {
                ProviderKind::Gemini
                    if raw_adv.is_none_or(|r| r.api_base_url.trim().is_empty()) =>
                {
                    &["AUMN_ADVISOR_BASE_URL", "GEMINI_BASE_URL"]
                }
                ProviderKind::DeepSeek
                    if raw_adv.is_none_or(|r| {
                        r.api_base_url.trim().is_empty()
                            || r.api_base_url == "https://api.deepseek.com"
                    }) =>
                {
                    &["AUMN_ADVISOR_BASE_URL", "DEEPSEEK_BASE_URL"]
                }
                ProviderKind::OpenAi
                    if raw_adv.is_none_or(|r| r.api_base_url.trim().is_empty()) =>
                {
                    &["AUMN_ADVISOR_BASE_URL", "OPENAI_BASE_URL"]
                }
                _ => &["AUMN_ADVISOR_BASE_URL"],
            };
            push_route_entries(
                self,
                &mut entries,
                "models.advisor",
                adv,
                &["AUMN_ADVISOR_PROVIDER"],
                adv_base_envs,
                adv_key_envs,
                &["AUMN_ADVISOR_MODEL"],
                reveal_secrets,
            );
        }

        for (alias, route) in &eff.models.aliases {
            let prefix = format!("models.aliases.{alias}");
            push_route_entries(
                self,
                &mut entries,
                &prefix,
                route,
                &[],
                &[],
                &[],
                &[],
                reveal_secrets,
            );
        }

        // Worker / Patrol / AcpCoder
        push(
            &mut entries,
            "models.worker.provider",
            json!(eff.models.worker.provider),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.worker.model",
            json!(eff.models.worker.model),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.worker.codex_auth_path",
            json!(eff.models.worker.codex_auth_path.to_string_lossy()),
            false,
            &["AUMN_CODEX_AUTH_PATH"],
        );
        push(
            &mut entries,
            "models.worker.codex_endpoint",
            json!(eff.models.worker.codex_endpoint),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.worker.oauth_token_url",
            json!(eff.models.worker.oauth_token_url),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.worker.oauth_client_id",
            json!(eff.models.worker.oauth_client_id),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.worker.allow_token_refresh",
            json!(eff.models.worker.allow_token_refresh),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.worker.max_tool_turns",
            json!(eff.models.worker.max_tool_turns),
            false,
            &[],
        );

        push(
            &mut entries,
            "models.patrol.provider",
            json!(eff.models.patrol.provider),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.patrol.model",
            json!(eff.models.patrol.model),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.patrol.max_tool_turns",
            json!(eff.models.patrol.max_tool_turns),
            false,
            &[],
        );

        let raw_res = &raw_cfg.models.research;
        let raw_res_has_key = raw_res
            .api_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty());
        let res_key_envs: &[&str] = if eff.models.research.is_inherit() {
            &["AUMN_RESEARCH_API_KEY"]
        } else {
            match classify_provider(&eff.models.research.provider) {
                ProviderKind::Gemini if !raw_res_has_key => {
                    &["AUMN_RESEARCH_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY"]
                }
                ProviderKind::DeepSeek if !raw_res_has_key => {
                    &["AUMN_RESEARCH_API_KEY", "DEEPSEEK_API_KEY"]
                }
                ProviderKind::OpenAi if !raw_res_has_key => {
                    &["AUMN_RESEARCH_API_KEY", "OPENAI_API_KEY"]
                }
                _ => &["AUMN_RESEARCH_API_KEY"],
            }
        };
        let res_base_envs: &[&str] = if eff.models.research.is_inherit() {
            &["AUMN_RESEARCH_BASE_URL"]
        } else {
            match classify_provider(&eff.models.research.provider) {
                ProviderKind::Gemini if raw_res.api_base_url.trim().is_empty() => {
                    &["AUMN_RESEARCH_BASE_URL", "GEMINI_BASE_URL"]
                }
                ProviderKind::DeepSeek if raw_res.api_base_url.trim().is_empty() => {
                    &["AUMN_RESEARCH_BASE_URL", "DEEPSEEK_BASE_URL"]
                }
                ProviderKind::OpenAi if raw_res.api_base_url.trim().is_empty() => {
                    &["AUMN_RESEARCH_BASE_URL", "OPENAI_BASE_URL"]
                }
                _ => &["AUMN_RESEARCH_BASE_URL"],
            }
        };
        push(
            &mut entries,
            "models.research.provider",
            json!(eff.models.research.provider),
            false,
            &["AUMN_RESEARCH_PROVIDER"],
        );
        push(
            &mut entries,
            "models.research.model",
            json!(eff.models.research.model),
            false,
            &["AUMN_RESEARCH_MODEL"],
        );
        push(
            &mut entries,
            "models.research.api_base_url",
            json!(eff.models.research.api_base_url),
            false,
            res_base_envs,
        );
        let res_key_display = match eff.models.research.api_key.as_deref() {
            Some(k) if !k.is_empty() => json!(super::secrets_env::mask_secret_value(k, reveal_secrets)),
            _ => serde_json::Value::Null,
        };
        push(
            &mut entries,
            "models.research.api_key",
            res_key_display,
            true,
            res_key_envs,
        );
        push(
            &mut entries,
            "models.research.temperature",
            json!(eff.models.research.temperature),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.research.reasoning_effort",
            json!(eff.models.research.reasoning_effort),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.research.max_tool_turns",
            json!(eff.models.research.max_tool_turns),
            false,
            &[],
        );

        push(
            &mut entries,
            "models.acp_coder.enabled",
            json!(eff.models.acp_coder.enabled),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.acp_coder.backend",
            serde_json::to_value(eff.models.acp_coder.backend)?,
            false,
            &[],
        );
        push(
            &mut entries,
            "models.acp_coder.enabled_backends",
            serde_json::to_value(eff.models.acp_coder.enabled_backends())?,
            false,
            &[],
        );
        push(
            &mut entries,
            "models.acp_coder.codex_bin",
            json!(eff.models.acp_coder.codex_bin),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.acp_coder.codex_acp_bin",
            json!(eff.models.acp_coder.codex_acp_bin),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.acp_coder.agy_bin",
            json!(eff.models.acp_coder.agy_bin),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.acp_coder.model",
            json!(eff.models.acp_coder.model),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.acp_coder.service_tier",
            json!(eff.models.acp_coder.service_tier),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.acp_coder.reasoning_effort",
            json!(eff.models.acp_coder.reasoning_effort),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.acp_coder.default_workspace",
            json!(eff.models.acp_coder.default_workspace.to_string_lossy()),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.acp_coder.allowed_roots",
            json!(paths_to_strings(&eff.models.acp_coder.allowed_roots)),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.acp_coder.allow_outside_workspace",
            json!(eff.models.acp_coder.allow_outside_workspace),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.acp_coder.sandbox_mode",
            json!(eff.models.acp_coder.sandbox_mode),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.acp_coder.use_worktree",
            json!(eff.models.acp_coder.use_worktree),
            false,
            &[],
        );
        push(
            &mut entries,
            "models.acp_coder.timeout_secs",
            json!(eff.models.acp_coder.timeout_secs),
            false,
            &[],
        );

        // Channels
        push(
            &mut entries,
            "channels.telegram.enabled",
            json!(eff.channels.telegram.enabled),
            false,
            &[],
        );
        push(
            &mut entries,
            "channels.telegram.api_base_url",
            json!(eff.channels.telegram.api_base_url),
            false,
            &[],
        );
        push(
            &mut entries,
            "channels.telegram.bot_token",
            json!(eff.channels.telegram.bot_token),
            true,
            &["TELEGRAM_BOT_TOKEN"],
        );
        let tg_allowed_envs: &[&str] = if raw_cfg.channels.telegram.allowed_user_ids.is_empty() {
            &["TELEGRAM_ALLOWED_USER_IDS"]
        } else {
            &[]
        };
        push(
            &mut entries,
            "channels.telegram.allowed_user_ids",
            json!(eff.channels.telegram.allowed_user_ids),
            false,
            tg_allowed_envs,
        );
        push(
            &mut entries,
            "channels.telegram.default_chat_id",
            json!(eff.channels.telegram.default_chat_id),
            false,
            &["TELEGRAM_DEFAULT_CHAT_ID"],
        );
        push(
            &mut entries,
            "channels.telegram.poll_timeout_secs",
            json!(eff.channels.telegram.poll_timeout_secs),
            false,
            &[],
        );

        push(
            &mut entries,
            "channels.onebot.enabled",
            json!(eff.channels.onebot.enabled),
            false,
            &[],
        );
        push(
            &mut entries,
            "channels.onebot.ws_url",
            json!(eff.channels.onebot.ws_url),
            false,
            &[],
        );
        push(
            &mut entries,
            "channels.onebot.access_token",
            json!(eff.channels.onebot.access_token),
            true,
            &["ONEBOT_ACCESS_TOKEN", "AUMN_ONEBOT_TOKEN"],
        );
        push(
            &mut entries,
            "channels.onebot.allowed_user_ids",
            json!(eff.channels.onebot.allowed_user_ids),
            false,
            &[],
        );

        // Hub / Cal / Tavily / Browser
        push(
            &mut entries,
            "hub.enabled",
            json!(eff.hub.enabled),
            false,
            &[],
        );
        push(
            &mut entries,
            "hub.uds_path",
            eff.hub
                .uds_path
                .as_ref()
                .map_or(JsonValue::Null, |p| json!(p.to_string_lossy())),
            false,
            &["AUMN_HUB_UDS", "AUMN_HUB_SOCKET"],
        );
        push(
            &mut entries,
            "hub.http_base_url",
            json!(eff.hub.http_base_url),
            false,
            &["AUMN_HUB_URL"],
        );
        push(
            &mut entries,
            "hub.consumer_id",
            json!(eff.hub.consumer_id),
            false,
            &[],
        );
        push(
            &mut entries,
            "hub.stream_batch_size",
            json!(eff.hub.stream_batch_size),
            false,
            &[],
        );
        push(
            &mut entries,
            "hub.token",
            json!(eff.hub.token),
            true,
            &["AUMN_HUB_TOKEN"],
        );

        push(
            &mut entries,
            "cal.enabled",
            json!(eff.cal.enabled),
            false,
            &[],
        );
        push(
            &mut entries,
            "cal.uds_path",
            eff.cal
                .uds_path
                .as_ref()
                .map_or(JsonValue::Null, |p| json!(p.to_string_lossy())),
            false,
            &["AUMN_CAL_SOCKET"],
        );
        push(
            &mut entries,
            "cal.http_base_url",
            json!(eff.cal.http_base_url),
            false,
            &["AUMN_CAL_URL"],
        );
        push(
            &mut entries,
            "cal.reminder_hook",
            eff.cal
                .reminder_hook
                .as_ref()
                .map_or(JsonValue::Null, |p| json!(p.to_string_lossy())),
            false,
            &[],
        );
        push(
            &mut entries,
            "cal.token",
            json!(eff.cal.token),
            true,
            &["AUMN_CAL_AGENT_TOKEN", "AUMN_CAL_TOKEN"],
        );

        push(
            &mut entries,
            "tavily.enabled",
            json!(eff.tavily.enabled),
            false,
            &[],
        );
        push(
            &mut entries,
            "tavily.api_base_url",
            json!(eff.tavily.api_base_url),
            false,
            &["TAVILY_BASE_URL"],
        );
        push(
            &mut entries,
            "tavily.api_key",
            json!(eff.tavily.api_key),
            true,
            &["TAVILY_API_KEY"],
        );
        push(
            &mut entries,
            "tavily.timeout_secs",
            json!(eff.tavily.timeout_secs),
            false,
            &[],
        );
        push(
            &mut entries,
            "tavily.max_results",
            json!(eff.tavily.max_results),
            false,
            &[],
        );

        push(
            &mut entries,
            "browser.enabled",
            json!(eff.browser.enabled),
            false,
            &["AUMN_BROWSER_ENABLED", "EGO_BROWSER_ENABLED"],
        );
        push(
            &mut entries,
            "browser.ego_browser_bin",
            json!(eff.browser.ego_browser_bin),
            false,
            &["AUMN_BROWSER_BIN", "EGO_BROWSER_BIN"],
        );
        push(
            &mut entries,
            "browser.server_name",
            json!(eff.browser.server_name),
            false,
            &["AUMN_BROWSER_SERVER_NAME", "EGO_BROWSER_SERVER_NAME"],
        );
        push(
            &mut entries,
            "browser.timeout_secs",
            json!(eff.browser.timeout_secs),
            false,
            &["AUMN_BROWSER_TIMEOUT_SECS", "EGO_BROWSER_TIMEOUT_SECS"],
        );

        // Patrol / Scheduler / Tracking / Hooks
        push(
            &mut entries,
            "patrol.enabled",
            json!(eff.patrol.enabled),
            false,
            &[],
        );
        push(
            &mut entries,
            "patrol.interval_secs",
            json!(eff.patrol.interval_secs),
            false,
            &[],
        );
        push(
            &mut entries,
            "patrol.quiet_hours_start",
            json!(eff.patrol.quiet_hours_start),
            false,
            &[],
        );
        push(
            &mut entries,
            "patrol.quiet_hours_end",
            json!(eff.patrol.quiet_hours_end),
            false,
            &[],
        );
        push(
            &mut entries,
            "patrol.lookahead_days",
            json!(eff.patrol.lookahead_days),
            false,
            &[],
        );
        push(
            &mut entries,
            "patrol.max_batch_events",
            json!(eff.patrol.max_batch_events),
            false,
            &[],
        );

        push(
            &mut entries,
            "scheduler.enabled",
            json!(eff.scheduler.enabled),
            false,
            &[],
        );
        push(
            &mut entries,
            "scheduler.cron_tool",
            json!(eff.scheduler.cron_tool),
            false,
            &[],
        );
        push(
            &mut entries,
            "scheduler.tick_secs",
            json!(eff.scheduler.tick_secs),
            false,
            &[],
        );
        push(
            &mut entries,
            "scheduler.morning_briefing_time",
            json!(eff.scheduler.morning_briefing_time),
            false,
            &[],
        );
        push(
            &mut entries,
            "scheduler.evening_briefing_time",
            json!(eff.scheduler.evening_briefing_time),
            false,
            &[],
        );
        push(
            &mut entries,
            "scheduler.default_reminder_lead_mins",
            json!(eff.scheduler.default_reminder_lead_mins),
            false,
            &[],
        );
        for task in &eff.scheduler.cron_tasks {
            let p = format!("scheduler.cron_tasks.{}", task.id);
            entries.push(ConfigEntry {
                key: format!("{p}.cron"),
                value: json!(task.cron),
                source: ValueSource::AgentToml,
                secret: false,
                shadowed_file_source: None,
            });
            entries.push(ConfigEntry {
                key: format!("{p}.timezone"),
                value: json!(task.timezone),
                source: ValueSource::AgentToml,
                secret: false,
                shadowed_file_source: None,
            });
            entries.push(ConfigEntry {
                key: format!("{p}.prompt"),
                value: json!(task.prompt),
                source: ValueSource::AgentToml,
                secret: false,
                shadowed_file_source: None,
            });
        }

        push(
            &mut entries,
            "tracking.enabled",
            json!(eff.tracking.enabled),
            false,
            &[],
        );
        push(
            &mut entries,
            "tracking.context_max_items",
            json!(eff.tracking.context_max_items),
            false,
            &[],
        );
        push(
            &mut entries,
            "tracking.default_strategy",
            serde_json::to_value(eff.tracking.default_strategy)?,
            false,
            &[],
        );
        push(
            &mut entries,
            "tracking.debounce_ms",
            json!(eff.tracking.debounce_ms),
            false,
            &[],
        );
        push(
            &mut entries,
            "tracking.max_coalesce_ms",
            json!(eff.tracking.max_coalesce_ms),
            false,
            &[],
        );

        push(
            &mut entries,
            "research.enabled",
            json!(eff.research.enabled),
            false,
            &["AUMN_RESEARCH_ENABLED"],
        );
        push(
            &mut entries,
            "research.interval_secs",
            json!(eff.research.interval_secs),
            false,
            &[],
        );
        push(
            &mut entries,
            "research.respect_quiet_hours",
            json!(eff.research.respect_quiet_hours),
            false,
            &[],
        );
        push(
            &mut entries,
            "research.base_cooldown_secs",
            json!(eff.research.base_cooldown_secs),
            false,
            &[],
        );
        push(
            &mut entries,
            "research.max_cooldown_secs",
            json!(eff.research.max_cooldown_secs),
            false,
            &[],
        );
        push(
            &mut entries,
            "research.max_daily_runs",
            json!(eff.research.max_daily_runs),
            false,
            &[],
        );
        push(
            &mut entries,
            "research.max_daily_runs_per_item",
            json!(eff.research.max_daily_runs_per_item),
            false,
            &[],
        );
        push(
            &mut entries,
            "research.include_cal_goals",
            json!(eff.research.include_cal_goals),
            false,
            &[],
        );
        push(
            &mut entries,
            "research.auto_schedule_followup",
            json!(eff.research.auto_schedule_followup),
            false,
            &[],
        );
        push(
            &mut entries,
            "research.default_bind_tracking",
            json!(eff.research.default_bind_tracking),
            false,
            &[],
        );
        push(
            &mut entries,
            "research.prompt_file",
            json!(eff.research.prompt_file),
            false,
            &[],
        );

        push(
            &mut entries,
            "hooks.enabled",
            json!(eff.hooks.enabled),
            false,
            &[],
        );
        push(
            &mut entries,
            "hooks.state_dir",
            json!(eff.hooks.state_dir.to_string_lossy()),
            false,
            &[],
        );
        push(
            &mut entries,
            "hooks.script_timeout_secs",
            json!(eff.hooks.script_timeout_secs),
            false,
            &[],
        );
        push(
            &mut entries,
            "hooks.max_consecutive_failures",
            json!(eff.hooks.max_consecutive_failures),
            false,
            &[],
        );
        push(
            &mut entries,
            "hooks.seed_builtins",
            json!(eff.hooks.seed_builtins),
            false,
            &[],
        );

        // Memory / Skills / Workspace / Inspect
        push(
            &mut entries,
            "memory.enabled",
            json!(eff.memory.enabled),
            false,
            &[],
        );
        push(
            &mut entries,
            "memory.repo_path",
            json!(eff.memory.repo_path.to_string_lossy()),
            false,
            &["AUMN_MEMORY_PATH"],
        );
        push(
            &mut entries,
            "memory.auto_git_commit",
            json!(eff.memory.auto_git_commit),
            false,
            &[],
        );
        push(
            &mut entries,
            "memory.preamble_max_bytes",
            json!(eff.memory.preamble_max_bytes),
            false,
            &[],
        );
        push(
            &mut entries,
            "memory.archivist_idle_secs",
            json!(eff.memory.archivist_idle_secs),
            false,
            &[],
        );
        push(
            &mut entries,
            "memory.archivist_cron_time",
            json!(eff.memory.archivist_cron_time),
            false,
            &[],
        );
        push(
            &mut entries,
            "memory.search_top_k",
            json!(eff.memory.search_top_k),
            false,
            &[],
        );

        push(
            &mut entries,
            "skills.enabled",
            json!(eff.skills.enabled),
            false,
            &[],
        );
        push(
            &mut entries,
            "skills.dir",
            json!(eff.skills.dir.to_string_lossy()),
            false,
            &["AUMN_SKILLS_DIR"],
        );
        push(
            &mut entries,
            "skills.max_read_bytes",
            json!(eff.skills.max_read_bytes),
            false,
            &[],
        );

        push(
            &mut entries,
            "workspace.main_mode",
            serde_json::to_value(eff.workspace.main_mode)?,
            false,
            &[],
        );
        push(
            &mut entries,
            "workspace.allowed_roots",
            json!(paths_to_strings(&eff.workspace.allowed_roots)),
            false,
            &[],
        );
        push(
            &mut entries,
            "workspace.shell_timeout_secs",
            json!(eff.workspace.shell_timeout_secs),
            false,
            &[],
        );
        push(
            &mut entries,
            "workspace.max_shell_timeout_secs",
            json!(eff.workspace.max_shell_timeout_secs),
            false,
            &[],
        );
        push(
            &mut entries,
            "workspace.max_output_bytes",
            json!(eff.workspace.max_output_bytes),
            false,
            &[],
        );
        push(
            &mut entries,
            "workspace.pty_enabled",
            json!(eff.workspace.pty_enabled),
            false,
            &["AUMN_PTY_ENABLED"],
        );
        push(
            &mut entries,
            "workspace.max_pty_sessions",
            json!(eff.workspace.max_pty_sessions),
            false,
            &[],
        );
        push(
            &mut entries,
            "workspace.pty_idle_timeout_secs",
            json!(eff.workspace.pty_idle_timeout_secs),
            false,
            &[],
        );

        push(
            &mut entries,
            "inspect.allowed_roots",
            json!(paths_to_strings(&eff.inspect.allowed_roots)),
            false,
            &[],
        );
        push(
            &mut entries,
            "inspect.max_output_bytes",
            json!(eff.inspect.max_output_bytes),
            false,
            &[],
        );
        push(
            &mut entries,
            "inspect.git_timeout_ms",
            json!(eff.inspect.git_timeout_ms),
            false,
            &[],
        );

        push(
            &mut entries,
            "isolation.group",
            json!(eff.isolation.group),
            false,
            &[],
        );
        push(
            &mut entries,
            "isolation.extra_private_roots",
            json!(paths_to_strings(&eff.isolation.extra_private_roots)),
            false,
            &[],
        );
        push(
            &mut entries,
            "isolation.root_equivalent_groups",
            json!(eff.isolation.root_equivalent_groups),
            false,
            &[],
        );

        // MCP
        let mcp_file_source = if self.profile_mode {
            ValueSource::McpToml
        } else {
            ValueSource::AgentToml
        };
        push(&mut entries, "mcp.enabled", json!(raw_mcp.enabled), false, &[]);
        push(
            &mut entries,
            "mcp.exposure_mode",
            serde_json::to_value(raw_mcp.exposure_mode)?,
            false,
            &[],
        );
        push(
            &mut entries,
            "mcp.approval_mode",
            serde_json::to_value(raw_mcp.approval_mode)?,
            false,
            &[],
        );
        push(
            &mut entries,
            "mcp.connect_timeout_secs",
            json!(raw_mcp.connect_timeout_secs),
            false,
            &[],
        );
        push(
            &mut entries,
            "mcp.call_timeout_secs",
            json!(raw_mcp.call_timeout_secs),
            false,
            &[],
        );
        push(
            &mut entries,
            "mcp.rules",
            serde_json::to_value(&raw_mcp.rules)?,
            false,
            &[],
        );
        for server in &raw_mcp.servers {
            let p = format!("mcp.servers.{}", server.name);
            let mut add_srv = |field: &str, val: JsonValue, secret: bool| {
                entries.push(ConfigEntry {
                    key: format!("{p}.{field}"),
                    value: mask_json_value(val, secret, reveal_secrets),
                    source: mcp_file_source,
                    secret,
                    shadowed_file_source: None,
                });
            };
            add_srv("enabled", json!(server.enabled), false);
            add_srv("transport", serde_json::to_value(server.transport)?, false);
            add_srv("url", json!(server.url), false);
            add_srv("command", json!(server.command), false);
            add_srv("args", json!(server.args), false);
            add_srv(
                "cwd",
                server
                    .cwd
                    .as_ref()
                    .map_or(JsonValue::Null, |c| json!(c.to_string_lossy())),
                false,
            );
            add_srv(
                "headers",
                mask_kv_map(&server.headers, reveal_secrets),
                false,
            );
            add_srv("env", mask_kv_map(&server.env, reveal_secrets), false);
            add_srv("allowed_roles", json!(server.allowed_roles), false);
            add_srv("include_tools", json!(server.include_tools), false);
            add_srv("exclude_tools", json!(server.exclude_tools), false);
            add_srv("resident_tools", json!(server.resident_tools), false);
        }

        // Secrets vault entries (all canonical keys + any custom keys in secrets.env)
        let mut secret_keys: Vec<String> = CANONICAL_SECRET_KEYS
            .iter()
            .map(|(k, _)| (*k).to_string())
            .collect();
        for (k, _) in self.secrets_doc.entries() {
            if !secret_keys.iter().any(|existing| existing == k) {
                secret_keys.push(k.to_string());
            }
        }
        for key in secret_keys {
            let proc_val = self.process_env_value(&key);
            let file_val = self.secrets_doc.get(&key);
            let (raw_val, source, shadowed) = match (proc_val, file_val) {
                (Some(pv), Some(_)) => (
                    Some(pv),
                    ValueSource::Env,
                    Some(ValueSource::SecretsEnv),
                ),
                (Some(pv), None) => (Some(pv), ValueSource::Env, None),
                (None, Some(fv)) => (Some(fv), ValueSource::SecretsEnv, None),
                (None, None) => (None, ValueSource::Default, None),
            };
            let val = match raw_val {
                Some(v) => JsonValue::String(mask_secret_value(v, reveal_secrets)),
                None => JsonValue::Null,
            };
            entries.push(ConfigEntry {
                key: format!("secrets.{key}"),
                value: val,
                source,
                secret: true,
                shadowed_file_source: shadowed,
            });
        }

        if let Some(raw_prefix) = section_filter {
            let prefix = raw_prefix.trim().trim_matches('.');
            if !prefix.is_empty() {
                entries.retain(|e| {
                    e.key == prefix
                        || e.key.starts_with(&format!("{prefix}."))
                        || e.key
                            .strip_prefix("secrets.")
                            .is_some_and(|sk| sk == prefix)
                });
            }
        }
        Ok(entries)
    }

    pub fn format_show_text(
        &self,
        section_filter: Option<&str>,
        reveal_secrets: bool,
    ) -> Result<String> {
        let entries = self.show_entries(section_filter, reveal_secrets)?;
        let mut out = String::new();
        out.push_str(&format!(
            "# agent.toml: {}\n# secrets.env: {}\n",
            self.agent_toml_path.display(),
            self.secrets_env_path.display()
        ));
        if let Some(mcp_path) = &self.mcp_toml_path {
            out.push_str(&format!("# mcp/config.toml: {}\n", mcp_path.display()));
        }
        out.push('\n');

        let mut current_section = String::new();
        for entry in entries {
            let sec = entry
                .key
                .split('.')
                .next()
                .unwrap_or("general")
                .to_string();
            if sec != current_section {
                if !current_section.is_empty() {
                    out.push('\n');
                }
                out.push_str(&format!("=== [{sec}] ===\n"));
                current_section = sec;
            }
            let val_str = format_json_inline(&entry.value);
            out.push_str(&format!(
                "{} = {}  {}",
                entry.key,
                val_str,
                entry.source.cli_badge()
            ));
            if let Some(shadowed) = entry.shadowed_file_source {
                out.push_str(&format!("  (覆盖 {})", shadowed.cli_badge()));
            }
            out.push('\n');
        }
        Ok(out)
    }

    pub fn format_show_json(
        &self,
        section_filter: Option<&str>,
        reveal_secrets: bool,
    ) -> Result<String> {
        let entries = self.show_entries(section_filter, reveal_secrets)?;
        let payload = json!({
            "profile_mode": self.profile_mode,
            "files": {
                "agent_toml": self.agent_toml_path,
                "secrets_env": self.secrets_env_path,
                "mcp_toml": self.mcp_toml_path,
            },
            "entries": entries,
        });
        Ok(serde_json::to_string_pretty(&payload)?)
    }

    /// Read any dotted config key or secret key (`GEMINI_API_KEY` / `secrets.GEMINI_API_KEY`).
    pub fn get_entry(&self, raw_key: &str, reveal: bool) -> Result<ConfigEntry> {
        let key = match raw_key.trim() {
            "scheduler.schedule_tool" => "scheduler.cron_tool",
            other => other,
        };
        ensure!(!key.is_empty(), "配置键名不能为空");

        if let Some(env_key) = self.classify_as_secret_env_key(key) {
            validate_env_key_name(&env_key)?;
            let proc_val = self.process_env_value(&env_key);
            let file_val = self.secrets_doc.get(&env_key);
            return match (proc_val, file_val) {
                (Some(pv), shadowed) => Ok(ConfigEntry {
                    key: env_key,
                    value: JsonValue::String(mask_secret_value(pv, reveal)),
                    source: ValueSource::Env,
                    secret: true,
                    shadowed_file_source: shadowed.map(|_| ValueSource::SecretsEnv),
                }),
                (None, Some(fv)) => Ok(ConfigEntry {
                    key: env_key,
                    value: JsonValue::String(mask_secret_value(fv, reveal)),
                    source: ValueSource::SecretsEnv,
                    secret: true,
                    shadowed_file_source: None,
                }),
                (None, None) => bail!("密钥 `{env_key}` 当前未设置"),
            };
        }

        // Virtual `.enabled` queries on optional model routes for TUI/CLI convenience
        if key == "models.main_fallback.enabled" {
            let eff = self.effective_config()?;
            let (raw_cfg, _) = self.raw_configs()?;
            let fb_envs: &[&str] = if raw_cfg.models.main_fallback.is_none() {
                &["DEEPSEEK_API_KEY"]
            } else {
                &[]
            };
            let (source, shadowed) = self.resolve_source("models.main_fallback", fb_envs);
            let active = eff
                .models
                .main_fallback
                .as_ref()
                .is_some_and(|r| classify_provider(&r.provider) != ProviderKind::Disabled);
            return Ok(ConfigEntry {
                key: key.to_string(),
                value: json!(active),
                source,
                secret: false,
                shadowed_file_source: shadowed,
            });
        }
        if key == "models.advisor.enabled" {
            let eff = self.effective_config()?;
            let (source, shadowed) = self.resolve_source(
                "models.advisor",
                &[
                    "AUMN_ADVISOR_PROVIDER",
                    "AUMN_ADVISOR_API_KEY",
                    "AUMN_ADVISOR_BASE_URL",
                    "AUMN_ADVISOR_MODEL",
                ],
            );
            let active = eff
                .models
                .advisor
                .as_ref()
                .is_some_and(|r| classify_provider(&r.provider) != ProviderKind::Disabled);
            return Ok(ConfigEntry {
                key: key.to_string(),
                value: json!(active),
                source,
                secret: false,
                shadowed_file_source: shadowed,
            });
        }

        // Nested MCP server header / env lookup (`mcp.servers.<name>.headers.<k>` or `.env.<k>`)
        if let Some(rest) = key.strip_prefix("mcp.servers.") {
            let parts: Vec<&str> = rest.splitn(3, '.').collect();
            if parts.len() == 3 && matches!(parts[1], "headers" | "env") {
                let (_, raw_mcp) = self.raw_configs()?;
                let srv = raw_mcp
                    .servers
                    .iter()
                    .find(|s| s.name == parts[0])
                    .ok_or_else(|| anyhow!("找不到 MCP 服务 `{}`", parts[0]))?;
                let map = if parts[1] == "headers" {
                    &srv.headers
                } else {
                    &srv.env
                };
                let v = map
                    .get(parts[2])
                    .ok_or_else(|| anyhow!("MCP 服务 `{}` 未设置 {}.{}", parts[0], parts[1], parts[2]))?;
                let secret = is_sensitive_kv_entry(parts[2], v);
                return Ok(ConfigEntry {
                    key: key.to_string(),
                    value: JsonValue::String(mask_secret_value(v, reveal || !secret)),
                    source: if self.profile_mode {
                        ValueSource::McpToml
                    } else {
                        ValueSource::AgentToml
                    },
                    secret,
                    shadowed_file_source: None,
                });
            }
        }

        let entries = self.show_entries(None, reveal)?;
        if let Some(found) = entries.into_iter().find(|e| e.key == key) {
            return Ok(found);
        }

        if key.starts_with("models.advisor.") {
            bail!("当前未启用或未配置 `models.advisor`");
        }
        if key.starts_with("models.main_fallback.") {
            bail!("当前未启用或未配置 `models.main_fallback`");
        }
        if key.starts_with("models.aliases.") {
            bail!("找不到指定的模型别名或字段 `{key}`");
        }
        if key.starts_with("mcp.servers.") {
            bail!("找不到指定的 MCP 服务或字段 `{key}`");
        }
        if key.starts_with("scheduler.cron_tasks.") {
            bail!("找不到指定的定时任务或字段 `{key}`");
        }
        bail!("未知的配置项 `{key}`")
    }

    pub fn format_get_text(&self, raw_key: &str, reveal: bool) -> Result<String> {
        let entry = self.get_entry(raw_key, reveal)?;
        Ok(match &entry.value {
            JsonValue::Null => String::new(),
            JsonValue::String(s) => s.clone(),
            other => serde_json::to_string(other)?,
        })
    }

    pub fn format_get_json(&self, raw_key: &str, reveal: bool) -> Result<String> {
        let entry = self.get_entry(raw_key, reveal)?;
        Ok(serde_json::to_string_pretty(&entry)?)
    }

    /// Type-aware & validated setter across `agent.toml`, `secrets.env`, and `mcp/config.toml`.
    pub fn set_key(&mut self, raw_key: &str, raw_value: &str) -> Result<SetOutcome> {
        let key = match raw_key.trim() {
            "scheduler.schedule_tool" => "scheduler.cron_tool",
            other => other,
        };
        ensure!(!key.is_empty(), "配置键名不能为空");

        // 1. Check credential routing to secrets.env
        if let Some((env_key, strip_toml_path)) = self.routed_credential_target(key)? {
            self.secrets_doc.set(&env_key, raw_value)?;
            if let Some(path) = strip_toml_path {
                remove_toml_path(&mut self.agent_doc, path);
            }
            self.modified_keys.insert(key.to_string());
            self.modified_keys.insert(env_key.clone());
            self.modified_keys.insert(format!("secrets.{env_key}"));
            let shadowed = self.process_env_value(&env_key).is_some();
            return Ok(SetOutcome {
                canonical_key: env_key,
                target_file: "secrets.env",
                secret: true,
                routed_from: Some(key.to_string()),
                shadowed_by_process_env: shadowed,
            });
        }

        // 2. Direct secrets.env variable (`GEMINI_API_KEY` or `secrets.GEMINI_API_KEY`)
        if let Some(env_key) = self.classify_as_secret_env_key(key) {
            self.secrets_doc.set(&env_key, raw_value)?;
            self.modified_keys.insert(env_key.clone());
            self.modified_keys.insert(format!("secrets.{env_key}"));
            let shadowed = self.process_env_value(&env_key).is_some();
            return Ok(SetOutcome {
                canonical_key: env_key,
                target_file: "secrets.env",
                secret: true,
                routed_from: None,
                shadowed_by_process_env: shadowed,
            });
        }

        // 3. MCP settings (`mcp.*`)
        if let Some(mcp_subkey) = key.strip_prefix("mcp.") {
            let (target_file, is_secret) = self.set_mcp_key(mcp_subkey, raw_value)?;
            self.modified_keys.insert(key.to_string());
            return Ok(SetOutcome {
                canonical_key: key.to_string(),
                target_file,
                secret: is_secret,
                routed_from: None,
                shadowed_by_process_env: false,
            });
        }

        // 4. `agent.toml` settings
        let is_secret = self.set_agent_toml_key(key, raw_value)?;
        self.modified_keys.insert(key.to_string());
        let shadowed = self
            .get_entry(key, false)
            .ok()
            .is_some_and(|e| e.source == ValueSource::Env);
        Ok(SetOutcome {
            canonical_key: key.to_string(),
            target_file: "agent.toml",
            secret: is_secret,
            routed_from: None,
            shadowed_by_process_env: shadowed,
        })
    }

    /// Remove an explicit override, optional route, dynamic entry, or secret key.
    pub fn unset_key(&mut self, raw_key: &str) -> Result<UnsetOutcome> {
        let key = match raw_key.trim() {
            "scheduler.schedule_tool" => "scheduler.cron_tool",
            other => other,
        };
        ensure!(!key.is_empty(), "配置键名不能为空");

        // Credential aliases unset both `agent.toml` field and canonical `secrets.env` key in profile mode
        if let Some((env_key, strip_toml_path)) = self.routed_credential_target_for_unset(key) {
            let mut removed = self.secrets_doc.unset(&env_key);
            if let Some(path) = strip_toml_path {
                removed |= remove_toml_path(&mut self.agent_doc, path);
            }
            self.modified_keys.insert(key.to_string());
            self.modified_keys.insert(env_key.clone());
            self.modified_keys.insert(format!("secrets.{env_key}"));
            return Ok(UnsetOutcome {
                canonical_key: env_key,
                target_file: "secrets.env",
                removed,
            });
        }

        if let Some(env_key) = self.classify_as_secret_env_key(key) {
            validate_env_key_name(&env_key)?;
            let removed = self.secrets_doc.unset(&env_key);
            self.modified_keys.insert(env_key.clone());
            self.modified_keys.insert(format!("secrets.{env_key}"));
            return Ok(UnsetOutcome {
                canonical_key: env_key,
                target_file: "secrets.env",
                removed,
            });
        }

        if let Some(mcp_subkey) = key.strip_prefix("mcp.") {
            let (target_file, removed) = self.unset_mcp_key(mcp_subkey)?;
            self.modified_keys.insert(key.to_string());
            return Ok(UnsetOutcome {
                canonical_key: key.to_string(),
                target_file,
                removed,
            });
        }

        if let Some(rest) = key.strip_prefix("scheduler.cron_tasks.") {
            ensure!(!rest.contains('.'), "删除定时任务请使用 `scheduler.cron_tasks.<id>`");
            let removed = remove_array_of_tables_item_by_field(
                &mut self.agent_doc,
                &["scheduler"],
                "cron_tasks",
                "id",
                rest,
            );
            self.modified_keys.insert(key.to_string());
            return Ok(UnsetOutcome {
                canonical_key: key.to_string(),
                target_file: "agent.toml",
                removed,
            });
        }

        if key == "models.main_fallback" || key == "models.advisor" {
            let sub = key.strip_prefix("models.").unwrap();
            let removed = remove_toml_path(&mut self.agent_doc, &["models", sub]);
            self.modified_keys.insert(key.to_string());
            return Ok(UnsetOutcome {
                canonical_key: key.to_string(),
                target_file: "agent.toml",
                removed,
            });
        }

        if let Some(rest) = key.strip_prefix("models.aliases.") {
            let parts: Vec<&str> = rest.split('.').collect();
            let removed = match parts.as_slice() {
                [alias] => remove_toml_path(&mut self.agent_doc, &["models", "aliases", alias]),
                [alias, field] => {
                    validate_route_field_name(field)?;
                    remove_toml_path(&mut self.agent_doc, &["models", "aliases", alias, field])
                }
                _ => bail!("无效的模型别名路径 `{key}`"),
            };
            self.modified_keys.insert(key.to_string());
            return Ok(UnsetOutcome {
                canonical_key: key.to_string(),
                target_file: "agent.toml",
                removed,
            });
        }

        if key == "scheduler.cron_tool" {
            let mut removed = remove_toml_path(&mut self.agent_doc, &["scheduler", "cron_tool"]);
            removed |= remove_toml_path(&mut self.agent_doc, &["scheduler", "schedule_tool"]);
            self.modified_keys.insert(key.to_string());
            return Ok(UnsetOutcome {
                canonical_key: key.to_string(),
                target_file: "agent.toml",
                removed,
            });
        }

        // Verify it's a known agent.toml scalar/table field before unsetting
        validate_known_agent_toml_key(key)?;
        let segments: Vec<&str> = key.split('.').collect();
        let removed = remove_toml_path(&mut self.agent_doc, &segments);
        self.modified_keys.insert(key.to_string());
        Ok(UnsetOutcome {
            canonical_key: key.to_string(),
            target_file: "agent.toml",
            removed,
        })
    }

    /// Add or update a `CronTaskConfig` inside `[[scheduler.cron_tasks]]` preserving comments.
    pub fn upsert_cron_task(&mut self, task: &CronTaskConfig) -> Result<()> {
        crate::scheduler::cron::compile_tasks(std::slice::from_ref(task))
            .map_err(|e| anyhow!("定时任务校验失败: {e}"))?;
        let sched = ensure_table_path(&mut self.agent_doc, &["scheduler"])?;
        let aot = ensure_array_of_tables(sched, "cron_tasks")?;
        if let Some(existing) = aot
            .iter_mut()
            .find(|t| t.get("id").and_then(Item::as_str) == Some(task.id.as_str()))
        {
            set_table_value_preserving_decor(existing, "cron", TomlValue::from(task.cron.as_str()));
            set_table_value_preserving_decor(
                existing,
                "timezone",
                TomlValue::from(task.timezone.as_str()),
            );
            set_table_value_preserving_decor(
                existing,
                "prompt",
                TomlValue::from(task.prompt.as_str()),
            );
        } else {
            let mut t = Table::new();
            t.insert("id", Item::Value(TomlValue::from(task.id.as_str())));
            t.insert("cron", Item::Value(TomlValue::from(task.cron.as_str())));
            t.insert(
                "timezone",
                Item::Value(TomlValue::from(task.timezone.as_str())),
            );
            t.insert("prompt", Item::Value(TomlValue::from(task.prompt.as_str())));
            aot.push(t);
        }
        self.modified_keys
            .insert(format!("scheduler.cron_tasks.{}", task.id));
        Ok(())
    }

    /// Add or update an `McpServerConfig` inside `[[servers]]` (`mcp/config.toml`) or `[[mcp.servers]]`.
    pub fn upsert_mcp_server(&mut self, server: &McpServerConfig) -> Result<()> {
        let name = server.name.trim();
        ensure!(!name.is_empty(), "MCP 服务名称不能为空");
        let transport_str = match server.transport {
            McpTransport::Stdio => "stdio",
            McpTransport::StreamableHttp => "streamable_http",
        };

        let write_into = |aot: &mut ArrayOfTables| {
            let target = if let Some(existing) = aot
                .iter_mut()
                .find(|t| t.get("name").and_then(Item::as_str) == Some(name))
            {
                existing
            } else {
                let mut t = Table::new();
                t.insert("name", Item::Value(TomlValue::from(name)));
                aot.push(t);
                aot.iter_mut().last().unwrap()
            };
            set_table_value_preserving_decor(target, "name", TomlValue::from(name));
            set_table_value_preserving_decor(target, "enabled", TomlValue::from(server.enabled));
            set_table_value_preserving_decor(target, "transport", TomlValue::from(transport_str));
            match server.transport {
                McpTransport::Stdio => {
                    set_table_value_preserving_decor(
                        target,
                        "command",
                        TomlValue::from(server.command.as_str()),
                    );
                    set_table_value_preserving_decor(
                        target,
                        "args",
                        strings_to_toml_array(&server.args),
                    );
                    if let Some(cwd) = &server.cwd
                        && !cwd.as_os_str().is_empty()
                    {
                        set_table_value_preserving_decor(
                            target,
                            "cwd",
                            TomlValue::from(cwd.to_string_lossy().as_ref()),
                        );
                    } else {
                        target.remove("cwd");
                    }
                    if !server.env.is_empty() {
                        set_table_value_preserving_decor(
                            target,
                            "env",
                            btreemap_to_inline_table(&server.env),
                        );
                    } else {
                        target.remove("env");
                    }
                }
                McpTransport::StreamableHttp => {
                    set_table_value_preserving_decor(
                        target,
                        "url",
                        TomlValue::from(server.url.as_str()),
                    );
                    if !server.headers.is_empty() {
                        set_table_value_preserving_decor(
                            target,
                            "headers",
                            btreemap_to_inline_table(&server.headers),
                        );
                    } else {
                        target.remove("headers");
                    }
                }
            }
            set_table_value_preserving_decor(
                target,
                "allowed_roles",
                strings_to_toml_array(&server.allowed_roles),
            );
            if !server.include_tools.is_empty() {
                set_table_value_preserving_decor(
                    target,
                    "include_tools",
                    strings_to_toml_array(&server.include_tools),
                );
            } else {
                target.remove("include_tools");
            }
            if !server.exclude_tools.is_empty() {
                set_table_value_preserving_decor(
                    target,
                    "exclude_tools",
                    strings_to_toml_array(&server.exclude_tools),
                );
            } else {
                target.remove("exclude_tools");
            }
            if !server.resident_tools.is_empty() {
                set_table_value_preserving_decor(
                    target,
                    "resident_tools",
                    strings_to_toml_array(&server.resident_tools),
                );
            } else {
                target.remove("resident_tools");
            }
        };

        if let Some(mcp_doc) = &mut self.mcp_doc {
            let aot = ensure_array_of_tables(mcp_doc.as_table_mut(), "servers")?;
            write_into(aot);
        } else {
            let mcp_tbl = ensure_table_path(&mut self.agent_doc, &["mcp"])?;
            let aot = ensure_array_of_tables(mcp_tbl, "servers")?;
            write_into(aot);
        }
        self.modified_keys.insert(format!("mcp.servers.{name}"));
        Ok(())
    }

    /// Append a validated `McpApprovalRule` into `[[rules]]` (`mcp/config.toml` or `[mcp]` in `agent.toml`).
    pub fn add_mcp_rule(&mut self, rule: &McpApprovalRule) -> Result<()> {
        ensure!(
            !rule.server.trim().is_empty(),
            "MCP 审批规则的 server 不能为空（可使用 `*` 匹配所有服务）"
        );
        ensure!(
            !rule.tool_glob.trim().is_empty(),
            "MCP 审批规则的 tool_glob 不能为空（例如 `get_*` 或 `*`）"
        );
        RuleBasedApprover::new(std::slice::from_ref(rule))
            .map_err(|e| anyhow!("MCP 审批规则校验失败: {e}"))?;

        let action_str = match rule.action {
            RuleAction::Allow => "allow",
            RuleAction::Deny => "deny",
        };
        let mut t = Table::new();
        t.insert("server", Item::Value(TomlValue::from(rule.server.trim())));
        t.insert(
            "tool_glob",
            Item::Value(TomlValue::from(rule.tool_glob.trim())),
        );
        t.insert("action", Item::Value(TomlValue::from(action_str)));

        if let Some(mcp_doc) = &mut self.mcp_doc {
            let aot = ensure_array_of_tables(mcp_doc.as_table_mut(), "rules")?;
            aot.push(t);
        } else {
            let mcp_tbl = ensure_table_path(&mut self.agent_doc, &["mcp"])?;
            let aot = ensure_array_of_tables(mcp_tbl, "rules")?;
            aot.push(t);
        }
        self.modified_keys.insert("mcp.rules".into());
        Ok(())
    }

    /// Remove the `index`-th `McpApprovalRule` from `[[rules]]`.
    pub fn remove_mcp_rule(&mut self, index: usize) -> Result<bool> {
        let removed = if let Some(mcp_doc) = &mut self.mcp_doc {
            remove_indexed_table_entry(mcp_doc.as_table_mut(), "rules", index)
        } else if let Some(mcp_tbl) = self
            .agent_doc
            .get_mut("mcp")
            .and_then(Item::as_table_mut)
        {
            remove_indexed_table_entry(mcp_tbl, "rules", index)
        } else {
            false
        };
        if removed {
            self.modified_keys.insert("mcp.rules".into());
        }
        Ok(removed)
    }

    fn classify_as_secret_env_key(&self, key: &str) -> Option<String> {
        if let Some(rest) = key.strip_prefix("secrets.") {
            return Some(rest.to_string());
        }
        if key.contains('.') {
            return None;
        }
        if matches!(
            key,
            "timezone"
                | "db_path"
                | "prompts_dir"
                | "style_guide_path"
                | "identity"
                | "hub"
                | "cal"
                | "models"
                | "patrol"
                | "scheduler"
                | "channels"
                | "skills"
                | "mcp"
                | "memory"
                | "inspect"
                | "workspace"
                | "hooks"
                | "tracking"
                | "tavily"
                | "browser"
                | "secrets"
        ) {
            return None;
        }
        if self.secrets_doc.contains_key(key)
            || is_secret_env_key(key)
            || (key
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
                && key
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'))
        {
            return Some(key.to_string());
        }
        None
    }

    fn routed_credential_target(&self, key: &str) -> Result<Option<CredentialRoute>> {
        // `cal.token` is `#[serde(skip)]` in CalConfig, so always store in secrets.env
        if key == "cal.token" {
            return Ok(Some((
                "AUMN_CAL_AGENT_TOKEN".into(),
                Some(&["cal", "token"]),
            )));
        }
        if !self.profile_mode {
            return Ok(None);
        }
        match key {
            "models.main.api_key" => {
                let eff = self
                    .effective_config()
                    .unwrap_or_else(|_| AgentConfig::default());
                let env_name = match classify_provider(&eff.models.main.provider) {
                    ProviderKind::Gemini => "GEMINI_API_KEY",
                    ProviderKind::DeepSeek => "DEEPSEEK_API_KEY",
                    ProviderKind::OpenAi => "OPENAI_API_KEY",
                    ProviderKind::CodexOAuth => {
                        bail!(
                            "当前主模型 provider 为 `{}`（Codex OAuth），无需 api_key；请运行 `aumn-agent auth login`",
                            eff.models.main.provider
                        )
                    }
                    ProviderKind::Disabled | ProviderKind::Unknown => {
                        bail!(
                            "请先配置有效的 `models.main.provider`（gemini / deepseek / openai），再设置 API 密钥"
                        )
                    }
                };
                Ok(Some((
                    env_name.into(),
                    Some(&["models", "main", "api_key"]),
                )))
            }
            "models.main_fallback.api_key" => Ok(Some((
                "AUMN_MAIN_FALLBACK_API_KEY".into(),
                Some(&["models", "main_fallback", "api_key"]),
            ))),
            "models.advisor.api_key" => Ok(Some((
                "AUMN_ADVISOR_API_KEY".into(),
                Some(&["models", "advisor", "api_key"]),
            ))),
            "models.research.api_key" => Ok(Some((
                "AUMN_RESEARCH_API_KEY".into(),
                Some(&["models", "research", "api_key"]),
            ))),
            "channels.telegram.bot_token" => Ok(Some((
                "TELEGRAM_BOT_TOKEN".into(),
                Some(&["channels", "telegram", "bot_token"]),
            ))),
            "channels.onebot.access_token" => Ok(Some((
                "ONEBOT_ACCESS_TOKEN".into(),
                Some(&["channels", "onebot", "access_token"]),
            ))),
            "tavily.api_key" => Ok(Some((
                "TAVILY_API_KEY".into(),
                Some(&["tavily", "api_key"]),
            ))),
            "hub.token" => Ok(Some(("AUMN_HUB_TOKEN".into(), Some(&["hub", "token"])))),
            _ => Ok(None),
        }
    }

    fn routed_credential_target_for_unset(&self, key: &str) -> Option<CredentialRoute> {
        if key == "cal.token" {
            return Some(("AUMN_CAL_AGENT_TOKEN".into(), Some(&["cal", "token"])));
        }
        if !self.profile_mode {
            return None;
        }
        match key {
            "models.main.api_key" => {
                let eff = self
                    .effective_config()
                    .unwrap_or_else(|_| AgentConfig::default());
                let env_name = match classify_provider(&eff.models.main.provider) {
                    ProviderKind::DeepSeek => "DEEPSEEK_API_KEY",
                    ProviderKind::OpenAi => "OPENAI_API_KEY",
                    _ => "GEMINI_API_KEY",
                };
                Some((env_name.into(), Some(&["models", "main", "api_key"])))
            }
            "models.main_fallback.api_key" => Some((
                "AUMN_MAIN_FALLBACK_API_KEY".into(),
                Some(&["models", "main_fallback", "api_key"]),
            )),
            "models.advisor.api_key" => Some((
                "AUMN_ADVISOR_API_KEY".into(),
                Some(&["models", "advisor", "api_key"]),
            )),
            "models.research.api_key" => Some((
                "AUMN_RESEARCH_API_KEY".into(),
                Some(&["models", "research", "api_key"]),
            )),
            "channels.telegram.bot_token" => Some((
                "TELEGRAM_BOT_TOKEN".into(),
                Some(&["channels", "telegram", "bot_token"]),
            )),
            "channels.onebot.access_token" => Some((
                "ONEBOT_ACCESS_TOKEN".into(),
                Some(&["channels", "onebot", "access_token"]),
            )),
            "tavily.api_key" => Some(("TAVILY_API_KEY".into(), Some(&["tavily", "api_key"]))),
            "hub.token" => Some(("AUMN_HUB_TOKEN".into(), Some(&["hub", "token"]))),
            _ => None,
        }
    }

    fn set_mcp_key(&mut self, subkey: &str, raw_val: &str) -> Result<(&'static str, bool)> {
        let target_label = if self.profile_mode {
            "mcp/config.toml"
        } else {
            "agent.toml"
        };

        if subkey == "rules" {
            let trimmed = raw_val.trim();
            let rules: Vec<McpApprovalRule> = if trimmed.is_empty() {
                Vec::new()
            } else {
                serde_json::from_str(trimmed).map_err(|_| {
                    anyhow!(
                        "设置 `mcp.rules` 需要 JSON 规则数组（示例: `[{{\"server\":\"*\",\"tool_glob\":\"get_*\",\"action\":\"allow\"}}]`）"
                    )
                })?
            };
            for r in &rules {
                ensure!(!r.server.trim().is_empty(), "MCP 规则 `server` 不能为空");
                ensure!(
                    !r.tool_glob.trim().is_empty(),
                    "MCP 规则 `tool_glob` 不能为空"
                );
            }
            RuleBasedApprover::new(&rules).map_err(|e| anyhow!("MCP 审批规则校验失败: {e}"))?;
            let write_rules = |root_tbl: &mut Table| -> Result<()> {
                if rules.is_empty() {
                    root_tbl.remove("rules");
                } else {
                    let mut aot = ArrayOfTables::new();
                    for r in &rules {
                        let action_str = match r.action {
                            RuleAction::Allow => "allow",
                            RuleAction::Deny => "deny",
                        };
                        let mut t = Table::new();
                        t.insert("server", Item::Value(TomlValue::from(r.server.trim())));
                        t.insert(
                            "tool_glob",
                            Item::Value(TomlValue::from(r.tool_glob.trim())),
                        );
                        t.insert("action", Item::Value(TomlValue::from(action_str)));
                        aot.push(t);
                    }
                    root_tbl.insert("rules", Item::ArrayOfTables(aot));
                }
                Ok(())
            };
            if let Some(mcp_doc) = &mut self.mcp_doc {
                write_rules(mcp_doc.as_table_mut())?;
            } else {
                let mcp_tbl = ensure_table_path(&mut self.agent_doc, &["mcp"])?;
                write_rules(mcp_tbl)?;
            }
            return Ok((target_label, false));
        }

        if let Some(rest) = subkey.strip_prefix("servers.") {
            let parts: Vec<&str> = rest.splitn(3, '.').collect();
            let server_name = parts[0].trim();
            ensure!(!server_name.is_empty(), "MCP 服务名称不能为空");
            if parts.len() == 1 {
                let mut srv: McpServerConfig = serde_json::from_str(raw_val).map_err(|_| {
                    anyhow!(
                        "设置 `mcp.servers.{server_name}` 需要 JSON 对象，或使用 `mcp.servers.{server_name}.<field>`"
                    )
                })?;
                srv.name = server_name.to_string();
                let has_secret = srv
                    .headers
                    .iter()
                    .chain(srv.env.iter())
                    .any(|(k, v)| is_sensitive_kv_entry(k, v));
                self.upsert_mcp_server(&srv)?;
                return Ok((target_label, has_secret));
            }
            let field = parts[1];
            let nested = parts.get(2).copied();
            let mut touched_secret = false;
            let mut apply_server = |aot: &mut ArrayOfTables| -> Result<()> {
                let srv_tbl = if let Some(existing) = aot
                    .iter_mut()
                    .find(|t| t.get("name").and_then(Item::as_str) == Some(server_name))
                {
                    existing
                } else {
                    let mut t = Table::new();
                    t.insert("name", Item::Value(TomlValue::from(server_name)));
                    aot.push(t);
                    aot.iter_mut().last().unwrap()
                };
                match (field, nested) {
                    ("enabled", None) => {
                        let b = parse_bool_strict("mcp.servers.enabled", raw_val)?;
                        set_table_value_preserving_decor(srv_tbl, "enabled", TomlValue::from(b));
                    }
                    ("transport", None) => {
                        let v = parse_enum_str(
                            "mcp.servers.transport",
                            raw_val,
                            &["stdio", "streamable_http"],
                        )?;
                        set_table_value_preserving_decor(srv_tbl, "transport", TomlValue::from(v));
                    }
                    ("url" | "command", None) => {
                        set_table_value_preserving_decor(srv_tbl, field, TomlValue::from(raw_val));
                    }
                    ("cwd", None) => {
                        if raw_val.trim().is_empty() {
                            srv_tbl.remove("cwd");
                        } else {
                            set_table_value_preserving_decor(
                                srv_tbl,
                                "cwd",
                                TomlValue::from(raw_val.trim()),
                            );
                        }
                    }
                    (
                        "args" | "allowed_roles" | "include_tools" | "exclude_tools"
                        | "resident_tools",
                        None,
                    ) => {
                        let items = parse_string_list(raw_val)?;
                        set_table_value_preserving_decor(
                            srv_tbl,
                            field,
                            strings_to_toml_array(&items),
                        );
                    }
                    ("headers" | "env", None) => {
                        let existing_map = extract_table_string_map(srv_tbl, field);
                        let mut map = parse_string_map(field, raw_val)?;
                        for (k, v) in &mut map {
                            if v == MASKED_SECRET
                                && let Some(prev) = existing_map.get(k)
                                && is_sensitive_kv_entry(k, prev)
                            {
                                *v = prev.clone();
                            }
                        }
                        touched_secret = map.iter().any(|(k, v)| is_sensitive_kv_entry(k, v));
                        if map.is_empty() {
                            srv_tbl.remove(field);
                        } else {
                            set_table_value_preserving_decor(
                                srv_tbl,
                                field,
                                btreemap_to_inline_table(&map),
                            );
                        }
                    }
                    ("headers" | "env", Some(sub_k)) => {
                        ensure!(!sub_k.is_empty(), "{field} 键名不能为空");
                        let mut existing_map = extract_table_string_map(srv_tbl, field);
                        let final_val = if raw_val == MASKED_SECRET
                            && let Some(prev) = existing_map.get(sub_k)
                            && is_sensitive_kv_entry(sub_k, prev)
                        {
                            prev.clone()
                        } else {
                            raw_val.to_string()
                        };
                        touched_secret = is_sensitive_kv_entry(sub_k, &final_val);
                        existing_map.insert(sub_k.to_string(), final_val);
                        set_table_value_preserving_decor(
                            srv_tbl,
                            field,
                            btreemap_to_inline_table(&existing_map),
                        );
                    }
                    _ => bail!(
                        "未知的 MCP 服务字段 `{field}`（可选字段: enabled, transport, command, args, cwd, env, url, headers, allowed_roles, include_tools, exclude_tools, resident_tools）"
                    ),
                }
                Ok(())
            };

            if let Some(mcp_doc) = &mut self.mcp_doc {
                let aot = ensure_array_of_tables(mcp_doc.as_table_mut(), "servers")?;
                apply_server(aot)?;
            } else {
                let mcp_tbl = ensure_table_path(&mut self.agent_doc, &["mcp"])?;
                let aot = ensure_array_of_tables(mcp_tbl, "servers")?;
                apply_server(aot)?;
            }
            return Ok((target_label, touched_secret));
        }

        let toml_val = match subkey {
            "enabled" => TomlValue::from(parse_bool_strict("mcp.enabled", raw_val)?),
            "exposure_mode" => {
                let v = parse_enum_str(
                    "mcp.exposure_mode",
                    raw_val,
                    &["direct", "namespace", "search"],
                )?;
                let _: McpExposureMode = serde_json::from_value(json!(v))?;
                TomlValue::from(v)
            }
            "approval_mode" => {
                let v = parse_enum_str(
                    "mcp.approval_mode",
                    raw_val,
                    &[
                        "allow_all",
                        "read_only_only",
                        "rule_based",
                        "llm_judge",
                        "destructive_auto",
                    ],
                )?;
                let _: McpApprovalMode = serde_json::from_value(json!(v))?;
                TomlValue::from(v)
            }
            "connect_timeout_secs" | "call_timeout_secs" => {
                TomlValue::from(parse_i64_u64(&format!("mcp.{subkey}"), raw_val, false)?)
            }
            _ => bail!(
                "未知的 MCP 配置项 `mcp.{subkey}`（可选: enabled, exposure_mode, approval_mode, connect_timeout_secs, call_timeout_secs, rules, servers.<name>.<field>）"
            ),
        };

        if let Some(mcp_doc) = &mut self.mcp_doc {
            set_table_value_preserving_decor(mcp_doc.as_table_mut(), subkey, toml_val);
        } else {
            let mcp_tbl = ensure_table_path(&mut self.agent_doc, &["mcp"])?;
            set_table_value_preserving_decor(mcp_tbl, subkey, toml_val);
        }
        Ok((target_label, false))
    }

    fn unset_mcp_key(&mut self, subkey: &str) -> Result<(&'static str, bool)> {
        let target_label = if self.profile_mode {
            "mcp/config.toml"
        } else {
            "agent.toml"
        };

        if subkey == "rules" {
            let removed = if let Some(mcp_doc) = &mut self.mcp_doc {
                remove_toml_path(mcp_doc, &["rules"])
            } else {
                remove_toml_path(&mut self.agent_doc, &["mcp", "rules"])
            };
            return Ok((target_label, removed));
        }
        if let Some(idx_str) = subkey.strip_prefix("rules.") {
            let idx: usize = idx_str
                .parse()
                .map_err(|_| anyhow!("无效的 MCP 规则索引 `mcp.{subkey}`"))?;
            let removed = self.remove_mcp_rule(idx)?;
            return Ok((target_label, removed));
        }

        if let Some(rest) = subkey.strip_prefix("servers.") {
            let parts: Vec<&str> = rest.splitn(3, '.').collect();
            let server_name = parts[0];
            let removed = if let Some(mcp_doc) = &mut self.mcp_doc {
                match parts.as_slice() {
                    [_] => remove_array_of_tables_item_by_field(
                        mcp_doc,
                        &[],
                        "servers",
                        "name",
                        server_name,
                    ),
                    [_, field] => remove_server_field(mcp_doc.as_table_mut(), server_name, field),
                    [_, map_field @ ("headers" | "env"), k] => {
                        remove_server_map_key(mcp_doc.as_table_mut(), server_name, map_field, k)
                    }
                    _ => bail!("无效的 MCP 服务路径 `mcp.{subkey}`"),
                }
            } else {
                if matches!(
                    self.agent_doc.get("mcp"),
                    Some(Item::Value(TomlValue::InlineTable(_)))
                ) && let Some(Item::Value(TomlValue::InlineTable(inline))) =
                    self.agent_doc.as_table_mut().remove("mcp")
                {
                    self.agent_doc
                        .as_table_mut()
                        .insert("mcp", Item::Table(inline.into_table()));
                }
                match parts.as_slice() {
                    [_] => remove_array_of_tables_item_by_field(
                        &mut self.agent_doc,
                        &["mcp"],
                        "servers",
                        "name",
                        server_name,
                    ),
                    [_, field] => self
                        .agent_doc
                        .get_mut("mcp")
                        .and_then(Item::as_table_mut)
                        .is_some_and(|t| remove_server_field(t, server_name, field)),
                    [_, map_field @ ("headers" | "env"), k] => self
                        .agent_doc
                        .get_mut("mcp")
                        .and_then(Item::as_table_mut)
                        .is_some_and(|t| remove_server_map_key(t, server_name, map_field, k)),
                    _ => bail!("无效的 MCP 服务路径 `mcp.{subkey}`"),
                }
            };
            return Ok((target_label, removed));
        }

        ensure!(
            matches!(
                subkey,
                "enabled"
                    | "exposure_mode"
                    | "approval_mode"
                    | "connect_timeout_secs"
                    | "call_timeout_secs"
            ),
            "未知的 MCP 配置项 `mcp.{subkey}`"
        );
        let removed = if let Some(mcp_doc) = &mut self.mcp_doc {
            remove_toml_path(mcp_doc, &[subkey])
        } else {
            remove_toml_path(&mut self.agent_doc, &["mcp", subkey])
        };
        Ok((target_label, removed))
    }

    fn set_agent_toml_key(&mut self, key: &str, raw_val: &str) -> Result<bool> {
        // Dynamic optional routes & aliases
        if key == "models.main_fallback.enabled" {
            let en = parse_bool_strict(key, raw_val)?;
            if en {
                let tbl = ensure_table_path(&mut self.agent_doc, &["models", "main_fallback"])?;
                let was_disabled = tbl
                    .get("provider")
                    .and_then(Item::as_str)
                    .is_some_and(|p| classify_provider(p) == ProviderKind::Disabled);
                if !tbl.contains_key("provider") || was_disabled {
                    set_table_value_preserving_decor(tbl, "provider", TomlValue::from("deepseek"));
                    if !tbl.contains_key("model") {
                        set_table_value_preserving_decor(
                            tbl,
                            "model",
                            TomlValue::from("deepseek-chat"),
                        );
                    }
                }
            } else {
                remove_toml_path(&mut self.agent_doc, &["models", "main_fallback"]);
            }
            return Ok(false);
        }
        if key == "models.advisor.enabled" {
            let en = parse_bool_strict(key, raw_val)?;
            if en {
                let tbl = ensure_table_path(&mut self.agent_doc, &["models", "advisor"])?;
                let was_disabled = tbl
                    .get("provider")
                    .and_then(Item::as_str)
                    .is_some_and(|p| classify_provider(p) == ProviderKind::Disabled);
                if !tbl.contains_key("provider") || was_disabled {
                    set_table_value_preserving_decor(
                        tbl,
                        "provider",
                        TomlValue::from("codex_oauth"),
                    );
                    if !tbl.contains_key("model") {
                        set_table_value_preserving_decor(
                            tbl,
                            "model",
                            TomlValue::from("gpt-6.2-astra"),
                        );
                    }
                }
            } else {
                remove_toml_path(&mut self.agent_doc, &["models", "advisor"]);
            }
            return Ok(false);
        }

        if let Some(field) = key.strip_prefix("models.main.") {
            return set_model_route_field(&mut self.agent_doc, &["models", "main"], key, field, raw_val, false);
        }
        if let Some(field) = key.strip_prefix("models.main_fallback.") {
            return set_model_route_field(
                &mut self.agent_doc,
                &["models", "main_fallback"],
                key,
                field,
                raw_val,
                true,
            );
        }
        if let Some(field) = key.strip_prefix("models.advisor.") {
            return set_model_route_field(
                &mut self.agent_doc,
                &["models", "advisor"],
                key,
                field,
                raw_val,
                true,
            );
        }
        if let Some(rest) = key.strip_prefix("models.aliases.") {
            let (alias, field) = rest.split_once('.').ok_or_else(|| {
                anyhow!("设置模型别名请指定字段，例如 `models.aliases.<name>.provider` 或 `models.aliases.<name>.model`")
            })?;
            ensure!(
                valid_model_alias(alias),
                "模型别名 `{alias}` 格式无效：不能为 `default`，且仅允许 ASCII 字母、数字、`-` 和 `_`"
            );
            return set_model_route_field(
                &mut self.agent_doc,
                &["models", "aliases", alias],
                key,
                field,
                raw_val,
                true,
            );
        }

        if let Some(rest) = key.strip_prefix("scheduler.cron_tasks.") {
            if let Some((id, field)) = rest.split_once('.') {
                let sched = ensure_table_path(&mut self.agent_doc, &["scheduler"])?;
                let aot = ensure_array_of_tables(sched, "cron_tasks")?;
                let task_tbl = aot
                    .iter_mut()
                    .find(|t| t.get("id").and_then(Item::as_str) == Some(id))
                    .ok_or_else(|| {
                        anyhow!(
                            "找不到定时任务 `{id}`；新建任务可使用 JSON: `config set scheduler.cron_tasks.{id} '{{\"cron\":\"0 9 * * *\",\"timezone\":\"Asia/Shanghai\",\"prompt\":\"...\"}}'`"
                        )
                    })?;
                match field {
                    "cron" => {
                        crate::scheduler::cron::parse_five_field_cron(raw_val.trim(), id)?;
                        set_table_value_preserving_decor(
                            task_tbl,
                            "cron",
                            TomlValue::from(raw_val.trim()),
                        );
                    }
                    "timezone" => {
                        TimeZone::get(raw_val.trim())
                            .map_err(|_| anyhow!("无效的 IANA 时区 `{}`", raw_val.trim()))?;
                        set_table_value_preserving_decor(
                            task_tbl,
                            "timezone",
                            TomlValue::from(raw_val.trim()),
                        );
                    }
                    "prompt" => {
                        ensure!(!raw_val.trim().is_empty(), "定时任务 prompt 不能为空");
                        set_table_value_preserving_decor(
                            task_tbl,
                            "prompt",
                            TomlValue::from(raw_val),
                        );
                    }
                    _ => bail!("未知的定时任务字段 `{field}`（可选: cron, timezone, prompt）"),
                }
                return Ok(false);
            } else {
                #[derive(serde::Deserialize)]
                struct PartialCron {
                    cron: String,
                    timezone: String,
                    prompt: String,
                }
                let parsed: PartialCron = serde_json::from_str(raw_val).map_err(|_| {
                    anyhow!(
                        "新建定时任务需要 JSON 对象: `{{\"cron\":\"0 9 * * *\",\"timezone\":\"Asia/Shanghai\",\"prompt\":\"...\"}}`"
                    )
                })?;
                self.upsert_cron_task(&CronTaskConfig {
                    id: rest.to_string(),
                    cron: parsed.cron,
                    timezone: parsed.timezone,
                    prompt: parsed.prompt,
                })?;
                return Ok(false);
            }
        }

        enum ValSpec {
            Set(TomlValue, bool),
            Remove(bool),
        }

        let spec = match key {
            "timezone" => {
                let tz = raw_val.trim();
                TimeZone::get(tz).map_err(|_| {
                    anyhow!("无效的 IANA 时区 `{tz}`（示例: Asia/Shanghai、UTC）")
                })?;
                ValSpec::Set(TomlValue::from(tz), false)
            }
            "db_path" | "prompts_dir" => {
                ensure!(!raw_val.trim().is_empty(), "`{key}` 路径不能为空");
                ValSpec::Set(TomlValue::from(raw_val.trim()), false)
            }
            "style_guide_path"
            | "hub.uds_path"
            | "cal.uds_path"
            | "cal.reminder_hook"
            | "browser.server_name"
            | "models.acp_coder.service_tier" => {
                if raw_val.trim().is_empty() {
                    ValSpec::Remove(false)
                } else {
                    ValSpec::Set(TomlValue::from(raw_val.trim()), false)
                }
            }
            "identity.owner_name"
            | "hub.http_base_url"
            | "hub.consumer_id"
            | "cal.http_base_url"
            | "tavily.api_base_url"
            | "browser.ego_browser_bin"
            | "channels.telegram.api_base_url"
            | "channels.telegram.default_chat_id"
            | "channels.onebot.ws_url"
            | "models.worker.model"
            | "models.worker.codex_auth_path"
            | "models.worker.codex_endpoint"
            | "models.worker.oauth_token_url"
            | "models.worker.oauth_client_id"
            | "models.patrol.model"
            | "models.research.model"
            | "models.research.api_base_url"
            | "models.acp_coder.codex_bin"
            | "models.acp_coder.codex_acp_bin"
            | "models.acp_coder.agy_bin"
            | "models.acp_coder.model"
            | "models.acp_coder.default_workspace"
            | "hooks.state_dir"
            | "memory.repo_path"
            | "skills.dir"
            | "isolation.group" => ValSpec::Set(TomlValue::from(raw_val.trim()), false),

            "models.worker.provider" => {
                validate_provider_name(key, raw_val, false)?;
                ValSpec::Set(TomlValue::from(raw_val.trim()), false)
            }
            "models.patrol.provider" => {
                validate_provider_name(key, raw_val, true)?;
                ValSpec::Set(TomlValue::from(raw_val.trim()), false)
            }
            "models.research.provider" => {
                validate_research_provider_name(key, raw_val)?;
                ValSpec::Set(TomlValue::from(raw_val.trim()), false)
            }
            "models.research.temperature" => {
                let t = raw_val
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| anyhow!("`{key}` 需要浮点数（0.0 到 2.0）"))?;
                ensure!(
                    t.is_finite() && (0.0..=2.0).contains(&t),
                    "`{key}` 必须在 0.0 到 2.0 之间"
                );
                ValSpec::Set(TomlValue::from(t), false)
            }
            "models.research.reasoning_effort" => {
                if raw_val.trim().is_empty() {
                    ValSpec::Remove(false)
                } else {
                    let v = parse_enum_str(
                        key,
                        raw_val,
                        &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
                    )?;
                    ValSpec::Set(TomlValue::from(v), false)
                }
            }
            "research.prompt_file" => {
                let s = raw_val.trim();
                ensure!(
                    !s.is_empty() && !s.contains(".."),
                    "`research.prompt_file` 必须为非空相对文件名（不能包含 `..`）"
                );
                ValSpec::Set(TomlValue::from(s), false)
            }
            "models.acp_coder.backend" => {
                let v = parse_enum_str(key, raw_val, &["codex", "agy"])?;
                let _: AcpCoderBackend = serde_json::from_value(json!(v))?;
                ValSpec::Set(TomlValue::from(v), false)
            }
            "models.acp_coder.enabled_backends" => {
                let items = parse_string_list(raw_val)?
                    .iter()
                    .map(|value| parse_enum_str(key, value, &["codex", "agy"]).map(str::to_owned))
                    .collect::<Result<Vec<_>>>()?;
                ensure!(!items.is_empty(), "至少启用一个编码后端");
                ValSpec::Set(strings_to_toml_array(&items), false)
            }
            "models.acp_coder.sandbox_mode" => {
                let v = parse_enum_str(
                    key,
                    raw_val,
                    &["danger-full-access", "workspace-write", "read-only"],
                )?;
                ValSpec::Set(TomlValue::from(v), false)
            }
            "models.acp_coder.reasoning_effort" => {
                let v = parse_enum_str(
                    key,
                    raw_val,
                    &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
                )?;
                ValSpec::Set(TomlValue::from(v), false)
            }
            "workspace.main_mode" => {
                let v = parse_enum_str(key, raw_val, &["workspace-write", "full-access"])?;
                let _: MainMode = serde_json::from_value(json!(v))?;
                // Also remove legacy `allow_unrestricted_shell` if present when upgrading `workspace.main_mode`
                remove_toml_path(
                    &mut self.agent_doc,
                    &["workspace", "allow_unrestricted_shell"],
                );
                ValSpec::Set(TomlValue::from(v), false)
            }
            "tracking.default_strategy" => {
                let v = parse_enum_str(
                    key,
                    raw_val,
                    &[
                        "per_event",
                        "periodic_batch",
                        "item_due_check",
                        "debounced_batch_and_due",
                    ],
                )?;
                let _: TrackingCheckStrategy = serde_json::from_value(json!(v))?;
                ValSpec::Set(TomlValue::from(v), false)
            }

            "patrol.quiet_hours_start" | "patrol.quiet_hours_end" => {
                validate_hhmm_or_empty(key, raw_val, false)?;
                ValSpec::Set(TomlValue::from(raw_val.trim()), false)
            }
            "scheduler.morning_briefing_time"
            | "scheduler.evening_briefing_time"
            | "memory.archivist_cron_time" => {
                validate_hhmm_or_empty(key, raw_val, true)?;
                ValSpec::Set(TomlValue::from(raw_val.trim()), false)
            }

            // Explicit `--config` mode fallback for credential fields
            "hub.token"
            | "tavily.api_key"
            | "models.research.api_key"
            | "channels.telegram.bot_token"
            | "channels.onebot.access_token" => {
                if raw_val.is_empty() {
                    ValSpec::Remove(true)
                } else {
                    ValSpec::Set(TomlValue::from(raw_val), true)
                }
            }

            "scheduler.cron_tool" => {
                let enabled = parse_bool_strict(key, raw_val)?;
                remove_toml_path(&mut self.agent_doc, &["scheduler", "schedule_tool"]);
                ValSpec::Set(TomlValue::from(enabled), false)
            }

            // Booleans
            "models.worker.allow_token_refresh"
            | "models.acp_coder.allow_outside_workspace"
            | "models.acp_coder.use_worktree"
            | "hub.enabled"
            | "cal.enabled"
            | "models.acp_coder.enabled"
            | "channels.telegram.enabled"
            | "channels.onebot.enabled"
            | "tavily.enabled"
            | "browser.enabled"
            | "patrol.enabled"
            | "scheduler.enabled"
            | "tracking.enabled"
            | "research.enabled"
            | "research.respect_quiet_hours"
            | "research.include_cal_goals"
            | "research.auto_schedule_followup"
            | "research.default_bind_tracking"
            | "hooks.enabled"
            | "hooks.seed_builtins"
            | "memory.enabled"
            | "memory.auto_git_commit"
            | "skills.enabled"
            | "workspace.pty_enabled" => ValSpec::Set(TomlValue::from(parse_bool_strict(key, raw_val)?), false),

            "workspace.max_pty_sessions" | "workspace.pty_idle_timeout_secs" => {
                let n = parse_i64_u64(key, raw_val, false)?;
                ensure!(n >= 1, "配置项 `{key}` 必须大于等于 1");
                ValSpec::Set(TomlValue::from(n), false)
            }
            "research.interval_secs"
            | "research.base_cooldown_secs"
            | "research.max_cooldown_secs" => {
                let n = parse_i64_u64(key, raw_val, false)?;
                ensure!(n >= 10, "配置项 `{key}` 必须大于等于 10 秒");
                ValSpec::Set(TomlValue::from(n), false)
            }

            // Unsigned integers
            "identity.break_glass_debounce_ms"
            | "models.worker.max_tool_turns"
            | "models.patrol.max_tool_turns"
            | "models.research.max_tool_turns"
            | "research.max_daily_runs"
            | "research.max_daily_runs_per_item"
            | "models.acp_coder.timeout_secs"
            | "channels.telegram.poll_timeout_secs"
            | "hub.stream_batch_size"
            | "tavily.timeout_secs"
            | "tavily.max_results"
            | "browser.timeout_secs"
            | "patrol.interval_secs"
            | "patrol.max_batch_events"
            | "scheduler.tick_secs"
            | "tracking.context_max_items"
            | "hooks.script_timeout_secs"
            | "memory.preamble_max_bytes"
            | "memory.archivist_idle_secs"
            | "memory.search_top_k"
            | "skills.max_read_bytes"
            | "workspace.shell_timeout_secs"
            | "workspace.max_shell_timeout_secs"
            | "workspace.max_output_bytes"
            | "inspect.max_output_bytes"
            | "inspect.git_timeout_ms" => {
                ValSpec::Set(TomlValue::from(parse_i64_u64(key, raw_val, false)?), false)
            }

            // Signed integers
            "patrol.lookahead_days"
            | "tracking.debounce_ms"
            | "tracking.max_coalesce_ms"
            | "hooks.max_consecutive_failures" => {
                ValSpec::Set(TomlValue::from(parse_i64_u64(key, raw_val, true)?), false)
            }

            // String / PathBuf arrays
            "identity.mention_keywords"
            | "identity.vip_senders"
            | "identity.urgent_keywords"
            | "channels.onebot.allowed_user_ids"
            | "models.acp_coder.allowed_roots"
            | "workspace.allowed_roots"
            | "inspect.allowed_roots"
            | "isolation.extra_private_roots"
            | "isolation.root_equivalent_groups" => {
                let items = parse_string_list(raw_val)?;
                ValSpec::Set(strings_to_toml_array(&items), false)
            }

            // i64 arrays
            "channels.telegram.allowed_user_ids" | "scheduler.default_reminder_lead_mins" => {
                let nums = parse_i64_list(key, raw_val)?;
                let mut arr = Array::new();
                for n in nums {
                    arr.push(n);
                }
                ValSpec::Set(TomlValue::Array(arr), false)
            }

            _ => bail!("未知的配置项 `{key}`"),
        };

        let segments: Vec<&str> = key.split('.').collect();
        match spec {
            ValSpec::Set(val, secret) => {
                let (parents, last) = segments.split_at(segments.len() - 1);
                let tbl = ensure_table_path(&mut self.agent_doc, parents)?;
                set_table_value_preserving_decor(tbl, last[0], val);
                Ok(secret)
            }
            ValSpec::Remove(secret) => {
                remove_toml_path(&mut self.agent_doc, &segments);
                Ok(secret)
            }
        }
    }

    fn resolve_source(&self, key: &str, env_keys: &[&str]) -> (ValueSource, Option<ValueSource>) {
        let file_source = self.explicit_file_source(key);
        for &ek in env_keys {
            if self.process_env_value(ek).is_some() {
                let shadowed = file_source.or_else(|| {
                    (self.profile_mode
                        && self.secrets_doc.get(ek).is_some_and(|v| !v.is_empty()))
                    .then_some(ValueSource::SecretsEnv)
                });
                return (ValueSource::Env, shadowed);
            }
        }
        if self.profile_mode {
            for &ek in env_keys {
                if self.secrets_doc.get(ek).is_some_and(|v| !v.is_empty()) {
                    return (ValueSource::SecretsEnv, None);
                }
            }
        } else if key == "cal.token"
            && (self
                .secrets_doc
                .get("AUMN_CAL_AGENT_TOKEN")
                .is_some_and(|v| !v.is_empty())
                || self
                    .secrets_doc
                    .get("AUMN_CAL_TOKEN")
                    .is_some_and(|v| !v.is_empty()))
        {
            return (ValueSource::SecretsEnv, None);
        }

        (file_source.unwrap_or(ValueSource::Default), None)
    }

    fn explicit_file_source(&self, key: &str) -> Option<ValueSource> {
        if let Some(mcp_sub) = key.strip_prefix("mcp.") {
            if let Some(mcp_doc) = &self.mcp_doc {
                let segs: Vec<&str> = mcp_sub.split('.').collect();
                if toml_doc_has_path(mcp_doc, &segs) {
                    return Some(ValueSource::McpToml);
                }
                return None;
            } else {
                let segs: Vec<&str> = key.split('.').collect();
                if toml_doc_has_path(&self.agent_doc, &segs) {
                    return Some(ValueSource::AgentToml);
                }
                return None;
            }
        }
        if key == "scheduler.cron_tool" {
            return (toml_doc_has_path(&self.agent_doc, &["scheduler", "cron_tool"])
                || toml_doc_has_path(&self.agent_doc, &["scheduler", "schedule_tool"]))
            .then_some(ValueSource::AgentToml);
        }
        let segs: Vec<&str> = key.split('.').collect();
        toml_doc_has_path(&self.agent_doc, &segs).then_some(ValueSource::AgentToml)
    }
}

#[allow(clippy::too_many_arguments)]
fn push_route_entries(
    ws: &ConfigWorkspace,
    entries: &mut Vec<ConfigEntry>,
    prefix: &str,
    route: &super::ModelRouteConfig,
    provider_envs: &[&str],
    base_envs: &[&str],
    key_envs: &[&str],
    model_envs: &[&str],
    reveal_secrets: bool,
) {
    let mut add = |field: &str, val: JsonValue, secret: bool, envs: &[&str]| {
        let full = format!("{prefix}.{field}");
        let (source, shadowed) = ws.resolve_source(&full, envs);
        entries.push(ConfigEntry {
            key: full,
            value: mask_json_value(val, secret, reveal_secrets),
            source,
            secret,
            shadowed_file_source: shadowed,
        });
    };
    add("provider", json!(route.provider), false, provider_envs);
    add("model", json!(route.model), false, model_envs);
    add("api_base_url", json!(route.api_base_url), false, base_envs);
    add("api_key", json!(route.api_key), true, key_envs);
    add("temperature", json!(route.temperature), false, &[]);
    add(
        "reasoning_effort",
        json!(route.reasoning_effort),
        false,
        &[],
    );
    add("transport", json!(route.transport), false, &[]);
    add(
        "gemini_live_ws_url",
        json!(route.gemini_live_ws_url),
        false,
        &[],
    );
    add(
        "max_history_messages",
        json!(route.max_history_messages),
        false,
        &[],
    );
    add("max_tool_turns", json!(route.max_tool_turns), false, &[]);
    add(
        "session_idle_rotation_secs",
        json!(route.session_idle_rotation_secs),
        false,
        &[],
    );
}

fn set_model_route_field(
    doc: &mut DocumentMut,
    table_path: &[&str],
    full_key: &str,
    field: &str,
    raw_val: &str,
    allow_disabled_provider: bool,
) -> Result<bool> {
    validate_route_field_name(field)?;
    let tbl = ensure_table_path(doc, table_path)?;
    match field {
        "provider" => {
            validate_provider_name(full_key, raw_val, allow_disabled_provider)?;
            set_table_value_preserving_decor(tbl, "provider", TomlValue::from(raw_val.trim()));
            Ok(false)
        }
        "api_base_url" | "model" => {
            set_table_value_preserving_decor(tbl, field, TomlValue::from(raw_val.trim()));
            Ok(false)
        }
        "api_key" => {
            if raw_val.is_empty() {
                tbl.remove("api_key");
            } else {
                set_table_value_preserving_decor(tbl, "api_key", TomlValue::from(raw_val));
            }
            Ok(true)
        }
        "temperature" => {
            let f: f64 = raw_val
                .trim()
                .parse()
                .map_err(|_| anyhow!("`{full_key}` 需要浮点数（例如 0.4）"))?;
            ensure!(
                f.is_finite() && (0.0..=2.0).contains(&f),
                "`{full_key}` 必须在 0.0 到 2.0 之间"
            );
            set_table_value_preserving_decor(tbl, "temperature", TomlValue::from(f));
            Ok(false)
        }
        "max_history_messages" | "max_tool_turns" | "session_idle_rotation_secs" => {
            let n = parse_i64_u64(full_key, raw_val, false)?;
            set_table_value_preserving_decor(tbl, field, TomlValue::from(n));
            Ok(false)
        }
        "reasoning_effort" => {
            let trimmed = raw_val.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                tbl.remove("reasoning_effort");
            } else {
                let v = parse_enum_str(
                    full_key,
                    trimmed,
                    &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
                )?;
                set_table_value_preserving_decor(tbl, "reasoning_effort", TomlValue::from(v));
            }
            Ok(false)
        }
        "transport" => {
            let v = parse_enum_str(full_key, raw_val, &["rest", "gemini_live_ws"])?;
            set_table_value_preserving_decor(tbl, "transport", TomlValue::from(v));
            Ok(false)
        }
        "gemini_live_ws_url" => {
            if raw_val.trim().is_empty() {
                tbl.remove("gemini_live_ws_url");
            } else {
                set_table_value_preserving_decor(
                    tbl,
                    "gemini_live_ws_url",
                    TomlValue::from(raw_val.trim()),
                );
            }
            Ok(false)
        }
        _ => unreachable!(),
    }
}

fn validate_route_field_name(field: &str) -> Result<()> {
    ensure!(
        matches!(
            field,
            "provider"
                | "api_base_url"
                | "api_key"
                | "model"
                | "temperature"
                | "max_history_messages"
                | "max_tool_turns"
                | "session_idle_rotation_secs"
                | "reasoning_effort"
                | "transport"
                | "gemini_live_ws_url"
        ),
        "未知的模型路由字段 `{field}`（可选: provider, model, api_base_url, api_key, temperature, reasoning_effort, transport, gemini_live_ws_url, max_history_messages, max_tool_turns, session_idle_rotation_secs）"
    );
    Ok(())
}

fn validate_route_fields(label: &str, route: &super::ModelRouteConfig) -> Result<()> {
    ensure!(
        route.temperature.is_finite() && (0.0..=2.0).contains(&route.temperature),
        "`{label}.temperature` 必须在 0.0 到 2.0 之间"
    );
    if let Some(effort) = &route.reasoning_effort {
        ensure!(
            parse_reasoning_effort(effort).is_some(),
            "`{label}.reasoning_effort` 无效（可选值: off, minimal, low, medium, high, xhigh, max）"
        );
    }
    ensure!(
        route.transport.eq_ignore_ascii_case("rest")
            || route.transport.eq_ignore_ascii_case("gemini_live_ws"),
        "`{label}.transport` 无效（可选值: rest, gemini_live_ws）"
    );
    Ok(())
}

fn validate_provider_name(key: &str, raw: &str, allow_disabled: bool) -> Result<()> {
    if matches!(key, "models.worker.provider" | "models.patrol.provider")
        && crate::subagents::providers::uses_main_route(raw)
    {
        return Ok(());
    }
    match classify_provider(raw) {
        ProviderKind::Gemini
        | ProviderKind::CodexOAuth
        | ProviderKind::DeepSeek
        | ProviderKind::OpenAi => Ok(()),
        ProviderKind::Disabled if allow_disabled => Ok(()),
        ProviderKind::Disabled => bail!(
            "`{key}` 不能设置为 disabled（可选值: gemini, codex_oauth, deepseek, openai）"
        ),
        ProviderKind::Unknown => {
            if allow_disabled {
                bail!(
                    "`{key}` 的值无效（可选值: gemini, codex_oauth, deepseek, openai, disabled）"
                )
            } else {
                bail!("`{key}` 的值无效（可选值: gemini, codex_oauth, deepseek, openai）")
            }
        }
    }
}

fn validate_research_provider_name(key: &str, raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("inherit")
        || trimmed.eq_ignore_ascii_case("auto")
    {
        return Ok(());
    }
    match classify_provider(trimmed) {
        ProviderKind::Gemini
        | ProviderKind::CodexOAuth
        | ProviderKind::DeepSeek
        | ProviderKind::OpenAi
        | ProviderKind::Disabled => Ok(()),
        ProviderKind::Unknown => bail!(
            "`{key}` 的值无效（可选值: inherit, gemini, codex_oauth, deepseek, openai, disabled）"
        ),
    }
}

fn validate_hhmm_or_empty(key: &str, raw: &str, allow_empty: bool) -> Result<()> {
    let s = raw.trim();
    if s.is_empty() && allow_empty {
        return Ok(());
    }
    let valid = s.split_once(':').is_some_and(|(hh, mm)| {
        hh.len() == 2
            && mm.len() == 2
            && hh.parse::<u8>().is_ok_and(|h| h < 24)
            && mm.parse::<u8>().is_ok_and(|m| m < 60)
    });
    ensure!(
        valid,
        "`{key}` 需要 24 小时制 HH:MM 时间格式（例如 08:30）{}",
        if allow_empty { "，或留空禁用" } else { "" }
    );
    Ok(())
}

fn validate_known_agent_toml_key(key: &str) -> Result<()> {
    if let Some(f) = key.strip_prefix("models.main.") {
        return validate_route_field_name(f);
    }
    if let Some(f) = key.strip_prefix("models.main_fallback.") {
        return validate_route_field_name(f);
    }
    if let Some(f) = key.strip_prefix("models.advisor.") {
        return validate_route_field_name(f);
    }
    let known = matches!(
        key,
        "timezone"
            | "db_path"
            | "prompts_dir"
            | "style_guide_path"
            | "identity.owner_name"
            | "identity.mention_keywords"
            | "identity.vip_senders"
            | "identity.urgent_keywords"
            | "identity.break_glass_debounce_ms"
            | "models.worker.provider"
            | "models.worker.model"
            | "models.worker.codex_auth_path"
            | "models.worker.codex_endpoint"
            | "models.worker.oauth_token_url"
            | "models.worker.oauth_client_id"
            | "models.worker.allow_token_refresh"
            | "models.worker.max_tool_turns"
            | "models.patrol.provider"
            | "models.patrol.model"
            | "models.patrol.max_tool_turns"
            | "models.research.provider"
            | "models.research.model"
            | "models.research.api_base_url"
            | "models.research.api_key"
            | "models.research.temperature"
            | "models.research.reasoning_effort"
            | "models.research.max_tool_turns"
            | "models.acp_coder.backend"
            | "models.acp_coder.enabled_backends"
            | "models.acp_coder.codex_bin"
            | "models.acp_coder.codex_acp_bin"
            | "models.acp_coder.agy_bin"
            | "models.acp_coder.model"
            | "models.acp_coder.service_tier"
            | "models.acp_coder.reasoning_effort"
            | "models.acp_coder.default_workspace"
            | "models.acp_coder.allowed_roots"
            | "models.acp_coder.allow_outside_workspace"
            | "models.acp_coder.sandbox_mode"
            | "models.acp_coder.use_worktree"
            | "models.acp_coder.timeout_secs"
            | "hub.enabled"
            | "cal.enabled"
            | "models.acp_coder.enabled"
            | "channels.telegram.enabled"
            | "channels.telegram.api_base_url"
            | "channels.telegram.bot_token"
            | "channels.telegram.allowed_user_ids"
            | "channels.telegram.default_chat_id"
            | "channels.telegram.poll_timeout_secs"
            | "channels.onebot.enabled"
            | "channels.onebot.ws_url"
            | "channels.onebot.access_token"
            | "channels.onebot.allowed_user_ids"
            | "hub.uds_path"
            | "hub.http_base_url"
            | "hub.consumer_id"
            | "hub.stream_batch_size"
            | "hub.token"
            | "cal.uds_path"
            | "cal.http_base_url"
            | "cal.reminder_hook"
            | "cal.token"
            | "tavily.enabled"
            | "tavily.api_base_url"
            | "tavily.api_key"
            | "tavily.timeout_secs"
            | "tavily.max_results"
            | "browser.enabled"
            | "browser.ego_browser_bin"
            | "browser.server_name"
            | "browser.timeout_secs"
            | "patrol.enabled"
            | "patrol.interval_secs"
            | "patrol.quiet_hours_start"
            | "patrol.quiet_hours_end"
            | "patrol.lookahead_days"
            | "patrol.max_batch_events"
            | "scheduler.enabled"
            | "scheduler.cron_tool"
            | "scheduler.tick_secs"
            | "scheduler.morning_briefing_time"
            | "scheduler.evening_briefing_time"
            | "scheduler.default_reminder_lead_mins"
            | "tracking.enabled"
            | "tracking.context_max_items"
            | "tracking.default_strategy"
            | "tracking.debounce_ms"
            | "tracking.max_coalesce_ms"
            | "research.enabled"
            | "research.interval_secs"
            | "research.respect_quiet_hours"
            | "research.base_cooldown_secs"
            | "research.max_cooldown_secs"
            | "research.max_daily_runs"
            | "research.max_daily_runs_per_item"
            | "research.include_cal_goals"
            | "research.auto_schedule_followup"
            | "research.default_bind_tracking"
            | "research.prompt_file"
            | "hooks.enabled"
            | "hooks.state_dir"
            | "hooks.script_timeout_secs"
            | "hooks.max_consecutive_failures"
            | "hooks.seed_builtins"
            | "memory.enabled"
            | "memory.repo_path"
            | "memory.auto_git_commit"
            | "memory.preamble_max_bytes"
            | "memory.archivist_idle_secs"
            | "memory.archivist_cron_time"
            | "memory.search_top_k"
            | "skills.enabled"
            | "skills.dir"
            | "skills.max_read_bytes"
            | "workspace.main_mode"
            | "workspace.allowed_roots"
            | "workspace.shell_timeout_secs"
            | "workspace.max_shell_timeout_secs"
            | "workspace.max_output_bytes"
            | "workspace.pty_enabled"
            | "workspace.max_pty_sessions"
            | "workspace.pty_idle_timeout_secs"
            | "inspect.allowed_roots"
            | "inspect.max_output_bytes"
            | "inspect.git_timeout_ms"
            | "isolation.group"
            | "isolation.extra_private_roots"
            | "isolation.root_equivalent_groups"
    );
    ensure!(known, "未知的配置项 `{key}`");
    Ok(())
}

fn validate_service_http_url(label: &str, raw: &str) -> Result<()> {
    let trimmed = raw.trim().trim_end_matches('/');
    let url = reqwest::Url::parse(&format!("{trimmed}/")).map_err(|_| {
        anyhow!("`{label}` HTTP 地址格式无效（示例: http://127.0.0.1:18080 或 https://...）")
    })?;
    ensure!(
        crate::service_probe::clean_http_base(&url),
        "`{label}` 不能包含 URL 账号密码、查询参数或片段"
    );
    ensure!(
        crate::service_probe::allowed_http_endpoint(&url),
        "`{label}` 仅允许本地回环 HTTP (127.0.0.1 / localhost / [::1]) 或 HTTPS 地址"
    );
    Ok(())
}

fn verify_toml_unchanged_on_disk(path: &Path, expected_raw: &str, existed: bool) -> Result<()> {
    match fs::read_to_string(path) {
        Ok(current) => {
            ensure!(
                existed && current == expected_raw,
                "磁盘上的配置文件 {} 在编辑期间已被其他进程修改，请退出后重新打开以避免覆盖外部变更",
                path.display()
            );
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            ensure!(
                !existed,
                "磁盘上的配置文件 {} 在编辑期间已被外部移除，请重新打开后再试",
                path.display()
            );
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("检查 {} 状态失败", path.display())),
    }
}

fn parse_bool_strict(key: &str, raw: &str) -> Result<bool> {
    parse_env_bool(raw).ok_or_else(|| anyhow!("配置项 `{key}` 需要布尔值（true 或 false）"))
}

fn parse_i64_u64(key: &str, raw: &str, allow_negative: bool) -> Result<i64> {
    let trimmed = raw.trim();
    if allow_negative {
        trimmed
            .parse::<i64>()
            .map_err(|_| anyhow!("配置项 `{key}` 需要整数值"))
    } else {
        let u = trimmed
            .parse::<u64>()
            .map_err(|_| anyhow!("配置项 `{key}` 需要非负整数值"))?;
        i64::try_from(u).map_err(|_| anyhow!("配置项 `{key}` 整数超出范围"))
    }
}

fn parse_enum_str<'a>(key: &str, raw: &str, options: &[&'a str]) -> Result<&'a str> {
    let trimmed = raw.trim();
    options
        .iter()
        .copied()
        .find(|opt| opt.eq_ignore_ascii_case(trimmed))
        .ok_or_else(|| {
            anyhow!(
                "配置项 `{key}` 的值无效；可选值: {}",
                options.join(", ")
            )
        })
}

pub fn parse_string_list(raw: &str) -> Result<Vec<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') {
        let arr: Vec<String> = serde_json::from_str(trimmed)
            .map_err(|_| anyhow!("无法解析 JSON 字符串数组（示例: `[\"a\", \"b\"]`）"))?;
        return Ok(arr);
    }
    Ok(trimmed
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect())
}

pub fn parse_i64_list(key: &str, raw: &str) -> Result<Vec<i64>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') {
        let vals: Vec<JsonValue> = serde_json::from_str(trimmed)
            .map_err(|_| anyhow!("配置项 `{key}` 的 JSON 整数数组格式无效"))?;
        let mut out = Vec::with_capacity(vals.len());
        for v in vals {
            if let Some(n) = v.as_i64() {
                out.push(n);
            } else if let Some(s) = v.as_str().and_then(|s| s.trim().parse::<i64>().ok()) {
                out.push(s);
            } else {
                bail!("配置项 `{key}` 数组中的元素必须是整数");
            }
        }
        return Ok(out);
    }
    let mut out = Vec::new();
    for item in trimmed.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let n = item
            .parse::<i64>()
            .map_err(|_| anyhow!("配置项 `{key}` 需要整数列表，无法解析 `{item}`"))?;
        out.push(n);
    }
    Ok(out)
}

pub fn parse_string_map(label: &str, raw: &str) -> Result<BTreeMap<String, String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return Ok(BTreeMap::new());
    }
    if trimmed.starts_with('{') {
        let map: BTreeMap<String, String> = serde_json::from_str(trimmed)
            .map_err(|_| anyhow!("`{label}` 的 JSON 键值对象格式无效（示例: `{{\"KEY\":\"${{VAR}}\"}}`）"))?;
        return Ok(map);
    }
    let mut map = BTreeMap::new();
    for pair in trimmed.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (k, v) = pair
            .split_once('=')
            .ok_or_else(|| anyhow!("`{label}` 需要 `KEY=VALUE`（逗号分隔）或 JSON 对象"))?;
        let k = k.trim();
        ensure!(!k.is_empty(), "`{label}` 中的键名不能为空");
        map.insert(k.to_string(), v.trim().to_string());
    }
    Ok(map)
}

fn strings_to_toml_array(items: &[String]) -> TomlValue {
    let mut arr = Array::new();
    for item in items {
        arr.push(item.as_str());
    }
    TomlValue::Array(arr)
}

fn btreemap_to_inline_table(map: &BTreeMap<String, String>) -> TomlValue {
    let mut tbl = InlineTable::new();
    for (k, v) in map {
        tbl.insert(k, TomlValue::from(v.as_str()));
    }
    TomlValue::InlineTable(tbl)
}

fn extract_table_string_map(tbl: &Table, key: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(like) = tbl.get(key).and_then(Item::as_table_like) {
        for (k, v) in like.iter() {
            if let Some(s) = v.as_str() {
                out.insert(k.to_string(), s.to_string());
            }
        }
    }
    out
}

fn set_table_value_preserving_decor(tbl: &mut Table, key: &str, mut new_val: TomlValue) {
    if let Some(slot) = tbl.get_mut(key) {
        if let Some(existing_val) = slot.as_value() {
            let prefix = existing_val.decor().prefix().cloned();
            let suffix = existing_val.decor().suffix().cloned();
            let decor = new_val.decor_mut();
            if let Some(p) = prefix {
                decor.set_prefix(p);
            }
            if let Some(s) = suffix {
                decor.set_suffix(s);
            }
        }
        *slot = Item::Value(new_val);
    } else {
        tbl.insert(key, Item::Value(new_val));
    }
}

fn ensure_table_path<'a>(doc: &'a mut DocumentMut, segments: &[&str]) -> Result<&'a mut Table> {
    let mut cur = doc.as_table_mut();
    let len = segments.len();
    for (idx, &seg) in segments.iter().enumerate() {
        let is_intermediate = idx + 1 < len;
        if !cur.contains_key(seg) {
            let mut t = Table::new();
            if is_intermediate {
                t.set_implicit(true);
            }
            cur.insert(seg, Item::Table(t));
        } else if matches!(cur.get(seg), Some(Item::Value(TomlValue::InlineTable(_)))) {
            // Upgrade inline table to regular table if needed for sub-navigation
            if let Some(Item::Value(TomlValue::InlineTable(inline))) = cur.remove(seg) {
                cur.insert(seg, Item::Table(inline.into_table()));
            }
        }
        cur = cur
            .get_mut(seg)
            .and_then(Item::as_table_mut)
            .ok_or_else(|| anyhow!("TOML 节点 `{seg}` 不是表结构"))?;
    }
    Ok(cur)
}

fn ensure_array_of_tables<'a>(tbl: &'a mut Table, key: &str) -> Result<&'a mut ArrayOfTables> {
    if !tbl.contains_key(key) {
        tbl.insert(key, Item::ArrayOfTables(ArrayOfTables::new()));
    } else if matches!(tbl.get(key), Some(Item::Value(TomlValue::Array(_))))
        && let Some(Item::Value(TomlValue::Array(arr))) = tbl.remove(key)
    {
        let mut aot = ArrayOfTables::new();
        for elem in arr {
            if let TomlValue::InlineTable(inline) = elem {
                aot.push(inline.into_table());
            }
        }
        tbl.insert(key, Item::ArrayOfTables(aot));
    }
    tbl.get_mut(key)
        .and_then(Item::as_array_of_tables_mut)
        .ok_or_else(|| anyhow!("TOML 节点 `{key}` 不是表数组 `[[{key}]]`"))
}

fn extract_comment_prefix(raw: Option<&str>) -> Option<String> {
    let s = raw?;
    if !s.contains('#') {
        return None;
    }
    let mut out = s.trim_end_matches([' ', '\t']).to_string();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

fn prepend_decor_prefix(decor: &mut toml_edit::Decor, comment_prefix: &str) {
    let existing = decor
        .prefix()
        .and_then(|r| r.as_str())
        .unwrap_or("")
        .to_string();
    decor.set_prefix(format!("{comment_prefix}{existing}"));
}

fn attach_comment_to_table_item(tbl: &mut Table, key: &str, comment_prefix: &str) -> bool {
    if matches!(tbl.get(key), Some(Item::Value(_))) {
        if let Some(mut k) = tbl.key_mut(key) {
            prepend_decor_prefix(k.leaf_decor_mut(), comment_prefix);
            return true;
        }
        return false;
    }
    match tbl.get_mut(key) {
        Some(Item::Table(sub_tbl)) => {
            if sub_tbl.is_implicit() {
                let first_sub = sub_tbl.iter().next().map(|(k, _)| k.to_string());
                if let Some(fk) = first_sub
                    && attach_comment_to_table_item(sub_tbl, &fk, comment_prefix)
                {
                    return true;
                }
            }
            prepend_decor_prefix(sub_tbl.decor_mut(), comment_prefix);
            true
        }
        Some(Item::ArrayOfTables(aot)) => {
            if let Some(first_t) = aot.iter_mut().next() {
                prepend_decor_prefix(first_t.decor_mut(), comment_prefix);
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

fn remove_key_preserving_comments(tbl: &mut Table, key: &str) -> (bool, Option<String>) {
    if !tbl.contains_key(key) {
        return (false, None);
    }
    let key_comment = extract_comment_prefix(
        tbl.key(key)
            .and_then(|k| k.leaf_decor().prefix())
            .and_then(|r| r.as_str()),
    );
    let item_table_comment = match tbl.get(key) {
        Some(Item::Table(sub)) => {
            extract_comment_prefix(sub.decor().prefix().and_then(|r| r.as_str()))
        }
        Some(Item::ArrayOfTables(aot)) => aot
            .iter()
            .next()
            .and_then(|t| extract_comment_prefix(t.decor().prefix().and_then(|r| r.as_str()))),
        _ => None,
    };
    let combined_comment = match (key_comment, item_table_comment) {
        (Some(a), Some(b)) => Some(format!("{a}{b}")),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    let ordered_keys: Vec<String> = tbl.iter().map(|(k, _)| k.to_string()).collect();
    let pos = ordered_keys.iter().position(|k| k == key);
    let next_keys: Vec<String> = pos
        .map(|i| ordered_keys[i + 1..].to_vec())
        .unwrap_or_default();

    tbl.remove(key);

    if let Some(comment) = combined_comment {
        for nk in next_keys {
            if attach_comment_to_table_item(tbl, &nk, &comment) {
                return (true, None);
            }
        }
        return (true, Some(comment));
    }
    (true, None)
}

fn remove_from_inline_table(inline: &mut InlineTable, segs: &[&str]) -> bool {
    let Some((&first, rest)) = segs.split_first() else {
        return false;
    };
    if rest.is_empty() {
        return inline.remove(first).is_some();
    }
    let Some(TomlValue::InlineTable(sub)) = inline.get_mut(first) else {
        return false;
    };
    let removed = remove_from_inline_table(sub, rest);
    if removed && sub.is_empty() {
        inline.remove(first);
    }
    removed
}

fn remove_toml_path(doc: &mut DocumentMut, segments: &[&str]) -> bool {
    fn rec(tbl: &mut Table, segs: &[&str]) -> (bool, Option<String>) {
        let Some((&first, rest)) = segs.split_first() else {
            return (false, None);
        };
        if rest.is_empty() {
            return remove_key_preserving_comments(tbl, first);
        }
        if let Some(Item::Value(TomlValue::InlineTable(inline))) = tbl.get_mut(first) {
            let removed = remove_from_inline_table(inline, rest);
            let now_empty = inline.is_empty();
            if removed && now_empty {
                let (_, orphan) = remove_key_preserving_comments(tbl, first);
                return (true, orphan);
            }
            return (removed, None);
        }
        let ordered_keys: Vec<String> = tbl.iter().map(|(k, _)| k.to_string()).collect();
        let pos = ordered_keys.iter().position(|k| k == first);
        let next_keys: Vec<String> = pos
            .map(|i| ordered_keys[i + 1..].to_vec())
            .unwrap_or_default();

        let (removed, mut child_orphan, should_drop_child) = {
            let Some(child) = tbl.get_mut(first).and_then(Item::as_table_mut) else {
                return (false, None);
            };
            let (removed, orphan) = rec(child, rest);
            let drop_child = removed
                && child.is_empty()
                && child
                    .decor()
                    .prefix()
                    .is_none_or(|r| r.as_str().is_none_or(|s| !s.contains('#')))
                && child
                    .decor()
                    .suffix()
                    .is_none_or(|r| r.as_str().is_none_or(|s| !s.contains('#')));
            (removed, orphan, drop_child)
        };
        if should_drop_child {
            let (_, parent_orphan) = remove_key_preserving_comments(tbl, first);
            child_orphan = match (parent_orphan, child_orphan) {
                (Some(a), Some(b)) => Some(format!("{a}{b}")),
                (a, b) => a.or(b),
            };
        }
        if let Some(comment) = child_orphan {
            for nk in next_keys {
                if attach_comment_to_table_item(tbl, &nk, &comment) {
                    return (removed, None);
                }
            }
            return (removed, Some(comment));
        }
        (removed, None)
    }

    let (removed, orphan_comment) = rec(doc.as_table_mut(), segments);
    if let Some(comment) = orphan_comment {
        let existing_trailing = doc.trailing().as_str().unwrap_or("").to_string();
        doc.set_trailing(format!("{existing_trailing}{comment}"));
    }
    removed
}

fn remove_indexed_table_entry(tbl: &mut Table, key: &str, index: usize) -> bool {
    if let Some(aot) = tbl.get_mut(key).and_then(Item::as_array_of_tables_mut) {
        if index < aot.len() {
            aot.remove(index);
            if aot.is_empty() {
                tbl.remove(key);
            }
            return true;
        }
        return false;
    }
    if let Some(Item::Value(TomlValue::Array(arr))) = tbl.get_mut(key) {
        if index < arr.len() {
            arr.remove(index);
            if arr.is_empty() {
                tbl.remove(key);
            }
            return true;
        }
        return false;
    }
    false
}

fn upgrade_inline_table_array_if_present(tbl: &mut Table, key: &str) {
    if matches!(tbl.get(key), Some(Item::Value(TomlValue::Array(_))))
        && let Some(Item::Value(TomlValue::Array(arr))) = tbl.remove(key)
    {
        let mut aot = ArrayOfTables::new();
        for elem in arr {
            if let TomlValue::InlineTable(inline) = elem {
                aot.push(inline.into_table());
            }
        }
        tbl.insert(key, Item::ArrayOfTables(aot));
    }
}

fn remove_array_of_tables_item_by_field(
    doc: &mut DocumentMut,
    table_path: &[&str],
    aot_key: &str,
    match_field: &str,
    match_value: &str,
) -> bool {
    let mut cur = doc.as_table_mut();
    for &seg in table_path {
        if matches!(cur.get(seg), Some(Item::Value(TomlValue::InlineTable(_))))
            && let Some(Item::Value(TomlValue::InlineTable(inline))) = cur.remove(seg)
        {
            cur.insert(seg, Item::Table(inline.into_table()));
        }
        let Some(next) = cur.get_mut(seg).and_then(Item::as_table_mut) else {
            return false;
        };
        cur = next;
    }
    upgrade_inline_table_array_if_present(cur, aot_key);
    let Some(aot) = cur.get_mut(aot_key).and_then(Item::as_array_of_tables_mut) else {
        return false;
    };
    let mut remove_idx = None;
    for (idx, t) in aot.iter().enumerate() {
        if t.get(match_field).and_then(Item::as_str) == Some(match_value) {
            remove_idx = Some(idx);
            break;
        }
    }
    if let Some(idx) = remove_idx {
        aot.remove(idx);
        if aot.is_empty() {
            let _ = remove_key_preserving_comments(cur, aot_key);
        }
        true
    } else {
        false
    }
}

fn remove_server_field(mcp_root: &mut Table, server_name: &str, field: &str) -> bool {
    upgrade_inline_table_array_if_present(mcp_root, "servers");
    let Some(aot) = mcp_root
        .get_mut("servers")
        .and_then(Item::as_array_of_tables_mut)
    else {
        return false;
    };
    let Some(srv) = aot
        .iter_mut()
        .find(|t| t.get("name").and_then(Item::as_str) == Some(server_name))
    else {
        return false;
    };
    let (removed, _) = remove_key_preserving_comments(srv, field);
    removed
}

fn remove_server_map_key(
    mcp_root: &mut Table,
    server_name: &str,
    map_field: &str,
    key: &str,
) -> bool {
    upgrade_inline_table_array_if_present(mcp_root, "servers");
    let Some(aot) = mcp_root
        .get_mut("servers")
        .and_then(Item::as_array_of_tables_mut)
    else {
        return false;
    };
    let Some(srv) = aot
        .iter_mut()
        .find(|t| t.get("name").and_then(Item::as_str) == Some(server_name))
    else {
        return false;
    };
    let mut map = extract_table_string_map(srv, map_field);
    let existed = map.remove(key).is_some();
    if existed {
        if map.is_empty() {
            let _ = remove_key_preserving_comments(srv, map_field);
        } else {
            set_table_value_preserving_decor(srv, map_field, btreemap_to_inline_table(&map));
        }
    }
    existed
}

fn item_has_named_server(item: &Item, server_name: &str, sub_field: Option<&str>) -> bool {
    if let Some(aot) = item.as_array_of_tables() {
        return aot.iter().any(|t| {
            t.get("name").and_then(Item::as_str) == Some(server_name)
                && sub_field.is_none_or(|f| t.contains_key(f))
        });
    }
    if let Some(arr) = item.as_array() {
        return arr.iter().any(|v| {
            v.as_inline_table().is_some_and(|t| {
                t.get("name").and_then(TomlValue::as_str) == Some(server_name)
                    && sub_field.is_none_or(|f| t.contains_key(f))
            })
        });
    }
    false
}

fn toml_doc_has_path(doc: &DocumentMut, segments: &[&str]) -> bool {
    if segments.first() == Some(&"servers") && segments.len() >= 2 {
        return doc
            .get("servers")
            .is_some_and(|item| item_has_named_server(item, segments[1], segments.get(2).copied()));
    }
    if segments.len() >= 3 && segments[0] == "mcp" && segments[1] == "servers" {
        return doc
            .get("mcp")
            .and_then(Item::as_table_like)
            .and_then(|t| t.get("servers"))
            .is_some_and(|item| item_has_named_server(item, segments[2], segments.get(3).copied()));
    }
    let mut cur: &dyn toml_edit::TableLike = doc.as_table();
    for (idx, &seg) in segments.iter().enumerate() {
        let Some(item) = cur.get(seg) else {
            return false;
        };
        if idx + 1 == segments.len() {
            return !item.is_none();
        }
        let Some(next) = item.as_table_like() else {
            return false;
        };
        cur = next;
    }
    false
}

fn read_optional_text(path: &Path) -> Result<(String, bool)> {
    match fs::read_to_string(path) {
        Ok(s) => Ok((s, true)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok((String::new(), false)),
        Err(e) => Err(e).with_context(|| format!("读取 {} 失败", path.display())),
    }
}

fn parse_toml_doc(raw: &str, path: &Path) -> Result<DocumentMut> {
    raw.parse::<DocumentMut>().map_err(|err| {
        let line = err.span().map_or(1, |s| {
            raw.as_bytes()[..s.start.min(raw.len())]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
                + 1
        });
        anyhow!("配置文件 {} 第 {line} 行 TOML 语法无效", path.display())
    })
}

fn parse_toml_with_sanitized_err<T: serde::de::DeserializeOwned>(
    raw: &str,
    path: &Path,
) -> Result<T> {
    toml::from_str(raw).map_err(|err| {
        let line = err.span().map_or(1, |s| {
            raw.as_bytes()[..s.start.min(raw.len())]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
                + 1
        });
        anyhow!("配置文件 {} 第 {line} 行设置无效", path.display())
    })
}

fn has_mode_0600(path: &Path) -> bool {
    fs::metadata(path)
        .is_ok_and(|m| m.permissions().mode() & 0o7777 == 0o600)
}

fn paths_to_strings(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

fn is_pure_env_interpolation(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.starts_with("${") && trimmed.ends_with('}') && !trimmed[2..trimmed.len() - 1].contains('$') {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("bearer ")
        .or_else(|| lower.strip_prefix("basic "))
    {
        let orig_rest = trimmed[trimmed.len() - rest.len()..].trim();
        return orig_rest.starts_with("${")
            && orig_rest.ends_with('}')
            && !orig_rest[2..orig_rest.len() - 1].contains('$');
    }
    false
}

fn is_sensitive_kv_entry(key: &str, value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() || is_pure_env_interpolation(trimmed) {
        return false;
    }
    if is_secret_env_key(key) {
        return true;
    }
    let lower_val = trimmed.to_ascii_lowercase();
    lower_val.starts_with("bearer ")
        || lower_val.starts_with("basic ")
        || lower_val.starts_with("sk-")
        || lower_val.starts_with("ghp_")
        || lower_val.starts_with("github_pat_")
        || lower_val.starts_with("xoxb-")
        || lower_val.starts_with("xoxp-")
        || lower_val.starts_with("tvly-")
        || trimmed.starts_with("AIza")
}

fn mask_kv_map(map: &BTreeMap<String, String>, reveal: bool) -> JsonValue {
    let mut obj = serde_json::Map::new();
    for (k, v) in map {
        if !reveal && is_sensitive_kv_entry(k, v) {
            obj.insert(k.clone(), JsonValue::String(MASKED_SECRET.to_string()));
        } else {
            obj.insert(k.clone(), JsonValue::String(v.clone()));
        }
    }
    JsonValue::Object(obj)
}

fn mask_json_kv_object(val: &JsonValue) -> JsonValue {
    let Some(obj) = val.as_object() else {
        return val.clone();
    };
    let mut masked = serde_json::Map::new();
    for (k, v) in obj {
        if let Some(s) = v.as_str()
            && is_sensitive_kv_entry(k, s)
        {
            masked.insert(k.clone(), JsonValue::String(MASKED_SECRET.to_string()));
        } else {
            masked.insert(k.clone(), v.clone());
        }
    }
    JsonValue::Object(masked)
}

fn mask_json_value(val: JsonValue, secret: bool, reveal: bool) -> JsonValue {
    if !secret || reveal {
        return val;
    }
    match val {
        JsonValue::Null => JsonValue::Null,
        JsonValue::String(s) if s.is_empty() => JsonValue::String(String::new()),
        _ => JsonValue::String(MASKED_SECRET.to_string()),
    }
}

fn format_json_inline(val: &JsonValue) -> String {
    match val {
        JsonValue::Null => "(未设置)".into(),
        JsonValue::String(s) => format!("{s:?}"),
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".into()),
    }
}

fn format_json_for_diff_key(key: &str, val: &JsonValue, secret: bool) -> String {
    if secret {
        return match val {
            JsonValue::Null => "(未设置)".into(),
            JsonValue::String(s) if s.is_empty() => "\"\"".into(),
            _ => MASKED_SECRET.into(),
        };
    }
    if key.starts_with("mcp.servers.") && (key.ends_with(".headers") || key.ends_with(".env")) {
        return format_json_inline(&mask_json_kv_object(val));
    }
    format_json_inline(val)
}
