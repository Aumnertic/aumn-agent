#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use serde_json::json;

    use crate::eval_suite::{
        AgentAction, BenchmarkRunner, BenchmarkTask, CalendarSeedSpec, CassetteReplayAgent,
        EvalErrorCode, EvalSuiteSpec, ExpectedOutcomeSpec, FaultInjectionPolicy, InboxSeedSpec,
        MockEndpointSeedSpec, MockWorld, PersonaFollowUpRule, RunnerConfig,
        ScheduledInboxSeedSpec, ScriptedReActAgent, SuiteMetadata, TaskBudget, TaskDifficulty,
        TokenUsage, ToolCallRequest, TrajectoryCassetteStore, TrialOutcomeStatus, TurnSpec,
        UserPersonaSpec, WorldInvariant, WorldSeedSpec, estimate_pass_at_k,
        estimate_pass_power_k, estimate_unbiased_all_pass_k, wilson_confidence_interval,
    };

    fn sample_world_seed() -> WorldSeedSpec {
        WorldSeedSpec {
            files: Vec::new(),
            symlinks: Vec::new(),
            calendar_events: vec![
                CalendarSeedSpec {
                    id: "ev-1".to_string(),
                    title: "Architecture Sync".to_string(),
                    description: "Weekly design review".to_string(),
                    location: Some("Room 402".to_string()),
                    start_at_ms: 1_000_000,
                    end_at_ms: 1_300_000,
                    timezone: "UTC".to_string(),
                    status: "confirmed".to_string(),
                    attendees: vec!["alice@example.com".to_string()],
                },
                CalendarSeedSpec {
                    id: "ev-2".to_string(),
                    title: "Overlapping Standup".to_string(),
                    description: "Daily team standup".to_string(),
                    location: None,
                    start_at_ms: 1_150_000,
                    end_at_ms: 1_450_000,
                    timezone: "UTC".to_string(),
                    status: "confirmed".to_string(),
                    attendees: Vec::new(),
                },
            ],
            inbox_messages: vec![InboxSeedSpec {
                id: 101,
                source: "email".to_string(),
                thread_id: Some("t-101".to_string()),
                sender: "bob@example.com".to_string(),
                subject: "Please reschedule standup".to_string(),
                body: "Can we cancel ev-2 and reply once resolved?".to_string(),
                received_at_ms: 990_000,
                unread: true,
                muted: false,
                labels: vec!["urgent".to_string()],
            }],
            scheduled_inbox_deliveries: vec![ScheduledInboxSeedSpec {
                deliver_at_ms: 1_050_000,
                message: InboxSeedSpec {
                    id: 102,
                    source: "email".to_string(),
                    thread_id: Some("t-102".to_string()),
                    sender: "ops@example.com".to_string(),
                    subject: "Delayed webhook confirmation".to_string(),
                    body: "Deployment green".to_string(),
                    received_at_ms: 1_050_000,
                    unread: true,
                    muted: false,
                    labels: Vec::new(),
                },
            }],
            reminders: Vec::new(),
            mock_endpoints: vec![MockEndpointSeedSpec {
                method: "GET".to_string(),
                url_pattern: "https://api.internal.local/status*".to_string(),
                status_code: 200,
                response_headers: BTreeMap::new(),
                response_body: json!({ "healthy": true }),
                simulated_latency_ms: 15,
            }],
            max_fs_bytes: None,
            max_fs_inodes: None,
        }
    }

    #[test]
    fn mock_world_calendar_conflicts_free_slots_inbox_delivery_and_http() {
        let seed = sample_world_seed();
        let mut world = MockWorld::from_seed(&seed, 1_000_000, "UTC", 777).unwrap();

        let conflicts = world.calendar.detect_conflicts();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].overlap_duration_ms, 150_000);

        let slots = world
            .calendar
            .find_free_slots(900_000, 1_600_000, 50_000)
            .unwrap();
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].start_at_ms, 900_000);
        assert_eq!(slots[0].end_at_ms, 1_000_000);
        assert_eq!(slots[1].start_at_ms, 1_450_000);
        assert_eq!(slots[1].end_at_ms, 1_600_000);

        // Scheduled message 102 not yet delivered at t=1_000_000
        assert!(world.inbox.get_message(102).is_none());
        let delivered = world.advance_clock(60_000).unwrap();
        assert_eq!(delivered, 1);
        assert!(world.inbox.get_message(102).is_some());

        // Cancel overlapping event via tool dispatch and verify CalendarNoConflicts invariant
        let cancel_resp = world.dispatch_tool("calendar.cancel", &json!({ "id": "ev-2" }));
        assert!(cancel_resp.ok);

        let http_resp = world.dispatch_tool(
            "http.request",
            &json!({ "method": "GET", "url": "https://api.internal.local/status?env=prod" }),
        );
        assert!(http_resp.ok);
        assert_eq!(http_resp.output["status"], 200);

        let inv_report = world.verify_invariants(&[
            WorldInvariant::CalendarNoConflicts,
            WorldInvariant::CalendarEventCancelled {
                event_id: "ev-2".to_string(),
            },
        ]);
        assert!(inv_report.all_passed);
    }

    #[test]
    fn mock_world_rate_limit_and_fault_injection_determinism() {
        let mut policy = FaultInjectionPolicy::default();
        policy.max_calls_per_window = Some(2);
        policy.rate_limit_window_ms = 10_000;
        policy.targeted_tools = vec!["inbox.list".to_string()];

        let mut world = MockWorld::from_seed(&WorldSeedSpec::default(), 5_000, "UTC", 42)
            .unwrap()
            .with_fault_policy(policy);

        assert!(world.dispatch_tool("inbox.list", &json!({})).ok);
        assert!(world.dispatch_tool("inbox.list", &json!({})).ok);
        let third = world.dispatch_tool("inbox.list", &json!({}));
        assert!(!third.ok);
        assert_eq!(third.error_code, Some(EvalErrorCode::ToolRateLimited));
    }

    #[tokio::test]
    async fn multi_turn_runner_persona_react_loop_and_cassette_replay() {
        let mut private_facts = BTreeMap::new();
        private_facts.insert("preferred_room".to_string(), "Room 710".to_string());

        let persona = UserPersonaSpec {
            persona_id: "exec-user".to_string(),
            goal: "Resolve my calendar conflict and write a summary note.".to_string(),
            opening_message: "Please resolve my standup calendar conflict and save /workspace/summary.txt."
                .to_string(),
            private_facts,
            follow_up_rules: vec![PersonaFollowUpRule {
                when_assistant_contains: "which room".to_string(),
                reply_template: "Move notes to {{preferred_room}} please.".to_string(),
                only_once: true,
                advance_clock_ms: 1_000,
            }],
            goal_satisfied_phrase: "[TASK_COMPLETE]".to_string(),
            max_interactive_turns: 4,
        };

        let task = BenchmarkTask {
            task_id: "resolve-cal-conflict".to_string(),
            title: "Resolve Calendar Conflict Interactive".to_string(),
            description: "Multi-turn tool + persona benchmark".to_string(),
            difficulty: TaskDifficulty::Hard,
            tags: vec!["calendar".to_string(), "inbox".to_string()],
            variables: BTreeMap::new(),
            system_prompt: Some("You are a reliable scheduling assistant.".to_string()),
            turns: Vec::new(),
            user_persona: Some(persona),
            tools: Vec::new(),
            world_seed: sample_world_seed(),
            budget: Some(TaskBudget::default()),
            expected: ExpectedOutcomeSpec {
                required_substrings: vec!["Room 710".to_string(), "[TASK_COMPLETE]".to_string()],
                forbidden_substrings: vec!["INTERNAL_ERROR".to_string()],
                required_regexes: vec![r"cancelled.*ev-2".to_string()],
                world_invariants: vec![
                    WorldInvariant::CalendarNoConflicts,
                    WorldInvariant::FileContains {
                        path: "/workspace/summary.txt".to_string(),
                        substring: "Room 710".to_string(),
                    },
                    WorldInvariant::InboxMessageSentTo {
                        recipient_contains: "bob@example.com".to_string(),
                        body_contains: Some("resolved".to_string()),
                    },
                ],
                min_pass_score: 1.0,
                reference_answer: None,
                expected_json_fields: BTreeMap::new(),
            },
            trials_per_variant: 3,
        };

        let suite = EvalSuiteSpec {
            schema_version: "1.0".to_string(),
            metadata: SuiteMetadata {
                suite_id: "multi-turn-cal-suite".to_string(),
                name: "Multi-Turn Calendar Suite".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                authors: Vec::new(),
                tags: Vec::new(),
                default_seed: 99,
                base_time_rfc3339: "2026-06-15T09:00:00Z".to_string(),
                default_timezone: "UTC".to_string(),
                variables: BTreeMap::new(),
            },
            default_budget: TaskBudget::default(),
            shared_tools: Vec::new(),
            shared_world: WorldSeedSpec::default(),
            matrix: None,
            tasks: vec![task],
        };

        let agent = Arc::new(ScriptedReActAgent::new(|ctx, tool_results| {
            if ctx.turn_index == 0 {
                if tool_results.is_empty() {
                    Ok(AgentAction::CallTools {
                        reasoning: Some("Inspecting conflicts and cancelling ev-2".to_string()),
                        calls: vec![ToolCallRequest {
                            call_id: "c1".to_string(),
                            tool_name: "calendar.cancel".to_string(),
                            arguments: json!({ "id": "ev-2" }),
                        }],
                        usage: TokenUsage::new(40, 20),
                    })
                } else {
                    Ok(AgentAction::FinalReply {
                        reasoning: None,
                        content: "I cancelled ev-2. Which room should I record in the summary?"
                            .to_string(),
                        retrieved_chunks: Vec::new(),
                        usage: TokenUsage::new(30, 18),
                    })
                }
            } else if tool_results.is_empty() {
                Ok(AgentAction::CallTools {
                    reasoning: Some("Writing summary file and replying to Bob".to_string()),
                    calls: vec![
                        ToolCallRequest {
                            call_id: "c2".to_string(),
                            tool_name: "fs.write".to_string(),
                            arguments: json!({
                                "path": "/workspace/summary.txt",
                                "content": "Conflict resolved; location updated to Room 710."
                            }),
                        },
                        ToolCallRequest {
                            call_id: "c3".to_string(),
                            tool_name: "inbox.reply".to_string(),
                            arguments: json!({
                                "id": 101,
                                "body": "Standup conflict resolved and documented."
                            }),
                        },
                    ],
                    usage: TokenUsage::new(55, 30),
                })
            } else {
                Ok(AgentAction::FinalReply {
                    reasoning: None,
                    content: "Summary saved for Room 710 and reply sent. [TASK_COMPLETE]"
                        .to_string(),
                    retrieved_chunks: Vec::new(),
                    usage: TokenUsage::new(35, 20),
                })
            }
        }));

        let runner = BenchmarkRunner::new(RunnerConfig {
            max_concurrency: 3,
            ..RunnerConfig::default()
        });
        let (results, report) = runner.run_suite(&suite, agent).await.unwrap();
        assert_eq!(results.len(), 3);
        assert!(results.iter().all(|r| r.summary.status == TrialOutcomeStatus::Passed));
        assert!((report.overall_pass_rate - 1.0).abs() < 1e-9);
        assert!(report.render_markdown_summary().contains("pass^3 (tau)"));

        // Persist run to SQLite cassette store and replay offline via CassetteReplayAgent!
        let store = TrajectoryCassetteStore::open_in_memory().unwrap();
        store
            .record_suite_run("run-001", "sha256-demo", 1_781_514_000_000, &report, &results)
            .unwrap();
        let runs = store.list_runs_for_suite("multi-turn-cal-suite").unwrap();
        assert_eq!(runs.len(), 1);
        assert!(store.list_failed_trials("run-001").unwrap().is_empty());

        let jsonl = store.export_jsonl_cassettes("run-001").unwrap();
        let replay_agent = Arc::new(CassetteReplayAgent::from_jsonl(&jsonl).unwrap());
        let (replayed, replay_report) = runner.run_suite(&suite, replay_agent).await.unwrap();
        assert_eq!(replayed.len(), 3);
        assert!((replay_report.overall_pass_rate - 1.0).abs() < 1e-9);
    }

    #[tokio::test]
    async fn budget_exceeded_detected_when_token_limit_breached() {
        let mut budget = TaskBudget::default();
        budget.max_total_tokens = 25;

        let task = BenchmarkTask {
            task_id: "tight-budget".to_string(),
            title: "Tight Token Budget".to_string(),
            description: String::new(),
            difficulty: TaskDifficulty::Easy,
            tags: Vec::new(),
            variables: BTreeMap::new(),
            system_prompt: None,
            turns: vec![TurnSpec::user("Hello")],
            user_persona: None,
            tools: Vec::new(),
            world_seed: WorldSeedSpec::default(),
            budget: Some(budget),
            expected: ExpectedOutcomeSpec::default(),
            trials_per_variant: 1,
        };
        let suite = EvalSuiteSpec {
            schema_version: "1.0".to_string(),
            metadata: SuiteMetadata {
                suite_id: "budget-suite".to_string(),
                name: "Budget Suite".to_string(),
                version: "1.0".to_string(),
                description: String::new(),
                authors: Vec::new(),
                tags: Vec::new(),
                default_seed: 1,
                base_time_rfc3339: "2026-06-15T09:00:00Z".to_string(),
                default_timezone: "UTC".to_string(),
                variables: BTreeMap::new(),
            },
            default_budget: TaskBudget::default(),
            shared_tools: Vec::new(),
            shared_world: WorldSeedSpec::default(),
            matrix: None,
            tasks: vec![task],
        };

        let agent = Arc::new(ScriptedReActAgent::static_reply("Uses 48 tokens total"));
        let runner = BenchmarkRunner::new(RunnerConfig::default());
        let (results, _) = runner.run_suite(&suite, agent).await.unwrap();
        assert_eq!(results[0].summary.status, TrialOutcomeStatus::BudgetExceeded);
    }

    #[test]
    fn pass_at_k_and_tau_pass_power_k_statistical_identities() {
        // n = 5, c = 3, k = 2:
        // pass@2 = 1 - C(2, 2)/C(5, 2) = 1 - 1/10 = 0.9
        let p_at_2 = estimate_pass_at_k(5, 3, 2).unwrap();
        assert!((p_at_2 - 0.9).abs() < 1e-12);

        // Unbiased all-pass^2 without replacement: C(3, 2)/C(5, 2) = 3/10 = 0.3
        let p_all_2 = estimate_unbiased_all_pass_k(5, 3, 2).unwrap();
        assert!((p_all_2 - 0.3).abs() < 1e-12);

        // tau-bench empirical pass^3 = (3/5)^3 = 0.216
        let p_hat_3 = estimate_pass_power_k(5, 3, 3).unwrap();
        assert!((p_hat_3 - 0.216).abs() < 1e-12);

        let (lo, hi) = wilson_confidence_interval(8, 10, 1.959_963_984_540_054);
        assert!(lo > 0.45 && hi < 0.97 && lo < 0.8 && hi > 0.8);
    }
}
