use std::fmt::Write;

use anyhow::{Context, Result};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use tracing::warn;

use crate::cal_client::CalTodo;
use crate::channels::controls::{CommandSpec, control_reply, split_command, telegram_help};
use crate::config::ModelRouteConfig;
use crate::store::{ChatTask, ControlChange, SessionEnd, now_ms};
use crate::tools::format_ms_in_tz;

use super::{MainAgent, history};

type CommandReply = (String, Option<ControlChange>);
const TASK_LIMIT: i64 = 10;

impl MainAgent {
    pub(super) async fn handle_telegram_command(
        &self,
        chat_id: &str,
        spec: &CommandSpec,
        args: &str,
        update_id: Option<i64>,
    ) -> Result<String> {
        let (text, change) = match self.telegram_command(chat_id, spec, args).await {
            Ok(reply) => reply,
            Err(err) => {
                warn!(command = spec.name, %err, "Telegram command failed");
                let text = match spec.name {
                    "today" => "读取今天的日程失败，请稍后重试。".to_owned(),
                    "tomorrow" => "读取明天的日程失败，请稍后重试。".to_owned(),
                    "agenda" => "读取指定日期的日程失败，请稍后重试。".to_owned(),
                    "todo" => "读取待办失败，请稍后重试。".to_owned(),
                    "compact" => "生成摘要失败，已保留原上下文。".to_owned(),
                    _ => format!("/{} 执行失败，请稍后重试。", spec.name),
                };
                (text, None)
            }
        };
        let reply = control_reply("telegram", chat_id, update_id, text)?;
        self.store
            .complete_control_command("telegram", update_id, &reply, change)?;
        Ok(reply.delivery_id)
    }

    async fn telegram_command(
        &self,
        chat_id: &str,
        spec: &CommandSpec,
        args: &str,
    ) -> Result<CommandReply> {
        match (spec.name, args) {
            ("new", "") => Ok((
                "已归档当前会话并新开会话。原始记录可供已有记忆归档流程采集。".into(),
                Some(ControlChange::Session {
                    chat_id: chat_id.into(),
                    end: SessionEnd::Archive,
                }),
            )),
            ("clear", "") => Ok((
                "已清除当前上下文并停止采集这段对话。此操作不可撤销，已有长期记忆及已进入归档日志的批次会保留。".into(),
                Some(ControlChange::Session {
                    chat_id: chat_id.into(),
                    end: SessionEnd::Clear,
                }),
            )),
            ("compact", "") => self.compact_chat(chat_id).await,
            ("status", "") => Ok((self.chat_status(chat_id)?, None)),
            ("model", "") => Ok((self.model_selection(chat_id)?, None)),
            ("model", "default") => Ok((
                format!("后续回合将使用默认主模型 {}。", route_name(self.models.foreground_route(None))),
                Some(ControlChange::Model {
                    chat_id: chat_id.into(),
                    alias: None,
                }),
            )),
            ("model", alias) => match self.models.foreground_alias(alias) {
                Some(route) => Ok((
                    format!("后续回合将首选 {alias}（{}）。", route_name(route)),
                    Some(ControlChange::Model {
                        chat_id: chat_id.into(),
                        alias: Some(alias.into()),
                    }),
                )),
                None => Ok((format!("没有这个模型别名。{}", self.available_aliases()), None)),
            },
            ("tasks", "") => Ok((format_tasks(&self.chat_tasks(chat_id, TASK_LIMIT)?, &self.cfg.timezone)?, None)),
            ("dnd" | "mute", _) => self.dnd_command(chat_id, spec, args),
            ("today" | "tomorrow" | "todo", "") | ("agenda", _) if !self.cfg.cal.enabled => Ok((
                "当前未启用 aumn-cal。可以在 aumn-agent config 的「外部服务与检索浏览器」中启用日历和待办。".into(), None,
            )),
            ("today" | "tomorrow", "") | ("agenda", _) => Ok((self.day_agenda(spec, args).await?, None)),
            ("todo", "") => Ok((self.todos().await?, None)),
            ("help", "") => Ok((telegram_help(), None)),
            _ => Ok((format!("用法 {}", spec.usage()), None)),
        }
    }

    async fn compact_chat(&self, chat_id: &str) -> Result<CommandReply> {
        let limit = self.cfg.models.main.max_history_messages;
        if limit == 0 {
            return Ok(("当前配置已停用会话历史。".into(), None));
        }
        let logical_key = format!("telegram:{chat_id}");
        let session_key = self.store.current_active_session_key(&logical_key)?;
        let alias = self.store.telegram_model_override(chat_id)?;
        let models = self.turn_models(alias.as_deref());
        let summary = history::prepare_compaction(
            &self.store,
            &session_key,
            limit,
            models.as_ref().ok().map(|models| models.summary_model()),
        )
        .await?;
        match summary {
            Some(summary) => Ok((
                "已压缩较早的会话历史，原始记录仍可归档。".into(),
                Some(ControlChange::Compact {
                    logical_key,
                    session_key,
                    summary,
                }),
            )),
            None => Ok(("当前没有可压缩的原文。".into(), None)),
        }
    }

    fn model_selection(&self, chat_id: &str) -> Result<String> {
        Ok(format!(
            "{}\n{}",
            self.model_status(chat_id)?,
            self.available_aliases()
        ))
    }

    fn available_aliases(&self) -> String {
        let aliases = self.models.foreground_aliases().collect::<Vec<_>>();
        if aliases.is_empty() {
            "当前未配置模型别名。".into()
        } else {
            format!(
                "可用别名 {}。用 /model default 恢复默认。",
                aliases.join("、")
            )
        }
    }

    fn model_status(&self, chat_id: &str) -> Result<String> {
        let mut text = format!(
            "配置主模型 {}\n",
            route_name(self.models.foreground_route(None))
        );
        if let Some(alias) = self.store.telegram_model_override(chat_id)? {
            if let Some(route) = self.models.foreground_alias(&alias) {
                writeln!(text, "本聊天首选 {alias}（{}）", route_name(route))?;
            } else {
                writeln!(text, "本聊天的别名 {alias} 已移除，使用默认配置")?;
            }
        }
        if let Some(route) = &self.cfg.models.main_fallback {
            writeln!(text, "配置备用模型 {}", route_name(route))?;
        }
        if let Some(last) = self.store.telegram_last_model_route(chat_id)? {
            let kind = if last.fallback { "备用" } else { "首选" };
            write!(
                text,
                "本聊天最近实际路由 {} / {}（{kind}）",
                last.provider, last.model
            )?;
        } else {
            text.push_str("本聊天暂无实际路由记录");
        }
        Ok(text)
    }

    fn chat_status(&self, chat_id: &str) -> Result<String> {
        let logical_key = format!("telegram:{chat_id}");
        let session = self.store.get_chat_session(&logical_key)?;
        let active_key = session
            .as_ref()
            .map_or(logical_key.as_str(), |s| &s.active_session_key);
        let generation = session.as_ref().map_or(0, |s| s.generation);
        let carryover = session
            .as_ref()
            .is_some_and(|s| s.carryover_summary.is_some());
        let (total, raw, compacted) = self.store.history_usage(active_key)?;
        let limit = self.cfg.models.main.max_history_messages;
        let model = self.model_status(chat_id)?;
        let tasks = self.chat_tasks(chat_id, 1)?;
        let running = tasks
            .first()
            .filter(|task| task.running)
            .map_or(0, |task| task.total_in_group);
        let patrol = self.store.list_patrol_runs(1)?.first().map_or_else(
            || "暂无执行记录".to_owned(),
            |run| format_ms_in_tz(run.created_at_ms, &self.cfg.timezone),
        );
        let dnd = self.dnd_status(self.store.telegram_dnd_until(chat_id)?, now_ms())?;
        Ok(format!(
            "会话 #{}\n{model}\n\n上下文按消息统计。会话共 {total} 条，未压缩 {raw} 条，历史窗口配置 {limit} 条。\n\
             压缩摘要 {}，会话衔接 {}。\n\n后台运行中任务 {running} 个\n最近巡检 {patrol}\n记忆归档配置 {}\n{dnd}",
            generation,
            if compacted { "有" } else { "无" },
            if carryover { "有" } else { "无" },
            if self.cfg.memory.enabled && self.cfg.scheduler.enabled {
                "开启"
            } else {
                "关闭"
            },
        ))
    }

    fn chat_tasks(&self, chat_id: &str, limit: i64) -> Result<Vec<ChatTask>> {
        let primary = self.channels.primary();
        let legacy = primary.name() == "telegram";
        let unassigned = legacy && primary.default_chat_id().as_deref() == Some(chat_id);
        self.store
            .list_telegram_chat_tasks(chat_id, legacy, unassigned, limit)
    }

    fn dnd_command(&self, chat_id: &str, spec: &CommandSpec, args: &str) -> Result<CommandReply> {
        let now = now_ms();
        let until = match args {
            "" | "status" => {
                return Ok((
                    self.dnd_status(self.store.telegram_dnd_until(chat_id)?, now)?,
                    None,
                ));
            }
            "off" => None,
            _ => {
                let (first, rest) = split_command(args);
                let duration = if first == "on" { rest } else { args };
                let Some(ms) = dnd_duration_ms(duration) else {
                    return Ok((
                        format!("用法 {}。时长可用 s、m、h、d，最长 7 天。", spec.usage()),
                        None,
                    ));
                };
                Some(now + ms)
            }
        };
        Ok((
            self.dnd_status(until, now)?,
            Some(ControlChange::Dnd {
                chat_id: chat_id.into(),
                until,
            }),
        ))
    }

    fn dnd_status(&self, until: Option<i64>, now: i64) -> Result<String> {
        let Some(until) = until.filter(|&at| at > now) else {
            return Ok("免打扰已关闭。".into());
        };
        let local =
            Timestamp::from_millisecond(until)?.to_zoned(TimeZone::get(&self.cfg.timezone)?);
        Ok(format!(
            "非紧急主动通知静音至 {}（{}）。",
            local.strftime("%F %T"),
            self.cfg.timezone
        ))
    }

    async fn day_agenda(&self, spec: &CommandSpec, args: &str) -> Result<String> {
        let tz = TimeZone::get(&self.cfg.timezone)?;
        let today = Timestamp::now().to_zoned(tz.clone()).date();
        let (date, title, empty) = match spec.name {
            "today" => (today, "今日日程", "今天没有日程。"),
            "tomorrow" => (today.tomorrow()?, "明日日程", "明天没有日程。"),
            "agenda" => {
                // Jiff also accepts a full datetime as a Date. Require the advertised date only.
                let Some(date) = args
                    .parse::<Date>()
                    .ok()
                    .filter(|d| args.len() == 10 && d.to_string() == args && *d != Date::MAX)
                else {
                    return Ok(format!("用法 {}", spec.usage()));
                };
                (date, "日程", "当天没有日程。")
            }
            _ => unreachable!("not a day agenda command"),
        };
        // Resolve both midnights independently: the local day need not be 24 hours.
        let start = date.at(0, 0, 0, 0).to_zoned(tz.clone())?;
        let end = date.tomorrow()?.at(0, 0, 0, 0).to_zoned(tz)?;
        if start.date() != date || end.timestamp() <= start.timestamp() {
            return Ok(format!("{date} 在时区 {} 中不存在。", self.cfg.timezone));
        }
        let statuses = ["confirmed", "tentative"];
        let mut events = self
            .cal
            .list_events(
                start.timestamp().as_millisecond(),
                end.timestamp().as_millisecond(),
                Some(&statuses),
            )
            .await?;
        events.retain(|event| statuses.contains(&event.status.as_str()));
        events.sort_by_key(|event| (event.start_at_ms, event.end_at_ms));
        let mut text = format!("{title} {date}（{}）", self.cfg.timezone);
        if events.is_empty() {
            write!(text, "\n{empty}")?;
        }
        for event in events {
            let time = if event.all_day {
                "全天".into()
            } else {
                format!(
                    "{} 至 {}",
                    format_ms_in_tz(event.start_at_ms, &self.cfg.timezone),
                    format_ms_in_tz(event.end_at_ms, &self.cfg.timezone)
                )
            };
            let status = if event.status == "tentative" {
                "（待确认）"
            } else {
                ""
            };
            write!(text, "\n• {time}  {}{status}", event.title)?;
            if let Some(location) = event.location.filter(|location| !location.is_empty()) {
                write!(text, " · {location}")?;
            }
        }
        Ok(text)
    }

    async fn todos(&self) -> Result<String> {
        TimeZone::get(&self.cfg.timezone)?;
        let value = self.cal.list_todos(Some("todo"), None).await?;
        let rows = if value.is_array() {
            value
        } else {
            value
                .get("todos")
                .context("aumn-cal todo list omitted todos")?
                .clone()
        };
        let todos: Vec<CalTodo> = serde_json::from_value(rows)?;
        let mut text = "未完成的待办".to_owned();
        let mut open = todos
            .into_iter()
            .filter(|todo| todo.status == "todo")
            .peekable();
        if open.peek().is_none() {
            text.push_str("\n当前没有待办。");
        }
        for todo in open {
            write!(text, "\n• {}（{}）", todo.title, todo.list_slug)?;
            if let Some(due) = todo
                .due_at_ms
                .map(|at| format_ms_in_tz(at, &self.cfg.timezone))
                .or(todo.due_date)
            {
                write!(text, " · 到期 {due}")?;
            }
        }
        Ok(text)
    }
}

fn route_name(route: &ModelRouteConfig) -> String {
    format!("{} / {}", route.provider, route.model)
}

fn format_tasks(tasks: &[ChatTask], timezone: &str) -> Result<String> {
    let mut text = String::new();
    for (running, title) in [(true, "运行中"), (false, "最近结束")] {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(title);
        let mut group = tasks
            .iter()
            .filter(|task| task.running == running)
            .peekable();
        if let Some(first) = group.peek() {
            if first.total_in_group > TASK_LIMIT {
                write!(
                    text,
                    "（共 {} 个，显示最近 {TASK_LIMIT} 个）",
                    first.total_in_group
                )?;
            }
        } else {
            text.push_str("\n暂无。");
        }
        for task in group {
            let time = format_ms_in_tz(task.at_ms, timezone);
            write!(
                text,
                "\n• {} [{}] {} · {} · {time}",
                task.id, task.role, task.title, task.status
            )?;
        }
    }
    Ok(text)
}

fn dnd_duration_ms(duration: &str) -> Option<i64> {
    let unit = match duration.as_bytes().last()? {
        b's' => 1_000,
        b'm' => 60_000,
        b'h' => 3_600_000,
        b'd' => 86_400_000,
        _ => return None,
    };
    let digits = &duration[..duration.len() - 1];
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms = digits.parse::<i64>().ok()?.checked_mul(unit)?;
    (1..=7 * 86_400_000).contains(&ms).then_some(ms)
}
