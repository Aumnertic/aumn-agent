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
                            "summary_markdown": "群里刚发了美赛校内选拔通知（周五 20:00 截止），我已先在工作区 `artifacts/mcm_signup_checklist.md` 整理好材料清单与草稿结构。",
                            "tracked_item_id": "trk_mcm",
                            "artifacts": [{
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
                        assert!(contents.contains("mcm_signup_checklist.md"));
                        let decision = json!({
                            "decision": "notify",
                            "reason": "发现美赛报名新截止时间且已提前准备好清单草稿",
                            "message": "刚看到竞赛群发了**美赛校内选拔通知**（周五 20:00 截止），我已经先帮你在 `artifacts/mcm_signup_checklist.md` 拟好了报名材料清单，你要不要确认一下队友名单？"
                        })
                        .to_string();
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
    let artifact_path = workspace_dir.join("artifacts/mcm_signup_checklist.md");
    assert!(artifact_path.exists(), "Do-First artifact must exist on disk");
    let sent = tg_sent.lock().unwrap();
    assert_eq!(sent.len(), 1, "expected proactive Telegram message, got: {sent:?}");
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
