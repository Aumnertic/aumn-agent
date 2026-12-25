//! Bidirectional Bridge Between the Google A2A Wire Protocol (`A2aClient` / `A2aServer`) and
//! Multi-Agent Swarm Topologies (`SwarmAgent`, `HandoffRouter`, `SupervisorOrchestrator`).

use std::sync::Arc;

use async_trait::async_trait;

use crate::a2a_swarm::agent_card::{AgentCard, AgentSkill};
use crate::a2a_swarm::client::A2aClient;
use crate::a2a_swarm::error::{A2aError, A2aResult, epoch_ms_now};
use crate::a2a_swarm::jsonrpc::TaskSendParams;
use crate::a2a_swarm::message::{Artifact, Message};
use crate::a2a_swarm::server::{A2aTaskEmitter, A2aTaskHandler};
use crate::a2a_swarm::task::TaskState;
use crate::a2a_swarm::topology::handoff::{ContextVariables, HandoffRouter};
use crate::a2a_swarm::topology::{
    SwarmAgent, SwarmTurnAction, SwarmTurnInput, SwarmTurnOutput, TokenUsageDelta,
};

/// Wraps a remote Google A2A HTTP/SSE peer discovered via [`AgentCard`] as a local [`SwarmAgent`]
/// so remote microservices participate transparently in `HandoffRouter`, `SupervisorOrchestrator`,
/// `GroupChatManager`, `ContractNetCoordinator`, and `MoaEngine`.
pub struct RemoteA2aSwarmAgent {
    id: String,
    card: AgentCard,
    client: Arc<A2aClient>,
    prefer_streaming: bool,
    pinned_skill_id: Option<String>,
}

impl RemoteA2aSwarmAgent {
    /// Creates a [`RemoteA2aSwarmAgent`] targeting `card.url` over `client`.
    pub fn new(id: impl Into<String>, card: AgentCard, client: Arc<A2aClient>) -> Self {
        let prefer_streaming = card.capabilities.streaming;
        Self {
            id: id.into(),
            card,
            client,
            prefer_streaming,
            pinned_skill_id: None,
        }
    }

    /// Forces unary `tasks/send` (`false`) or SSE `tasks/sendSubscribe` (`true`).
    pub fn with_streaming(mut self, enabled: bool) -> Self {
        self.prefer_streaming = enabled && self.card.capabilities.streaming;
        self
    }

    /// Pins outbound `TaskSendParams::skill_id` to a specific advertised skill on the remote card.
    pub fn with_skill_id(mut self, skill_id: impl Into<String>) -> Self {
        self.pinned_skill_id = Some(skill_id.into());
        self
    }

    /// Underlying remote [`AgentCard`].
    pub fn agent_card(&self) -> &AgentCard {
        &self.card
    }
}

#[async_trait]
impl SwarmAgent for RemoteA2aSwarmAgent {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.card.name
    }

    fn skills(&self) -> &[AgentSkill] {
        &self.card.skills
    }

    fn role_description(&self) -> &str {
        &self.card.description
    }

    async fn execute_turn(&self, input: SwarmTurnInput) -> A2aResult<SwarmTurnOutput> {
        let start_ms = epoch_ms_now();
        let mut params = TaskSendParams::new(input.instruction);
        params.skill_id = self.pinned_skill_id.clone();

        if !input.context.is_empty()
            && let Ok(val) = serde_json::to_value(&input.context)
            && let Some(obj) = val.as_object()
        {
            params.metadata = Some(obj.clone());
        }

        if self.prefer_streaming {
            let sub = self.client.send_subscribe(&self.card.url, &params).await?;
            let (events, assembler) = sub.drain_and_assemble().await?;
            let artifacts = assembler.into_artifacts();
            let elapsed = u64::try_from((epoch_ms_now() - start_ms).max(0)).unwrap_or(0);

            let mut reply_text = String::new();
            for art in &artifacts {
                let piece = art.concatenated_text();
                if !piece.is_empty() {
                    if !reply_text.is_empty() {
                        reply_text.push('\n');
                    }
                    reply_text.push_str(&piece);
                }
            }
            if reply_text.is_empty() {
                for ev in events.iter().rev() {
                    if let crate::a2a_swarm::jsonrpc::A2aStreamEvent::StatusUpdate(st) = ev
                        && let Some(ref m) = st.status.message
                    {
                        reply_text = m.combined_text();
                        break;
                    }
                }
            }

            return Ok(SwarmTurnOutput {
                agent_id: self.id.clone(),
                message: Message::agent_text(reply_text),
                artifacts,
                context_updates: ContextVariables::new(),
                action: SwarmTurnAction::Respond,
                confidence: 0.9,
                usage: TokenUsageDelta {
                    latency_ms: elapsed,
                    ..Default::default()
                },
            });
        }

        let task = self.client.send_task(&self.card.url, &params).await?;
        let elapsed = u64::try_from((epoch_ms_now() - start_ms).max(0)).unwrap_or(0);
        if task.status.state == TaskState::Failed || task.status.state == TaskState::Rejected {
            let reason = task
                .status
                .message
                .as_ref()
                .map(Message::combined_text)
                .unwrap_or_else(|| format!("remote A2A task entered `{}`", task.status.state));
            return Err(A2aError::Orchestration(reason));
        }

        let mut reply_text = String::new();
        for art in &task.artifacts {
            let piece = art.concatenated_text();
            if !piece.is_empty() {
                if !reply_text.is_empty() {
                    reply_text.push('\n');
                }
                reply_text.push_str(&piece);
            }
        }
        if reply_text.is_empty()
            && let Some(m) = &task.status.message
        {
            reply_text = m.combined_text();
        }

        Ok(SwarmTurnOutput {
            agent_id: self.id.clone(),
            message: Message::agent_text(reply_text),
            artifacts: task.artifacts,
            context_updates: ContextVariables::new(),
            action: SwarmTurnAction::Respond,
            confidence: 0.9,
            usage: TokenUsageDelta {
                latency_ms: elapsed,
                ..Default::default()
            },
        })
    }
}

/// Exposes a local [`HandoffRouter`] swarm as a standards-compliant Google A2A [`A2aTaskHandler`]
/// so external A2A clients can invoke an entire multi-agent handoff mesh over HTTP/SSE.
pub struct HandoffRouterA2aHandler {
    router: Arc<HandoffRouter>,
    default_entry_agent: String,
}

impl HandoffRouterA2aHandler {
    /// Creates a new [`HandoffRouterA2aHandler`] triaging incoming A2A requests into `router`.
    pub fn new(router: Arc<HandoffRouter>, default_entry_agent: impl Into<String>) -> Self {
        Self {
            router,
            default_entry_agent: default_entry_agent.into(),
        }
    }
}

#[async_trait]
impl A2aTaskHandler for HandoffRouterA2aHandler {
    async fn handle_task(
        &self,
        message: Message,
        _params: TaskSendParams,
        emitter: A2aTaskEmitter,
    ) -> A2aResult<()> {
        let prompt = message.combined_text();
        let entry_agent = self
            .router
            .triage_entry_agent(&prompt, &self.default_entry_agent)?;

        emitter
            .emit_status(
                TaskState::Working,
                Some(Message::agent_text(format!(
                    "triaged request to `{entry_agent}`"
                ))),
            )
            .await?;

        let run_result = self
            .router
            .run(&entry_agent, message, ContextVariables::new())
            .await?;

        for (idx, mut art) in run_result.artifacts.into_iter().enumerate() {
            art.index = idx;
            art.append = Some(false);
            art.last_chunk = Some(true);
            emitter.emit_artifact_chunk(art).await?;
        }

        let summary_art = Artifact::text(
            "swarm-response.txt",
            run_result.final_message.combined_text(),
            999,
        );
        emitter.emit_artifact_chunk(summary_art).await?;
        emitter
            .emit_status(TaskState::Completed, Some(run_result.final_message))
            .await?;
        Ok(())
    }
}
