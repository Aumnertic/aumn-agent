use anyhow::Result;
use rig_core::DynModel;
use rig_core::completion::{CompletionRequest, Reasoning};
use rig_core::operation::Completion;

use crate::main_agent::StoredChatReply;
use crate::skills::SkillRegistry;
use crate::store::Store;
use crate::subagents::providers::{ModelRegistry, parse_reasoning_effort, REASONING_OPTIONS};

pub(crate) const BOT_COMMANDS: [(&str, &str); 3] = [
    ("thinking", "查看或调整思考强度"),
    ("stop", "停止当前回合"),
    ("skills", "列出可用 Skills"),
];

pub(crate) fn split_command(text: &str) -> (&str, &str) {
    text.split_once(char::is_whitespace)
        .map_or((text, ""), |(name, args)| (name, args.trim()))
}

pub(crate) fn is_local_command(name: &str) -> bool {
    name == "/pair"
        || name
            .strip_prefix('/')
            .is_some_and(|name| BOT_COMMANDS.iter().any(|(command, _)| *command == name))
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
            match models.main_model() {
                Ok(model) => {
                    let default = models
                        .main_reasoning()
                        .filter(|reasoning| supports(&model, *reasoning));
                    let options = REASONING_OPTIONS
                        .iter()
                        .filter(|(_, reasoning)| supports(&model, *reasoning))
                        .map(|(name, _)| *name)
                        .collect::<Vec<_>>();
                    let current = resolve_session_reasoning(store, models, channel, chat_id, &model)?;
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
    let id = update_id.map_or_else(
        || format!("outbox_reply_{}", uuid::Uuid::now_v7().simple()),
        |id| {
            if channel == "telegram" {
                format!("outbox_reply_telegram_{id}")
            } else {
                format!("outbox_reply_{channel}_{id}")
            }
        },
    );
    let delivery = StoredChatReply {
        channel: Some(channel.to_owned()),
        chat_id: Some(chat_id.to_owned()),
        text: reply,
        briefing: None,
        reschedule_prompt: false,
        stopped_calendar_update: None,
    }
    .into_outbox(id)?;
    let delivery_id = delivery.delivery_id.clone();
    store.complete_control_command(
        channel,
        update_id,
        &delivery,
        setting.as_deref().map(|value| (key.as_str(), value)),
    )?;
    Ok(delivery_id)
}

pub(crate) fn resolve_session_reasoning(
    store: &Store,
    models: &ModelRegistry,
    channel: &str,
    chat_id: &str,
    model: &DynModel<Completion>,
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
        .or_else(|| {
            models
                .main_reasoning()
                .filter(|reasoning| supports(model, *reasoning))
        }))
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
