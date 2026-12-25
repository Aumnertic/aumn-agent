#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::eval_suite::{
        AbExperimentConfig, AbExperimentEngine, BootstrapFewShotCompiler, BootstrapFewShotConfig,
        ChainOfThoughtModule, CompiledProgramArtifact, DeterministicLmBackend, ExactMatchAssertion,
        ExperimentDecision, LmGenerationResponse, MultipleTestingMethod,
        OperatingBudgetConstraint, PairedTaskObservation, ParetoOptimizerConfig,
        ParetoPromptOptimizer, PromptExample, PromptSignature, TextNormalization, TokenUsage,
        adjust_p_values, mann_whitney_u_test, mcnemar_paired_test, paired_bca_bootstrap_ci,
        required_sample_size_per_arm, standard_normal_cdf, standard_normal_inv_cdf, welch_t_test,
        wilcoxon_signed_rank_test,
    };

    #[tokio::test]
    async fn dspy_chain_of_thought_bootstrap_fewshot_and_pareto_optimizer_improve_accuracy() {
        let sig = PromptSignature::parse_shorthand(
            "sla_qa",
            "context, question -> answer",
            "Answer the question from context.",
        )
        .unwrap();
        let student = Arc::new(ChainOfThoughtModule::new("qa_cot", &sig));

        let trainset = vec![
            PromptExample::new("ex1")
                .with_input("context", "Gold tier includes 99.9% SLA.")
                .with_input("question", "What is Gold SLA?")
                .with_label("answer", "99.9%"),
            PromptExample::new("ex2")
                .with_input("context", "Platinum tier includes 99.99% SLA.")
                .with_input("question", "What is Platinum SLA?")
                .with_label("answer", "99.99%"),
            PromptExample::new("ex3")
                .with_input("context", "Silver tier includes 99.5% SLA.")
                .with_input("question", "What is Silver SLA?")
                .with_label("answer", "99.5%"),
        ];
        let valset = vec![
            PromptExample::new("val1")
                .with_input("context", "Diamond tier includes 99.995% SLA.")
                .with_input("question", "What is Diamond SLA?")
                .with_label("answer", "99.995%"),
            PromptExample::new("val2")
                .with_input("context", "Bronze tier includes 99.0% SLA.")
                .with_input("question", "What is Bronze SLA?")
                .with_label("answer", "99.0%"),
        ];

        // Mock LM: without demonstrations or tight instructions it emits verbose text ("The SLA is 99.995%");
        // once compiled with demonstrations OR tightened instructions it emits clean exact answers!
        let lm = DeterministicLmBackend::new(|req| {
            let pct = req
                .prompt
                .split("Current Task")
                .nth(1)
                .unwrap_or(&req.prompt)
                .split_whitespace()
                .find(|tok| tok.ends_with('%'))
                .unwrap_or("unknown");

            let has_demos = req.prompt.contains("Demonstration 1");
            let has_tight_inst = req.prompt.contains("conversational filler")
                || req.prompt.contains("minimal tokens");

            let ans = if has_demos || has_tight_inst {
                pct.to_owned()
            } else {
                format!("Based on the text, it is approximately {pct} today.")
            };

            let prompt_toks = (req.prompt.len() / 4) as u64;
            let comp_toks = (ans.len() / 2 + 12) as u64;
            let completion = if req.prompt.contains("Output JSON:") {
                format!("{{\"reasoning\":\"checked\",\"answer\":\"{ans}\"}}")
            } else {
                format!("[[ ## reasoning ## ]]\nVerified percentage in context.\n\n[[ ## answer ## ]]\n{ans}\n")
            };

            Ok(LmGenerationResponse {
                completion,
                usage: TokenUsage::new(prompt_toks, comp_toks),
                simulated_latency_ms: 20.0 + (prompt_toks as f64) * 0.1,
            })
        });

        let metric = ExactMatchAssertion::against_reference(TextNormalization::CaseAndWhitespace);

        // 1. BootstrapFewShot compilation lifts validation accuracy from 0.0 -> 1.0!
        let compiler = BootstrapFewShotCompiler::new(BootstrapFewShotConfig {
            max_bootstrapped_demos: 2,
            max_labeled_demos: 2,
            random_search_trials: 3,
            ..BootstrapFewShotConfig::default()
        });
        let (_compiled_prog, boot_report) = compiler
            .compile(student.clone(), None, &lm, &trainset, &valset, &metric)
            .await
            .unwrap();
        assert_eq!(boot_report.baseline_val_score, 0.0);
        assert_eq!(boot_report.compiled_val_score, 1.0);

        // Verify JSON artifact serialization roundtrip
        let serialized = boot_report.artifact.to_pretty_json().unwrap();
        let reloaded = CompiledProgramArtifact::from_json_str(&serialized).unwrap();
        assert_eq!(reloaded, boot_report.artifact);

        // 2. NSGA-II Pareto frontier optimization discovers both 0-shot concise (cheaper/faster) and 2-shot candidates!
        let pareto = ParetoPromptOptimizer::new(ParetoOptimizerConfig {
            generations: 2,
            candidates_per_generation: 4,
            demo_shot_counts: vec![0, 2],
            ..ParetoOptimizerConfig::default()
        });
        let pareto_report = pareto
            .optimize(student, &lm, &trainset, &valset, &metric)
            .await
            .unwrap();
        assert!(!pareto_report.pareto_frontier.is_empty());
        assert!(pareto_report.hypervolume_2d_acc_cost > 0.0);

        let chosen = pareto_report
            .select_operating_point(&OperatingBudgetConstraint {
                min_accuracy: 0.95,
                ..OperatingBudgetConstraint::default()
            })
            .unwrap();
        assert!((chosen.objectives.accuracy - 1.0).abs() < 1e-9);
    }

    #[test]
    fn welch_t_mann_whitney_wilcoxon_bca_ci_and_ab_experiment_engine() {
        // Verify inverse normal CDF roundtrip accuracy
        for p in [0.005, 0.025, 0.1, 0.5, 0.9, 0.975, 0.995] {
            let z = standard_normal_inv_cdf(p);
            let p_back = standard_normal_cdf(z);
            assert!((p - p_back).abs() < 1e-6, "p={p}, p_back={p_back}");
        }

        let arm_a = [0.52, 0.48, 0.55, 0.50, 0.47, 0.51, 0.49, 0.53, 0.50, 0.46, 0.54, 0.49];
        let arm_b = [0.78, 0.74, 0.81, 0.76, 0.72, 0.79, 0.75, 0.80, 0.77, 0.73, 0.82, 0.75];

        let welch = welch_t_test(&arm_a, &arm_b).unwrap();
        assert!(welch.t_statistic > 15.0);
        assert!(welch.two_sided_p_value < 1e-8);
        assert!(welch.hedges_g > 4.0);

        let mwu = mann_whitney_u_test(&arm_a, &arm_b).unwrap();
        assert!((mwu.cliffs_delta - 1.0).abs() < 1e-9);
        assert!(mwu.two_sided_p_value < 1e-3);

        let wilcox = wilcoxon_signed_rank_test(&arm_a, &arm_b).unwrap();
        assert_eq!(wilcox.w_minus, 0.0);
        assert!(wilcox.two_sided_p_value < 0.01);

        let mcn = mcnemar_paired_test(
            &[false, false, false, false, false, false, false, false, true, true],
            &[true, true, true, true, true, true, true, true, true, true],
        )
        .unwrap();
        assert!(mcn.two_sided_p_value < 0.02);

        let bca = paired_bca_bootstrap_ci(&arm_a, &arm_b, 0.95, 1_000, 42).unwrap();
        assert!(bca.bca_low > 0.20 && bca.bca_high < 0.32);

        let adj = adjust_p_values(
            &[0.001, 0.020, 0.045, 0.40],
            MultipleTestingMethod::BenjaminiHochbergFdr,
        );
        assert_eq!(adj.len(), 4);
        assert!(adj[0] <= adj[1] && adj[1] <= adj[2] && adj[2] <= adj[3]);

        let n_req = required_sample_size_per_arm(0.10, 0.05, 0.05, 0.80, true).unwrap();
        assert!(n_req >= 30 && n_req <= 40);

        // Full A/B Experiment Engine ship decision + guardrail block verification
        let observations: Vec<PairedTaskObservation> = arm_a
            .iter()
            .zip(arm_b.iter())
            .enumerate()
            .map(|(i, (&sa, &sb))| PairedTaskObservation {
                task_id: format!("task-{i}"),
                baseline_score: sa,
                candidate_score: sb,
                baseline_passed: sa >= 0.70,
                candidate_passed: sb >= 0.70,
                baseline_cost_usd: 0.0020,
                candidate_cost_usd: 0.0022,
                baseline_latency_ms: 120.0 + i as f64,
                candidate_latency_ms: 135.0 + i as f64,
            })
            .collect();

        let engine = AbExperimentEngine::new(AbExperimentConfig::default());
        let report = engine.analyze_paired_observations(&observations).unwrap();
        assert!(matches!(report.decision, ExperimentDecision::ShipCandidate { .. }));
        assert!(report.render_markdown().contains("ShipCandidate"));

        // Verify guardrail block when cost explodes 3x over baseline
        let expensive_obs: Vec<PairedTaskObservation> = observations
            .into_iter()
            .map(|mut o| {
                o.candidate_cost_usd = 0.0090;
                o
            })
            .collect();
        let blocked = engine.analyze_paired_observations(&expensive_obs).unwrap();
        assert!(matches!(
            blocked.decision,
            ExperimentDecision::BlockedByGuardrail { .. }
        ));
    }
}
