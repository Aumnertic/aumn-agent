//! CrewAI-Inspired Role-Based Autonomous Team (`RoleCrew`) — Persona Synthesis (Role, Goal,
//! Backstory), Shared Working Memory Notes, Peer Delegation Requests (`DELEGATE_TO: <role>`),
//! and Structured Deliverable Verification.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::a2a_swarm::error::{A2aError, A2aResult};
use crate::a2a_swarm::message::{Artifact, Message};
use crate::a2a_swarm::topology::handoff::ContextVariables;
use crate::a2a_swarm::topology::{
    AgentId, ExecutionStepTrace, SwarmAgent, SwarmTurnInput, TokenUsageDelta,
};

/// CrewAI-style rich role persona wrapping an underlying [`SwarmAgent`].
#[derive(Clone)]
pub struct CrewMemberSpec {
    /// Underlying execution agent.
    pub agent: Arc<dyn SwarmAgent>,
    /// Functional job title (e.g., `"Senior Security Researcher"`).
    pub role_title: String,
    /// Primary objective guiding the member's decisions.
    pub personal_goal: String,
    /// Domain expertise backstory framing the member's reasoning style.
    pub backstory: String,
    /// Whether this crew member is permitted to delegate sub-questions to peers mid-task.
    pub allow_delegation: bool,
}

impl CrewMemberSpec {
    /// Constructs a new [`CrewMemberSpec`].
    pub fn new(
        agent: Arc<dyn SwarmAgent>,
        role_title: impl Into<String>,
        personal_goal: impl Into<String>,
        backstory: impl Into<String>,
    ) -> Self {
        Self {
            agent,
            role_title: role_title.into(),
            personal_goal: personal_goal.into(),
            backstory: backstory.into(),
            allow_delegation: true,
        }
    }

    /// Enables or disables peer delegation for this member.
    pub fn with_delegation(mut self, enabled: bool) -> Self {
        self.allow_delegation = enabled;
        self
    }

    fn format_persona_header(&self, peer_roles: &[(&str, &str)]) -> String {
        let mut out = format!(
            "[Role: {} | Agent: `{}`]\nGoal: {}\nBackstory: {}\n",
            self.role_title,
            self.agent.id(),
            self.personal_goal,
            self.backstory
        );
        if self.allow_delegation && !peer_roles.is_empty() {
            out.push_str(
                "Available Peers (emit `DELEGATE_TO: <agent_id> | <question>` on first line to consult):\n",
            );
            for (pid, ptitle) in peer_roles {
                if *pid != self.agent.id() {
                    out.push_str(&format!("- `{pid}` ({ptitle})\n"));
                }
            }
        }
        out
    }
}

/// Assignment item scheduled inside a [`RoleCrew`] mission.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrewAssignment {
    /// Unique assignment ID.
    pub assignment_id: String,
    /// Detailed task description.
    pub description: String,
    /// Expected deliverable format & quality criteria.
    pub expected_output: String,
    /// Assigned primary crew member's `agent_id`.
    pub owner_agent_id: AgentId,
    /// Earlier `assignment_id`s whose outputs are injected as context into this assignment.
    pub context_assignments: Vec<String>,
}

impl CrewAssignment {
    /// Creates a new [`CrewAssignment`].
    pub fn new(
        assignment_id: impl Into<String>,
        owner_agent_id: impl Into<String>,
        description: impl Into<String>,
        expected_output: impl Into<String>,
    ) -> Self {
        Self {
            assignment_id: assignment_id.into(),
            description: description.into(),
            expected_output: expected_output.into(),
            owner_agent_id: owner_agent_id.into(),
            context_assignments: Vec::new(),
        }
    }

    /// Injects outputs from specified prior assignments into this assignment's briefing.
    pub fn with_context_from<I, S>(mut self, prior_ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.context_assignments = prior_ids.into_iter().map(Into::into).collect();
        self
    }
}

/// Record of a mid-assignment peer consultation (`owner -> helper -> owner`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerDelegationEvent {
    /// Assignment during which delegation occurred.
    pub assignment_id: String,
    /// Requesting crew member ID.
    pub requester_id: AgentId,
    /// Consulted peer crew member ID.
    pub delegate_id: AgentId,
    /// Sub-question asked.
    pub question: String,
    /// Answer returned by the consulted peer.
    pub response: String,
}

/// Final mission summary produced by [`RoleCrew::kickoff`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrewMissionReport {
    /// Mission name.
    pub mission_name: String,
    /// Final output per `assignment_id`.
    pub assignment_outputs: BTreeMap<String, String>,
    /// Chronological shared crew memory notes accumulated across assignments.
    pub shared_memory_notes: Vec<String>,
    /// Mid-assignment peer consultations executed.
    pub delegations: Vec<PeerDelegationEvent>,
    /// Final deliverable message of the last assignment.
    pub final_deliverable: Message,
    /// Artifacts produced across all assignments.
    pub artifacts: Vec<Artifact>,
    /// Merged context variables.
    pub context: ContextVariables,
    /// Step traces.
    pub traces: Vec<ExecutionStepTrace>,
    /// Aggregated token and latency usage.
    pub total_usage: TokenUsageDelta,
}

/// CrewAI-style role-driven multi-agent mission executor with peer consultation and shared memory.
pub struct RoleCrew {
    mission_name: String,
    members: BTreeMap<AgentId, CrewMemberSpec>,
    assignments: Vec<CrewAssignment>,
    max_delegations_per_assignment: usize,
}

impl RoleCrew {
    /// Creates a new [`RoleCrew`] for `mission_name`.
    pub fn new(mission_name: impl Into<String>) -> Self {
        Self {
            mission_name: mission_name.into(),
            members: BTreeMap::new(),
            assignments: Vec::new(),
            max_delegations_per_assignment: 2,
        }
    }

    /// Sets the maximum peer consultation hops allowed per assignment.
    pub fn with_max_delegations(mut self, limit: usize) -> Self {
        self.max_delegations_per_assignment = limit;
        self
    }

    /// Adds a [`CrewMemberSpec`], rejecting duplicate agent IDs.
    pub fn add_member(&mut self, member: CrewMemberSpec) -> A2aResult<&mut Self> {
        let id = member.agent.id().trim().to_owned();
        if id.is_empty() || self.members.contains_key(&id) {
            return Err(A2aError::Orchestration(format!(
                "invalid or duplicate crew member ID `{id}`"
            )));
        }
        self.members.insert(id, member);
        Ok(self)
    }

    /// Appends a [`CrewAssignment`], verifying that `owner_agent_id` is a registered crew member.
    pub fn add_assignment(&mut self, assignment: CrewAssignment) -> A2aResult<&mut Self> {
        if !self.members.contains_key(&assignment.owner_agent_id) {
            return Err(A2aError::Orchestration(format!(
                "assignment `{}` references unknown crew member `{}`",
                assignment.assignment_id, assignment.owner_agent_id
            )));
        }
        if self
            .assignments
            .iter()
            .any(|a| a.assignment_id == assignment.assignment_id)
        {
            return Err(A2aError::Orchestration(format!(
                "duplicate assignment_id `{}`",
                assignment.assignment_id
            )));
        }
        self.assignments.push(assignment);
        Ok(self)
    }

    /// Executes all crew assignments in sequence, honoring mid-task `DELEGATE_TO:` peer
    /// consultations and propagating shared working-memory takeaways.
    pub async fn kickoff(&self, mut context: ContextVariables) -> A2aResult<CrewMissionReport> {
        if self.assignments.is_empty() {
            return Err(A2aError::Orchestration(
                "cannot kickoff RoleCrew with zero assignments".to_owned(),
            ));
        }

        let peer_roles: Vec<(&str, &str)> = self
            .members
            .iter()
            .map(|(id, m)| (id.as_str(), m.role_title.as_str()))
            .collect();

        let mut assignment_outputs: BTreeMap<String, String> = BTreeMap::new();
        let mut shared_memory_notes: Vec<String> = Vec::new();
        let mut delegations: Vec<PeerDelegationEvent> = Vec::new();
        let mut artifacts = Vec::new();
        let mut traces = Vec::new();
        let mut total_usage = TokenUsageDelta::default();
        let mut final_deliverable = Message::agent_text("");

        for assign in &self.assignments {
            let owner = &self.members[&assign.owner_agent_id];
            let mut prior_ctx = BTreeMap::new();
            for dep_id in &assign.context_assignments {
                if let Some(val) = assignment_outputs.get(dep_id) {
                    prior_ctx.insert(dep_id.clone(), val.clone());
                }
            }

            let mut consult_notes: Vec<String> = Vec::new();
            let max_loops = if owner.allow_delegation {
                self.max_delegations_per_assignment + 1
            } else {
                1
            };

            let mut accepted_text = String::new();

            for hop in 0..max_loops {
                let prompt = build_crew_prompt(
                    owner,
                    &peer_roles,
                    assign,
                    &prior_ctx,
                    &shared_memory_notes,
                    &consult_notes,
                );
                let out = owner
                    .agent
                    .execute_turn(SwarmTurnInput {
                        turn_index: traces.len(),
                        instruction: Message::user_text(prompt),
                        visible_history: Vec::new(),
                        context: context.clone(),
                        upstream_outputs: prior_ctx.clone(),
                    })
                    .await?;

                total_usage.accumulate(out.usage);
                context.merge_from(&out.context_updates);
                artifacts.extend(out.artifacts.clone());
                traces.push(ExecutionStepTrace::from_output(
                    traces.len(),
                    "role_crew",
                    &out,
                ));

                let text = out.message.combined_text();
                if hop + 1 < max_loops
                    && owner.allow_delegation
                    && let Some((target_id, question)) = parse_delegation_directive(&text)
                    && target_id != owner.agent.id()
                    && let Some(helper) = self.members.get(&target_id)
                {
                    let helper_prompt = format!(
                        "{}\nPeer Consultation from `{}` ({}):\nQuestion: {question}",
                        helper.format_persona_header(&[]),
                        owner.agent.id(),
                        owner.role_title
                    );
                    let helper_out = helper
                        .agent
                        .execute_turn(SwarmTurnInput {
                            turn_index: traces.len(),
                            instruction: Message::user_text(helper_prompt),
                            visible_history: Vec::new(),
                            context: context.clone(),
                            upstream_outputs: prior_ctx.clone(),
                        })
                        .await?;
                    total_usage.accumulate(helper_out.usage);
                    context.merge_from(&helper_out.context_updates);
                    artifacts.extend(helper_out.artifacts.clone());
                    traces.push(ExecutionStepTrace::from_output(
                        traces.len(),
                        "role_crew-delegate",
                        &helper_out,
                    ));
                    let answer = helper_out.message.combined_text();
                    consult_notes.push(format!("Peer `{target_id}` answered: {answer}"));
                    delegations.push(PeerDelegationEvent {
                        assignment_id: assign.assignment_id.clone(),
                        requester_id: owner.agent.id().to_owned(),
                        delegate_id: target_id,
                        question,
                        response: answer,
                    });
                    continue;
                }

                accepted_text = text;
                final_deliverable = out.message;
                break;
            }

            shared_memory_notes.push(format!(
                "[{} / {}]: {}",
                assign.assignment_id,
                owner.role_title,
                crate::a2a_swarm::topology::truncate_utf8_safe(&accepted_text, 160)
            ));
            assignment_outputs.insert(assign.assignment_id.clone(), accepted_text);
        }

        Ok(CrewMissionReport {
            mission_name: self.mission_name.clone(),
            assignment_outputs,
            shared_memory_notes,
            delegations,
            final_deliverable,
            artifacts,
            context,
            traces,
            total_usage,
        })
    }
}

fn build_crew_prompt(
    owner: &CrewMemberSpec,
    peer_roles: &[(&str, &str)],
    assign: &CrewAssignment,
    prior_ctx: &BTreeMap<String, String>,
    shared_notes: &[String],
    consult_notes: &[String],
) -> String {
    let mut buf = owner.format_persona_header(peer_roles);
    buf.push_str(&format!(
        "\n### Assignment `{}`:\n{}\nExpected Output: {}\n",
        assign.assignment_id, assign.description, assign.expected_output
    ));
    if !prior_ctx.is_empty() {
        buf.push_str("\n### Context From Upstream Assignments:\n");
        for (k, v) in prior_ctx {
            buf.push_str(&format!("- `{k}`: {v}\n"));
        }
    }
    if !shared_notes.is_empty() {
        buf.push_str("\n### Shared Crew Working Memory:\n");
        for note in shared_notes.iter().rev().take(5).rev() {
            buf.push_str(&format!("- {note}\n"));
        }
    }
    if !consult_notes.is_empty() {
        buf.push_str("\n### Completed Peer Consultations (now produce final deliverable):\n");
        for cn in consult_notes {
            buf.push_str(&format!("- {cn}\n"));
        }
    }
    buf
}

fn parse_delegation_directive(text: &str) -> Option<(String, String)> {
    let first_line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let upper = first_line.to_ascii_uppercase();
    if !upper.starts_with("DELEGATE_TO:") {
        return None;
    }
    let rest = first_line["DELEGATE_TO:".len()..].trim();
    let (raw_target, raw_question) = rest.split_once('|')?;
    let target = raw_target.trim().trim_matches('`').to_owned();
    let question = raw_question.trim().to_owned();
    if target.is_empty() || question.is_empty() {
        None
    } else {
        Some((target, question))
    }
}
