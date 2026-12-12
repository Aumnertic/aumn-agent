use anyhow::Result;
use jiff::tz::TimeZone;

use crate::subagents::providers::{ProviderKind, classify_provider};

use super::AgentConfig;
use super::manager::{ConfigWorkspace, DiffKind, parse_i64_list, parse_string_list};
use super::secrets_env::MASKED_SECRET;
use super::term::{
    KeyEvent, LineBuffer, TermBackend, display_width, sanitize_single_line, strip_ansi,
    truncate_to_width,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardOutcome {
    Saved,
    Cancelled,
}

#[derive(Debug, Clone)]
struct WizardDraft {
    quick: bool,
    hub_enabled: bool,
    cal_enabled: bool,
    coder_enabled: bool,
    main_base_url: String,
    timezone: String,
    owner_name: String,
    mention_keywords: String,

    main_provider: String,
    main_model: String,
    main_api_key: Option<String>,

    fallback_enabled: bool,
    fallback_provider: String,
    fallback_model: String,
    fallback_api_key: Option<String>,

    advisor_enabled: bool,
    advisor_provider: String,
    advisor_model: String,
    advisor_api_key: Option<String>,

    telegram_enabled: bool,
    telegram_bot_token: Option<String>,
    telegram_default_chat_id: String,
    telegram_allowed_user_ids: String,

    onebot_enabled: bool,
    onebot_ws_url: String,
    onebot_access_token: Option<String>,

    hub_http_base_url: String,
    hub_token: Option<String>,
    cal_http_base_url: String,
    cal_token: Option<String>,
    tavily_enabled: bool,
    tavily_api_key: Option<String>,
    browser_enabled: bool,
    ego_browser_bin: String,
}

impl WizardDraft {
    fn from_workspace(ws: &ConfigWorkspace) -> Self {
        let cfg = ws
            .effective_config()
            .unwrap_or_else(|_| AgentConfig::default());
        let (raw_cfg, _) = ws
            .raw_configs()
            .unwrap_or_else(|_| (AgentConfig::default(), Default::default()));

        let fb_route = raw_cfg
            .models
            .main_fallback
            .clone()
            .or_else(|| cfg.models.main_fallback.clone());
        let adv_route = raw_cfg
            .models
            .advisor
            .clone()
            .or_else(|| cfg.models.advisor.clone());

        Self {
            quick: !raw_cfg.hub.enabled
                && !raw_cfg.cal.enabled
                && !raw_cfg.models.acp_coder.enabled
                && raw_cfg.channels.telegram.enabled,
            hub_enabled: raw_cfg.hub.enabled,
            cal_enabled: raw_cfg.cal.enabled,
            coder_enabled: raw_cfg.models.acp_coder.enabled,
            main_base_url: raw_cfg.models.main.api_base_url.clone(),
            timezone: raw_cfg.timezone.clone(),
            owner_name: raw_cfg.identity.owner_name.clone(),
            mention_keywords: format_string_list_lossless(&raw_cfg.identity.mention_keywords),

            main_provider: normalize_provider_choice(&raw_cfg.models.main.provider, "gemini"),
            main_model: raw_cfg.models.main.model.clone(),
            main_api_key: None,

            fallback_enabled: raw_cfg
                .models
                .main_fallback
                .as_ref()
                .is_some_and(|r| classify_provider(&r.provider) != ProviderKind::Disabled),
            fallback_provider: fb_route
                .as_ref()
                .map(|r| normalize_provider_choice(&r.provider, "deepseek"))
                .unwrap_or_else(|| "deepseek".into()),
            fallback_model: fb_route
                .as_ref()
                .map(|r| r.model.clone())
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "deepseek-chat".into()),
            fallback_api_key: None,

            advisor_enabled: raw_cfg
                .models
                .advisor
                .as_ref()
                .is_some_and(|r| classify_provider(&r.provider) != ProviderKind::Disabled),
            advisor_provider: adv_route
                .as_ref()
                .map(|r| normalize_provider_choice(&r.provider, "codex_oauth"))
                .unwrap_or_else(|| "codex_oauth".into()),
            advisor_model: adv_route
                .as_ref()
                .map(|r| r.model.clone())
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "gpt-6.2-astra".into()),
            advisor_api_key: None,

            telegram_enabled: raw_cfg.channels.telegram.enabled,
            telegram_bot_token: None,
            telegram_default_chat_id: raw_cfg.channels.telegram.default_chat_id.clone(),
            telegram_allowed_user_ids: raw_cfg
                .channels
                .telegram
                .allowed_user_ids
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(", "),

            onebot_enabled: raw_cfg.channels.onebot.enabled,
            onebot_ws_url: raw_cfg.channels.onebot.ws_url.clone(),
            onebot_access_token: None,

            hub_http_base_url: raw_cfg.hub.http_base_url.clone(),
            hub_token: None,
            cal_http_base_url: raw_cfg.cal.http_base_url.clone(),
            cal_token: None,
            tavily_enabled: raw_cfg.tavily.enabled,
            tavily_api_key: None,
            browser_enabled: raw_cfg.browser.enabled,
            ego_browser_bin: raw_cfg.browser.ego_browser_bin.clone(),
        }
    }

    fn apply_to(&self, ws: &mut ConfigWorkspace) -> Result<()> {
        let (prior_raw, _) = ws
            .raw_configs()
            .unwrap_or_else(|_| (AgentConfig::default(), Default::default()));

        ws.set_key("timezone", &self.timezone)?;
        ws.set_key("identity.owner_name", &self.owner_name)?;
        if !self.quick {
            ws.set_key("identity.mention_keywords", &self.mention_keywords)?;
        }

        let changed_provider = classify_provider(&prior_raw.models.main.provider)
            != classify_provider(&self.main_provider);
        if changed_provider && !ws.is_profile_mode() {
            // An explicit config has one inline key slot for all providers.
            ws.unset_key("models.main.api_key")?;
        }
        ws.set_key("models.main.provider", &self.main_provider)?;
        ws.set_key("models.main.model", &self.main_model)?;
        let current_base = prior_raw.models.main.api_base_url.trim();
        let suggested_base = default_base_url_for_provider(&self.main_provider);
        let stale_stock_base = (self.main_provider != "gemini"
            && current_base == "https://generativelanguage.googleapis.com")
            || (self.main_provider != "deepseek" && current_base == "https://api.deepseek.com")
            || ((self.main_provider == "gemini" || self.main_provider == "deepseek")
                && current_base.is_empty());
        if self.main_provider == "openai" {
            ws.set_key("models.main.api_base_url", &self.main_base_url)?;
        } else if stale_stock_base || changed_provider {
            ws.set_key("models.main.api_base_url", suggested_base)?;
        }
        if let Some(key) = &self.main_api_key
            && !key.is_empty()
        {
            let target_key = if ws.is_profile_mode() {
                main_provider_env_key(&self.main_provider).unwrap_or("models.main.api_key")
            } else {
                "models.main.api_key"
            };
            ws.set_key(target_key, key)?;
        }

        if self.quick || self.telegram_enabled {
            ws.set_key("channels.telegram.enabled", "true")?;
            if let Some(tok) = &self.telegram_bot_token {
                ws.set_key("channels.telegram.bot_token", tok)?;
            }
        } else {
            ws.set_key("channels.telegram.enabled", "false")?;
        }
        if self.quick {
            return Ok(());
        }

        if self.telegram_enabled {
            ws.set_key(
                "channels.telegram.default_chat_id",
                &self.telegram_default_chat_id,
            )?;
            ws.set_key(
                "channels.telegram.allowed_user_ids",
                &self.telegram_allowed_user_ids,
            )?;
        }

        if self.fallback_enabled {
            ws.set_key("models.main_fallback.provider", &self.fallback_provider)?;
            ws.set_key("models.main_fallback.model", &self.fallback_model)?;
            if let Some(key) = &self.fallback_api_key
                && !key.is_empty()
            {
                ws.set_key("models.main_fallback.api_key", key)?;
            }
        } else if prior_raw
            .models
            .main_fallback
            .as_ref()
            .is_none_or(|r| classify_provider(&r.provider) != ProviderKind::Disabled)
        {
            let _ = ws.unset_key("models.main_fallback");
        }

        if self.advisor_enabled {
            ws.set_key("models.advisor.provider", &self.advisor_provider)?;
            ws.set_key("models.advisor.model", &self.advisor_model)?;
            if let Some(key) = &self.advisor_api_key
                && !key.is_empty()
            {
                ws.set_key("models.advisor.api_key", key)?;
            }
        } else if prior_raw
            .models
            .advisor
            .as_ref()
            .is_none_or(|r| classify_provider(&r.provider) != ProviderKind::Disabled)
        {
            let _ = ws.unset_key("models.advisor");
        }

        ws.set_key(
            "channels.onebot.enabled",
            if self.onebot_enabled { "true" } else { "false" },
        )?;
        if self.onebot_enabled {
            ws.set_key("channels.onebot.ws_url", &self.onebot_ws_url)?;
            if let Some(tok) = &self.onebot_access_token
                && !tok.is_empty()
            {
                ws.set_key("channels.onebot.access_token", tok)?;
            }
        }

        ws.set_key("models.acp_coder.enabled", &self.coder_enabled.to_string())?;
        ws.set_key("hub.enabled", &self.hub_enabled.to_string())?;
        ws.set_key("cal.enabled", &self.cal_enabled.to_string())?;
        if self.hub_enabled {
            ws.set_key("hub.http_base_url", &self.hub_http_base_url)?;
            if let Some(tok) = &self.hub_token
                && !tok.is_empty()
            {
                ws.set_key("hub.token", tok)?;
            }
        }
        if self.cal_enabled {
            ws.set_key("cal.http_base_url", &self.cal_http_base_url)?;
            if let Some(tok) = &self.cal_token
                && !tok.is_empty()
            {
                ws.set_key("cal.token", tok)?;
            }
        }
        ws.set_key(
            "tavily.enabled",
            if self.tavily_enabled { "true" } else { "false" },
        )?;
        if self.tavily_enabled
            && let Some(key) = &self.tavily_api_key
            && !key.is_empty()
        {
            ws.set_key("tavily.api_key", key)?;
        }

        ws.set_key(
            "browser.enabled",
            if self.browser_enabled { "true" } else { "false" },
        )?;
        if self.browser_enabled {
            ws.set_key("browser.ego_browser_bin", &self.ego_browser_bin)?;
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptId {
    SetupMode,
    HubEnable,
    CalEnable,
    CoderEnable,
    MainBaseUrl,
    Timezone,
    OwnerName,
    MentionKeywords,
    MainProvider,
    MainModel,
    MainCredential,
    FallbackEnable,
    FallbackProvider,
    FallbackModel,
    FallbackCredential,
    AdvisorEnable,
    AdvisorProvider,
    AdvisorModel,
    AdvisorCredential,
    TelegramEnable,
    TelegramToken,
    TelegramChatId,
    TelegramAllowedUsers,
    OneBotEnable,
    OneBotWsUrl,
    OneBotToken,
    HubUrl,
    HubToken,
    CalUrl,
    CalToken,
    TavilyEnable,
    TavilyKey,
    BrowserEnable,
    BrowserBin,
    PreviewAndSave,
}

impl WizardDraft {
    fn active_prompts(&self) -> Vec<PromptId> {
        use PromptId::*;
        let mut list = vec![SetupMode, Timezone, OwnerName];
        if !self.quick {
            list.push(MentionKeywords);
        }
        list.extend([MainProvider, MainModel]);
        if self.main_provider == "openai" {
            list.push(MainBaseUrl);
        }
        list.push(MainCredential);
        if self.quick {
            list.extend([TelegramToken, PreviewAndSave]);
            return list;
        }
        list.push(FallbackEnable);
        if self.fallback_enabled {
            list.push(PromptId::FallbackProvider);
            list.push(PromptId::FallbackModel);
            if classify_provider(&self.fallback_provider) != ProviderKind::CodexOAuth {
                list.push(PromptId::FallbackCredential);
            }
        }
        list.push(PromptId::AdvisorEnable);
        if self.advisor_enabled {
            list.push(PromptId::AdvisorProvider);
            list.push(PromptId::AdvisorModel);
            list.push(PromptId::AdvisorCredential);
        }
        list.push(PromptId::TelegramEnable);
        if self.telegram_enabled {
            list.push(PromptId::TelegramToken);
            list.push(PromptId::TelegramChatId);
            list.push(PromptId::TelegramAllowedUsers);
        }
        list.push(PromptId::OneBotEnable);
        if self.onebot_enabled {
            list.push(PromptId::OneBotWsUrl);
            list.push(PromptId::OneBotToken);
        }
        list.push(HubEnable);
        if self.hub_enabled {
            list.extend([HubUrl, HubToken]);
        }
        list.push(CalEnable);
        if self.cal_enabled {
            list.extend([CalUrl, CalToken]);
        }
        list.push(CoderEnable);
        list.push(PromptId::TavilyEnable);
        if self.tavily_enabled {
            list.push(PromptId::TavilyKey);
        }
        list.push(PromptId::BrowserEnable);
        if self.browser_enabled {
            list.push(PromptId::BrowserBin);
        }
        list.push(PromptId::PreviewAndSave);
        list
    }
}

enum StepAction {
    Next,
    Back,
    Cancel,
    Saved,
}

enum PromptResult<T> {
    Next(T),
    Back,
    Cancel,
}

impl<T> PromptResult<T> {
    fn apply(self, mut f: impl FnMut(T)) -> StepAction {
        match self {
            Self::Next(v) => {
                f(v);
                StepAction::Next
            }
            Self::Back => StepAction::Back,
            Self::Cancel => StepAction::Cancel,
        }
    }
}

/// Walk the selected setup path without committing changes before confirmation.
pub fn run_wizard(ws: &mut ConfigWorkspace, term: &mut dyn TermBackend) -> Result<WizardOutcome> {
    let mut draft = WizardDraft::from_workspace(ws);
    let mut cursor_idx: usize = 0;

    loop {
        let prompts = draft.active_prompts();
        if cursor_idx >= prompts.len() {
            cursor_idx = prompts.len() - 1;
        }
        let prompt_id = prompts[cursor_idx];
        let action = match prompt_id {
            PromptId::PreviewAndSave => run_preview_step(ws, &draft, term)?,
            other => run_single_prompt(ws, &mut draft, other, term)?,
        };
        match action {
            StepAction::Next => {
                let updated_prompts = draft.active_prompts();
                if let Some(pos) = updated_prompts.iter().position(|&p| p == prompt_id) {
                    cursor_idx = (pos + 1).min(updated_prompts.len() - 1);
                } else {
                    cursor_idx += 1;
                }
            }
            StepAction::Back => {
                if cursor_idx == 0 {
                    return Ok(WizardOutcome::Cancelled);
                }
                cursor_idx -= 1;
            }
            StepAction::Cancel => return Ok(WizardOutcome::Cancelled),
            StepAction::Saved => return Ok(WizardOutcome::Saved),
        }
    }
}

fn step_banner_for(p: PromptId) -> (usize, &'static str) {
    match p {
        PromptId::SetupMode => (1, "选择配置方式"),
        PromptId::Timezone | PromptId::OwnerName | PromptId::MentionKeywords => (1, "基础与身份"),
        PromptId::MainBaseUrl
        | PromptId::MainProvider
        | PromptId::MainModel
        | PromptId::MainCredential => (2, "主模型与凭据"),
        PromptId::FallbackEnable
        | PromptId::FallbackProvider
        | PromptId::FallbackModel
        | PromptId::FallbackCredential
        | PromptId::AdvisorEnable
        | PromptId::AdvisorProvider
        | PromptId::AdvisorModel
        | PromptId::AdvisorCredential => (3, "备用与顾问模型"),
        PromptId::TelegramEnable
        | PromptId::TelegramToken
        | PromptId::TelegramChatId
        | PromptId::TelegramAllowedUsers
        | PromptId::OneBotEnable
        | PromptId::OneBotWsUrl
        | PromptId::OneBotToken => (4, "消息通道"),
        PromptId::HubEnable
        | PromptId::CalEnable
        | PromptId::CoderEnable
        | PromptId::HubUrl
        | PromptId::HubToken
        | PromptId::CalUrl
        | PromptId::CalToken
        | PromptId::TavilyEnable
        | PromptId::TavilyKey
        | PromptId::BrowserEnable
        | PromptId::BrowserBin => (5, "外部服务与增强工具"),
        PromptId::PreviewAndSave => (6, "脱敏变更预览与保存"),
    }
}

fn run_single_prompt(
    ws: &ConfigWorkspace,
    draft: &mut WizardDraft,
    prompt_id: PromptId,
    term: &mut dyn TermBackend,
) -> Result<StepAction> {
    let (mut step_no, step_name) = step_banner_for(prompt_id);
    if draft.quick && step_no == 4 {
        step_no = 3;
    }

    Ok(match prompt_id {
        PromptId::SetupMode => prompt_choice(
            term,
            step_no,
            step_name,
            "你想配置哪些功能？",
            "快捷设置保留其他服务的当前状态。可随时在配置中心单独开关。",
            &[
                ("quick", "快捷设置 · 主模型 + Telegram 私聊"),
                ("full", "逐项设置 · 所有通道、服务和编码工具"),
            ],
            if draft.quick { "quick" } else { "full" },
        )?
        .apply(|choice| {
            draft.quick = choice == "quick";
        }),
        PromptId::HubEnable => prompt_bool(
            term,
            step_no,
            step_name,
            "启用 aumn-hub 收件箱与巡检？",
            "需要运行 aumn-hub。关闭后不访问收件箱，也不轮询 Hub Hook。",
            draft.hub_enabled,
        )?
        .apply(|v| draft.hub_enabled = v),
        PromptId::CalEnable => prompt_bool(
            term,
            step_no,
            step_name,
            "启用 aumn-cal 日历和待办？",
            "需要运行 aumn-cal。内置定时任务可独立使用。",
            draft.cal_enabled,
        )?
        .apply(|v| draft.cal_enabled = v),
        PromptId::CoderEnable => prompt_bool(
            term,
            step_no,
            step_name,
            "启用编码子代理？",
            "需另装并登录 Codex 或 Agy。普通后台任务无需这些工具。",
            draft.coder_enabled,
        )?
        .apply(|v| draft.coder_enabled = v),
        PromptId::MainBaseUrl => prompt_text(
            term,
            step_no,
            step_name,
            "OpenAI 兼容接口地址 (models.main.api_base_url)",
            "留空使用默认端点，或填写服务商的 API 根地址，例如 http://127.0.0.1:8080/v1",
            &draft.main_base_url,
            false,
            None,
            |val| {
                if val.trim().is_empty() {
                    Ok(String::new())
                } else {
                    validate_wizard_service_url("models.main.api_base_url", val)
                }
            },
        )?
        .apply(|v| draft.main_base_url = v),
        PromptId::Timezone => prompt_text(
            term,
            step_no,
            step_name,
            "IANA 时区 (timezone)",
            "用于简报排期、静默时段与定时任务（示例: Asia/Shanghai, UTC, America/New_York）",
            &draft.timezone,
            false,
            None,
            |val| {
                let trimmed = val.trim();
                TimeZone::get(trimmed)
                    .map_err(|_| format!("无效的 IANA 时区 `{trimmed}`，请重新输入"))?;
                Ok(trimmed.to_string())
            },
        )?
        .apply(|v| draft.timezone = v),

        PromptId::OwnerName => prompt_text(
            term,
            step_no,
            step_name,
            "主人称呼 (identity.owner_name)",
            "助手在简报与收件箱分诊中识别您的身份名称",
            &draft.owner_name,
            false,
            None,
            |val| {
                let t = val.trim();
                if t.is_empty() {
                    Err("主人称呼不能为空".into())
                } else {
                    Ok(t.to_string())
                }
            },
        )?
        .apply(|v| draft.owner_name = v),

        PromptId::MentionKeywords => prompt_text(
            term,
            step_no,
            step_name,
            "提及唤醒关键词 (identity.mention_keywords)",
            "使用英文逗号分隔多个关键词（支持中文）或输入 JSON 数组",
            &draft.mention_keywords,
            false,
            None,
            |val| {
                let parsed = parse_string_list(val).map_err(|e| e.to_string())?;
                Ok(format_string_list_lossless(&parsed))
            },
        )?
        .apply(|v| draft.mention_keywords = v),

        PromptId::MainProvider => {
            let options = [
                ("gemini", "Google AI Studio Gemini（推荐低延迟主力交互）"),
                ("codex_oauth", "ChatGPT / Codex 订阅 OAuth（免 API Key）"),
                ("deepseek", "DeepSeek 官方接口"),
                ("openai", "OpenAI 或兼容接口"),
            ];
            let prev = draft.main_provider.clone();
            prompt_choice(
                term,
                step_no,
                step_name,
                "主模型服务商 (models.main.provider)",
                "选择前台对话主 Agent 所使用的模型服务商",
                &options,
                &draft.main_provider,
            )?
            .apply(|chosen| {
                if chosen != prev {
                    draft.main_model = default_model_for_provider(&chosen, false).to_string();
                    draft.main_api_key = None;
                    draft.main_base_url = default_base_url_for_provider(&chosen).into();
                }
                draft.main_provider = chosen;
            })
        }

        PromptId::MainModel => prompt_text(
            term,
            step_no,
            step_name,
            "主模型名称 (models.main.model)",
            "例如 gemini-3.8-flash、gpt-6.2-sol、deepseek-chat",
            &draft.main_model,
            false,
            None,
            |val| {
                let t = val.trim();
                if t.is_empty() {
                    Err("模型名称不能为空".into())
                } else {
                    Ok(t.to_string())
                }
            },
        )?
        .apply(|v| draft.main_model = v),

        PromptId::MainCredential => {
            if classify_provider(&draft.main_provider) == ProviderKind::CodexOAuth {
                let (ready, auth_path) = ws.is_codex_oauth_configured();
                let status = if ready {
                    format!("✓ 已检测到可用的 Codex OAuth 凭据（{}）", auth_path.display())
                } else {
                    format!(
                        "⚠ 尚未检测到 Codex OAuth 凭据（{}）。保存配置后请运行 `aumn-agent auth login` 完成授权。",
                        auth_path.display()
                    )
                };
                prompt_info(
                    term,
                    step_no,
                    step_name,
                    "Codex OAuth 凭据状态检查",
                    &status,
                )?
            } else {
                let env_key = main_provider_env_key(&draft.main_provider).unwrap_or("API_KEY");
                let already = has_secret_configured(
                    ws,
                    env_key,
                    Some("models.main.api_key"),
                    draft.main_api_key.as_deref(),
                );
                prompt_secret(
                    term,
                    step_no,
                    step_name,
                    &format!("主模型密钥 ({env_key})"),
                    already,
                )?
                .apply(|opt| {
                    if let Some(v) = opt {
                        draft.main_api_key = Some(v);
                    }
                })
            }
        }

        PromptId::FallbackEnable => prompt_bool(
            term,
            step_no,
            step_name,
            "是否配置主模型备用路由 (models.main_fallback)?",
            "当主模型接口限流或故障时自动降级切换",
            draft.fallback_enabled,
        )?
        .apply(|b| draft.fallback_enabled = b),

        PromptId::FallbackProvider => {
            let options = [
                ("deepseek", "DeepSeek（推荐高可用备用模型）"),
                ("gemini", "Google AI Studio Gemini"),
                ("openai", "OpenAI 或兼容接口"),
                ("codex_oauth", "ChatGPT / Codex 订阅 OAuth"),
            ];
            let prev = draft.fallback_provider.clone();
            prompt_choice(
                term,
                step_no,
                step_name,
                "备用模型服务商 (models.main_fallback.provider)",
                "选择主模型不可用时的备用服务商",
                &options,
                &draft.fallback_provider,
            )?
            .apply(|chosen| {
                if chosen != prev {
                    draft.fallback_api_key = None;
                    draft.fallback_model = default_model_for_provider(&chosen, false).to_string();
                }
                draft.fallback_provider = chosen;
            })
        }

        PromptId::FallbackModel => prompt_text(
            term,
            step_no,
            step_name,
            "备用模型名称 (models.main_fallback.model)",
            "例如 deepseek-chat、gemini-3.8-flash",
            &draft.fallback_model,
            false,
            None,
            |val| {
                let t = val.trim();
                if t.is_empty() {
                    Err("备用模型名称不能为空".into())
                } else {
                    Ok(t.to_string())
                }
            },
        )?
        .apply(|v| draft.fallback_model = v),

        PromptId::FallbackCredential => {
            let already = has_secret_configured(
                ws,
                "AUMN_MAIN_FALLBACK_API_KEY",
                Some("models.main_fallback.api_key"),
                draft.fallback_api_key.as_deref(),
            ) || (draft.fallback_provider == "deepseek"
                && has_secret_configured(ws, "DEEPSEEK_API_KEY", None, None));
            prompt_secret(
                term,
                step_no,
                step_name,
                "备用模型密钥 (AUMN_MAIN_FALLBACK_API_KEY)",
                already,
            )?
            .apply(|opt| {
                if let Some(v) = opt {
                    draft.fallback_api_key = Some(v);
                }
            })
        }

        PromptId::AdvisorEnable => prompt_bool(
            term,
            step_no,
            step_name,
            "是否显式启用顾问模型 (models.advisor / ask_advisor)?",
            "供主 Agent 在复杂推理、架构审查或方案权衡时调用高阶模型",
            draft.advisor_enabled,
        )?
        .apply(|b| draft.advisor_enabled = b),

        PromptId::AdvisorProvider => {
            let options = [
                ("codex_oauth", "ChatGPT / Codex 订阅 OAuth（推荐 gpt-6.2-astra）"),
                ("gemini", "Google AI Studio Gemini（gemini-3.8-pro）"),
                ("deepseek", "DeepSeek Reasoner"),
                ("openai", "OpenAI 或兼容接口"),
            ];
            let prev = draft.advisor_provider.clone();
            prompt_choice(
                term,
                step_no,
                step_name,
                "顾问模型服务商 (models.advisor.provider)",
                "选择 ask_advisor 工具所使用的推理模型服务商",
                &options,
                &draft.advisor_provider,
            )?
            .apply(|chosen| {
                if chosen != prev {
                    draft.advisor_api_key = None;
                    draft.advisor_model = default_model_for_provider(&chosen, true).to_string();
                }
                draft.advisor_provider = chosen;
            })
        }

        PromptId::AdvisorModel => prompt_text(
            term,
            step_no,
            step_name,
            "顾问模型名称 (models.advisor.model)",
            "例如 gpt-6.2-astra、gemini-3.8-pro、deepseek-reasoner",
            &draft.advisor_model,
            false,
            None,
            |val| {
                let t = val.trim();
                if t.is_empty() {
                    Err("顾问模型名称不能为空".into())
                } else {
                    Ok(t.to_string())
                }
            },
        )?
        .apply(|v| draft.advisor_model = v),

        PromptId::AdvisorCredential => {
            if classify_provider(&draft.advisor_provider) == ProviderKind::CodexOAuth {
                let (ready, auth_path) = ws.is_codex_oauth_configured();
                let status = if ready {
                    format!("✓ 已检测到可用的 Codex OAuth 凭据（{}）", auth_path.display())
                } else {
                    format!(
                        "⚠ 尚未检测到 Codex OAuth 凭据（{}）。保存后请运行 `aumn-agent auth login`。",
                        auth_path.display()
                    )
                };
                prompt_info(term, step_no, step_name, "顾问模型 Codex OAuth 检查", &status)?
            } else {
                let already = has_secret_configured(
                    ws,
                    "AUMN_ADVISOR_API_KEY",
                    Some("models.advisor.api_key"),
                    draft.advisor_api_key.as_deref(),
                );
                prompt_secret(
                    term,
                    step_no,
                    step_name,
                    "顾问模型专用密钥 (AUMN_ADVISOR_API_KEY)",
                    already,
                )?
                .apply(|opt| {
                    if let Some(v) = opt {
                        draft.advisor_api_key = Some(v);
                    }
                })
            }
        }

        PromptId::TelegramEnable => prompt_bool(
            term,
            step_no,
            step_name,
            "是否启用 Telegram 消息通道 (channels.telegram.enabled)?",
            "用于接收您的日常指令、推送晨晚简报与日程审批卡片",
            draft.telegram_enabled,
        )?
        .apply(|b| draft.telegram_enabled = b),

        PromptId::TelegramToken => {
            let already = has_secret_configured(
                ws,
                "TELEGRAM_BOT_TOKEN",
                Some("channels.telegram.bot_token"),
                draft.telegram_bot_token.as_deref(),
            );
            prompt_secret(
                term,
                step_no,
                step_name,
                "Telegram Bot Token (TELEGRAM_BOT_TOKEN)",
                already,
            )?
            .apply(|opt| {
                if let Some(v) = opt {
                    draft.telegram_bot_token = Some(v);
                }
            })
        }

        PromptId::TelegramChatId => prompt_text(
            term,
            step_no,
            step_name,
            "Telegram 默认推送 Chat ID (channels.telegram.default_chat_id)",
            "主动通知和晨晚简报默认投递的会话 ID（可留空稍后通过私聊配对）",
            &draft.telegram_default_chat_id,
            false,
            None,
            |val| Ok(val.trim().to_string()),
        )?
        .apply(|v| draft.telegram_default_chat_id = v),

        PromptId::TelegramAllowedUsers => prompt_text(
            term,
            step_no,
            step_name,
            "Telegram 白名单用户 ID (channels.telegram.allowed_user_ids)",
            "逗号分隔的数字 User ID（可留空，启动后发 /pair 用 `aumn-agent telegram pair` 配对）",
            &draft.telegram_allowed_user_ids,
            false,
            None,
            |val| {
                let ids = parse_i64_list("channels.telegram.allowed_user_ids", val)
                    .map_err(|e| e.to_string())?;
                Ok(ids
                    .iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>()
                    .join(", "))
            },
        )?
        .apply(|v| draft.telegram_allowed_user_ids = v),

        PromptId::OneBotEnable => prompt_bool(
            term,
            step_no,
            step_name,
            "是否启用 OneBot v11 通道 (channels.onebot.enabled)?",
            "可选 QQ / 微信桥接通道（NapCat / Lagrange）",
            draft.onebot_enabled,
        )?
        .apply(|b| draft.onebot_enabled = b),

        PromptId::OneBotWsUrl => prompt_text(
            term,
            step_no,
            step_name,
            "OneBot WebSocket 地址 (channels.onebot.ws_url)",
            "例如 ws://127.0.0.1:3001",
            &draft.onebot_ws_url,
            false,
            None,
            |val| {
                let t = val.trim();
                if t.is_empty() {
                    Err("OneBot ws_url 不能为空".into())
                } else {
                    Ok(t.to_string())
                }
            },
        )?
        .apply(|v| draft.onebot_ws_url = v),

        PromptId::OneBotToken => {
            let already = has_secret_configured(
                ws,
                "ONEBOT_ACCESS_TOKEN",
                Some("channels.onebot.access_token"),
                draft.onebot_access_token.as_deref(),
            );
            prompt_secret(
                term,
                step_no,
                step_name,
                "OneBot Access Token (ONEBOT_ACCESS_TOKEN)",
                already,
            )?
            .apply(|opt| {
                if let Some(v) = opt {
                    draft.onebot_access_token = Some(v);
                }
            })
        }

        PromptId::HubUrl => prompt_text(
            term,
            step_no,
            step_name,
            "aumn-hub 收件箱 HTTP 地址 (hub.http_base_url)",
            "UDS 不可用时的本地回环 HTTP (127.0.0.1 / localhost) 或远程 HTTPS 端点",
            &draft.hub_http_base_url,
            false,
            None,
            |val| validate_wizard_service_url("hub.http_base_url", val),
        )?
        .apply(|v| draft.hub_http_base_url = v),

        PromptId::HubToken => {
            let already = has_secret_configured(
                ws,
                "AUMN_HUB_TOKEN",
                Some("hub.token"),
                draft.hub_token.as_deref(),
            );
            prompt_secret(
                term,
                step_no,
                step_name,
                "aumn-hub 访问凭据 (AUMN_HUB_TOKEN)",
                already,
            )?
            .apply(|opt| {
                if let Some(v) = opt {
                    draft.hub_token = Some(v);
                }
            })
        }

        PromptId::CalUrl => prompt_text(
            term,
            step_no,
            step_name,
            "aumn-cal 日历服务 HTTP 地址 (cal.http_base_url)",
            "UDS 不可用时的本地回环 HTTP (127.0.0.1 / localhost) 或远程 HTTPS 端点",
            &draft.cal_http_base_url,
            false,
            None,
            |val| validate_wizard_service_url("cal.http_base_url", val),
        )?
        .apply(|v| draft.cal_http_base_url = v),

        PromptId::CalToken => {
            let already = has_secret_configured(
                ws,
                "AUMN_CAL_AGENT_TOKEN",
                Some("cal.token"),
                draft.cal_token.as_deref(),
            );
            prompt_secret(
                term,
                step_no,
                step_name,
                "aumn-cal Agent Token (AUMN_CAL_AGENT_TOKEN)",
                already,
            )?
            .apply(|opt| {
                if let Some(v) = opt {
                    draft.cal_token = Some(v);
                }
            })
        }

        PromptId::TavilyEnable => prompt_bool(
            term,
            step_no,
            step_name,
            "是否启用 Tavily 联网搜索工具 (tavily.enabled)?",
            "供主 Agent 与长期跟进研究任务检索实时公开网页信息",
            draft.tavily_enabled,
        )?
        .apply(|b| draft.tavily_enabled = b),

        PromptId::TavilyKey => {
            let already = has_secret_configured(
                ws,
                "TAVILY_API_KEY",
                Some("tavily.api_key"),
                draft.tavily_api_key.as_deref(),
            );
            prompt_secret(
                term,
                step_no,
                step_name,
                "Tavily API Key (TAVILY_API_KEY)",
                already,
            )?
            .apply(|opt| {
                if let Some(v) = opt {
                    draft.tavily_api_key = Some(v);
                }
            })
        }

        PromptId::BrowserEnable => prompt_bool(
            term,
            step_no,
            step_name,
            "是否启用 ego-browser 浏览器自动化工具 (browser.enabled)?",
            "供助手操作本地已登录浏览器执行网页交互与信息提取",
            draft.browser_enabled,
        )?
        .apply(|b| draft.browser_enabled = b),

        PromptId::BrowserBin => prompt_text(
            term,
            step_no,
            step_name,
            "ego-browser 可执行命令路径 (browser.ego_browser_bin)",
            "默认 ego-browser（从 PATH 查找）或填写绝对路径",
            &draft.ego_browser_bin,
            false,
            None,
            |val| {
                let t = val.trim();
                if t.is_empty() {
                    Err("browser.ego_browser_bin 不能为空".into())
                } else {
                    Ok(t.to_string())
                }
            },
        )?
        .apply(|v| draft.ego_browser_bin = v),

        PromptId::PreviewAndSave => unreachable!(),
    })
}

/// Offline checks only. Visiting a wizard page must not make requests or start a poller.
pub fn setup_hints(ws: &ConfigWorkspace, cfg: &AgentConfig) -> Vec<&'static str> {
    let mut hints = Vec::new();
    if classify_provider(&cfg.models.main.provider) == ProviderKind::CodexOAuth {
        if !ws.is_codex_oauth_configured().0 {
            hints.push("主模型需要授权。请运行 aumn-agent auth login。");
        }
    } else if cfg
        .models
        .main
        .api_key
        .as_deref()
        .is_none_or(|v| v.trim().is_empty())
    {
        hints.push("尚未配置主模型密钥。可回到主模型设置，或在运行环境中提供。");
    }
    if cfg.channels.telegram.enabled {
        if cfg
            .channels
            .telegram
            .bot_token
            .as_deref()
            .is_none_or(|v| v.trim().is_empty())
        {
            hints.push("缺少 Telegram Bot Token，机器人还不能接收消息。");
        } else if cfg.channels.telegram.allowed_user_ids.is_empty() {
            hints.push("启动 serve 后私聊机器人发送 /pair，再运行 aumn-agent telegram pair。");
        }
    } else if !cfg.channels.onebot.enabled {
        hints.push("尚未启用消息通道。请在配置中心启用 Telegram 或 OneBot。");
    }
    hints
}

/// Use only a fixed prompt and getMe. Provider responses (including errors)
/// can contain credentials or arbitrary terminal characters, so never render them.
fn test_connections(ws: &ConfigWorkspace) -> Result<String> {
    use crate::{
        channels::telegram::TelegramChannel, store::Store, subagents::providers::ModelRegistry,
    };
    use rig_core::completion::{CompletionRequest, OnUnsupported};
    use std::time::Duration;

    let mut cfg = ws.effective_config()?;
    cfg.models.worker.codex_auth_path = ws.resolve_codex_auth_path(&cfg);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let model = async {
            let model = ModelRegistry::new(cfg.clone()).main_model()?;
            let ping = CompletionRequest::new("Reply OK.")
                .max_tokens(32)
                .on_unsupported(OnUnsupported::Ignore);
            model.call(ping).await?;
            Ok::<_, anyhow::Error>(())
        };
        let telegram = async {
            if !cfg.channels.telegram.enabled {
                return Ok::<_, anyhow::Error>("已关闭");
            }
            let bot = TelegramChannel::new(cfg.channels.telegram.clone(), Store::open_in_memory()?);
            bot.bot_username().await?;
            Ok("可用")
        };
        let (model, telegram) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(15), model),
            tokio::time::timeout(Duration::from_secs(5), telegram),
        );
        let model = match model {
            Ok(Ok(())) => "可用",
            Ok(Err(_)) => "失败，请检查模型名、地址与凭据",
            Err(_) => "超时",
        };
        let telegram = match telegram {
            Ok(Ok(status)) => status,
            Ok(Err(_)) => "失败，请检查 Bot Token 和网络",
            Err(_) => "超时",
        };
        Ok(format!("主模型 {model} · Telegram {telegram}"))
    })
}

fn run_preview_step(
    ws: &mut ConfigWorkspace,
    draft: &WizardDraft,
    term: &mut dyn TermBackend,
) -> Result<StepAction> {
    let mut preview = ws.clone_for_staging();
    let apply_err = draft.apply_to(&mut preview).err();
    let validation_err = if apply_err.is_none() {
        preview.validate().err()
    } else {
        None
    };
    let diffs = preview.masked_diff_groups().unwrap_or_default();
    let invalid = apply_err.is_some() || validation_err.is_some();
    let mut save_err: Option<String> = apply_err.or(validation_err).map(|e| e.to_string());
    let mut scroll: usize = 0;
    let mut probe: Option<String> = None;

    loop {
        let (cols, rows) = term.size();
        let cols = cols.max(1);
        let rows = rows.max(1);
        let mut lines = Vec::new();
        lines.push(styled_trunc(
            "\x1b[1;36m",
            "⚡ aumn-agent · 脱敏变更预览与保存",
            cols,
        ));
        lines.push(truncate_to_width(&"─".repeat(cols), cols));

        if let Some(status) = &probe {
            lines.push(styled_trunc("\x1b[1;36m", status, cols));
        }
        if let Ok(cfg) = preview.effective_config() {
            let status = |on| if on { "开" } else { "关" };
            lines.push(truncate_to_width(
                &format!(
                    "收件箱 {}   日历 {}   编码子代理 {}   工作区 {}",
                    status(cfg.hub.enabled),
                    status(cfg.cal.enabled),
                    status(cfg.models.acp_coder.enabled),
                    cfg.workspace.main_mode.as_str(),
                ),
                cols,
            ));
            for hint in setup_hints(&preview, &cfg) {
                lines.push(styled_trunc("\x1b[33m", hint, cols));
            }
        }
        if diffs.is_empty() {
            lines.push(truncate_to_width(
                "当前未产生任何文件变更（与磁盘现有配置一致）。",
                cols,
            ));
        } else {
            for group in &diffs {
                lines.push(styled_trunc(
                    "\x1b[1;33m",
                    &format!("● {} ({})", group.label, group.path.display()),
                    cols,
                ));
                for ch in &group.changes {
                    let (sym_plain, color) = match ch.kind {
                        DiffKind::Added => ("+", "\x1b[32m"),
                        DiffKind::Modified => ("~", "\x1b[33m"),
                        DiffKind::Removed => ("-", "\x1b[31m"),
                    };
                    let plain = sanitize_single_line(&format!(
                        "  {sym_plain} {}: {} -> {}",
                        ch.key, ch.before, ch.after
                    ));
                    let trunc = truncate_to_width(&plain, cols);
                    lines.push(format!("{color}{trunc}\x1b[0m"));
                }
            }
        }

        lines.push(String::new());
        if let Some(err) = &save_err {
            lines.push(styled_trunc(
                "\x1b[1;31m",
                &format!("✗ 完整性校验未通过: {}", sanitize_single_line(err)),
                cols,
            ));
        } else {
            lines.push(styled_trunc(
                "\x1b[1;32m",
                "✓ 配置格式有效。保存后可用 doctor 检查运行环境和连接。",
                cols,
            ));
        }

        let footer = if save_err.is_none() {
            "t 试连(可能计费) · Enter 保存 · b 返回 · Esc 取消"
        } else {
            "↑↓ 查看问题 · b 返回 · Esc 取消"
        };
        let body_budget = rows.saturating_sub(1);
        let max_scroll = lines.len().saturating_sub(body_budget);
        if scroll > max_scroll {
            scroll = max_scroll;
        }
        let mut visible: Vec<String> = lines.into_iter().skip(scroll).take(body_budget).collect();
        visible.push(truncate_to_width(footer, cols));
        term.render_frame(&visible.join("\n"))?;

        match term.read_key()? {
            KeyEvent::Char('t') if save_err.is_none() => {
                term.render_frame(&truncate_to_width(
                    "正在试连主模型和 Telegram，最长 15 秒…",
                    cols,
                ))?;
                probe = Some(test_connections(&preview).unwrap_or_else(|_| {
                    "无法执行试连，请运行 aumn-agent doctor 进一步检查。".into()
                }));
                scroll = 0;
            }
            KeyEvent::Up | KeyEvent::Char('k') => {
                scroll = scroll.saturating_sub(1);
            }
            KeyEvent::Down | KeyEvent::Char('j') => {
                if scroll < max_scroll {
                    scroll += 1;
                }
            }
            KeyEvent::Enter | KeyEvent::Char('y') | KeyEvent::Char('Y') | KeyEvent::Char('s') => {
                if invalid {
                    continue;
                }
                match preview.save() {
                    Ok(()) => {
                        *ws = preview;
                        return Ok(StepAction::Saved);
                    }
                    Err(err) => {
                        save_err = Some(err.to_string());
                    }
                }
            }
            KeyEvent::Backspace | KeyEvent::Left | KeyEvent::Char('b') => {
                return Ok(StepAction::Back);
            }
            KeyEvent::Esc
            | KeyEvent::Char('q')
            | KeyEvent::Char('n')
            | KeyEvent::Ctrl('c')
            | KeyEvent::Eof => {
                return Ok(StepAction::Cancel);
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn prompt_text(
    term: &mut dyn TermBackend,
    step_no: usize,
    step_name: &str,
    title: &str,
    hint: &str,
    initial: &str,
    secret: bool,
    placeholder_note: Option<&str>,
    mut validate: impl FnMut(&str) -> std::result::Result<String, String>,
) -> Result<PromptResult<String>> {
    let mut buf = LineBuffer::new(initial, secret);
    let mut err_msg: Option<String> = None;

    loop {
        let (cols, rows) = term.size();
        let cols = cols.max(1);
        let rows = rows.max(1);
        let mut lines = Vec::new();
        lines.push(styled_trunc(
            "\x1b[1;36m",
            &format!("⚡ aumn-agent 配置向导 · {step_no} {step_name}"),
            cols,
        ));
        lines.push(truncate_to_width(&"─".repeat(cols), cols));
        lines.push(styled_trunc("\x1b[1m", title, cols));
        lines.push(truncate_to_width(hint, cols));
        if let Some(note) = placeholder_note {
            lines.push(styled_trunc("\x1b[33m", note, cols));
        }
        lines.push(String::new());
        let input_line = if cols <= 4 {
            buf.render_with_cursor(cols)
        } else {
            let box_w = cols - 4;
            format!("  > {}", buf.render_with_cursor(box_w))
        };
        let focus_idx = lines.len();
        lines.push(input_line);
        lines.push(String::new());
        if let Some(err) = &err_msg {
            lines.push(styled_trunc(
                "\x1b[31m",
                &format!("✗ {}", sanitize_single_line(err)),
                cols,
            ));
        }
        lines.push(styled_trunc(
            "\x1b[2m",
            "[Enter] 下一步  [Esc] 返回上一步  [Ctrl-U] 清空光标前  [Ctrl-C] 取消退出",
            cols,
        ));
        let visible = fit_lines_around(lines, rows, focus_idx);
        term.render_frame(&visible.join("\n"))?;

        let key = term.read_key()?;
        match key {
            KeyEvent::Enter => match validate(&buf.as_string()) {
                Ok(clean) => return Ok(PromptResult::Next(clean)),
                Err(msg) => {
                    err_msg = Some(msg);
                }
            },
            KeyEvent::Esc => return Ok(PromptResult::Back),
            KeyEvent::Ctrl('c') | KeyEvent::Eof => return Ok(PromptResult::Cancel),
            other => {
                if buf.handle_key(&other) {
                    err_msg = None;
                }
            }
        }
    }
}

fn prompt_secret(
    term: &mut dyn TermBackend,
    step_no: usize,
    step_name: &str,
    title: &str,
    already_configured: bool,
) -> Result<PromptResult<Option<String>>> {
    let note = if already_configured {
        format!("当前: 已配置 {MASKED_SECRET}（按 Enter 保持不变，输入新值则更新）")
    } else {
        "当前: 未设置（输入将以掩码安全保存，或按 Enter 跳过）".to_string()
    };
    let res = prompt_text(
        term,
        step_no,
        step_name,
        title,
        "输入过程中全程掩码隐藏，明文绝不回显",
        "",
        true,
        Some(&note),
        |raw| {
            if raw.contains('\0') || raw.contains('\r') || raw.contains('\n') {
                Err("密钥不能包含控制字符".into())
            } else {
                Ok(raw.to_string())
            }
        },
    )?;
    Ok(match res {
        PromptResult::Next(s) if s.is_empty() => PromptResult::Next(None),
        PromptResult::Next(s) => PromptResult::Next(Some(s)),
        PromptResult::Back => PromptResult::Back,
        PromptResult::Cancel => PromptResult::Cancel,
    })
}

fn prompt_choice(
    term: &mut dyn TermBackend,
    step_no: usize,
    step_name: &str,
    title: &str,
    hint: &str,
    options: &[(&str, &str)],
    current: &str,
) -> Result<PromptResult<String>> {
    let mut selected = options
        .iter()
        .position(|(val, _)| val.eq_ignore_ascii_case(current))
        .unwrap_or(0);

    loop {
        let (cols, rows) = term.size();
        let cols = cols.max(1);
        let rows = rows.max(1);
        let mut lines = Vec::new();
        lines.push(styled_trunc(
            "\x1b[1;36m",
            &format!("⚡ aumn-agent 配置向导 · {step_no} {step_name}"),
            cols,
        ));
        lines.push(truncate_to_width(&"─".repeat(cols), cols));
        lines.push(styled_trunc("\x1b[1m", title, cols));
        lines.push(truncate_to_width(hint, cols));
        lines.push(String::new());
        let mut focus_idx = lines.len();
        for (idx, (val, desc)) in options.iter().enumerate() {
            let row_text = format!("{val} — {desc}");
            if idx == selected {
                focus_idx = lines.len();
                lines.push(styled_trunc("\x1b[1;32m", &format!("  ❯ {row_text}"), cols));
            } else {
                lines.push(truncate_to_width(&format!("    {row_text}"), cols));
            }
        }
        lines.push(String::new());
        lines.push(styled_trunc(
            "\x1b[2m",
            "[↑/↓ 或 j/k] 选择  [Enter] 确认下一步  [Esc/←] 返回上一步  [Ctrl-C] 取消退出",
            cols,
        ));
        let visible = fit_lines_around(lines, rows, focus_idx);
        term.render_frame(&visible.join("\n"))?;

        match term.read_key()? {
            KeyEvent::Up | KeyEvent::Char('k') => {
                if selected == 0 {
                    selected = options.len() - 1;
                } else {
                    selected -= 1;
                }
            }
            KeyEvent::Down | KeyEvent::Char('j') => {
                selected = (selected + 1) % options.len();
            }
            KeyEvent::Enter | KeyEvent::Right => {
                return Ok(PromptResult::Next(options[selected].0.to_string()));
            }
            KeyEvent::Esc | KeyEvent::Left | KeyEvent::Backspace => {
                return Ok(PromptResult::Back);
            }
            KeyEvent::Ctrl('c') | KeyEvent::Eof => return Ok(PromptResult::Cancel),
            _ => {}
        }
    }
}

fn prompt_bool(
    term: &mut dyn TermBackend,
    step_no: usize,
    step_name: &str,
    title: &str,
    hint: &str,
    current: bool,
) -> Result<PromptResult<bool>> {
    let options = [("true", "是 / 启用"), ("false", "否 / 不启用")];
    let cur_str = if current { "true" } else { "false" };
    Ok(
        match prompt_choice(term, step_no, step_name, title, hint, &options, cur_str)? {
            PromptResult::Next(chosen) => PromptResult::Next(chosen == "true"),
            PromptResult::Back => PromptResult::Back,
            PromptResult::Cancel => PromptResult::Cancel,
        },
    )
}

fn prompt_info(
    term: &mut dyn TermBackend,
    step_no: usize,
    step_name: &str,
    title: &str,
    message: &str,
) -> Result<StepAction> {
    loop {
        let (cols, rows) = term.size();
        let cols = cols.max(1);
        let rows = rows.max(1);
        let mut lines = Vec::new();
        lines.push(styled_trunc(
            "\x1b[1;36m",
            &format!("⚡ aumn-agent 配置向导 · {step_no} {step_name}"),
            cols,
        ));
        lines.push(truncate_to_width(&"─".repeat(cols), cols));
        lines.push(styled_trunc("\x1b[1m", title, cols));
        lines.push(String::new());
        let focus_idx = lines.len();
        lines.push(truncate_to_width(&sanitize_single_line(message), cols));
        lines.push(String::new());
        lines.push(styled_trunc(
            "\x1b[2m",
            "[Enter] 继续下一步  [Esc/←] 返回上一步  [Ctrl-C] 取消退出",
            cols,
        ));
        let visible = fit_lines_around(lines, rows, focus_idx);
        term.render_frame(&visible.join("\n"))?;

        match term.read_key()? {
            KeyEvent::Enter | KeyEvent::Right | KeyEvent::Char(' ') => return Ok(StepAction::Next),
            KeyEvent::Esc | KeyEvent::Left | KeyEvent::Backspace => return Ok(StepAction::Back),
            KeyEvent::Ctrl('c') | KeyEvent::Eof => return Ok(StepAction::Cancel),
            _ => {}
        }
    }
}

fn normalize_provider_choice(raw: &str, fallback: &str) -> String {
    match classify_provider(raw) {
        ProviderKind::Gemini => "gemini".into(),
        ProviderKind::CodexOAuth => "codex_oauth".into(),
        ProviderKind::DeepSeek => "deepseek".into(),
        ProviderKind::OpenAi => "openai".into(),
        ProviderKind::Disabled | ProviderKind::Unknown => fallback.into(),
    }
}

fn default_model_for_provider(provider: &str, is_advisor: bool) -> &'static str {
    match classify_provider(provider) {
        ProviderKind::Gemini => {
            if is_advisor {
                "gemini-3.8-pro"
            } else {
                "gemini-3.8-flash"
            }
        }
        ProviderKind::CodexOAuth => {
            if is_advisor {
                "gpt-6.2-astra"
            } else {
                "gpt-6.2-sol"
            }
        }
        ProviderKind::DeepSeek => {
            if is_advisor {
                "deepseek-reasoner"
            } else {
                "deepseek-chat"
            }
        }
        ProviderKind::OpenAi => {
            if is_advisor {
                "gpt-6.2-astra"
            } else {
                "gpt-6.2-sol"
            }
        }
        _ => "gemini-3.8-flash",
    }
}

fn default_base_url_for_provider(provider: &str) -> &'static str {
    match classify_provider(provider) {
        ProviderKind::Gemini => "https://generativelanguage.googleapis.com",
        ProviderKind::DeepSeek => "https://api.deepseek.com",
        _ => "",
    }
}

fn main_provider_env_key(provider: &str) -> Option<&'static str> {
    match classify_provider(provider) {
        ProviderKind::Gemini => Some("GEMINI_API_KEY"),
        ProviderKind::DeepSeek => Some("DEEPSEEK_API_KEY"),
        ProviderKind::OpenAi => Some("OPENAI_API_KEY"),
        _ => None,
    }
}

fn has_secret_configured(
    ws: &ConfigWorkspace,
    env_key: &str,
    config_key: Option<&str>,
    staged: Option<&str>,
) -> bool {
    if staged.is_some_and(|s| !s.is_empty()) {
        return true;
    }
    if ws.process_env_value(env_key).is_some()
        || ws
            .secrets_doc()
            .get(env_key)
            .is_some_and(|v| !v.is_empty())
    {
        return true;
    }
    if let Some(ck) = config_key
        && let Ok(entry) = ws.get_entry(ck, false)
    {
        return matches!(entry.value, serde_json::Value::String(s) if !s.is_empty());
    }
    false
}

fn format_string_list_lossless(items: &[String]) -> String {
    let needs_json = items
        .iter()
        .any(|s| s.contains(',') || s.trim() != s || s.starts_with('['));
    if needs_json {
        serde_json::to_string(items).unwrap_or_else(|_| items.join(", "))
    } else {
        items.join(", ")
    }
}

fn validate_wizard_service_url(label: &str, raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("`{label}` 不能为空"));
    }
    let clean = trimmed.trim_end_matches('/');
    let url = reqwest::Url::parse(&format!("{clean}/")).map_err(|_| {
        format!("`{label}` HTTP 地址格式无效（示例: http://127.0.0.1:18080 或 https://...）")
    })?;
    if !crate::service_probe::clean_http_base(&url) {
        return Err(format!("`{label}` 不能包含 URL 账号密码、查询参数或片段"));
    }
    if !crate::service_probe::allowed_http_endpoint(&url) {
        return Err(format!(
            "`{label}` 仅允许本地回环 HTTP (127.0.0.1 / localhost / [::1]) 或 HTTPS 地址"
        ));
    }
    Ok(trimmed.to_string())
}

fn styled_trunc(ansi_prefix: &str, plain: &str, cols: usize) -> String {
    let trunc = truncate_to_width(plain, cols);
    let _ = display_width(&strip_ansi(&trunc));
    format!("{ansi_prefix}{trunc}\x1b[0m")
}

fn fit_lines_around(lines: Vec<String>, max_rows: usize, focus_idx: usize) -> Vec<String> {
    let max_rows = max_rows.max(1);
    if lines.len() <= max_rows {
        return lines;
    }
    let half = max_rows / 2;
    let start = if focus_idx <= half {
        0
    } else {
        (focus_idx - half).min(lines.len() - max_rows)
    };
    lines.into_iter().skip(start).take(max_rows).collect()
}
