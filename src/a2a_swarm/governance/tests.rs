//! Unit and algebraic convergence tests for `QuotaTree`, `CycleDetector` (Tarjan SCC deadlocks &
//! ping-pong oscillation), `VectorClock` / `HybridLogicalClock` / `CausalContext`, `LwwElementSet`,
//! `OrSet`, `CrdtJsonScratchpad`, `RgaSequence` / `RgaTextScratchpad`, `ReputationRouter`, and
//! `SwarmGovernor`.

use crate::a2a_swarm::agent_card::AgentSkill;
use crate::a2a_swarm::governance::SwarmGovernor;
use crate::a2a_swarm::governance::crdt_rga::{RgaSequence, RgaTextScratchpad};
use crate::a2a_swarm::governance::crdt_sets::{
    CrdtJsonScratchpad, LwwElementSet, LwwSetBias, OrSet,
};
use crate::a2a_swarm::governance::cycle_detector::{
    ConversationTurnSample, CycleDetector, CycleDetectorConfig, CycleIntervention,
};
use crate::a2a_swarm::governance::quota_tree::{QuotaNodeStatus, QuotaTree, ResourceBudget};
use crate::a2a_swarm::governance::reputation_router::{
    CapabilityRoutingPolicy, PeerHealthStatus, ReputationRouter, ReputationRouterConfig,
};
use crate::a2a_swarm::governance::vector_clock::{
    CausalContext, CausalRelation, Dot, HybridLogicalClock, VectorClock,
};
use crate::a2a_swarm::topology::TokenUsageDelta;

#[test]
fn quota_tree_enforces_conservation_leases_rebalancing_and_cascading_revocation() {
    let root_cap = ResourceBudget::new(10_000, 5_000, 60_000, 50);
    let mut tree = QuotaTree::new("coord", root_cap).with_soft_warning_ratio(0.80);

    tree.allocate_child("coord", "sup-a", ResourceBudget::new(6_000, 3_000, 30_000, 20))
        .expect("allocate sup-a");
    tree.allocate_child("coord", "sup-b", ResourceBudget::new(3_000, 1_500, 20_000, 15))
        .expect("allocate sup-b");

    // Over-allocating beyond parent's remaining 1_000 tokens must fail!
    assert!(
        tree.allocate_child("coord", "sup-c", ResourceBudget::new(2_000, 100, 100, 1))
            .is_err()
    );

    tree.allocate_child("sup-a", "worker-a1", ResourceBudget::new(2_000, 1_000, 10_000, 8))
        .expect("allocate worker-a1");
    tree.allocate_child("sup-a", "worker-a2", ResourceBudget::new(2_000, 1_000, 10_000, 8))
        .expect("allocate worker-a2");

    // Acquire and settle a lease on worker-a1 pushing it above 80% warning ratio (1_700 / 2_000).
    let lease = tree
        .acquire_lease("worker-a1", ResourceBudget::new(1_800, 500, 2_000, 2))
        .expect("acquire lease");
    let rem = tree
        .commit_lease(&lease.lease_id, ResourceBudget::new(1_700, 450, 1_500, 2))
        .expect("commit with 100-token refund");
    assert_eq!(rem.tokens, 300);
    assert!(tree.is_near_exhaustion("worker-a1"));

    // Rebalance siblings under `sup-a`: reclaims 50% of idle `worker-a2` (1_000 tokens) -> `worker-a1`!
    let moved = tree
        .rebalance_siblings("sup-a", 0.50)
        .expect("rebalance siblings");
    assert_eq!(moved.tokens, 1_000);
    assert_eq!(tree.get_node("worker-a1").unwrap().ceiling.tokens, 3_000);
    assert_eq!(tree.get_node("worker-a2").unwrap().ceiling.tokens, 1_000);

    // Cascading revocation of `sup-a` revokes `sup-a`, `worker-a1`, and `worker-a2` and refunds parent!
    let active_lease = tree
        .acquire_lease("worker-a2", ResourceBudget::new(400, 100, 500, 1))
        .unwrap();
    let revoked_cnt = tree
        .revoke_subtree("sup-a", "budget policy cancel")
        .expect("revoke subtree");
    assert_eq!(revoked_cnt, 3);
    assert!(matches!(
        tree.get_node("worker-a1").unwrap().status,
        QuotaNodeStatus::Revoked { .. }
    ));
    assert!(tree.commit_lease(&active_lease.lease_id, ResourceBudget::default()).is_err());
    assert!(
        tree.acquire_lease("worker-a1", ResourceBudget::new(10, 1, 1, 0))
            .is_err()
    );
}

#[test]
fn cycle_detector_finds_tarjan_wait_deadlocks_and_ping_pong_oscillations() {
    let mut detector = CycleDetector::new(CycleDetectorConfig {
        history_window: 24,
        soft_oscillation_repeats: 3,
        hard_stagnation_repeats: 4,
        max_period: 3,
        semantic_repetition_threshold: 0.85,
    });

    // 1. 3-agent wait-for cycle: A (prio 10) -> B (prio 2) -> C (prio 8) -> A
    assert_eq!(
        detector.register_wait("agent-a", "agent-b", "lock-1", 10),
        CycleIntervention::Healthy
    );
    assert_eq!(
        detector.register_wait("agent-b", "agent-c", "lock-2", 2),
        CycleIntervention::Healthy
    );
    let deadlock = detector.register_wait("agent-c", "agent-a", "lock-3", 8);
    match deadlock {
        CycleIntervention::AbortDeadlockVictim {
            cycle_path,
            victim_agent,
            victim_resource_tag,
        } => {
            assert_eq!(cycle_path.len(), 4);
            assert_eq!(victim_agent, "agent-b");
            assert_eq!(victim_resource_tag, "lock-2");
        }
        other => panic!("expected AbortDeadlockVictim, got {other:?}"),
    }

    detector.clear_wait("agent-b", "agent-c");
    assert_eq!(detector.detect_deadlock(), CycleIntervention::Healthy);
    detector.clear_all_waits_for("agent-a");
    detector.clear_all_waits_for("agent-c");

    // 2. Period-2 ping-pong: 3 repeats with evolving state -> soft moderator prompt; 4 repeats stagnant -> hard break!
    let mut last_verdict = CycleIntervention::Healthy;
    for turn in 0..6 {
        let speaker = if turn % 2 == 0 { "alpha" } else { "beta" };
        last_verdict = detector.observe_turn(ConversationTurnSample {
            turn_index: turn,
            from_agent: speaker.to_owned(),
            to_agent: None,
            content: format!("step {turn} progress"),
            state_fingerprint: format!("fp-{turn}"),
        });
    }
    assert!(matches!(
        last_verdict,
        CycleIntervention::InjectModeratorPrompt { period: 2, .. }
    ));

    let mut stag_detector = CycleDetector::new(CycleDetectorConfig::default());
    let mut hard_verdict = CycleIntervention::Healthy;
    for turn in 0..8 {
        let speaker = if turn % 2 == 0 { "alpha" } else { "beta" };
        hard_verdict = stag_detector.observe_turn(ConversationTurnSample {
            turn_index: turn,
            from_agent: speaker.to_owned(),
            to_agent: None,
            content: "handing back unchanged".to_owned(),
            state_fingerprint: "frozen-hash".to_owned(),
        });
    }
    assert!(matches!(
        hard_verdict,
        CycleIntervention::ForceBreakLoop { .. }
    ));
}

#[test]
fn vector_clock_hlc_lww_set_and_delta_orset_converge_under_concurrent_mutations() {
    let mut vc_a = VectorClock::new();
    let mut vc_b = VectorClock::new();
    vc_a.increment("r1");
    vc_b.increment("r2");
    assert_eq!(vc_a.compare_causal(&vc_b), CausalRelation::Concurrent);
    vc_a.merge(&vc_b);
    assert_eq!(vc_a.compare_causal(&vc_b), CausalRelation::HappenedAfter);

    // Out-of-order CausalContext dot compaction
    let mut ctx = CausalContext::new();
    ctx.insert_dot(Dot::new("r1", 3));
    ctx.insert_dot(Dot::new("r1", 1));
    assert_eq!(ctx.detached_dot_count(), 1);
    ctx.insert_dot(Dot::new("r1", 2));
    assert_eq!(ctx.detached_dot_count(), 0);
    assert_eq!(ctx.frontier().get("r1"), 3);

    // LWW-Element-Set add-bias vs remove-bias on identical timestamp
    let mut hlc = HybridLogicalClock::new("r1", 1_000);
    let ts1 = hlc.tick(1_000);
    let mut lww_add = LwwElementSet::new(LwwSetBias::AddWins);
    lww_add.add("item", ts1.clone());
    lww_add.remove("item", ts1.clone());
    assert!(lww_add.contains(&"item"));

    let mut lww_rem = LwwElementSet::new(LwwSetBias::RemoveWins);
    lww_rem.add("item", ts1.clone());
    lww_rem.remove("item", ts1);
    assert!(!lww_rem.contains(&"item"));

    // Observed-Remove Set (OR-Set) Add-Wins under concurrent add & remove + out-of-order delta sync!
    let mut r1 = OrSet::new("replica-1");
    let mut r2 = OrSet::new("replica-2");

    let d_init = r1.add("shared-tool".to_owned());
    r2.apply_delta(&d_init);
    assert!(r2.contains(&"shared-tool".to_owned()));

    // Concurrent: r1 removes "shared-tool" while r2 re-adds "shared-tool" + adds "extra"!
    let d_rem = r1.remove(&"shared-tool".to_owned());
    let d_readd = r2.add("shared-tool".to_owned());
    let d_extra = r2.add("extra".to_owned());

    // Apply deltas in opposite orders + duplicate delivery (idempotence & commutativity).
    r1.apply_delta(&d_extra);
    r1.apply_delta(&d_readd);
    r1.apply_delta(&d_readd);

    r2.apply_delta(&d_rem);
    r2.apply_delta(&d_rem);

    assert_eq!(r1.elements(), r2.elements());
    assert_eq!(
        r1.elements(),
        vec!["extra".to_owned(), "shared-tool".to_owned()]
    );

    // JSON Scratchpad merge
    let mut pad_a = CrdtJsonScratchpad::new("a", 5_000);
    let mut pad_b = CrdtJsonScratchpad::new("b", 5_000);
    pad_a.put("plan", serde_json::json!({"v": 1}), 5_010);
    pad_b.put("plan", serde_json::json!({"v": 2}), 5_020);
    pad_a.merge(&pad_b, 5_030);
    pad_b.merge(&pad_a, 5_030);
    assert_eq!(pad_a.snapshot_map(), pad_b.snapshot_map());
    assert_eq!(pad_a.get("plan").unwrap()["v"], 2);
}

#[test]
fn rga_sequence_and_text_scratchpad_converge_across_all_op_arrival_permutations() {
    let mut doc_a = RgaTextScratchpad::new("agent-a", 1_000);
    let mut doc_b = RgaTextScratchpad::new("agent-b", 1_000);

    let seed_ops = doc_a.insert_str(0, "fn main() {}", 1_000).unwrap();
    doc_b.apply_ops(seed_ops.clone(), 1_000);
    assert_eq!(doc_a.text(), "fn main() {}");
    assert_eq!(doc_b.text(), "fn main() {}");

    // Concurrent edits inside `{}` at offset 11!
    let ops_a = doc_a.insert_str(11, " let x = 1; ", 1_010).unwrap();
    let ops_b = doc_b.insert_str(11, " let y = 2; ", 1_020).unwrap();
    let del_a = doc_a.delete_range(0, 2, 1_025).unwrap(); // delete "fn"

    // Apply in normal order on A & B
    doc_a.apply_ops(ops_b.clone(), 1_030);
    doc_b.apply_ops(ops_a.clone(), 1_030);
    doc_b.apply_ops(del_a.clone(), 1_030);

    assert_eq!(doc_a.text(), doc_b.text());
    // Verify non-interleaving of concurrent block inserts!
    assert!(doc_a.text().contains("let x = 1;"));
    assert!(doc_a.text().contains("let y = 2;"));

    // Apply ALL operations in REVERSE order to a fresh replica C (testing out-of-order causal buffering
    // where deletes and child inserts arrive BEFORE their `origin_left` parent anchors!).
    let mut all_ops = Vec::new();
    all_ops.extend(seed_ops);
    all_ops.extend(ops_a);
    all_ops.extend(ops_b);
    all_ops.extend(del_a);
    all_ops.reverse();

    let mut doc_c = RgaTextScratchpad::new("agent-c", 1_000);
    doc_c.apply_ops(all_ops, 1_050);
    assert_eq!(doc_c.text(), doc_a.text());

    // Tombstone GC once causal stability frontier advances past 2_000ms
    let mut seq = RgaSequence::new("r1", 100);
    seq.insert_at(0, "keep", 100).unwrap();
    seq.insert_at(1, "drop", 110).unwrap();
    seq.delete_at(1, 120).unwrap();
    let horizon = HybridLogicalClock::new("z", 500).tick(500);
    assert_eq!(seq.gc_stable_tombstones(&horizon), 1);
    assert_eq!(seq.to_vec(), vec!["keep"]);
}

#[test]
fn reputation_router_and_swarm_governor_quarantine_failing_peers_and_recover_via_probation() {
    let rust_skill = AgentSkill::builder("rust", "Rust", "Rust coding")
        .tags(["rust", "crdt"])
        .build();

    let mut gov = SwarmGovernor::new(
        "node-1",
        "root",
        ResourceBudget::new(50_000, 10_000, 120_000, 100),
    );
    gov.quotas
        .allocate_child("root", "fast-flaky", ResourceBudget::new(10_000, 2_000, 30_000, 20))
        .unwrap();
    gov.quotas
        .allocate_child("root", "steady-pro", ResourceBudget::new(10_000, 2_000, 30_000, 20))
        .unwrap();

    gov.router.register_skills(
        "fast-flaky",
        Some("http://127.0.0.1:9001".to_owned()),
        vec![rust_skill.clone()],
        1_000,
    );
    gov.router.register_skills(
        "steady-pro",
        Some("http://127.0.0.1:9002".to_owned()),
        vec![rust_skill],
        1_000,
    );

    // 3 consecutive failures on `fast-flaky` must trip Quarantine!
    for step in 0..3 {
        let ticket = gov
            .admit_turn(
                ConversationTurnSample {
                    turn_index: step,
                    from_agent: "fast-flaky".to_owned(),
                    to_agent: None,
                    content: format!("attempt {step}"),
                    state_fingerprint: format!("s-{step}"),
                },
                ResourceBudget::new(500, 100, 500, 1),
            )
            .unwrap();
        gov.settle_turn(
            ticket,
            "fast-flaky",
            false,
            0.2,
            TokenUsageDelta {
                prompt_tokens: 200,
                completion_tokens: 100,
                latency_ms: 80,
                cost_micros_usd: 50,
            },
            1,
        )
        .unwrap();
    }

    assert!(matches!(
        gov.router.get_entry("fast-flaky").unwrap().status,
        PeerHealthStatus::Quarantined { .. }
    ));

    // Routing for `["rust"]` must now select `steady-pro` under UCB1 & Thompson Sampling!
    for i in 0..5 {
        gov.router
            .record_outcome("steady-pro", true, 0.95, 120, 2_000 + i * 10)
            .unwrap();
    }
    let ucb_pick = gov
        .route_capable_agent(
            &["rust".to_owned()],
            CapabilityRoutingPolicy::Ucb1 { exploration_c: 0.5 },
            2_500,
        )
        .unwrap();
    assert_eq!(ucb_pick.agent_id, "steady-pro");

    let ts_pick = gov
        .route_capable_agent(
            &["rust".to_owned()],
            CapabilityRoutingPolicy::ThompsonSampling { seed: 42 },
            2_500,
        )
        .unwrap();
    assert_eq!(ts_pick.agent_id, "steady-pro");

    // Advance clock past quarantine cooldown (30_000ms) -> `fast-flaky` enters `Probation`, and a
    // successful outcome restores it to `Healthy`!
    let mut standalone = ReputationRouter::new(ReputationRouterConfig {
        quarantine_failure_threshold: 2,
        quarantine_cooldown_ms: 5_000,
        ..Default::default()
    });
    standalone.register_skills("p1", None, vec![], 0);
    standalone.record_outcome("p1", false, 0.0, 50, 100).unwrap();
    standalone.record_outcome("p1", false, 0.0, 50, 200).unwrap();
    assert!(standalone.select_route(&[], false, CapabilityRoutingPolicy::GreedyPosterior, 1_000).is_err());

    let probe = standalone
        .select_route(&[], false, CapabilityRoutingPolicy::GreedyPosterior, 6_000)
        .expect("recovered to probation after cooldown");
    assert!(probe.is_probation_probe);
    standalone.record_outcome("p1", true, 0.9, 40, 6_100).unwrap();
    assert_eq!(
        standalone.get_entry("p1").unwrap().status,
        PeerHealthStatus::Healthy
    );
}

#[tokio::test]
async fn phi_accrual_detector_bulkhead_lanes_and_speculative_hedger_protect_tail_latency() {
    use std::sync::Arc;
    use std::time::Duration;
    use crate::a2a_swarm::governance::fault_tolerance::{
        BulkheadRegistry, PhiAccrualDetector, SpeculativeHedger,
    };
    use crate::a2a_swarm::message::Message;
    use crate::a2a_swarm::topology::{FunctionalSwarmAgent, SwarmTurnInput, SwarmTurnOutput};

    // 1. Phi-Accrual detector: steady 100ms heartbeats -> alive at +150ms, suspected failed at +2_000ms!
    let mut phi = PhiAccrualDetector::new(6.0, 100.0);
    for step in 0..10 {
        phi.record_heartbeat("worker-1", step * 100);
    }
    assert!(phi.is_alive("worker-1", 1_020));
    assert!(!phi.is_alive("worker-1", 3_000));
    assert_eq!(phi.suspected_failed_agents(3_000).len(), 1);

    // 2. Bulkhead concurrency isolation lane
    let mut bulkheads = BulkheadRegistry::new();
    bulkheads.configure_lane("heavy-compile", 1, Duration::from_millis(25));
    let held_permit = bulkheads.acquire("heavy-compile").await.expect("slot 1");
    assert_eq!(bulkheads.available_permits("heavy-compile"), Some(0));
    assert!(bulkheads.acquire("heavy-compile").await.is_err());
    drop(held_permit);
    assert_eq!(bulkheads.available_permits("heavy-compile"), Some(1));

    // 3. SpeculativeHedger launches backup when primary stalls and returns fast backup result!
    struct StalledPrimary;
    #[async_trait::async_trait]
    impl crate::a2a_swarm::topology::SwarmAgent for StalledPrimary {
        fn id(&self) -> &str {
            "slow-primary"
        }
        fn name(&self) -> &str {
            "Slow"
        }
        fn skills(&self) -> &[crate::a2a_swarm::agent_card::AgentSkill] {
            &[]
        }
        async fn execute_turn(&self, _in: SwarmTurnInput) -> crate::a2a_swarm::error::A2aResult<SwarmTurnOutput> {
            tokio::time::sleep(Duration::from_millis(400)).await;
            Ok(SwarmTurnOutput::text_reply("slow-primary", "primary-late"))
        }
    }

    let fast_backup = Arc::new(FunctionalSwarmAgent::new(
        "fast-backup",
        "Backup",
        vec![],
        |_in| Ok(SwarmTurnOutput::text_reply("fast-backup", "hedged-fast-win")),
    ));

    let hedger = SpeculativeHedger::new(Duration::from_millis(30), Duration::from_secs(1));
    let outcome = hedger
        .execute_hedged(
            Arc::new(StalledPrimary),
            fast_backup,
            SwarmTurnInput::simple(Message::user_text("ping")),
        )
        .await
        .expect("hedged win");
    assert!(outcome.hedge_triggered);
    assert!(outcome.fulfilled_by_backup);
    assert_eq!(outcome.output.message.combined_text(), "hedged-fast-win");
}
