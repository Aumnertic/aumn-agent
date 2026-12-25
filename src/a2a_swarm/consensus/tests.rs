//! Comprehensive tests for Mixture-of-Agents (MoA), Self-Consistency Clustering, Dung Grounded &
//! DF-QuAD Argumentation Trees, Multi-Round Adversarial Debate, Swap-Mitigated Bradley-Terry
//! Rubric Judging, and Condorcet/Schulze/Borda/IRV/Confidence Voting.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::a2a_swarm::consensus::CandidateProposal;
use crate::a2a_swarm::consensus::argument_tree::{
    ArgumentNode, ArgumentNodeKind, ClaimRebuttalTree, GroundedLabel,
};
use crate::a2a_swarm::consensus::debate::{
    AdversarialDebateArena, DebateConfig, DebaterSeat, DebaterStance,
};
use crate::a2a_swarm::consensus::moa::{MoaConfig, MoaEngine, MoaLayerSpec};
use crate::a2a_swarm::consensus::rubric_judge::{
    EvaluationRubric, JudgeBallot, PairwiseDuelRecord, RubricCriterion, RubricJudgePanel,
    aggregate_panel_verdict,
};
use crate::a2a_swarm::consensus::self_consistency::{
    AnswerExtractionMode, SelfConsistencyClusterer, SelfConsistencyConfig,
};
use crate::a2a_swarm::consensus::voting::{RankedBallot, VotingEngine, VotingRule};
use crate::a2a_swarm::topology::handoff::ContextVariables;
use crate::a2a_swarm::topology::{
    AgentRoster, FunctionalSwarmAgent, SwarmTurnOutput, TokenUsageDelta,
};

#[tokio::test]
async fn moa_engine_prunes_critiqued_drafts_and_triggers_agreement_early_exit() {
    let mut roster = AgentRoster::new();
    roster
        .register(Arc::new(FunctionalSwarmAgent::new(
            "prop-a",
            "Proposer A",
            vec![],
            |_in| {
                Ok(SwarmTurnOutput::text_reply(
                    "prop-a",
                    "Use BTreeMap deterministic ordering for CRDT convergence",
                )
                .with_confidence(0.92))
            },
        )))
        .unwrap();
    roster
        .register(Arc::new(FunctionalSwarmAgent::new(
            "prop-b",
            "Proposer B",
            vec![],
            |_in| {
                Ok(SwarmTurnOutput::text_reply(
                    "prop-b",
                    "Use BTreeMap deterministic ordering for CRDT convergence",
                )
                .with_confidence(0.89))
            },
        )))
        .unwrap();
    roster
        .register(Arc::new(FunctionalSwarmAgent::new(
            "critic-1",
            "Critic 1",
            vec![],
            |_in| {
                Ok(SwarmTurnOutput::text_reply(
                    "critic-1",
                    "SCORE: 9.2\nStrong deterministic convergence guarantee.",
                )
                .with_confidence(0.95))
            },
        )))
        .unwrap();
    roster
        .register(Arc::new(FunctionalSwarmAgent::new(
            "synth",
            "Synthesizer",
            vec![],
            |_in| {
                Ok(SwarmTurnOutput::text_reply(
                    "synth",
                    "Final Synthesis: BTreeMap deterministic ordering ensures convergence.",
                ))
            },
        )))
        .unwrap();

    let layers = vec![
        MoaLayerSpec::new("L0", ["prop-a", "prop-b"])
            .with_critics(["critic-1"])
            .with_pruning(2, 0),
        MoaLayerSpec::new("L1-skipped-on-agreement", ["prop-a", "prop-b"]),
    ];
    let mut cfg = MoaConfig::new("synth");
    cfg.early_exit_agreement_threshold = 0.90;

    let engine = MoaEngine::new(roster, layers, cfg).expect("valid MoA engine");
    let report = engine
        .run("How to order CRDT entries?", ContextVariables::new())
        .await
        .expect("MoA run succeeds");

    assert!(report.diagnostics.early_stopped);
    assert_eq!(report.layers.len(), 1);
    assert!(
        report
            .synthesized_message
            .combined_text()
            .contains("Final Synthesis:")
    );
}

#[test]
fn self_consistency_clusterer_extracts_boxed_answers_and_computes_entropy() {
    let proposals = vec![
        CandidateProposal::new("p1", "a1", 0, "Step 1... \\boxed{42}", 0.95),
        CandidateProposal::new("p2", "a2", 0, "Reasoning... FINAL_ANSWER: 42", 0.90),
        CandidateProposal::new("p3", "a3", 0, "Alternative... \\boxed{42}", 0.85),
        CandidateProposal::new("p4", "a4", 0, "Outlier... \\boxed{999}", 0.30),
    ];

    let clusterer = SelfConsistencyClusterer::new(SelfConsistencyConfig {
        extraction_mode: AnswerExtractionMode::StructuredMarkerOrLastLine,
        similarity_threshold: 0.80,
        ..Default::default()
    });

    assert!(clusterer.should_stop_early(&proposals));
    let report = clusterer.cluster_proposals(&proposals).expect("cluster ok");
    assert_eq!(report.winning_cluster.canonical_answer, "42");
    assert_eq!(report.winning_cluster.vote_count, 3);
    assert!(report.plurality_margin > 0.70);
    assert!(report.diagnostics.shannon_entropy_bits < 0.60);
}

#[test]
fn dung_grounded_extension_reinstates_defended_claims_and_leaves_cycles_undecided() {
    let mut tree = ClaimRebuttalTree::new();
    // Classic reinstatement chain: C attacks B, B attacks A => B is Rejected, A is Accepted!
    tree.add_root_claim("A", "proposer", "Thesis A holds", 0.70, 0)
        .unwrap();
    tree.add_linked_argument(
        ArgumentNode {
            node_id: "B".to_owned(),
            author_agent: "opponent".to_owned(),
            kind: ArgumentNodeKind::Rebuttal,
            statement: "Counterexample B against A".to_owned(),
            base_strength: 0.80,
            round_index: 1,
        },
        "A",
        0.9,
    )
    .unwrap();
    tree.add_linked_argument(
        ArgumentNode {
            node_id: "C".to_owned(),
            author_agent: "proposer".to_owned(),
            kind: ArgumentNodeKind::Undercut,
            statement: "Refutation C invalidates B".to_owned(),
            base_strength: 0.95,
            round_index: 2,
        },
        "B",
        0.95,
    )
    .unwrap();

    // Separate symmetric cycle X <-> Y => both must remain Undecided!
    tree.add_root_claim("X", "ag1", "Cycle X", 0.5, 0).unwrap();
    tree.add_linked_argument(
        ArgumentNode {
            node_id: "Y".to_owned(),
            author_agent: "ag2".to_owned(),
            kind: ArgumentNodeKind::Rebuttal,
            statement: "Cycle Y".to_owned(),
            base_strength: 0.5,
            round_index: 1,
        },
        "X",
        1.0,
    )
    .unwrap();
    tree.add_edge(
        "X",
        "Y",
        crate::a2a_swarm::consensus::argument_tree::DialecticalRelation::Attacks,
        1.0,
    )
    .unwrap();

    assert!(tree.unanswered_attacks_on("A").is_empty());
    let eval = tree.evaluate(30);
    assert_eq!(eval.grounded_labels["C"], GroundedLabel::Accepted);
    assert_eq!(eval.grounded_labels["B"], GroundedLabel::Rejected);
    assert_eq!(eval.grounded_labels["A"], GroundedLabel::Accepted);
    assert_eq!(eval.grounded_labels["X"], GroundedLabel::Undecided);
    assert_eq!(eval.grounded_labels["Y"], GroundedLabel::Undecided);
    assert!(eval.posterior_strengths["A"] > eval.posterior_strengths["B"]);
}

#[tokio::test]
async fn adversarial_debate_arena_penalizes_dropped_rebuttals_and_renders_verdict() {
    let mut roster = AgentRoster::new();
    roster
        .register(Arc::new(FunctionalSwarmAgent::new(
            "affirm",
            "Affirmative",
            vec![],
            |input| {
                let prompt = input.instruction.combined_text();
                if prompt.contains("Debate Opening") {
                    Ok(SwarmTurnOutput::text_reply(
                        "affirm",
                        "WAL mode enables concurrent readers with single writer.",
                    )
                    .with_confidence(0.90))
                } else {
                    Ok(SwarmTurnOutput::text_reply(
                        "affirm",
                        "REBUT: claim-R0-neg\nCheckpointing bounds WAL file growth deterministically.",
                    )
                    .with_confidence(0.92))
                }
            },
        )))
        .unwrap();

    roster
        .register(Arc::new(FunctionalSwarmAgent::new(
            "neg",
            "Negative",
            vec![],
            |input| {
                let prompt = input.instruction.combined_text();
                if prompt.contains("Debate Opening") {
                    Ok(SwarmTurnOutput::text_reply(
                        "neg",
                        "Rollback journal is simpler.",
                    )
                    .with_confidence(0.55))
                } else {
                    // Supports own claim instead of answering affirmative's attack => leaves unanswered attack!
                    Ok(SwarmTurnOutput::text_reply(
                        "neg",
                        "SUPPORT: claim-R0-neg\nRepeating original claim without addressing rebuttal.",
                    )
                    .with_confidence(0.50))
                }
            },
        )))
        .unwrap();

    let arena = AdversarialDebateArena::new(
        roster,
        vec![
            DebaterSeat::new("affirm", DebaterStance::Affirmative),
            DebaterSeat::new("neg", DebaterStance::Negative),
        ],
        DebateConfig {
            rebuttal_rounds: 2,
            judge_agent_id: None,
            dropped_rebuttal_penalty: 0.15,
            convergence_similarity_threshold: 0.98,
        },
    )
    .expect("arena");

    let verdict = arena
        .conduct_debate("SQLite WAL vs Rollback Journal", ContextVariables::new())
        .await
        .expect("conduct debate");
    assert_eq!(verdict.winning_debater_id, "affirm");
    let neg_card = verdict
        .scorecards
        .iter()
        .find(|s| s.agent_id == "neg")
        .unwrap();
    assert!(neg_card.unanswered_attack_count >= 1);
}

#[tokio::test]
async fn rubric_panel_enforces_veto_gates_cancels_slot_bias_and_discounts_outlier_judge() {
    let proposals = vec![
        CandidateProposal::new("safe-strong", "a1", 0, "Safe verified patch", 0.9),
        CandidateProposal::new("unsafe-fast", "a2", 0, "Fast but uses unsafe UB", 0.9),
    ];
    let judge_ids = vec!["j1".to_owned(), "j2".to_owned(), "j3-outlier".to_owned()];

    let ballots = vec![
        JudgeBallot {
            judge_id: "j1".to_owned(),
            proposal_id: "safe-strong".to_owned(),
            criterion_scores: BTreeMap::from([("acc".to_owned(), 9.0), ("safe".to_owned(), 9.5)]),
            weighted_score: 0.925,
            triggered_vetoes: vec![],
        },
        JudgeBallot {
            judge_id: "j2".to_owned(),
            proposal_id: "safe-strong".to_owned(),
            criterion_scores: BTreeMap::from([("acc".to_owned(), 8.8), ("safe".to_owned(), 9.2)]),
            weighted_score: 0.90,
            triggered_vetoes: vec![],
        },
        JudgeBallot {
            judge_id: "j3-outlier".to_owned(),
            proposal_id: "safe-strong".to_owned(),
            criterion_scores: BTreeMap::from([("acc".to_owned(), 1.0), ("safe".to_owned(), 1.0)]),
            weighted_score: 0.10,
            triggered_vetoes: vec![],
        },
        JudgeBallot {
            judge_id: "j1".to_owned(),
            proposal_id: "unsafe-fast".to_owned(),
            criterion_scores: BTreeMap::from([("acc".to_owned(), 9.5), ("safe".to_owned(), 2.0)]),
            weighted_score: 0.575,
            triggered_vetoes: vec!["safe".to_owned()],
        },
        JudgeBallot {
            judge_id: "j2".to_owned(),
            proposal_id: "unsafe-fast".to_owned(),
            criterion_scores: BTreeMap::from([("acc".to_owned(), 9.0), ("safe".to_owned(), 2.0)]),
            weighted_score: 0.55,
            triggered_vetoes: vec!["safe".to_owned()],
        },
        JudgeBallot {
            judge_id: "j3-outlier".to_owned(),
            proposal_id: "unsafe-fast".to_owned(),
            criterion_scores: BTreeMap::from([("acc".to_owned(), 9.5), ("safe".to_owned(), 9.5)]),
            weighted_score: 0.95,
            triggered_vetoes: vec![],
        },
    ];

    let duels = vec![
        PairwiseDuelRecord {
            judge_id: "j1".to_owned(),
            proposal_a: "safe-strong".to_owned(),
            proposal_b: "unsafe-fast".to_owned(),
            net_preference_a: 1.0,
            position_consistent: true,
        },
        PairwiseDuelRecord {
            judge_id: "j3-outlier".to_owned(),
            proposal_a: "safe-strong".to_owned(),
            proposal_b: "unsafe-fast".to_owned(),
            net_preference_a: 0.0,
            position_consistent: false,
        },
    ];

    let report = aggregate_panel_verdict(
        &proposals,
        &judge_ids,
        ballots,
        duels,
        TokenUsageDelta::default(),
    );
    assert_eq!(report.winner_proposal_id, "safe-strong");
    assert!(
        report.judge_reliability_weights["j3-outlier"]
            < report.judge_reliability_weights["j1"] * 0.5
    );
    assert!(report.rankings[1].vetoed);

    // Also test live async RubricJudgePanel execution with swap mitigation!
    let mut roster = AgentRoster::new();
    roster
        .register(Arc::new(FunctionalSwarmAgent::new(
            "live-judge",
            "Live Judge",
            vec![],
            |input| {
                let p = input.instruction.combined_text();
                if p.contains("Compare Response 1 vs Response 2") {
                    // Always pick whichever slot holds "Safe verified patch"!
                    if let Some(pos_safe) = p.find("Safe verified patch")
                        && let Some(pos_r2) = p.find("[Response 2]:")
                    {
                        let reply = if pos_safe < pos_r2 {
                            "WINNER: 1"
                        } else {
                            "WINNER: 2"
                        };
                        return Ok(SwarmTurnOutput::text_reply("live-judge", reply));
                    }
                    Ok(SwarmTurnOutput::text_reply("live-judge", "WINNER: TIE"))
                } else if p.contains("unsafe UB") {
                    Ok(SwarmTurnOutput::text_reply(
                        "live-judge",
                        "CRITERION accuracy: 8.5\nCRITERION safety: 2.0",
                    ))
                } else {
                    Ok(SwarmTurnOutput::text_reply(
                        "live-judge",
                        "CRITERION accuracy: 9.2\nCRITERION safety: 9.8",
                    ))
                }
            },
        )))
        .unwrap();

    let mut rubric = EvaluationRubric::new("code-patch-rubric");
    rubric
        .add_criterion(RubricCriterion::new("accuracy", "Accuracy", "Correct logic", 0.5))
        .unwrap();
    rubric
        .add_criterion(
            RubricCriterion::new("safety", "Safety", "No UB/unsafe", 0.5).with_veto_floor(5.0),
        )
        .unwrap();

    let panel =
        RubricJudgePanel::new(roster, vec!["live-judge".to_owned()], rubric, true).unwrap();
    let live_rep = panel
        .evaluate_proposals("Fix memory bug", &proposals, ContextVariables::new())
        .await
        .expect("live panel");
    assert_eq!(live_rep.winner_proposal_id, "safe-strong");
    assert_eq!(live_rep.position_consistency_rate, 1.0);
}

#[test]
fn voting_engine_resolves_schulze_condorcet_cycles_irv_borda_and_brier_confidence() {
    let engine = VotingEngine::new();
    let cands = vec!["A".to_owned(), "B".to_owned(), "C".to_owned()];

    // Classic Condorcet cycle with asymmetric margins:
    // 5 voters: A > B > C
    // 4 voters: B > C > A
    // 3 voters: C > A > B
    // Pairwise:
    //   A vs B: 8 > 4 (A beats B with strength 8)
    //   B vs C: 9 > 3 (B beats C with strength 9)
    //   C vs A: 7 > 5 (C beats A with strength 7 — weakest link!)
    // Pure Condorcet winner = None; Smith set = {A, B, C}; Schulze widest beatpath winner = A!
    let mut cycle_ballots = Vec::new();
    for i in 0..5 {
        cycle_ballots.push(RankedBallot::new(format!("v-ab-{i}"), ["A", "B", "C"], 0.8));
    }
    for i in 0..4 {
        cycle_ballots.push(RankedBallot::new(format!("v-bc-{i}"), ["B", "C", "A"], 0.8));
    }
    for i in 0..3 {
        cycle_ballots.push(RankedBallot::new(format!("v-ca-{i}"), ["C", "A", "B"], 0.8));
    }

    let schulze = engine
        .tally(&cands, &cycle_ballots, VotingRule::CondorcetSchulze)
        .expect("Schulze tally");
    assert!(schulze.pure_condorcet_winner.is_none());
    assert_eq!(schulze.smith_set.len(), 3);
    assert_eq!(schulze.winner, "A");

    // IRV test where C is eliminated first and transfers push B over A:
    let irv_ballots = vec![
        RankedBallot::new("u1", ["A", "B", "C"], 0.8),
        RankedBallot::new("u2", ["A", "B", "C"], 0.8),
        RankedBallot::new("u3", ["B", "A", "C"], 0.8),
        RankedBallot::new("u4", ["B", "A", "C"], 0.8),
        RankedBallot::new("u5", ["C", "B", "A"], 0.8),
    ];
    let irv = engine
        .tally(&cands, &irv_ballots, VotingRule::InstantRunoff)
        .expect("IRV tally");
    assert_eq!(irv.winner, "B");
    assert_eq!(irv.irv_rounds.len(), 2);

    // Brier-calibrated confidence weighting: 1 well-calibrated high-confidence expert outweighs
    // 2 poorly-calibrated low-confidence voters!
    let conf_ballots = vec![
        RankedBallot::new("novice-1", ["Wrong", "Right"], 0.15).with_brier_error(0.45),
        RankedBallot::new("novice-2", ["Wrong", "Right"], 0.20).with_brier_error(0.40),
        RankedBallot::new("expert-1", ["Right", "Wrong"], 0.98).with_brier_error(0.02),
    ];
    let conf_out = engine
        .tally(
            &["Right".to_owned(), "Wrong".to_owned()],
            &conf_ballots,
            VotingRule::ConfidenceWeightedPlurality,
        )
        .expect("confidence plurality");
    assert_eq!(conf_out.winner, "Right");
}

#[test]
fn dawid_skene_em_recovers_latent_truth_against_inverted_adversary_and_calibrates_temp() {
    use crate::a2a_swarm::consensus::dawid_skene::{
        AgentAnnotation, DawidSkeneEstimator, TemperatureCalibrator,
    };

    // 3 experts mostly agree on true labels {q1: YES, q2: NO, q3: YES, q4: NO},
    // while 2 adversarial/confused agents output inverted labels!
    let true_items = [("q1", "YES"), ("q2", "NO"), ("q3", "YES"), ("q4", "NO")];
    let mut anns = Vec::new();
    for (qid, truth) in true_items {
        let inverted = if truth == "YES" { "NO" } else { "YES" };
        for exp in ["e1", "e2", "e3"] {
            anns.push(AgentAnnotation::new(qid, exp, truth));
        }
        anns.push(AgentAnnotation::new(qid, "adversary-1", inverted));
    }

    let report = DawidSkeneEstimator::default().fit(&anns).expect("EM fit");
    assert_eq!(report.map_labels["q1"], "YES");
    assert_eq!(report.map_labels["q2"], "NO");
    assert!(
        report.agent_reliability_diagonal["e1"]
            > report.agent_reliability_diagonal["adversary-1"] + 0.5
    );

    // Overconfident agent (claims 0.95 confidence when only 50% right) -> learned T > 1.0 softens confidence!
    let mut cal = TemperatureCalibrator::new();
    for i in 0..8 {
        cal.observe_and_refit(0.95, i % 2 == 0);
    }
    assert!(cal.temperature() > 1.1);
    assert!(cal.calibrate(0.95) < 0.95);
}
