//! Tests for PR 3 Collaborative Swarm Topologies: `GroupChatManager`, `BlackboardWorkspace` &
//! `BlackboardController`, `ContractNetCoordinator` (Vickrey + SLA fallback), `SwarmMeshBus`
//! (wildcard topics & request-reply), and `RoleCrew` (persona + peer consultation).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::a2a_swarm::agent_card::AgentSkill;
use crate::a2a_swarm::error::A2aResult;
use crate::a2a_swarm::message::Message;
use crate::a2a_swarm::topology::blackboard::{
    BlackboardController, BlackboardEntry, BlackboardWorkspace, BlackboardWrite, FactPattern,
    KnowledgeSource, spaces,
};
use crate::a2a_swarm::topology::contract_net::{
    AuctionMechanism, BidUtilityWeights, ContractNetCoordinator, ContractParticipant,
    ContractStatus, ContractorBid, SwarmAgentContractor, TaskAnnouncement,
};
use crate::a2a_swarm::topology::group_chat::{
    GroupChatConfig, GroupChatManager, GroupChatStopReason, SpeakerSelectionStrategy,
};
use crate::a2a_swarm::topology::handoff::ContextVariables;
use crate::a2a_swarm::topology::mesh_bus::{MeshEnvelope, SwarmMeshBus, topic_matches_pattern};
use crate::a2a_swarm::topology::role_crew::{CrewAssignment, CrewMemberSpec, RoleCrew};
use crate::a2a_swarm::topology::{AgentRoster, FunctionalSwarmAgent, SwarmTurnOutput};

fn make_skill(id: &str, tags: &[&str]) -> AgentSkill {
    AgentSkill::builder(id, id, format!("Skill {id}"))
        .tags(tags.iter().copied())
        .build()
}

#[tokio::test]
async fn group_chat_transition_graph_and_mentions_reach_consensus() {
    let mut roster = AgentRoster::new();
    roster
        .register(Arc::new(FunctionalSwarmAgent::new(
            "proposer",
            "Proposer",
            vec![make_skill("prop", &["design"])],
            |_in| {
                Ok(SwarmTurnOutput::text_reply(
                    "proposer",
                    "Drafted design; @critic please verify",
                ))
            },
        )))
        .expect("proposer");
    roster
        .register(Arc::new(FunctionalSwarmAgent::new(
            "critic",
            "Critic",
            vec![make_skill("crit", &["review"])],
            |_in| {
                Ok(SwarmTurnOutput::text_reply(
                    "critic",
                    "LGTM, consensus reached [RESOLVED]",
                ))
            },
        )))
        .expect("critic");

    let mut transitions = HashMap::new();
    transitions.insert("proposer".to_owned(), vec!["critic".to_owned()]);
    transitions.insert("critic".to_owned(), vec!["proposer".to_owned()]);

    let mgr = GroupChatManager::new(
        roster,
        SpeakerSelectionStrategy::TransitionGraph {
            allowed_transitions: transitions,
            is_allow_list: true,
        },
        GroupChatConfig::default(),
    );

    let report = mgr
        .run_session(
            Message::user_text("Design consensus protocol"),
            ContextVariables::new(),
        )
        .await
        .expect("group chat run");
    assert_eq!(
        report.stop_reason,
        GroupChatStopReason::TerminationPhraseMatched("[RESOLVED]".to_owned())
    );
    assert_eq!(report.transcript.len(), 3);
}

struct RootCauseKs;

#[async_trait]
impl KnowledgeSource for RootCauseKs {
    fn id(&self) -> &str {
        "ks-diagnosis"
    }
    fn priority(&self) -> u32 {
        25
    }
    fn trigger_pattern(&self) -> FactPattern {
        FactPattern::in_space(spaces::PROBLEM)
    }
    async fn contribute(
        &self,
        board: &BlackboardWorkspace,
        facts: &[BlackboardEntry],
    ) -> A2aResult<usize> {
        let p = &facts[0];
        board.write(
            BlackboardWrite::upsert(
                spaces::SOLUTION,
                "diagnosis",
                serde_json::json!({"cause": "mutex-contention"}),
                self.id(),
                0.95,
            )
            .with_provenance([p.entry_id.clone()])
            .with_tags(["verified"]),
        )?;
        Ok(1)
    }
}

#[tokio::test]
async fn blackboard_cas_provenance_and_agenda_solver_converge() {
    let board = BlackboardWorkspace::new();
    let problem = board
        .write(
            BlackboardWrite::upsert(
                spaces::PROBLEM,
                "inc-42",
                serde_json::json!({"p99_ms": 1800}),
                "alerting",
                1.0,
            )
            .with_expected_version(0),
        )
        .expect("CAS create");

    assert!(
        board
            .write(
                BlackboardWrite::upsert(
                    spaces::PROBLEM,
                    "inc-42",
                    serde_json::json!({}),
                    "stale",
                    0.4,
                )
                .with_expected_version(0)
            )
            .is_err()
    );

    let mut ctrl = BlackboardController::new(board.clone(), 8);
    ctrl.register_source(Arc::new(RootCauseKs));
    let goal = FactPattern::in_space(spaces::SOLUTION)
        .with_tag("verified")
        .with_min_confidence(0.9);
    let solve = ctrl
        .solve_until_quiescent(Some(&goal))
        .await
        .expect("solve");
    assert!(solve.goal_satisfied);
    let lineage = board
        .provenance_ancestors(&solve.solution_entries[0].entry_id)
        .unwrap();
    assert_eq!(lineage.len(), 1);
    assert_eq!(lineage[0].entry_id, problem.entry_id);
}

struct TimeoutContractor;

#[async_trait]
impl ContractParticipant for TimeoutContractor {
    fn contractor_id(&self) -> &str {
        "flaky-low-bidder"
    }
    async fn prepare_bid(&self, cfp: &TaskAnnouncement) -> A2aResult<Option<ContractorBid>> {
        Ok(Some(ContractorBid {
            cfp_id: cfp.cfp_id.clone(),
            contractor_id: self.contractor_id().to_owned(),
            proposed_cost_micros: 80,
            estimated_duration_ms: 15,
            skill_coverage: 1.0,
            confidence: 0.99,
            proposal_note: "cheapest".to_owned(),
        }))
    }
    async fn execute_contract(
        &self,
        _cfp: &TaskAnnouncement,
        _ctx: ContextVariables,
    ) -> A2aResult<SwarmTurnOutput> {
        tokio::time::sleep(Duration::from_millis(220)).await;
        Ok(SwarmTurnOutput::text_reply("flaky-low-bidder", "late"))
    }
}

#[tokio::test]
async fn contract_net_vickrey_auction_enforces_sla_and_retenders_on_timeout() {
    let mut cnp = ContractNetCoordinator::new(
        AuctionMechanism::VickreySecondPrice,
        BidUtilityWeights::default(),
        2,
    );
    cnp.register_contractor(Arc::new(TimeoutContractor))
        .unwrap();

    let solid = Arc::new(FunctionalSwarmAgent::new(
        "solid-rust",
        "Solid Contractor",
        vec![make_skill("rust", &["rust"])],
        |_in| {
            Ok(SwarmTurnOutput::text_reply(
                "solid-rust",
                "Delivered SLA_OK patch",
            ))
        },
    ));
    cnp.register_contractor(Arc::new(SwarmAgentContractor::new(solid, 400, 30, 0.93)))
        .unwrap();

    let cfp = TaskAnnouncement::new("Patch race", "Fix lock order", 1_000, 75)
        .with_required_skills(["rust"])
        .with_acceptance_criteria(["SLA_OK"]);

    let rep = cnp
        .announce_and_award(&cfp, ContextVariables::new())
        .await
        .expect("re-tender succeeds");
    assert_eq!(rep.fulfilled_by, "solid-rust");
    assert_eq!(rep.award_attempts.len(), 2);
    assert_eq!(rep.award_attempts[0].status, ContractStatus::Breached);
    assert_eq!(rep.award_attempts[1].status, ContractStatus::Fulfilled);
}

#[tokio::test]
async fn swarm_mesh_bus_routes_wildcards_and_correlated_request_reply() {
    assert!(topic_matches_pattern("swarm.*.done", "swarm.audit.done"));
    assert!(topic_matches_pattern("swarm.#", "swarm.a.b.c"));
    assert!(!topic_matches_pattern("swarm.*.done", "swarm.a.b.done"));

    let bus = SwarmMeshBus::default();
    let mut sub_all = bus.subscribe("observer", "swarm.rpc.#").unwrap();
    let mut sub_worker = bus.subscribe("worker-1", "swarm.rpc.echo").unwrap();

    let bus_responder = bus.clone();
    tokio::spawn(async move {
        if let Some(req) = sub_worker.recv().await {
            let _ = bus_responder.reply_to(
                &req,
                "worker-1",
                serde_json::json!({"echoed": req.payload}),
            );
        }
    });

    let reply = bus
        .request_reply(
            "swarm.rpc.echo",
            "caller-1",
            serde_json::json!({"ping": 7}),
            Duration::from_secs(2),
        )
        .await
        .expect("request_reply");
    assert_eq!(reply.sender_id, "worker-1");
    assert_eq!(reply.payload["echoed"]["ping"], 7);

    let observed = sub_all.try_recv().expect("wildcard observer got request");
    assert_eq!(observed.correlation_id, reply.correlation_id);
    assert_eq!(
        bus.replay_matching("#", Some(&reply.correlation_id)).len(),
        2
    );

    let root = MeshEnvelope::new("swarm.a", "ag", serde_json::json!({}));
    assert!(root.derive_child("swarm.b", "ag2", serde_json::json!({})).is_ok());
}

#[tokio::test]
async fn role_crew_executes_peer_consultation_and_propagates_shared_memory() {
    let writer = Arc::new(FunctionalSwarmAgent::new(
        "writer",
        "Tech Writer",
        vec![],
        |input| {
            let p = input.instruction.combined_text();
            if !p.contains("Completed Peer Consultations") {
                Ok(SwarmTurnOutput::text_reply(
                    "writer",
                    "DELEGATE_TO: auditor | Are all unsafe blocks forbidden?",
                ))
            } else {
                Ok(SwarmTurnOutput::text_reply(
                    "writer",
                    "Release Notes: #![forbid(unsafe_code)] verified across crate.",
                ))
            }
        },
    ));

    let auditor = Arc::new(FunctionalSwarmAgent::new(
        "auditor",
        "Security Auditor",
        vec![],
        |_in| {
            Ok(SwarmTurnOutput::text_reply(
                "auditor",
                "Yes, forbid(unsafe_code) is active at module root.",
            ))
        },
    ));

    let mut crew = RoleCrew::new("v1.0-security-release");
    crew.add_member(CrewMemberSpec::new(
        writer,
        "Lead Documentation Author",
        "Write accurate security release notes",
        "10 years documenting distributed Rust runtimes",
    ))
    .unwrap();
    crew.add_member(CrewMemberSpec::new(
        auditor,
        "Principal Rust Auditor",
        "Verify memory-safety invariants",
        "Compiler & static analysis specialist",
    ))
    .unwrap();

    crew.add_assignment(CrewAssignment::new(
        "rel-notes",
        "writer",
        "Draft the memory-safety section of the release notes",
        "Verified markdown summary",
    ))
    .unwrap();

    let report = crew
        .kickoff(ContextVariables::new())
        .await
        .expect("crew kickoff");
    assert_eq!(report.delegations.len(), 1);
    assert_eq!(report.delegations[0].delegate_id, "auditor");
    assert!(
        report
            .final_deliverable
            .combined_text()
            .contains("forbid(unsafe_code)")
    );
}

#[test]
fn sqlite_checkpoint_store_persists_blackboard_and_forks_time_travel_lineage() {
    use crate::a2a_swarm::topology::checkpoint::{SwarmCheckpointStore, TopologyCheckpoint};

    let board = BlackboardWorkspace::new();
    board
        .write(
            BlackboardWrite::upsert(
                spaces::HYPOTHESES,
                "h1",
                serde_json::json!({"idea": "index-scan"}),
                "planner",
                0.88,
            )
            .with_tags(["db"]),
        )
        .unwrap();

    let store = SwarmCheckpointStore::open_in_memory().expect("in-memory ckpt sqlite");
    let mut base_ctx = ContextVariables::new();
    base_ctx.set_text("branch", "mainline");

    let ckpt_0 = TopologyCheckpoint::from_blackboard(
        "sess-main",
        None,
        0,
        "after-hypothesis",
        &board,
        base_ctx,
    )
    .unwrap();
    store.save(&ckpt_0).expect("save ckpt_0");

    let mut patch = ContextVariables::new();
    patch.set_text("branch", "experiment-b");
    let forked = store
        .fork_from(&ckpt_0.checkpoint_id, "sess-fork", "forked-what-if", &patch)
        .expect("fork session");

    assert_eq!(forked.context.get_str("branch"), Some("experiment-b"));
    let restored_board = forked.restore_blackboard().expect("rehydrate blackboard");
    let h1 = restored_board
        .get(spaces::HYPOTHESES, "h1")
        .unwrap()
        .expect("entry restored");
    assert_eq!(h1.value["idea"], "index-scan");

    let chain = store
        .lineage_chain(&forked.checkpoint_id)
        .expect("lineage chain");
    assert_eq!(chain.len(), 2);
    assert_eq!(chain[0].checkpoint_id, ckpt_0.checkpoint_id);
    assert_eq!(
        store.list_session_timeline("sess-fork").unwrap().len(),
        1
    );
}
