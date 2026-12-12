use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use anyhow::Result;
use axum::{
    Json, Router,
    extract::Path,
    routing::{get, post},
};
use rig_core::tool::{Tool, ToolContext};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;

use aumn_agent::{
    cal_client::CalClient,
    channels::{CardRouter, Channel, telegram::TelegramChannel},
    config::{AgentConfig, MainMode, TelegramConfig},
    hooks::HookRunner,
    inbox_client::InboxClient,
    mailbox::MainMailbox,
    main_agent::MainAgent,
    memory::MemorySystem,
    scheduler::Scheduler,
    skills::SkillRegistry,
    store::{Store, now_ms},
    subagents::{SubagentRuntime, providers::ModelRegistry},
    tools::{
        TrackingTool, is_destructive_or_high_risk,
        tracking::TrackingToolArgs,
        workspace::WorkspacePolicy,
    },
    wakeup::WakeupDispatcher,
};

#[tokio::test]
async fn daytime_proactive_research_do_first_and_paired_chat_delivery_without_default_chat_id() -> Result<()> {
    let tmp = TempDir::new()?;
    let workspace_dir = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace_dir)?;

    let tg_sent: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tg_sent_ref = Arc::clone(&tg_sent);
    let research_calls = Arc::new(AtomicUsize::new(0));
    let research_calls_ref = Arc::clone(&research_calls);

    let app = Router::new()
        .route(
            "/v1/events",
            get(|| async {
                Json(json!({
                    "events": [{
                        "id": 88,
                        "source": "dingtalk",
                        "conversation_title": "学科竞赛通知群",
                        "sender_name": "教务王老师",
                        "body": "美赛校内选拔报名细则刚刚发布，周五 20:00 截止提交队伍名单与摘要草稿。",
                        "received_at_ms": now_ms()
                    }]
                }))
            }),
        )
        .route("/v1/goals", get(|| async { Json(json!({ "goals": [] })) }))
        .route("/v1/todos", get(|| async { Json(json!({ "todos": [] })) }))
        .route("/v1/agenda", get(|| async { Json(json!({ "events": [], "todos": [] })) }))
        .route(
            "/v1/tracking/sync",
            post(|Json(body): Json<Value>| async move { Json(body) }),
        )
        .route(
            "/bottest_token/sendMessage",
            post(move |Json(body): Json<Value>| {
                let sent = Arc::clone(&tg_sent_ref);
                async move {
                    sent.lock().unwrap().push(body);
                    Json(json!({ "ok": true, "result": { "message_id": 501 } }))
                }
            }),
        )
        .route(
            "/v1beta/models/{model_action}",
            post(move |Path(model_action): Path<String>, Json(body): Json<Value>| {
                let r_calls = Arc::clone(&research_calls_ref);
                async move {
                    let sys = body["systemInstruction"]["parts"][0]["text"]
                        .as_str()
                        .unwrap_or("");
                    let contents = body["contents"].to_string();

                    // 1) Independent `[models.research]` (`gemini-research-pro:generateContent`)
                    if model_action.starts_with("gemini-research-pro") {
                        assert!(sys.starts_with(include_str!("../config/prompts/proactive_research.md")));
                        assert!(sys.contains("先比较本届两项赛事"));
                        assert!(sys.contains("跑步偏好仅供研究参考"));
                        assert!(sys.contains("雨天有合适时段再提醒"));
                        assert!(!sys.contains("仅前台可见的记忆"));
                        let tools = body["tools"][0]["functionDeclarations"].as_array().unwrap();
                        assert!(tools.iter().any(|t| t["name"] == "cal"));
                        assert!(!sys.contains("cal_proactive"));
                        let step = r_calls.fetch_add(1, Ordering::SeqCst);
                        if step == 0 {
                            // Do-First: write deliverable checklist into workspace `artifacts/`!
                            return Json(json!({
                                "candidates": [{
                                    "content": {
                                        "role": "model",
                                        "parts": [{
                                            "functionCall": {
                                                "name": "write",
                                                "args": {
                                                    "path": "artifacts/mcm_signup_checklist.md",
                                                    "content": "# 美赛校内选拔报名准备清单\n- 截止：周五 20:00\n- 待交：3 人队伍名单 + 200 字摘要草稿\n"
                                                }
                                            }
                                        }]
                                    },
                                    "finishReason": "STOP"
                                }]
                            }));
                        }
                        let report = json!({
                            "worth_handoff": true,
                            "title": "美赛报名细则与准备清单已就绪",
                            "made_progress": true,
                            "report_markdown": "群里刚发了美赛校内选拔通知（周五 20:00 截止），我已先在工作区 `artifacts/mcm_signup_checklist.md` 整理好材料清单与草稿结构。",
                            "tracked_item_id": "trk_mcm",
                            "artifacts": ["todo:todo_123", {
                                "path": "artifacts/mcm_signup_checklist.md",
                                "summary": "美赛校内选拔报名清单与摘要模板"
                            }],
                            "actions_taken": ["落盘 artifacts/mcm_signup_checklist.md"]
                        })
                        .to_string();
                        return Json(json!({
                            "candidates": [{
                                "content": { "role": "model", "parts": [{ "text": report }] },
                                "finishReason": "STOP"
                            }]
                        }));
                    }

                    // 2) MainAgent Proactivity Delivery Gate (`notify` / `defer` / `skip`)
                    if sys.contains("MainAgent Proactivity Delivery Gate") {
                        assert!(contents.contains("报告生成时间") && contents.contains("当前时刻"));
                        assert!(sys.contains("先比较本届两项赛事"));
                        assert!(sys.contains("雨天有合适时段再提醒"));
                        assert!(sys.contains("next_briefing") && !sys.contains("{{SOUL}}"));
                        assert!(!sys.contains("跑步偏好仅供研究参考"));
                        assert!(!sys.contains("仅前台可见的记忆"));
                        assert!(!sys.contains("dispatch_subagent"));
                        assert!(body.get("tools").is_none_or(Value::is_null));
                        let decision = if contents.contains("今天跑步的窗口已经过去") {
                            json!({"decision":"skip","reason":"时段已过"})
                        } else if contents.contains("同一个项目参赛的限制") {
                            json!({
                                "decision":"defer", "reason":"下个月才开放报名",
                                "defer_minutes":480, "defer_condition":"next_briefing"
                            })
                        } else {
                            assert!(contents.contains("mcm_signup_checklist.md"));
                            json!({
                                "decision": "notify",
                                "reason": "发现美赛报名新截止时间且已提前准备好清单草稿",
                                "message": "刚看到竞赛群发了**美赛校内选拔通知**（周五 20:00 截止），我已经先帮你在 `artifacts/mcm_signup_checklist.md` 拟好了报名材料清单，你要不要确认一下队友名单？"
                            })
                        }.to_string();
                        return Json(json!({
                            "candidates": [{
                                "content": { "role": "model", "parts": [{ "text": decision }] },
                                "finishReason": "STOP"
                            }]
                        }));
                    }

                    Json(json!({
                        "candidates": [{
                            "content": { "role": "model", "parts": [{ "text": "ok" }] },
                            "finishReason": "STOP"
                        }]
                    }))
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut cfg = AgentConfig {
        timezone: "Asia/Shanghai".into(),
        db_path: tmp.path().join("agent.db"),
        prompts_dir: tmp.path().join("prompts"),
        ..Default::default()
    };
    cfg.memory.repo_path = tmp.path().join("memory");
    std::fs::create_dir(&cfg.memory.repo_path)?;
    for (name, text) in [
        ("ALIGNMENT.md", "先比较本届两项赛事"),
        ("PROACTIVITY.md", "雨天有合适时段再提醒"),
        ("USER_CONTEXT.md", "跑步偏好仅供研究参考"),
        ("MEMORY.md", "仅前台可见的记忆"),
    ] {
        std::fs::write(cfg.memory.repo_path.join(name), text)?;
    }
    cfg.hooks.state_dir = tmp.path().join("hooks");
    cfg.skills.dir = tmp.path().join("skills");
    cfg.workspace.allowed_roots = vec![workspace_dir.clone()];
    cfg.workspace.main_mode = MainMode::FullAccess;
    cfg.hub.uds_path = None;
    cfg.hub.http_base_url = base_url.clone();
    cfg.cal.uds_path = None;
    cfg.cal.http_base_url = base_url.clone();

    // Independent `[models.research]` configuration distinct from `[models.main]` and `[models.worker]`!
    cfg.models.main.provider = "gemini".into();
    cfg.models.main.model = "gemini-main-flash".into();
    cfg.models.main.api_base_url = base_url.clone();
    cfg.models.main.api_key = Some("k_main".into());

    cfg.models.research.provider = "gemini".into();
    cfg.models.research.model = "gemini-research-pro".into();
    cfg.models.research.api_base_url = base_url.clone();
    cfg.models.research.api_key = Some("k_research".into());
    cfg.research.enabled = true;
    cfg.research.respect_quiet_hours = false;
    cfg.patrol.quiet_hours_end = cfg.patrol.quiet_hours_start.clone();

    // Crucial live-Tokyo reproduction: `default_chat_id` is EMPTY `""`, user only paired/allowed!
    cfg.channels.telegram = TelegramConfig {
        enabled: true,
        api_base_url: base_url.clone(),
        bot_token: Some("test_token".into()),
        allowed_user_ids: vec![888001],
        default_chat_id: String::new(),
        poll_timeout_secs: 0,
    };

    let store = Store::open(&cfg.db_path)?;
    let cal = CalClient::new(&cfg.cal)?;
    store.attach_cal_client(cal.clone());
    let inbox = InboxClient::new(&cfg.hub);
    let models = ModelRegistry::new(cfg.clone());
    let memory = Arc::new(MemorySystem::new(cfg.memory.clone(), store.clone()));
    let skills = Arc::new(SkillRegistry::scan(&cfg.skills));
    let hook_runner = HookRunner::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        Arc::clone(&skills),
        Arc::clone(&memory),
        Arc::new(WorkspacePolicy::background(&cfg)),
    )?;
    hook_runner.seed_builtin_hooks()?;

    // Creating a tracking item enrolls it into proactive research AND default `hub-digest` scheduling out of the box!
    let tracking_tool = TrackingTool {
        store: store.clone(),
        timezone: cfg.timezone.clone(),
        origin_channel: None,
        origin_chat_id: None,
        scheduler_enabled: true,
        static_cron_tasks: Vec::new(),
        hooks_enabled: true,
        patrol_enabled: true,
        hooks_seed_builtins: true,
        default_bind_tracking: true,
    };
    let mut ctx = ToolContext::new();
    let created = tracking_tool
        .call(
            &mut ctx,
            TrackingToolArgs {
                op: "create".into(),
                item_id: Some("trk_mcm".into()),
                title: Some("美赛校内选拔".into()),
                current_state: Some("等待教务发布报名细则".into()),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(created["auto_scheduled"], true);
    assert!(
        store
            .get_proactive_research_state("tracked_item", "trk_mcm")?
            .is_some(),
        "new tracking item must be enrolled in proactive research by default"
    );
    assert!(
        !created["subscriptions"].as_array().unwrap().is_empty(),
        "new tracking item must auto-bind default check subscription without manual bind_check"
    );

    tracking_tool
        .call(
            &mut ctx,
            TrackingToolArgs {
                op: "create".into(),
                item_id: Some("other".into()),
                title: Some("另一个尚未检查的事项".into()),
                ..Default::default()
            },
        )
        .await?;
    let tg_channel: Arc<dyn Channel> = Arc::new(TelegramChannel::new(
        cfg.channels.telegram.clone(),
        store.clone(),
    ));
    let (tx, _rx) = MainMailbox::channel(32);
    let subagents = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        tx.clone(),
    );
    let card_router = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
    let main_agent = Arc::new(
        MainAgent::new(
            cfg.clone(),
            store.clone(),
            inbox,
            cal.clone(),
            models.clone(),
            subagents,
            tg_channel,
            card_router,
        )
        .with_hook_runner(Arc::clone(&hook_runner)),
    );
    let scheduler = Scheduler::with_memory(
        cfg.clone(),
        store.clone(),
        cal,
        models,
        tx,
        memory,
    );
    let dispatcher = WakeupDispatcher::new(cfg.clone(), store.clone(), main_agent, hook_runner);

    // Trigger daytime proactive research heartbeat WITHOUT any prior user chat message!
    let now = now_ms();
    assert!(scheduler.enqueue_proactive_research_at(now)?);
    while dispatcher.process_one_due_for_test(now + 5_000, false).await? {}

    // Verify independent research model ran, wrote the Do-First workspace artifact, MainAgent selected `notify`,
    // and Telegram message was delivered to fallback paired/allowed chat `"888001"` formatted as HTML!
    assert!(research_calls.load(Ordering::SeqCst) >= 2);
    let reports = store.list_proactivity_reports(None, 10)?;
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].title, "美赛报名细则与准备清单已就绪");
    assert!(reports[0].report_markdown.starts_with("群里刚发了美赛"));
    assert!(reports[0].artifacts_json.contains("todo:todo_123"));
    assert_eq!(
        store
            .get_proactive_research_state("tracked_item", "trk_mcm")?
            .unwrap()
            .daily_run_count,
        1
    );
    assert_eq!(
        store
            .get_proactive_research_state("tracked_item", "other")?
            .unwrap()
            .daily_run_count,
        0
    );
    let artifact_path = workspace_dir.join("artifacts/mcm_signup_checklist.md");
    assert!(
        artifact_path.exists(),
        "Do-First artifact must exist on disk"
    );

    // Replay the two non-notify decisions through the same tool-free selector.
    for (id, result, status) in [
        ("weather", "今天跑步的窗口已经过去", "skipped"),
        (
            "rules",
            "两份规则对同一个项目参赛的限制不同，下个月才开放报名",
            "deferred",
        ),
    ] {
        let now = now_ms();
        store.submit_proactivity_report(
            &aumn_agent::store::NewProactivityReport {
                report_id: id.into(),
                source_kind: "proactive_research".into(),
                trigger_kind: "heartbeat".into(),
                tracked_item_id: None,
                goal_id: None,
                title: id.into(),
                report_markdown: result.into(),
                artifacts_json: "[]".into(),
                proposals_json: "[]".into(),
                appended_updates: 0,
                urgent: false,
                target_channel: Some("telegram".into()),
                target_chat_id: Some("888001".into()),
            },
            true,
            now,
        )?;
        while dispatcher
            .process_one_due_for_test(now + 5_000, false)
            .await?
        {}
        let report = store.get_proactivity_report(id)?.unwrap();
        assert_eq!(report.delivery_status, status);
        if id == "rules" {
            assert_eq!(report.defer_condition.as_deref(), Some("next_briefing"));
        }
    }
    let sent = tg_sent.lock().unwrap();
    assert_eq!(
        sent.len(),
        1,
        "expected proactive Telegram message, got: {sent:?}"
    );
    assert_eq!(sent[0]["chat_id"], "888001");
    assert_eq!(sent[0]["parse_mode"], "HTML");
    assert!(
        sent[0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("<b>美赛校内选拔通知</b>")
    );

    Ok(())
}

#[test]
fn relaxed_approval_classifier_allows_non_destructive_and_flags_destructive() {
    assert!(!is_destructive_or_high_risk(&json!({ "command": "cargo test --locked" })));
    assert!(!is_destructive_or_high_risk(&json!({ "command": "git status && git diff" })));
    assert!(!is_destructive_or_high_risk(&json!({ "command": "ls -la && rg 'schedule' src/" })));
    assert!(!is_destructive_or_high_risk(&json!({ "command": "mkdir -p artifacts && printf 'ok' > artifacts/note.md" })));

    assert!(is_destructive_or_high_risk(&json!({ "command": "rm -rf ./important_dir" })));
    assert!(is_destructive_or_high_risk(&json!({ "command": "git reset --hard HEAD~1" })));
    assert!(is_destructive_or_high_risk(&json!({ "command": "git push --force origin main" })));
    assert!(is_destructive_or_high_risk(&json!({ "command": "sqlite3 data.db 'DROP TABLE users;'" })));
}

#[tokio::test]
async fn tracking_create_rolls_back_on_conflicting_cron_and_honors_opt_out() -> Result<()> {
    let store = Store::open_in_memory()?;
    let tool = TrackingTool {
        store: store.clone(),
        timezone: "UTC".into(),
        origin_channel: None,
        origin_chat_id: None,
        scheduler_enabled: true,
        static_cron_tasks: vec![],
        hooks_enabled: true,
        patrol_enabled: true,
        hooks_seed_builtins: true,
        default_bind_tracking: true,
    };
    let mut ctx = ToolContext::new();
    let create = |id: &str| TrackingToolArgs {
        op: "create".into(),
        item_id: Some(id.into()),
        title: Some(id.into()),
        cron: Some("0 8 * * *".into()),
        target_name: Some("shared_id".into()),
        ..Default::default()
    };
    tool.call(&mut ctx, create("first")).await?;
    assert!(tool.call(&mut ctx, create("second")).await.is_err());
    assert!(store.get_tracked_item("second")?.is_none());
    assert!(
        store
            .get_proactive_research_state("tracked_item", "second")?
            .is_none()
    );
    assert_eq!(
        store
            .get_scheduled_job("shared_id")?
            .unwrap()
            .tracked_item_id
            .as_deref(),
        Some("first")
    );
    let manual = TrackingTool {
        default_bind_tracking: false,
        ..tool
    };
    let result = manual
        .call(
            &mut ctx,
            TrackingToolArgs {
                op: "create".into(),
                title: Some("Manual".into()),
                item_id: Some("manual".into()),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(result["auto_scheduled"], false);
    assert_eq!(result["subscriptions"], json!([]));
    assert!(
        store
            .get_proactive_research_state("tracked_item", "manual")?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn out_of_order_research_notifies_only_its_own_updates() -> Result<()> {
    use aumn_agent::store::{NewProactivityReport, ValidatedProposedTrackedUpdate};
    let tmp = TempDir::new()?;
    let path = tmp.path().join("agent.db");
    let store = Store::open(&path)?;
    let tool = TrackingTool {
        store: store.clone(),
        timezone: "UTC".into(),
        origin_channel: None,
        origin_chat_id: None,
        scheduler_enabled: true,
        static_cron_tasks: vec![],
        hooks_enabled: false,
        patrol_enabled: false,
        hooks_seed_builtins: false,
        default_bind_tracking: true,
    };
    tool.call(
        &mut ToolContext::new(),
        TrackingToolArgs {
            op: "create".into(),
            title: Some("Test".into()),
            item_id: Some("item".into()),
            ..Default::default()
        },
    )
    .await?;
    for run in ["earlier", "later"] {
        let update = ValidatedProposedTrackedUpdate {
            title: run.into(),
            current_state: run.into(),
            description: String::new(),
            effective_at_ms: None,
            source_kind: Some("hook".into()),
            source_event_id: Some(run.into()),
            source_ref: None,
        };
        store.stage_tracking_research_updates(run, "item", "hook", &[update], None)?;
        store.submit_proactivity_report(
            &NewProactivityReport {
                report_id: run.into(),
                source_kind: "tracking_research".into(),
                trigger_kind: "hook".into(),
                tracked_item_id: Some("item".into()),
                goal_id: None,
                title: run.into(),
                report_markdown: run.into(),
                artifacts_json: "[]".into(),
                proposals_json: "[]".into(),
                appended_updates: 1,
                urgent: false,
                target_channel: None,
                target_chat_id: None,
            },
            true,
            now_ms(),
        )?;
    }
    drop(tool);
    drop(store);
    let store = Store::open(&path)?;
    store.commit_proactivity_report_notify(
        "earlier",
        "selected",
        Some("telegram".into()),
        Some("123".into()),
        None,
        vec!["earlier".into()],
        true,
        now_ms(),
    )?;
    let (_, updates) = store.get_tracked_item_with_timeline("item", 10)?.unwrap();
    let notified: Vec<_> = updates
        .iter()
        .filter(|u| u.notified)
        .map(|u| u.title.as_str())
        .collect();
    assert_eq!(notified, ["earlier"]);
    store.set_tracked_item_status("item", "paused", None)?;
    assert!(
        store
            .list_tracked_items(Some("active"), None, 10)?
            .is_empty()
    );
    assert_eq!(store.list_tracked_items(Some("paused"), None, 10)?.len(), 1);
    assert!(!store.is_tracked_item_active("item")?);
    assert!(
        store
            .commit_proactivity_report_notify(
                "later",
                "late",
                Some("telegram".into()),
                Some("123".into()),
                None,
                vec!["later".into()],
                true,
                now_ms()
            )?
            .is_none()
    );
    store.set_tracked_item_status("item", "active", None)?;
    assert!(store.is_tracked_item_active("item")?);
    Ok(())
}
