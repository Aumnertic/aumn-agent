//! Async unit & live TCP A2A bridge tests for `HandoffRouter`, `SupervisorOrchestrator`,
//! `CrewPipeline`, `RemoteA2aSwarmAgent`, and `HandoffRouterA2aHandler`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::a2a_swarm::agent_card::{AgentCapabilities, AgentCard, AgentSkill};
use crate::a2a_swarm::client::A2aClient;
use crate::a2a_swarm::jsonrpc::TaskSendParams;
use crate::a2a_swarm::message::Message;
use crate::a2a_swarm::server::A2aServer;
use crate::a2a_swarm::task::TaskState;
use crate::a2a_swarm::topology::a2a_adapter::{HandoffRouterA2aHandler, RemoteA2aSwarmAgent};
use crate::a2a_swarm::topology::handoff::{
    ContextValue, ContextVariables, HandoffEdgePolicy, HandoffGuard, HandoffRouter,
    HandoffRouterConfig, HandoffTranscriptFilter,
};
use crate::a2a_swarm::topology::pipeline::{CrewPipeline, PipelineStage};
use crate::a2a_swarm::topology::supervisor::{
    SubTaskPlan, SubTaskSpec, SupervisorConfig, SupervisorOrchestrator,
};
use crate::a2a_swarm::topology::{
    AgentRoster, FunctionalSwarmAgent, SwarmTurnOutput, TokenUsageDelta,
};

fn make_skill(id: &str, tags: &[&str]) -> AgentSkill {
    AgentSkill::builder(id, id, format!("Skill {id}"))
        .tags(tags.iter().copied())
        .build()
}

#[tokio::test]
async fn handoff_router_enforces_guards_filters_context_and_completes_chain() {
    let mut roster = AgentRoster::new();

    let triage = FunctionalSwarmAgent::new(
        "triage",
        "Triage Agent",
        vec![make_skill("triage", &["routing"])],
        |_input| {
            let mut delta = ContextVariables::new();
            delta.set_text("severity", "critical");
            delta.set_text("internal_secret", "top-secret-token");
            Ok(SwarmTurnOutput::handoff_to(
                "triage",
                "sec-ops",
                "Escalate CVE investigation",
                Some("security incident".to_owned()),
            )
            .with_context_updates(delta)
            .with_usage(TokenUsageDelta {
                prompt_tokens: 40,
                completion_tokens: 20,
                latency_ms: 5,
                cost_micros_usd: 10,
            }))
        },
    );

    let sec_ops = FunctionalSwarmAgent::new(
        "sec-ops",
        "Security Specialist",
        vec![make_skill("security", &["cve", "audit"])],
        |input| {
            assert!(input.context.get("internal_secret").is_none());
            assert_eq!(input.context.get_str("severity"), Some("critical"));
            Ok(SwarmTurnOutput::text_reply(
                "sec-ops",
                "Patched CVE-2026-0001 cleanly",
            ))
        },
    );

    roster.register(Arc::new(triage)).expect("register triage");
    roster
        .register(Arc::new(sec_ops))
        .expect("register sec-ops");

    let mut router = HandoffRouter::new(
        roster,
        HandoffRouterConfig {
            strict_allowlist: true,
            ..Default::default()
        },
    );
    router
        .add_edge_policy(
            HandoffEdgePolicy::new("triage", "sec-ops")
                .with_guard(HandoffGuard::ContextEquals {
                    key: "severity".to_owned(),
                    expected: ContextValue::Text("critical".to_owned()),
                })
                .with_filter(HandoffTranscriptFilter::RedactContextKeys {
                    keys: vec!["internal_secret".to_owned()],
                }),
        )
        .expect("add edge");

    let entry = router
        .triage_entry_agent("audit cve vulnerability", "triage")
        .expect("triage by skill tag");
    assert_eq!(entry, "sec-ops");

    let res = router
        .run(
            "triage",
            Message::user_text("Investigate production alert"),
            ContextVariables::new(),
        )
        .await
        .expect("handoff chain succeeds");
    assert_eq!(res.final_agent_id, "sec-ops");
    assert_eq!(res.hops.len(), 1);
    assert_eq!(
        res.final_message.combined_text(),
        "Patched CVE-2026-0001 cleanly"
    );
    assert_eq!(res.total_usage.total_tokens(), 60);
}

#[tokio::test]
async fn supervisor_orchestrator_schedules_dag_waves_and_critique_retries() {
    let mut workers = AgentRoster::new();
    let flaky_counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&flaky_counter);

    workers
        .register(Arc::new(FunctionalSwarmAgent::new(
            "indexer",
            "Code Indexer",
            vec![make_skill("index", &["ast", "symbols"])],
            |_in| Ok(SwarmTurnOutput::text_reply("indexer", "indexed 42 modules")),
        )))
        .expect("register indexer");

    workers
        .register(Arc::new(FunctionalSwarmAgent::new(
            "verifier",
            "Patch Verifier",
            vec![make_skill("verify", &["tests", "qa"])],
            move |_in| {
                let call_no = counter_clone.fetch_add(1, Ordering::SeqCst);
                if call_no == 0 {
                    Ok(SwarmTurnOutput::text_reply(
                        "verifier",
                        "draft without keyword",
                    ))
                } else {
                    Ok(SwarmTurnOutput::text_reply(
                        "verifier",
                        "ALL_CHECKS_GREEN across workspace",
                    ))
                }
            },
        )))
        .expect("register verifier");

    let lead = Arc::new(FunctionalSwarmAgent::new(
        "lead",
        "Lead Architect",
        vec![],
        |input| {
            let count = input.upstream_outputs.len();
            Ok(SwarmTurnOutput::text_reply(
                "lead",
                format!("Synthesized {count} subtasks"),
            ))
        },
    ));

    let mut plan = SubTaskPlan::new("Ship verified release");
    plan.add_subtask(
        SubTaskSpec::new("scan", "Scan Symbols", "Index crate").with_skill_tags(["ast"]),
    )
    .expect("add scan");
    plan.add_subtask(
        SubTaskSpec::new("qa", "Run QA", "Verify build")
            .with_skill_tags(["qa"])
            .with_dependencies(["scan"])
            .with_quality_gate(["ALL_CHECKS_GREEN"], 0.7, 2),
    )
    .expect("add qa");

    let sup = SupervisorOrchestrator::new(Some(lead), workers, SupervisorConfig::default());
    let report = sup
        .execute_plan(&plan, ContextVariables::new())
        .await
        .expect("execute DAG plan");

    assert_eq!(
        report.execution_waves,
        vec![vec!["scan".to_owned()], vec!["qa".to_owned()]]
    );
    assert_eq!(report.subtask_results["qa"].attempts, 2);
    assert_eq!(
        report.synthesized_output.combined_text(),
        "Synthesized 2 subtasks"
    );
}

#[tokio::test]
async fn pipeline_and_remote_a2a_swarm_bridge_roundtrip_over_tcp() {
    // 1. Host a local HandoffRouter behind a real TCP A2aServer using HandoffRouterA2aHandler.
    let mut remote_roster = AgentRoster::new();
    remote_roster
        .register(Arc::new(FunctionalSwarmAgent::new(
            "sql-expert",
            "SQL Optimizer",
            vec![make_skill("sql", &["sqlite", "query"])],
            |input| {
                Ok(SwarmTurnOutput::text_reply(
                    "sql-expert",
                    format!(
                        "EXPLAIN_OK for `{}`",
                        input.instruction.combined_text()
                    ),
                ))
            },
        )))
        .unwrap();

    let remote_router = Arc::new(HandoffRouter::new(
        remote_roster,
        HandoffRouterConfig::default(),
    ));
    let card = AgentCard::builder(
        "RemoteSqlSwarm",
        "Remote A2A Swarm Mesh",
        "http://127.0.0.1:0",
        "1.0.0",
    )
    .capabilities(AgentCapabilities::full())
    .skill(make_skill("sql", &["sqlite", "query"]))
    .build()
    .unwrap();

    let server_handle = A2aServer::new(
        card,
        Arc::new(HandoffRouterA2aHandler::new(remote_router, "sql-expert")),
    )
    .spawn("127.0.0.1:0")
    .await
    .expect("spawn remote A2A swarm server");

    let client = Arc::new(A2aClient::new().unwrap());
    let discovered = client
        .discover_agent_card(&server_handle.base_url())
        .await
        .expect("discover remote card");

    // 2. Wrap the remote A2A peer as a local SwarmAgent inside a CrewPipeline!
    let remote_agent = RemoteA2aSwarmAgent::new("remote-sql", discovered, Arc::clone(&client));
    let mut local_roster = AgentRoster::new();
    local_roster
        .register(Arc::new(remote_agent))
        .expect("register remote agent");

    let mut pipe = CrewPipeline::new(local_roster);
    pipe.add_stage(PipelineStage::sequential(
        "optimize",
        "remote-sql",
        "Optimize {{goal}}",
    ))
    .unwrap();

    let rep = pipe
        .execute("SELECT * FROM a2a_tasks", ContextVariables::new())
        .await
        .expect("execute pipeline over remote A2A SSE");
    assert!(rep.final_output.combined_text().contains("EXPLAIN_OK"));

    // Unary tasks/send also succeeds directly against HandoffRouterA2aHandler.
    let task = client
        .send_task(
            &server_handle.base_url(),
            &TaskSendParams::new(Message::user_text("PRAGMA wal_checkpoint")),
        )
        .await
        .unwrap();
    assert_eq!(task.status.state, TaskState::Completed);

    server_handle.shutdown().await;
}
