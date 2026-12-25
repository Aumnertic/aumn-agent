#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use crate::eval_suite::{
        AllOfGrader, AnyOfGrader, ArenaConfig, ArgPredicate, ExactMatchAssertion, FuzzyMatchAssertion,
        FuzzyMetric, GoldJudgePair, Grader, GradingContext, InvariantVerificationReport,
        JudgeCalibrator, JudgeRubric, JsonSchemaGrader, MatchOutcome, NumericToleranceAssertion,
        PairwiseArena, PairwiseMatch, RagTriadGrader, RegexAssertion, RetrievedContextChunk,
        RubricAspect, SequenceMatchMode, SuiteScorecard, TextNormalization, ToolCallRecord,
        ToolDispatchResponse, ToolSequenceGrader, TrajectoryDagGrader, TrajectoryStepNode,
        TrajectoryTranscript, TurnRecord, WeightedEnsembleGrader, WorldDiff,
    };

    #[test]
    fn assertions_and_composable_combinators_work_end_to_end() {
        let exact = Arc::new(ExactMatchAssertion::against_reference(
            TextNormalization::CaseAndWhitespace,
        ));
        let fuzzy = Arc::new(FuzzyMatchAssertion::new(FuzzyMetric::JaroWinkler, 0.85));
        let regex_g = Arc::new(
            RegexAssertion::new(r"Gate\s+([A-Z]\d+)")
                .unwrap()
                .expecting_capture_group_1("B14"),
        );
        let num_g = Arc::new(NumericToleranceAssertion::new(42.5, 0.25, 0.0));

        let any_text = Arc::new(AnyOfGrader::new("exact_or_fuzzy", vec![exact, fuzzy]));
        let ensemble = WeightedEnsembleGrader::new("composite", 0.8)
            .add_member(any_text, 2.0, true)
            .add_member(regex_g, 1.5, true)
            .add_member(num_g, 1.0, false);

        let ctx = GradingContext::from_output(
            "Where is boarding and how many minutes remain?",
            "Boarding is at Gate B14 with 42.6 minutes left.",
        )
        .with_reference("boarding is at gate b14 with 42.5 minutes left.");

        let res = ensemble.grade(&ctx).unwrap();
        assert!(res.passed, "ensemble failed: {}", res.reason);
        assert!(res.score > 0.9);
        assert_eq!(res.breakdown.len(), 3);
    }

    #[test]
    fn json_schema_draft_2020_subset_validates_refs_combinators_and_fences() {
        let schema = json!({
            "$defs": {
                "ActionItem": {
                    "type": "object",
                    "required": ["owner", "priority"],
                    "additionalProperties": false,
                    "properties": {
                        "owner": { "type": "string", "minLength": 2 },
                        "priority": { "type": "integer", "minimum": 1, "maximum": 5 }
                    }
                }
            },
            "type": "object",
            "required": ["status", "items"],
            "properties": {
                "status": { "enum": ["ready", "blocked"] },
                "items": {
                    "type": "array",
                    "minItems": 1,
                    "uniqueItems": true,
                    "items": { "$ref": "#/$defs/ActionItem" }
                }
            }
        });

        let grader = JsonSchemaGrader::new("action_schema", schema).unwrap();
        let valid_md = "Here is the structured report:\n```json\n{\"status\":\"ready\",\"items\":[{\"owner\":\"alice\",\"priority\":2}]}\n```";
        let ok_res = grader
            .grade(&GradingContext::from_output("extract", valid_md))
            .unwrap();
        assert!(ok_res.passed);

        let invalid_json = r#"{"status":"ready","items":[{"owner":"a","priority":9,"extra":1}]}"#;
        let bad_res = grader
            .grade(&GradingContext::from_output("extract", invalid_json))
            .unwrap();
        assert!(!bad_res.passed);
        assert!(bad_res.reason.contains("minLength"));
        assert!(bad_res.reason.contains("maximum"));
        assert!(bad_res.reason.contains("additionalProperties"));
    }

    fn make_mock_transcript(tools: &[(&str, serde_json::Value)]) -> TrajectoryTranscript {
        let calls: Vec<ToolCallRecord> = tools
            .iter()
            .enumerate()
            .map(|(idx, (name, args))| ToolCallRecord {
                call_id: format!("call-{idx}"),
                turn_index: 0,
                step_index: idx,
                tool_name: (*name).to_owned(),
                arguments: args.clone(),
                response: ToolDispatchResponse {
                    tool: (*name).to_owned(),
                    ok: true,
                    output: json!({"ok": true}),
                    error_code: None,
                    error_message: None,
                    simulated_latency_ms: 5,
                    timestamp_ms: 1000 + idx as i64,
                    truncated: false,
                },
            })
            .collect();

        TrajectoryTranscript {
            trial_id: "t-1".to_string(),
            suite_id: "s-1".to_string(),
            task_id: "task-1".to_string(),
            variant_id: "default".to_string(),
            trial_index: 0,
            seed: 1,
            turns: vec![TurnRecord {
                turn_index: 0,
                user_message: "sync inbox and calendar".to_string(),
                assistant_reasoning: None,
                assistant_output: "Completed sync.".to_string(),
                tool_calls: calls,
                retrieved_chunks: Vec::new(),
                token_usage: Default::default(),
                turn_wall_latency_ms: 12.0,
                virtual_time_start_ms: 1000,
                virtual_time_end_ms: 1020,
            }],
            world_diff: WorldDiff {
                elapsed_virtual_ms: 20,
                fs_diff: Default::default(),
                outbound_messages_sent: 1,
                http_requests_made: 0,
                total_tool_calls: tools.len(),
                failed_tool_calls: 0,
            },
            invariant_report: InvariantVerificationReport {
                all_passed: true,
                passed_count: 0,
                total_count: 0,
                checks: Vec::new(),
            },
            total_usage: Default::default(),
            total_cost_usd: 0.001,
            total_wall_latency_ms: 12.0,
        }
    }

    #[test]
    fn trajectory_dag_partial_order_and_sequence_matchers() {
        // Diamond DAG: (read_inbox, read_calendar) can run in either order, both must precede write_plan,
        // and write_plan must precede send_reply.
        let nodes = vec![
            TrajectoryStepNode::new("read_inbox", "inbox.list"),
            TrajectoryStepNode::new("read_cal", "calendar.list"),
            TrajectoryStepNode::new("write_plan", "fs.write").with_predicate(
                ArgPredicate::JsonPointerContains {
                    pointer: "/path".to_string(),
                    substring: "plan.md".to_string(),
                },
            ),
            TrajectoryStepNode::new("reply", "inbox.reply"),
        ];
        let edges = vec![
            ("read_inbox".to_string(), "write_plan".to_string()),
            ("read_cal".to_string(), "write_plan".to_string()),
            ("write_plan".to_string(), "reply".to_string()),
        ];

        let dag = TrajectoryDagGrader::new("diamond_dag", nodes, &edges)
            .unwrap()
            .with_forbidden_tools(["fs.delete"]);

        // Valid topological execution where calendar.list runs before inbox.list
        let good_tx = make_mock_transcript(&[
            ("calendar.list", json!({})),
            ("inbox.list", json!({})),
            ("fs.write", json!({"path": "/workspace/plan.md", "content": "ok"})),
            ("inbox.reply", json!({"id": 1, "body": "done"})),
        ]);
        let ok_res = dag
            .grade(&GradingContext::from_transcript(good_tx, None))
            .unwrap();
        assert!(ok_res.passed);

        // Violated precedence: fs.write executed BEFORE inbox.list
        let bad_tx = make_mock_transcript(&[
            ("calendar.list", json!({})),
            ("fs.write", json!({"path": "/workspace/plan.md", "content": "ok"})),
            ("inbox.list", json!({})),
            ("inbox.reply", json!({"id": 1, "body": "done"})),
        ]);
        let bad_res = dag
            .grade(&GradingContext::from_transcript(bad_tx, None))
            .unwrap();
        assert!(!bad_res.passed);

        // Sequence matcher check
        let seq = ToolSequenceGrader::new(
            "subseq",
            vec![
                TrajectoryStepNode::new("s1", "calendar.list"),
                TrajectoryStepNode::new("s2", "inbox.reply"),
            ],
            SequenceMatchMode::OrderedSubsequence,
        );
        let good_tx_2 = make_mock_transcript(&[
            ("calendar.list", json!({})),
            ("fs.list", json!({})),
            ("inbox.reply", json!({"id": 1})),
        ]);
        assert!(
            seq.grade(&GradingContext::from_transcript(good_tx_2, None))
                .unwrap()
                .passed
        );
    }

    #[test]
    fn rag_triad_detects_grounded_answers_and_numeric_hallucinations() {
        let chunks = vec![
            RetrievedContextChunk {
                chunk_id: "c1".to_string(),
                source_uri: "doc://sla".to_string(),
                text: "Enterprise tier guarantees 99.95% uptime SLA and 15 minute P1 response time."
                    .to_string(),
                score: 0.92,
            },
            RetrievedContextChunk {
                chunk_id: "c2".to_string(),
                source_uri: "doc://billing".to_string(),
                text: "Annual billing invoices are issued on the first business day.".to_string(),
                score: 0.41,
            },
        ];

        let rag = RagTriadGrader::new(0.60);
        let grounded_ctx = GradingContext::from_output(
            "What is the Enterprise uptime SLA and P1 response time?",
            "Enterprise tier guarantees 99.95% uptime SLA with a 15 minute P1 response time.",
        )
        .with_reference("Enterprise uptime SLA is 99.95% and P1 response time is 15 minutes.")
        .with_chunks(chunks.clone());

        let good = rag.grade(&grounded_ctx).unwrap();
        assert!(good.passed, "expected grounded RAG pass: {}", good.reason);

        // Hallucinated number 99.999% and 5 minute response not in retrieved context!
        let hallucinated_ctx = GradingContext::from_output(
            "What is the Enterprise uptime SLA and P1 response time?",
            "Enterprise tier guarantees 99.999% uptime SLA and 5 minute P1 response time.",
        )
        .with_chunks(chunks);
        let bad_report = rag.evaluate(&hallucinated_ctx);
        assert!(bad_report.groundedness < 0.5);
        assert!(!bad_report.claim_verifications[0].unsupported_literals.is_empty());
    }

    #[test]
    fn bradley_terry_arena_and_judge_rogan_gladen_calibration() {
        let mut arena = PairwiseArena::new(ArenaConfig {
            bootstrap_resamples: 80,
            ..ArenaConfig::default()
        });
        for i in 0..18 {
            arena.record_match(PairwiseMatch {
                task_id: format!("t-{i}"),
                competitor_a: "model-frontier".to_string(),
                competitor_b: "model-mid".to_string(),
                outcome: if i % 6 == 0 {
                    MatchOutcome::WinB
                } else {
                    MatchOutcome::WinA
                },
                swapped_presentation: i % 2 == 1,
            });
            arena.record_match(PairwiseMatch {
                task_id: format!("t-{i}"),
                competitor_a: "model-mid".to_string(),
                competitor_b: "model-small".to_string(),
                outcome: if i % 5 == 0 {
                    MatchOutcome::Tie
                } else {
                    MatchOutcome::WinA
                },
                swapped_presentation: false,
            });
        }

        let board = arena.compute_leaderboard().unwrap();
        assert_eq!(board.len(), 3);
        assert_eq!(board[0].competitor, "model-frontier");
        assert_eq!(board[1].competitor, "model-mid");
        assert_eq!(board[2].competitor, "model-small");
        assert!(board[0].bt_rating > board[1].bt_rating);
        assert!(board[1].bt_rating > board[2].bt_rating);

        let recs = arena.recommend_next_matchups(2).unwrap();
        assert_eq!(recs.len(), 2);

        // Judge Rubric + Rogan-Gladen prevalence bias correction
        let rubric = JudgeRubric {
            rubric_id: "helpfulness-v1".to_string(),
            system_instructions: "Evaluate assistant accuracy.".to_string(),
            aspects: vec![RubricAspect {
                aspect_id: "accuracy".to_string(),
                description: "Factual correctness".to_string(),
                max_points: 5,
                weight: 1.0,
            }],
            pass_threshold: 0.8,
        };
        let prompt = rubric.compile_judge_prompt("2+2?", "4", Some("4"));
        assert!(prompt.contains("accuracy"));
        let verdict = rubric
            .parse_verdict("```json\n{\"rationale\":\"Exact\",\"scores\":{\"accuracy\":5}}\n```")
            .unwrap();
        assert!(verdict.passed);

        // Gold set where judge has sensitivity ~0.9, specificity ~0.8
        let mut gold = Vec::new();
        for _ in 0..45 {
            gold.push(GoldJudgePair {
                human_pass: true,
                judge_pass: true,
                response_char_len: 120,
            });
        }
        for _ in 0..5 {
            gold.push(GoldJudgePair {
                human_pass: true,
                judge_pass: false,
                response_char_len: 110,
            });
        }
        for _ in 0..40 {
            gold.push(GoldJudgePair {
                human_pass: false,
                judge_pass: false,
                response_char_len: 95,
            });
        }
        for _ in 0..10 {
            gold.push(GoldJudgePair {
                human_pass: false,
                judge_pass: true,
                response_char_len: 200,
            });
        }

        let cal = JudgeCalibrator::fit(&gold).unwrap();
        assert!(cal.cohens_kappa > 0.65);

        // Unlabeled test set with true prevalence 0.60 -> expected observed judge positive rate:
        // p_obs = 0.6 * 0.9 + 0.4 * 0.2 = 0.54 + 0.08 = 0.62
        let mut unlabeled = vec![true; 62];
        unlabeled.extend(vec![false; 38]);
        let est =
            JudgeCalibrator::estimate_corrected_accuracy(&gold, &unlabeled, 200, 123).unwrap();
        assert!((est.rogan_gladen_corrected_rate - 0.60).abs() < 0.05);
        assert!(est.ci_95_low <= est.rogan_gladen_corrected_rate);
        assert!(est.ci_95_high >= est.rogan_gladen_corrected_rate);

        // Verify AllOfGrader + Scorecard JUnit XML & Markdown output
        let all_g = AllOfGrader::new(
            "smoke",
            vec![Arc::new(ExactMatchAssertion::literal(
                "ok",
                TextNormalization::CaseAndWhitespace,
            ))],
        );
        assert!(
            all_g
                .grade(&GradingContext::from_output("q", "OK"))
                .unwrap()
                .passed
        );
        let sc = SuiteScorecard::build("demo-suite", &[], &all_g, board).unwrap();
        assert!(sc.to_junit_xml().contains("<testsuite"));
        assert!(sc.to_markdown().contains("model-frontier"));
    }
}
