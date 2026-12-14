use anyhow::Result;
use rig_core::DynModel;
use rig_core::completion::{CompletionRequest, Reasoning};
use rig_core::operation::Completion;

use crate::main_agent::StoredChatReply;
use crate::skills::SkillRegistry;
use crate::store::{ControlChange, OutboundDeliveryRecord, Store};
use crate::subagents::providers::{ModelRegistry, REASONING_OPTIONS, parse_reasoning_effort};

pub(crate) struct CommandSpec {
    pub name: &'static str,
    pub description: &'static str,
    usage_suffix: &'static str,
    requires_private_provenance: bool,
}

impl CommandSpec {
    const fn new(
        name: &'static str,
        usage_suffix: &'static str,
        description: &'static str,
        requires_private_provenance: bool,
    ) -> Self {
        Self {
            name,
            description,
            usage_suffix,
            requires_private_provenance,
        }
    }

    pub fn usage(&self) -> String {
        format!("/{}{}", self.name, self.usage_suffix)
    }
}

pub(crate) const BOT_COMMANDS: &[CommandSpec] = &[
    CommandSpec::new("new", "", "归档当前会话并新开", true),
    CommandSpec::new(
        "clear",
        "",
        "清除当前上下文并停止采集这段对话（不可撤销）",
        true,
    ),
    CommandSpec::new("compact", "", "压缩较早的会话历史", true),
    CommandSpec::new("status", "", "查看会话、模型路由和后台状态", true),
    CommandSpec::new(
        "model",
        " [别名|default]",
        "查看、临时切换或恢复主模型",
        true,
    ),
    CommandSpec::new("tasks", "", "查看运行中与最近结束的任务", true),
    CommandSpec::new(
        "dnd",
        " [status|时长|off]",
        "查看或限时静音非紧急通知（如 /dnd 2h）",
        true,
    ),
    CommandSpec::new("mute", " [status|时长|off]", "同 /dnd", true),
    CommandSpec::new("today", "", "查看今天的日程", true),
    CommandSpec::new("tomorrow", "", "查看明天的日程", true),
    CommandSpec::new("agenda", " YYYY-MM-DD", "查看指定日期的日程", true),
    CommandSpec::new("todo", "", "查看未完成的待办", true),
    CommandSpec::new("help", "", "查看命令与用法", true),
    CommandSpec::new("pair", "", "在私聊获取配对码", false),
    CommandSpec::new("stop", "", "停止当前回合", false),
    CommandSpec::new("thinking", " [档位|default]", "查看或调整思考强度", false),
    CommandSpec::new("skills", "", "列出可用 Skills", false),
];

pub(crate) fn split_command(text: &str) -> (&str, &str) {
    text.split_once(char::is_whitespace)
        .map_or((text, ""), |(name, args)| (name, args.trim()))
}

pub(crate) fn is_local_command(name: &str) -> bool {
    command_spec(name).is_some()
}

fn command_spec(name: &str) -> Option<&'static CommandSpec> {
    let name = name.strip_prefix('/')?;
    BOT_COMMANDS.iter().find(|command| command.name == name)
}

pub(crate) fn private_command(name: &str) -> Option<&'static CommandSpec> {
    command_spec(name.split('@').next()?).filter(|spec| spec.requires_private_provenance)
}

/// Classifies an inbound update into one of four execution lanes:
/// - `"callback"`: button callbacks and `/pair` (never waits for chat turns or commands)
/// - `"direct"`: non-Agent local queries and control mutations (`/skills`, `/thinking`, `/model`,
///   `/dnd`, `/mute`, `/tasks`, `/today`, `/tomorrow`, `/agenda`, `/todo`, `/status`, `/help`,
///   `/stop`, or usage errors)
///   — ordered relative to prior `"direct"` / `"barrier"` commands in the same chat, never blocked
///   by an in-flight `"agent"` turn!
/// - `"barrier"`: session-rotating or model-summarizing commands (`/new`, `/clear`, `/compact`
///   without extra arguments) — ordered relative to all non-callback updates in the same chat
/// - `"agent"`: normal user dialogue and media turns requiring MainAgent inference
pub(crate) fn classify_inbound_lane(kind: &str, text: &str, has_media: bool) -> &'static str {
    if matches!(kind, "callback" | "private_pair") {
        return "callback";
    }
    if has_media {
        return "agent";
    }
    let (cmd, args) = split_command(text);
    let Some(spec) = private_command(cmd).or_else(|| command_spec(cmd)) else {
        return "agent";
    };
    if matches!(spec.name, "new" | "clear" | "compact") && args.is_empty() {
        "barrier"
    } else {
        "direct"
    }
}

pub(crate) fn is_direct_user_command(text: &str, has_media: bool) -> bool {
    classify_inbound_lane("message", text, has_media) == "direct"
}

pub(crate) fn telegram_help() -> String {
    BOT_COMMANDS
        .iter()
        .map(|spec| format!("{}  {}", spec.usage(), spec.description))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn handle_control_command(
    store: &Store,
    models: &ModelRegistry,
    skills: &SkillRegistry,
    channel: &str,
    chat_id: &str,
    text: &str,
    update_id: Option<i64>,
) -> Result<String> {
    let key = format!("thinking.{channel}.{chat_id}");
    let mut setting = None;
    let reply = match split_command(text) {
        ("/thinking", args) => {
            let args = args.to_ascii_lowercase();
            let alias = if channel == "telegram" {
                store.telegram_model_override(chat_id)?
            } else {
                None
            };
            let alias = alias.as_deref();
            match models.foreground_model(alias) {
                Ok(model) => {
                    let default = models
                        .foreground_reasoning(alias)
                        .filter(|reasoning| supports(&model, *reasoning));
                    let options = REASONING_OPTIONS
                        .iter()
                        .filter(|(_, reasoning)| supports(&model, *reasoning))
                        .map(|(name, _)| *name)
                        .collect::<Vec<_>>();
                    let current =
                        resolve_session_reasoning(store, channel, chat_id, &model, default)?;
                    let usage = format!(
                        "可用档位为 {}。发送 /thinking <档位> 切换，或发送 /thinking default 恢复默认。",
                        options.join("、")
                    );
                    if args.is_empty() {
                        format!("当前思考强度为 {}。\n\n{usage}", reasoning_name(current))
                    } else if args == "default" {
                        setting = Some("null".to_string());
                        format!("已恢复默认思考强度（{}）。", reasoning_name(default))
                    } else if options.contains(&args.as_str()) {
                        setting = Some(serde_json::to_string(&args)?);
                        format!("后续回合将使用 {args} 思考强度。")
                    } else {
                        format!("当前模型不支持该档位。\n\n{usage}")
                    }
                }
                Err(_) => "主模型尚未配置，暂时无法调整思考强度。".into(),
            }
        }
        ("/skills", "") => {
            let list = skills.list_available();
            if list.is_empty() {
                "当前没有可用的 Skill。".into()
            } else {
                list
            }
        }
        ("/skills", _) => "用法 /skills".into(),
        ("/stop", "") => "当前没有可停止的回合。".into(),
        ("/stop", _) => "用法 /stop".into(),
        ("/pair", _) => "请在 Bot 私聊发送 /pair 获取配对码。".into(),
        _ => unreachable!("only control commands reach this handler"),
    };
    let delivery = control_reply(channel, chat_id, update_id, reply)?;
    let delivery_id = delivery.delivery_id.clone();
    store.complete_control_command(
        channel,
        update_id,
        &delivery,
        setting.map(|value| ControlChange::Setting { key, value }),
    )?;
    Ok(delivery_id)
}

pub(crate) fn control_reply(
    channel: &str,
    chat_id: &str,
    update_id: Option<i64>,
    text: String,
) -> Result<OutboundDeliveryRecord> {
    let id = update_id.map_or_else(
        || format!("outbox_reply_{}", uuid::Uuid::now_v7().simple()),
        |id| format!("outbox_reply_{channel}_{id}"),
    );
    StoredChatReply {
        channel: Some(channel.to_owned()),
        chat_id: Some(chat_id.to_owned()),
        text,
        messages: Vec::new(),
        tracked_item_id: None,
        briefing: None,
        reschedule_prompt: false,
        stopped_calendar_update: None,
    }
    .into_outbox(id)
}

pub(crate) fn resolve_session_reasoning(
    store: &Store,
    channel: &str,
    chat_id: &str,
    model: &DynModel<Completion>,
    default: Option<Reasoning>,
) -> Result<Option<Reasoning>> {
    let raw = match store.get_kv(&format!("thinking.{channel}.{chat_id}"))? {
        Some(v) => Some(v),
        None if channel == "telegram" => store.get_kv(&format!("telegram.thinking.{chat_id}"))?,
        None => None,
    };
    let stored = raw
        .map(|value| serde_json::from_str::<Option<String>>(&value))
        .transpose()?
        .flatten();
    Ok(stored
        .as_deref()
        .and_then(parse_reasoning_effort)
        .filter(|reasoning| supports(model, *reasoning))
        .or_else(|| default.filter(|reasoning| supports(model, *reasoning))))
}

fn supports(model: &DynModel<Completion>, reasoning: Reasoning) -> bool {
    model
        .check(&CompletionRequest::new("test").reasoning(reasoning))
        .is_ok()
}

fn reasoning_name(reasoning: Option<Reasoning>) -> &'static str {
    REASONING_OPTIONS
        .iter()
        .find_map(|(name, option)| (Some(*option) == reasoning).then_some(*name))
        .unwrap_or("模型默认")
}
