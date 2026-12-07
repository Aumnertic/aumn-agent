use std::sync::Arc;

use anyhow::{Result, bail, ensure};
use rig_agent::Agent;
use rig_agent::completion::PromptError;
use rig_agent::run::{
    AgentRun, AgentRunStep, ModelTurn, ModelTurnOutcome, PendingToolCall, prepare::prepare_request,
};
use rig_core::{DynModel, completion::Message, operation::Completion, tool::ToolContext};
use serde::{Deserialize, Serialize};

use crate::store::Store;
use crate::tools::{CalendarQuickActTool, InboundToolCall};

#[derive(Serialize, Deserialize)]
struct SavedTurn {
    user_input: String,
    run: AgentRun,
    next_tool: usize,
}

// v5 stored only the next model request, after its entire tool batch.
#[derive(Deserialize)]
struct LegacyTurn {
    user_input: String,
    history: Vec<Message>,
    prompt: Message,
    completed_turns: usize,
}

pub(super) struct InboundTurn<'a> {
    pub store: &'a Store,
    pub channel: &'a str,
    pub id: i64,
}

impl InboundTurn<'_> {
    pub async fn run(
        &self,
        agent: &Agent,
        model: &DynModel<Completion>,
        calendar: &CalendarQuickActTool,
        input: String,
        history: Vec<Message>,
    ) -> Result<(String, String)> {
        let spec = agent.run_spec();
        let start = |prompt, history: Vec<Message>| {
            AgentRun::from_spec(
                &spec,
                prompt,
                Some(history.into_iter().map(Arc::new).collect()),
            )
        };
        let mut turn = match self.store.inbound_checkpoint(self.channel, self.id)? {
            Some(json) => {
                let value: serde_json::Value = serde_json::from_str(&json)?;
                if value.get("run").is_some() {
                    serde_json::from_value(value)?
                } else {
                    let old: LegacyTurn = serde_json::from_value(value)?;
                    SavedTurn {
                        user_input: old.user_input,
                        run: start(old.prompt, old.history).max_turns(
                            spec.effective_max_turns()
                                .saturating_sub(old.completed_turns),
                        ),
                        next_tool: 0,
                    }
                }
            }
            None => SavedTurn {
                run: start(Message::user(&input), history),
                user_input: input,
                next_tool: 0,
            },
        };
        loop {
            ensure!(
                self.store
                    .is_inbound_update_pending(self.channel, self.id)?,
                "inbound turn is no longer pending"
            );
            match turn.run.next_step()? {
                AgentRunStep::CallModel {
                    prompt,
                    history,
                    turn: number,
                } => {
                    let definitions = agent.tool_definitions(prompt.rag_text()).await?;
                    let prepared = prepare_request(
                        &spec,
                        &model.capabilities().completion,
                        prompt,
                        &history,
                        definitions,
                        turn.run.output_tool_name(),
                        None,
                    )?;
                    turn.run
                        .advertise_tools(number, prepared.request.tools.clone());
                    let response = model
                        .call(prepared.request)
                        .await
                        .map_err(PromptError::Provider)?;
                    let mut state = turn
                        .run
                        .model_response(ModelTurn::from_policy(&response, prepared.policy))?;
                    while matches!(state, ModelTurnOutcome::NeedsResolution(_)) {
                        state = turn.run.resolve_unhandled_invalid_tool_call()?;
                    }
                    turn.next_tool = 0;
                    // Keep the provider's original call IDs, signatures and arguments before
                    // the first side effect. A retry continues this exact accepted response.
                    self.save(&turn)?;
                }
                AgentRunStep::CallTools { calls } => {
                    for call in calls {
                        ensure!(
                            self.store
                                .is_inbound_update_pending(self.channel, self.id)?,
                            "inbound turn is no longer pending"
                        );
                        let answer = match call {
                            PendingToolCall::Execute(call) => {
                                let key = format!(
                                    "inbound:{}:{}:turn:{}:tool:{}",
                                    self.channel,
                                    self.id,
                                    turn.run.turn(),
                                    turn.next_tool
                                );
                                let mut context = ToolContext::new();
                                context.insert(InboundToolCall(key))?;
                                let name = match call.name().as_str() {
                                    "calendar_quick_act" => "cal",
                                    name => name,
                                };
                                let args = call.tool_call().function.arguments_json();
                                let mut result = agent
                                    .tool_server_handle()
                                    .toolset()
                                    .execute(name, &args, &mut context)
                                    .await;
                                if matches!(name, "calendar_quick_act" | "cal")
                                    && result.is_error()
                                    && self
                                        .store
                                        .has_unfinished_calendar_request(self.channel, self.id)?
                                    && !calendar.reconcile_pending().await?.is_empty()
                                {
                                    // The journal now contains the authoritative response. Return
                                    // it to the model with the original provider call ID.
                                    result = agent
                                        .tool_server_handle()
                                        .toolset()
                                        .execute(name, args, &mut context)
                                        .await;
                                }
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
                    return Ok((turn.user_input, reply.output().trim().to_owned()));
                }
            }
        }
    }

    fn save(&self, turn: &SavedTurn) -> Result<()> {
        self.store
            .save_inbound_checkpoint(self.channel, self.id, &serde_json::to_string(turn)?)
    }
}
