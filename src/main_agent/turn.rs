use std::sync::Arc;

use anyhow::{Result, bail, ensure};
use rig_agent::Agent;
use rig_agent::run::{
    AgentRun, AgentRunStep, ModelTurnOutcome, PendingToolCall, prepare::prepare_request,
};
use rig_core::{
    completion::Message,
    tool::{ToolContext, ToolOutput, ToolResult},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::MainMode;
use crate::store::{CompletedChatTurn, Store};
use crate::tools::approval::{ReviewCall, ReviewStatus, ReviewTurn};
use crate::tools::{
    CalendarQuickActTool, DispatchSubagentArgs, InboundToolCall, inbox::InboxArgs,
    workspace::ShellArgs,
};

use super::models::{ModelsUnavailable, TurnModels};

#[derive(Serialize, Deserialize)]
struct SavedTurn {
    user_input: String,
    run: AgentRun,
    next_tool: usize,
    // Legacy tool batches may have committed a Todo using its call position as the external ID.
    #[serde(default = "legacy_todo_positions")]
    legacy_todo_positions: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    using_fallback: Option<bool>,
    #[serde(default)]
    replay_before: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    effects: Vec<EffectReceipt>,
    #[serde(default)]
    main_mode: Option<MainMode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    media_notices: Vec<String>,
    #[serde(default)]
    observations: Vec<Value>,
}

fn legacy_todo_positions() -> bool {
    true
}

#[derive(Serialize, Deserialize)]
struct EffectReceipt {
    name: String,
    args: String,
    result: ToolResult,
    #[serde(default)]
    uncertain: bool,
    #[serde(default)]
    operation: Option<String>,
}

pub(super) fn restored_mode(checkpoint: Option<&str>, configured: MainMode) -> Result<MainMode> {
    #[derive(Deserialize)]
    struct Snapshot {
        main_mode: Option<MainMode>,
    }
    Ok(match checkpoint {
        Some(json) => configured.min(
            serde_json::from_str::<Snapshot>(json)?
                .main_mode
                .unwrap_or(MainMode::WorkspaceWrite),
        ),
        None => configured,
    })
}

impl SavedTurn {
    fn new(user_input: String, run: AgentRun) -> Self {
        Self {
            user_input,
            run,
            next_tool: 0,
            legacy_todo_positions: false,
            using_fallback: None,
            replay_before: 0,
            effects: Vec::new(),
            main_mode: None,
            media_notices: Vec::new(),
            observations: Vec::new(),
        }
    }

    fn record_route(&mut self, using_fallback: bool) {
        let switched = self
            .using_fallback
            .replace(using_fallback)
            .is_some_and(|previous| previous != using_fallback);
        if switched {
            self.replay_before = self.effects.len();
        }
    }

    fn completed_effect(
        &self,
        name: &str,
        args: &str,
        policy: &crate::tools::WorkspacePolicy,
    ) -> Option<&EffectReceipt> {
        self.effects
            .iter()
            .enumerate()
            .rev()
            .find(|(position, effect)| {
                (*position < self.replay_before || effect.uncertain)
                    && effect.name == name
                    && (effect.args == args || replay_key(name, &effect.args, policy) == args)
            })
            .map(|(_, effect)| effect)
    }
}

// v5 stored only the next model request, after its entire tool batch.
#[derive(Deserialize)]
struct LegacyTurn {
    user_input: String,
    history: Vec<Message>,
    prompt: Message,
    completed_turns: usize,
}

pub(super) struct UserTurn<'a> {
    pub store: &'a Store,
    pub inbound: Option<(&'a str, i64)>,
    pub review: Arc<ReviewTurn>,
    pub checkpoint: Option<String>,
    pub attachments: Vec<crate::channels::attachments::Attachment>,
}

impl UserTurn<'_> {
    pub async fn run(
        &self,
        agent: &Agent,
        models: &mut TurnModels<'_>,
        calendar: &CalendarQuickActTool,
        input: String,
        history: Vec<Message>,
        on_model_route: impl Fn(bool),
    ) -> Result<CompletedChatTurn> {
        let spec = agent.run_spec();
        let start = |prompt, history: Vec<Message>| {
            AgentRun::from_spec(
                &spec,
                prompt,
                Some(history.into_iter().map(Arc::new).collect()),
            )
        };
        let mut turn = match &self.checkpoint {
            Some(json) => {
                let value: serde_json::Value = serde_json::from_str(json)?;
                if value.get("run").is_some() {
                    serde_json::from_value(value)?
                } else {
                    let old: LegacyTurn = serde_json::from_value(value)?;
                    SavedTurn::new(
                        old.user_input,
                        start(old.prompt, old.history).max_turns(
                            spec.effective_max_turns()
                                .saturating_sub(old.completed_turns),
                        ),
                    )
                }
            }
            None => SavedTurn::new(input.clone(), start(Message::user(&input), history)),
        };
        if self.checkpoint.is_none() && !self.attachments.is_empty() {
            turn.observations.push(json!({"channel_attachments":self.attachments.iter().map(|a| a.metadata()).collect::<Vec<_>>()}));
        }
        turn.main_mode = Some(self.review.workspace().mode);
        self.save(&turn)?;
        let mut last_model_route = None;
        loop {
            self.ensure_pending()?;
            match turn.run.next_step()? {
                AgentRunStep::CallModel {
                    prompt,
                    history,
                    turn: number,
                } => {
                    let definitions = agent.tool_definitions(prompt.rag_text()).await?;
                    let response = models
                        .call(|model, rejected| {
                            let mut prepared = prepare_request(
                                &spec,
                                &model.capabilities().completion,
                                Arc::clone(&prompt),
                                &history,
                                definitions.clone(),
                                turn.run.output_tool_name(),
                                None,
                            )
                            .map_err(Box::new)?;
                            crate::channels::attachments::attach_to_request(
                                &mut prepared.request.chat_history,
                                &turn.user_input,
                                &self.attachments,
                                model,
                                rejected,
                            );
                            Ok(prepared)
                        })
                        .await;
                    let (response, advertised_tools) = match response {
                        Ok(response) => response,
                        Err(err) => {
                            if err.is::<ModelsUnavailable>() {
                                // Retain the stamped input and exact tool history during outages.
                                self.save(&turn)?;
                            }
                            return Err(err);
                        }
                    };
                    let using_fallback = models.using_fallback();
                    if models.fallback_configured() {
                        turn.record_route(using_fallback);
                    }
                    turn.media_notices = self
                        .attachments
                        .iter()
                        .filter_map(|item| {
                            if let Some(reason) = &item.error {
                                Some(format!("附件 {} 未能处理（{reason}）。", item.name))
                            } else if let Some(notice) = &item.inline_notice {
                                Some(format!("附件 {}（{notice}）。", item.name))
                            } else if !item
                                .supported(models.current_model(), models.rejected_media())
                            {
                                Some(format!(
                                    "当前模型未能读取附件 {}（{}）。",
                                    item.name, item.mime
                                ))
                            } else {
                                None
                            }
                        })
                        .collect();
                    turn.run.advertise_tools(number, advertised_tools);
                    let mut state = turn.run.model_response(response)?;
                    while matches!(state, ModelTurnOutcome::NeedsResolution(_)) {
                        state = turn.run.resolve_unhandled_invalid_tool_call()?;
                    }
                    turn.next_tool = 0;
                    turn.legacy_todo_positions = false;
                    // Keep the provider's original call IDs, signatures and arguments before
                    // the first side effect. A retry continues this exact accepted response.
                    self.save(&turn)?;
                    if last_model_route.replace(using_fallback) != Some(using_fallback) {
                        on_model_route(using_fallback);
                    }
                }
                AgentRunStep::CallTools { calls } => {
                    for call in calls {
                        self.ensure_pending()?;
                        let answer = match call {
                            PendingToolCall::Execute(call) => {
                                let name = match call.name().as_str() {
                                    "calendar_quick_act" => "cal",
                                    "cron" => "schedule",
                                    name => name,
                                };
                                let args = call.tool_call().function.arguments_json();
                                let result = self
                                    .execute_or_replay(
                                        agent,
                                        calendar,
                                        &mut turn,
                                        name,
                                        &args,
                                        models.fallback_configured(),
                                    )
                                    .await?;
                                let rendered_out = result.output().render();
                                let observation = json!({
                                    "tool": name,
                                    "arguments": crate::reliability::utf8::truncate_grapheme_chars(&args, 512, "…"),
                                    "output": crate::reliability::utf8::truncate_grapheme_chars(&rendered_out, 1000, "…"),
                                });
                                if turn.observations.len() >= 4 {
                                    turn.observations.remove(0);
                                }
                                turn.observations.push(observation);
                                // The saved result is paired with the current provider's call ID.
                                call.answer(result)
                            }
                            PendingToolCall::Malformed(call) => call.answer(None),
                            _ => bail!("unsupported Rig tool call in durable turn"),
                        };
                        turn.run.answer(answer)?;
                        turn.next_tool += 1;
                        self.save(&turn)?;
                    }
                }
                AgentRunStep::Done(reply) => {
                    let mut messages = crate::channels::split_reply_messages(&reply.output());
                    if !turn.media_notices.is_empty() {
                        let notices = turn
                            .media_notices
                            .iter()
                            .map(|s| s.trim())
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join("\n");
                        if !notices.is_empty() {
                            if let Some(last) = messages.last_mut() {
                                last.push('\n');
                                last.push_str(&notices);
                            } else {
                                messages.push(notices);
                            }
                        }
                    }
                    let joined_reply = messages.join("\n\n");
                    return Ok(CompletedChatTurn {
                        input: turn.user_input,
                        reply: joined_reply,
                        messages,
                        attachments: self
                            .attachments
                            .iter()
                            .map(|item| item.metadata())
                            .collect(),
                    });
                }
            }
        }
    }

    async fn execute_or_replay(
        &self,
        agent: &Agent,
        calendar: &CalendarQuickActTool,
        turn: &mut SavedTurn,
        name: &str,
        args: &str,
        fallback: bool,
    ) -> Result<ToolResult> {
        let workspace = self.review.workspace();
        let key = may_have_side_effects(name, args).then(|| replay_key(name, args, workspace));
        let previous = key
            .as_deref()
            .and_then(|key| turn.completed_effect(name, key, workspace));
        if let Some(effect) = previous
            && effect.operation.is_none()
        {
            return Ok(effect.result.clone());
        }
        let previous = previous.and_then(|p| p.operation.clone());
        if key.is_some() && previous.is_none() {
            // New work can change the state observed by earlier steps.
            turn.replay_before = 0;
        }
        let (mut result, status) = self
            .execute_tool(agent, calendar, turn, name, args, previous.as_deref())
            .await?;
        if status == ReviewStatus::Unavailable {
            if self.inbound.is_some() {
                // Recovery must retry this exact pending call, without replaying earlier steps.
                return Err(crate::tools::approval::ReviewUnavailable.into());
            }
            return Ok(result);
        }
        let Some(key) = key else { return Ok(result) };
        let op = self.review_operation(turn);
        let uncertain = status == ReviewStatus::Uncertain
            || (status == ReviewStatus::Allowed
                && result.is_error()
                && self.review.started(&op)?);
        if uncertain && result.is_error() {
            result = result.with_output(ToolOutput::text(
                "Process outcome is unconfirmed; check for partial side effects before retrying.",
            ));
        }
        let always_replay = uncertain || status == ReviewStatus::Denied;
        if fallback || always_replay {
            let reviewed = if status != ReviewStatus::NotReviewed && self.review.has_receipt(&op)? {
                Some(op)
            } else {
                previous
            };
            turn.effects.push(EffectReceipt {
                name: name.into(),
                args: key,
                result: result.clone(),
                uncertain: always_replay,
                operation: reviewed,
            });
        }
        Ok(result)
    }

    async fn execute_tool(
        &self,
        agent: &Agent,
        calendar: &CalendarQuickActTool,
        turn: &SavedTurn,
        name: &str,
        args: &str,
        replay_operation: Option<&str>,
    ) -> Result<(ToolResult, ReviewStatus)> {
        let call = Arc::new(
            ReviewCall::new(
                Arc::clone(&self.review),
                self.review_operation(turn),
                replay_operation.map(str::to_owned),
                turn.observations.clone(),
            )
            .bind_call(name, args)?,
        );
        if let Some(value) = call.checkpoint_result()? {
            let output = match value {
                Value::String(text) => ToolOutput::text(text),
                other => ToolOutput::json(other),
            };
            return Ok((ToolResult::success(output), call.status()));
        }
        let mut context = ToolContext::new().with_scope(call.clone());
        if let Some(key) = self.operation_key(turn) {
            if turn.legacy_todo_positions && name == "cal" {
                context.insert(crate::tools::LegacyTodoPosition(key.clone()))?;
            }
            context.insert(InboundToolCall(key))?;
        }
        let tools = agent.tool_server_handle().toolset();
        let result = tools.execute(name, args, &mut context).await;
        if name == "cal"
            && result.is_error()
            && let Some((channel, id)) = self.inbound
            && self.store.has_unfinished_calendar_request(channel, id)?
            && !calendar.reconcile_pending().await?.is_empty()
        {
            // The journal now contains the authoritative response for the original call.
            return Ok((tools.execute(name, args, &mut context).await, call.status()));
        }
        Ok((result, call.status()))
    }

    fn operation_key(&self, turn: &SavedTurn) -> Option<String> {
        self.inbound.map(|(channel, id)| {
            format!(
                "inbound:{channel}:{id}:turn:{}:tool:{}",
                turn.run.turn(),
                turn.next_tool
            )
        })
    }

    fn review_operation(&self, turn: &SavedTurn) -> String {
        self.operation_key(turn)
            .unwrap_or_else(|| format!("direct:{}:{}", turn.run.turn(), turn.next_tool))
    }

    fn save(&self, turn: &SavedTurn) -> Result<()> {
        if let Some((channel, id)) = self.inbound {
            self.store
                .save_inbound_checkpoint(channel, id, &serde_json::to_string(turn)?)?;
        }
        Ok(())
    }

    fn ensure_pending(&self) -> Result<()> {
        if let Some((channel, id)) = self.inbound {
            ensure!(
                self.store.is_inbound_update_pending(channel, id)?,
                "inbound turn is no longer pending"
            );
        }
        Ok(())
    }
}

fn replay_key(name: &str, args: &str, policy: &crate::tools::WorkspacePolicy) -> String {
    fn normalize<T: serde::de::DeserializeOwned + Serialize>(args: &str) -> Option<String> {
        let typed = serde_json::from_str::<T>(args).ok()?;
        serde_json::to_string(&typed).ok()
    }

    match name {
        "shell" => serde_json::from_str::<ShellArgs>(args)
            .ok()
            .and_then(|mut args| {
                let (cwd, timeout) = policy.shell_settings(&args).ok()?;
                args.cwd = Some(cwd.to_str()?.to_owned());
                args.timeout_secs = Some(timeout.as_secs());
                serde_json::to_string(&args).ok()
            }),
        "pty" => normalize::<crate::tools::PtyToolArgs>(args),
        "manage_hooks" => normalize::<crate::tools::hooks::ManageHooksArgs>(args),
        "schedule" => normalize::<crate::tools::ScheduleToolArgs>(args),
        "cron" => normalize::<crate::tools::CronToolArgs>(args),
        "tracking" => normalize::<crate::tools::TrackingToolArgs>(args),
        "browser" => normalize::<crate::tools::BrowserToolArgs>(args),
        "ask_advisor" => normalize::<crate::tools::AskAdvisorArgs>(args),
        "web_search" => normalize::<crate::tools::TavilySearchArgs>(args),
        "inbox" => normalize::<InboxArgs>(args),
        "dispatch_subagent" => normalize::<DispatchSubagentArgs>(args),
        "manage_subagents" => normalize::<crate::tools::ManageSubagentsArgs>(args),
        _ => serde_json::from_str::<Value>(args).ok().map(|mut v| {
            v.sort_all_objects();
            v.to_string()
        }),
    }
    .unwrap_or_else(|| args.to_owned())
}

fn may_have_side_effects(name: &str, args: &str) -> bool {
    let field_is = |field: &str, values: &[&str]| {
        serde_json::from_str::<serde_json::Value>(args).is_ok_and(|args| {
            args[field]
                .as_str()
                .is_some_and(|value| values.contains(&value))
        })
    };
    match name {
        "read"
        | "memory"
        | "load_skill"
        | "load_tool_namespace"
        | "tool_search"
        | "tool_describe"
        | "ask_advisor"
        | "web_search" => false,
        "pty" => !field_is("action", &["read", "poll", "list"]),
        "inbox" => field_is("op", &["set_policy"]),
        "cal" => !field_is(
            "op",
            &["agenda", "list", "list_todos", "list_goals", "get_goal"],
        ),
        "manage_subagents" => field_is(
            "action",
            &[
                "cancel",
                "send_input",
                "prompt",
                "reply",
                "interact",
                "respond_permission",
                "permission",
                "close",
                "finish",
            ],
        ),
        "manage_hooks" => !field_is("op", &["list", "get"]),
        "schedule" | "cron" => !field_is("op", &["list", "get", "reports"]),
        "tracking" => !field_is("op", &["list", "search", "get", "timeline"]),
        "browser" => !field_is("action", &["snapshot", "read", "screenshot"]),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restoring_a_turn_never_increases_its_mode() -> Result<()> {
        use MainMode::{FullAccess, WorkspaceWrite};
        assert_eq!(restored_mode(None, FullAccess)?, FullAccess);
        for legacy in [r#"{"user_input":"old"}"#, r#"{"main_mode":null}"#] {
            assert_eq!(restored_mode(Some(legacy), FullAccess)?, WorkspaceWrite);
        }
        for (snapshot, current, expected) in [
            (FullAccess, FullAccess, FullAccess),
            (FullAccess, WorkspaceWrite, WorkspaceWrite),
            (WorkspaceWrite, FullAccess, WorkspaceWrite),
            (WorkspaceWrite, WorkspaceWrite, WorkspaceWrite),
        ] {
            let json = serde_json::json!({"main_mode":snapshot}).to_string();
            assert_eq!(restored_mode(Some(&json), current)?, expected);
        }
        Ok(())
    }
}
