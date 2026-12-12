use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use aumn_agent::cal_client::{CalClient, CalendarEvent};
use aumn_agent::channels::telegram::TelegramChannel;
use aumn_agent::channels::{CardRouter, Channel, ChannelCapabilities, OutboundCard};
use aumn_agent::config::{
    AgentConfig, McpExposureMode, McpServerConfig, McpTransport, ModelRouteConfig, ModelsConfig,
    TelegramConfig, TrackingCheckStrategy,
};
use aumn_agent::eval::load_dataset;
use aumn_agent::hooks::HookRunner;
use aumn_agent::inbox_client::InboxClient;
use aumn_agent::mailbox::{MailboxSender, MainEvent, MainMailbox};
use aumn_agent::main_agent::MainAgent;
use aumn_agent::mcp::McpManager;
use aumn_agent::mcp::policy::McpApprovalMode;
use aumn_agent::memory::MemorySystem;
use aumn_agent::scheduler::Scheduler;
use aumn_agent::skills::SkillRegistry;
use aumn_agent::store::{HookUpsert, InboundUpdateRecord, Store, now_ms};
use aumn_agent::subagents::SubagentRuntime;
use aumn_agent::subagents::providers::ModelRegistry;
use aumn_agent::tools::browser::{BrowserTool, BrowserToolArgs};
use aumn_agent::tools::cron::{CronTool, CronToolArgs};
use aumn_agent::tools::tavily::{TavilySearchArgs, TavilySearchTool};
use aumn_agent::tools::tracking::{TrackingTool, TrackingToolArgs};
use aumn_agent::tools::{WorkspacePolicy, parse_flexible_time_ms};
use aumn_agent::tracking::{
    ProposedTrackedUpdate, ReplayScenario, ReplayTrackingEvent, TrackingWorkerReport,
    commit_tracking_worker_report, compare_scheduling_strategies, route_hook_wake_to_tracked_items,
    run_tracking_research_with_worker,
};
use aumn_agent::wakeup::WakeupDispatcher;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rig_core::tool::{Tool, ToolContext};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Generous async/subprocess progress bound so cold-start binary verification
/// (`python3` / `bash` / `aumn-agent`) and 14-way concurrent test execution on
/// 4-core CI runners do not flake, while genuine deadlocks or dropped wakeups
/// still fail deterministically well below Cargo's 60s slow-test threshold.
const ASYNC_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

fn open_raw_test_db(path: &std::path::Path) -> Result<rusqlite::Connection> {
    let conn = rusqlite::Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

/// Returns `(var_name, var_value)` for MCP `${VAR}` expansion tests so the
/// compiled test binary passes both under `cargo test` (`CARGO_PKG_NAME`) and
/// when executed directly (`env -u CARGO_PKG_NAME` / minimal CI env).
fn mcp_test_env_var() -> (&'static str, String) {
    for key in [
        "CARGO_PKG_NAME",
        "USER",
        "LOGNAME",
        "SHELL",
        "HOME",
        "TMPDIR",
        "PATH",
    ] {
        if let Ok(val) = std::env::var(key)
            && !val.is_empty()
            && val
                .bytes()
                .all(|b| (0x21..=0x7E).contains(&b) && b != b'"' && b != b'\\')
        {
            return (key, val);
        }
    }
    ("CARGO_PKG_NAME", env!("CARGO_PKG_NAME").to_owned())
}

#[derive(Default)]
struct RecordingChannel {
    texts: Mutex<Vec<(String, String)>>,
    cards: Mutex<Vec<(String, OutboundCard)>>,
    edited_cards: Mutex<Vec<(String, String, OutboundCard)>>,
}

#[async_trait]
impl Channel for RecordingChannel {
    fn name(&self) -> &'static str {
        "telegram"
    }
    fn is_enabled(&self) -> bool {
        true
    }
    fn capabilities(&self) -> ChannelCapabilities {
        ChannelCapabilities::default()
    }
    fn default_chat_id(&self) -> Option<String> {
        Some("10001".into())
    }
    fn is_user_authorized(&self, user_id: &str) -> Result<bool> {
        Ok(user_id == "777")
    }
    async fn keep_typing(&self, _chat_id: &str) -> Infallible {
        std::future::pending().await
    }
    async fn send_text(&self, chat_id: &str, text: &str) -> Result<String> {
        let mut guard = self.texts.lock().unwrap();
        guard.push((chat_id.to_owned(), text.to_owned()));
        Ok(format!("msg_{}", guard.len()))
    }
    async fn send_card(&self, chat_id: &str, card: &OutboundCard) -> Result<String> {
        let mut guard = self.cards.lock().unwrap();
        guard.push((chat_id.to_owned(), card.clone()));
        Ok(format!("card_{}", guard.len()))
    }
    async fn edit_card(&self, chat_id: &str, message_id: &str, card: &OutboundCard) -> Result<()> {
        self.edited_cards.lock().unwrap().push((
            chat_id.to_owned(),
            message_id.to_owned(),
            card.clone(),
        ));
        Ok(())
    }
    async fn run_inbound_loop(
        self: Arc<Self>,
        _mailbox_tx: MailboxSender,
        _card_router: Arc<CardRouter>,
        shutdown: CancellationToken,
    ) -> Result<()> {
        shutdown.cancelled().await;
        Ok(())
    }
}

fn sample_calendar_event(id: &str, title: &str, status: &str) -> CalendarEvent {
    CalendarEvent {
        id: id.into(),
        ics_uid: format!("{id}@aumn"),
        source: "agent".into(),
        external_id: None,
        title: title.into(),
        description: String::new(),
        location: None,
        category: "personal".into(),
        event_kind: "span".into(),
        all_day: false,
        start_at_ms: 1_796_900_000_000,
        end_at_ms: 1_796_903_600_000,
        start_date: None,
        end_date: None,
        timezone: "Asia/Shanghai".into(),
        rrule: None,
        status: status.into(),
        priority: 2,
        confidence: Some(0.92),
        source_inbox_id: None,
        source_ref: None,
        reminders_minutes: vec![15],
        created_by: "agent".into(),
        version: 1,
        created_at_ms: now_ms(),
        updated_at_ms: now_ms(),
    }
}

fn base_test_config(tmp: &TempDir, mock_url: &str) -> AgentConfig {
    let mut cfg = AgentConfig {
        timezone: "Asia/Shanghai".into(),
        db_path: tmp.path().join("agent.db"),
        prompts_dir: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("config/prompts"),
        ..AgentConfig::default()
    };
    cfg.memory.enabled = false;
    cfg.memory.repo_path = tmp.path().join("memory");
    fs::create_dir_all(&cfg.memory.repo_path).unwrap();
    cfg.skills.dir = tmp.path().join("skills");
    fs::create_dir_all(&cfg.skills.dir).unwrap();
    cfg.hooks.enabled = false;
    cfg.hooks.seed_builtins = false;
    cfg.hooks.state_dir = tmp.path().join("hooks");
    cfg.workspace.allowed_roots = vec![tmp.path().to_path_buf()];
    cfg.models.acp_coder.default_workspace = tmp.path().to_path_buf();
    cfg.hub.uds_path = Some(tmp.path().join("no_hub.sock"));
    cfg.hub.http_base_url = mock_url.to_owned();
    cfg.hub.token = Some("hub_tok".into());
    cfg.cal.uds_path = Some(tmp.path().join("no_cal.sock"));
    cfg.cal.http_base_url = mock_url.to_owned();
    cfg.cal.token = Some("cal_tok".into());
    cfg.models.main.api_base_url = mock_url.to_owned();
    cfg.models.main.api_key = Some("gem_tok".into());
    cfg.models.worker.provider = "gemini".into();
    cfg.models.worker.model = "gemini-3.8-flash".into();
    cfg.models.worker.codex_auth_path = tmp.path().join("codex_auth.json");
    cfg.channels.telegram = TelegramConfig {
        enabled: true,
        api_base_url: mock_url.to_owned(),
        bot_token: Some("tg_secret_tok".into()),
        allowed_user_ids: vec![777],
        default_chat_id: "10001".into(),
        poll_timeout_secs: 0,
    };
    cfg.scheduler.cron_tool = true;
    cfg.tracking.enabled = true;
    cfg
}

fn build_main_agent(
    cfg: &AgentConfig,
    store: Store,
    channel: Arc<dyn Channel>,
) -> (Arc<MainAgent>, MailboxSender, MainMailbox) {
    let (tx, rx) = MainMailbox::channel(64);
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal).unwrap();
    let models = ModelRegistry::new(cfg.clone());
    let subagents = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        tx.clone(),
    );
    let cards = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
    let main = Arc::new(MainAgent::new(
        cfg.clone(),
        store,
        inbox,
        cal,
        models,
        subagents,
        channel,
        cards,
    ));
    (main, tx, rx)
}

// ============================================================================
// 1. Dynamic `cron` Tool: Schedule ("0 18 * * 5"), List/Get, Wakeup & Cancel
// ============================================================================

#[tokio::test]
async fn cron_tool_schedules_lists_delivers_via_wakeup_and_cancels() -> Result<()> {
    let tmp = TempDir::new()?;
    let gemini_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&gemini_calls);
    let app = Router::new()
        .route(
            "/v1beta/models/{action}",
            post(move |Json(body): Json<Value>| {
                let calls = Arc::clone(&calls_ref);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let text = body["contents"].to_string();
                    let tools = body
                        .get("tools")
                        .cloned()
                        .unwrap_or(Value::Null)
                        .to_string();
                    let part = if text.contains("每周五 18:00 汇总本周待办")
                        && !text.contains("next_scheduled_at_local")
                        && !text.contains("汇总本周待办并发给用户")
                    {
                        assert!(tools.contains("\"name\":\"schedule\""));
                        json!({
                            "functionCall": {
                                "name": "schedule",
                                "args": {
                                    "op": "create",
                                    "task_id": "friday_todo_digest",
                                    "title": "周五待办汇总",
                                    "cron": "0 18 * * 5",
                                    "prompt": "汇总本周待办并发给用户"
                                }
                            }
                        })
                    } else if text.contains("next_scheduled_at_local") {
                        json!({"text": "已为您安排每周五 18:00（Asia/Shanghai）汇总本周待办。"})
                    } else if text.contains("汇总本周待办并发给用户") {
                        json!({"text": "📋 本周待办汇总：共完成 4 项，剩余 1 项待跟进。"})
                    } else {
                        json!({"text": "ok"})
                    };
                    Json(json!({
                        "candidates": [{
                            "content": { "role": "model", "parts": [part] },
                            "finishReason": "STOP"
                        }]
                    }))
                }
            }),
        )
        .route(
            "/v1/events",
            get(|| async { Json(json!({ "events": [] })) }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let cfg = base_test_config(&tmp, &base_url);
    let store = Store::open(&cfg.db_path)?;
    let channel = Arc::new(RecordingChannel::default());
    let (main, tx, rx) = build_main_agent(&cfg, store.clone(), channel.clone());

    // Edge cases: invalid cron expression and invalid timezone are rejected cleanly.
    let tool = CronTool {
        store: store.clone(),
        default_timezone: cfg.timezone.clone(),
        static_tasks: Vec::new(),
        origin_channel: Some("telegram".into()),
        origin_chat_id: Some("10001".into()),
    };
    let mut ctx = ToolContext::new();
    assert!(
        tool.call(
            &mut ctx,
            CronToolArgs {
                op: "create".into(),
                cron: Some("99 18 * * 5".into()),
                prompt: Some("test".into()),
                title: None,
                task_id: None,
                timezone: None,
                tracked_item_id: None,
                reason: None,
                include_cancelled: false,
            }
        )
        .await
        .is_err()
    );
    assert!(
        tool.call(
            &mut ctx,
            CronToolArgs {
                op: "create".into(),
                cron: Some("0 18 * * 5".into()),
                prompt: Some("test".into()),
                title: None,
                task_id: None,
                timezone: Some("Mars/Olympus".into()),
                tracked_item_id: None,
                reason: None,
                include_cancelled: false,
            }
        )
        .await
        .is_err()
    );

    // End-to-end user chat scheduling `0 18 * * 5`.
    main.handle_event(MainEvent::UserChat {
        channel: "telegram".into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        text: "每周五 18:00 汇总本周待办".into(),
        inbound_update_id: None,
    })
    .await?;

    let listed = tool
        .call(
            &mut ctx,
            CronToolArgs {
                op: "list".into(),
                cron: None,
                prompt: None,
                title: None,
                task_id: None,
                timezone: None,
                tracked_item_id: None,
                reason: None,
                include_cancelled: false,
            },
        )
        .await?;
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["tasks"][0]["task_id"], "friday_todo_digest");
    assert_eq!(listed["tasks"][0]["cron"], "0 18 * * 5");

    let inspected = tool
        .call(
            &mut ctx,
            CronToolArgs {
                op: "get".into(),
                cron: None,
                prompt: None,
                title: None,
                task_id: Some("friday_todo_digest".into()),
                timezone: None,
                tracked_item_id: None,
                reason: None,
                include_cancelled: false,
            },
        )
        .await?;
    assert_eq!(inspected["task"]["status"], "active");

    // Trigger Scheduler at past Friday 2026-12-04 18:00:10+08:00 (`<= now_ms()`, so `available_at_ms` is immediately claimable).
    let fri_1800_ms = parse_flexible_time_ms("2026-12-04T18:00:10+08:00", "Asia/Shanghai")?;
    {
        let raw_db = open_raw_test_db(&cfg.db_path)?;
        raw_db.execute(
            "UPDATE scheduled_cron_tasks SET created_at_ms = ?1 WHERE task_id = 'friday_todo_digest'",
            [fri_1800_ms - 3_600_000],
        )?;
    }
    let scheduler = Scheduler::new(
        cfg.clone(),
        store.clone(),
        CalClient::new(&cfg.cal)?,
        ModelRegistry::new(cfg.clone()),
        tx.clone(),
    );
    assert_eq!(scheduler.enqueue_due_cron_at(fri_1800_ms)?, 1);
    // Repeat tick within the same minute must deduplicate!
    assert_eq!(scheduler.enqueue_due_cron_at(fri_1800_ms + 15_000)?, 0);

    // Run WakeupDispatcher until cron wakeup + outbox delivery complete.
    let hook_runner = HookRunner::new(
        cfg.clone(),
        store.clone(),
        InboxClient::new(&cfg.hub),
        CalClient::new(&cfg.cal)?,
        ModelRegistry::new(cfg.clone()),
        Arc::new(SkillRegistry::scan(&cfg.skills)),
        Arc::new(MemorySystem::new(cfg.memory.clone(), store.clone())),
        Arc::new(WorkspacePolicy::background(&cfg)),
    )?;
    let dispatcher =
        WakeupDispatcher::new(cfg.clone(), store.clone(), Arc::clone(&main), hook_runner);
    let shutdown = CancellationToken::new();
    let loop_handle = tokio::spawn({
        let d = Arc::clone(&dispatcher);
        let stop = shutdown.clone();
        async move { d.run_loop(rx, stop).await }
    });

    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, async {
        loop {
            let texts = channel.texts.lock().unwrap().clone();
            if texts
                .iter()
                .any(|(cid, t)| cid == "10001" && t.contains("本周待办汇总"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    shutdown.cancel();
    let _ = loop_handle.await;

    // Cancel the task and verify next Friday queues zero wakeups.
    let cancelled = tool
        .call(
            &mut ctx,
            CronToolArgs {
                op: "cancel".into(),
                cron: None,
                prompt: None,
                title: None,
                task_id: Some("friday_todo_digest".into()),
                timezone: None,
                tracked_item_id: None,
                reason: Some("假期暂停".into()),
                include_cancelled: false,
            },
        )
        .await?;
    assert_eq!(cancelled["cancelled"], true);
    let next_fri_ms = parse_flexible_time_ms("2026-12-18T18:00:10+08:00", "Asia/Shanghai")?;
    assert_eq!(scheduler.enqueue_due_cron_at(next_fri_ms)?, 0);
    Ok(())
}

// ============================================================================
// 2. Non-Agent Async Event Dispatch: Bypass In-Flight Tool + Dependent Order + Receipt Reuse
// ============================================================================

#[derive(Default)]
struct DispatchMockState {
    model_calls: AtomicUsize,
    cal_ignore_calls: AtomicUsize,
    hold_cal_list: AtomicBool,
    cal_list_entered: Notify,
    cal_list_release: Notify,
    events: Mutex<HashMap<String, CalendarEvent>>,
    tg_sent: Mutex<Vec<Value>>,
    tg_callbacks: Mutex<Vec<Value>>,
}

#[tokio::test]
async fn non_agent_events_bypass_inflight_tool_preserve_dependent_order_and_reuse_receipts()
-> Result<()> {
    let tmp = TempDir::new()?;
    let state = Arc::new(DispatchMockState::default());
    state.hold_cal_list.store(true, Ordering::SeqCst);
    let tentative = sample_calendar_event("evt_ignore_99", "待忽略社团活动", "tentative");
    state
        .events
        .lock()
        .unwrap()
        .insert(tentative.id.clone(), tentative.clone());

    let app = {
        let st = Arc::clone(&state);
        Router::new()
            .route(
                "/v1beta/models/{action}",
                post({
                    let st = Arc::clone(&st);
                    move |Json(body): Json<Value>| {
                        let st = Arc::clone(&st);
                        async move {
                            st.model_calls.fetch_add(1, Ordering::SeqCst);
                            let contents = body["contents"].to_string();
                            let part = if !contents.contains("\"events\"")
                                && !contents.contains("\"count\"")
                            {
                                json!({
                                    "functionCall": {
                                        "name": "cal",
                                        "args": { "op": "list" }
                                    }
                                })
                            } else {
                                json!({"text": "已查完下周日程，目前没有已确认安排。"})
                            };
                            Json(json!({
                                "candidates": [{
                                    "content": { "role": "model", "parts": [part] },
                                    "finishReason": "STOP"
                                }]
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/events",
                get({
                    let st = Arc::clone(&st);
                    move || {
                        let st = Arc::clone(&st);
                        async move {
                            if st.hold_cal_list.swap(false, Ordering::SeqCst) {
                                st.cal_list_entered.notify_waiters();
                                st.cal_list_release.notified().await;
                            }
                            Json(json!({ "events": [] }))
                        }
                    }
                }),
            )
            .route(
                "/v1/events/{id}",
                get({
                    let st = Arc::clone(&st);
                    move |AxumPath(id): AxumPath<String>| {
                        let st = Arc::clone(&st);
                        async move {
                            match st.events.lock().unwrap().get(&id).cloned() {
                                Some(ev) => Json(json!({ "event": ev })).into_response(),
                                None => StatusCode::NOT_FOUND.into_response(),
                            }
                        }
                    }
                }),
            )
            .route(
                "/v1/events/{id}/{action}",
                post({
                    let st = Arc::clone(&st);
                    move |AxumPath((id, action)): AxumPath<(String, String)>| {
                        let st = Arc::clone(&st);
                        async move {
                            if action == "dismiss" {
                                st.cal_ignore_calls.fetch_add(1, Ordering::SeqCst);
                            }
                            let mut map = st.events.lock().unwrap();
                            let ev = map.get_mut(&id).unwrap();
                            ev.status = match action.as_str() {
                                "confirm" => "confirmed".into(),
                                "dismiss" => "dismissed".into(),
                                "cancel" => "cancelled".into(),
                                _ => ev.status.clone(),
                            };
                            ev.version += 1;
                            Json(json!({ "event": ev.clone() }))
                        }
                    }
                }),
            )
            .route(
                "/bottg_secret_tok/{method}",
                post({
                    let st = Arc::clone(&st);
                    move |AxumPath(method): AxumPath<String>, Json(payload): Json<Value>| {
                        let st = Arc::clone(&st);
                        async move {
                            match method.as_str() {
                                "sendMessage" => {
                                    let mut guard = st.tg_sent.lock().unwrap();
                                    guard.push(payload);
                                    let mid = guard.len() as i64;
                                    Json(json!({"ok": true, "result": {"message_id": mid}}))
                                }
                                "editMessageText" => Json(json!({"ok": true, "result": true})),
                                "answerCallbackQuery" => {
                                    st.tg_callbacks.lock().unwrap().push(payload);
                                    Json(json!({"ok": true, "result": true}))
                                }
                                _ => Json(json!({"ok": true, "result": []})),
                            }
                        }
                    }
                }),
            )
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut cfg = base_test_config(&tmp, &base_url);
    fs::create_dir_all(cfg.skills.dir.join("demo-skill"))?;
    fs::write(
        cfg.skills.dir.join("demo-skill/SKILL.md"),
        "---\nname: demo-skill\ndescription: 演示技能\n---\n内容\n",
    )?;
    cfg.patrol.quiet_hours_start = "03:00".into();
    cfg.patrol.quiet_hours_end = "03:01".into();

    let store = Store::open(&cfg.db_path)?;
    let tg = Arc::new(TelegramChannel::new(
        cfg.channels.telegram.clone(),
        store.clone(),
    ));
    let cal = CalClient::new(&cfg.cal)?;
    let router = CardRouter::new(store.clone(), cal, &cfg.timezone);
    // Pre-send an existing tentative proposal card in chat 10001 and extract its real "忽略" `callback_data`.
    let _card_id = router
        .send_tentative_proposal_card(tg.as_ref(), "10001", &tentative)
        .await?;
    let ignore_callback_data = {
        let sent = state.tg_sent.lock().unwrap();
        let rows = sent[0]["reply_markup"]["inline_keyboard"]
            .as_array()
            .expect("inline_keyboard rows");
        rows.iter()
            .flat_map(|r| r.as_array().into_iter().flatten())
            .find(|btn| btn["text"].as_str().unwrap_or_default().contains("忽略"))
            .and_then(|btn| btn["callback_data"].as_str())
            .expect("ignore button callback_data")
            .to_owned()
    };
    state.tg_sent.lock().unwrap().clear();

    let (main, tx, rx) = build_main_agent(&cfg, store.clone(), tg.clone());
    let shutdown = CancellationToken::new();
    let serial_handle = tokio::spawn({
        let main = Arc::clone(&main);
        let stop = shutdown.clone();
        async move { main.run_serial_loop(rx, stop).await }
    });

    let mk_inbound = |id: i64, kind: &str, text: &str, cb: Option<&str>| InboundUpdateRecord {
        channel: "telegram".into(),
        update_id: id,
        kind: kind.into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        callback_id: cb.map(str::to_owned),
        payload_text: text.into(),
        status: "pending".into(),
        created_at_ms: 1_796_800_000_000 + id,
        updated_at_ms: 1_796_800_000_000 + id,
    };

    // 1) Start Agent turn (update_id = 1) and wait until its tool call `cal(op="list")` suspends!
    let turn1 = mk_inbound(1, "message", "帮我查一下下周安排", None);
    store.enqueue_inbound_update(&turn1)?;
    assert_eq!(tg.recover_pending_inbound(&tx, &router).await?, 1);
    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, state.cal_list_entered.notified()).await?;
    let calls_at_suspend = state.model_calls.load(Ordering::SeqCst);
    assert_eq!(calls_at_suspend, 1);
    assert!(store.is_inbound_update_pending("telegram", 1)?);

    // 2) While update_id = 1 is suspended in the SAME chat `10001`, enqueue:
    //    - `/skills` (update 2)
    //    - card `[🗑 忽略]` callback (update 3)
    //    - `/thinking high` (update 4) -> `/thinking` (update 5) (dependent sequence!)
    let u_skills = mk_inbound(2, "message", "/skills", None);
    let u_ignore = mk_inbound(3, "callback", &ignore_callback_data, Some("cb_ignore_3"));
    let u_think_set = mk_inbound(4, "message", "/thinking high", None);
    let u_think_get = mk_inbound(5, "message", "/thinking", None);
    for u in [&u_skills, &u_ignore, &u_think_set, &u_think_get] {
        store.enqueue_inbound_update(u)?;
    }
    assert_eq!(tg.recover_pending_inbound(&tx, &router).await?, 4);

    // Wait for updates 2, 3, 4, 5 to finish BEFORE releasing the suspended Agent tool!
    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, async {
        loop {
            let all_done = [2_i64, 3, 4, 5].iter().all(|&id| {
                store
                    .inbound_update_status("telegram", id)
                    .ok()
                    .flatten()
                    .as_deref()
                    == Some("done")
            });
            let outbox_done = [2_i64, 4, 5].iter().all(|&id| {
                store
                    .is_outbox_sent(&format!("outbox_reply_telegram_{id}"))
                    .unwrap_or(false)
            });
            if all_done && outbox_done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await?;

    // Verify 0 extra model calls while original Agent turn 1 is still suspended!
    assert_eq!(state.model_calls.load(Ordering::SeqCst), calls_at_suspend);
    assert!(store.is_inbound_update_pending("telegram", 1)?);

    let sent_before_release: Vec<String> = state
        .tg_sent
        .lock()
        .unwrap()
        .iter()
        .filter_map(|v| v["text"].as_str().map(str::to_owned))
        .collect();
    assert!(
        sent_before_release.iter().any(|t| t.contains("demo-skill")),
        "expected /skills receipt before tool release, got {sent_before_release:?}"
    );
    // Dependent ordering check: `/thinking` (update 5) MUST observe `high` set by `/thinking high` (update 4)!
    assert!(
        sent_before_release.len() >= 3
            && sent_before_release
                .last()
                .is_some_and(|t| t.contains("high")),
        "dependent /thinking query must observe `high`, sent messages: {sent_before_release:?}"
    );
    let cb_toasts = state.tg_callbacks.lock().unwrap().clone();
    assert_eq!(cb_toasts.len(), 1);
    assert!(
        cb_toasts[0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("忽略")
    );

    // 3) Release suspended tool call and verify original turn 1 finishes normally.
    state.cal_list_release.notify_waiters();
    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, async {
        while !store.is_outbox_sent("outbox_reply_telegram_1")? {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert_eq!(state.model_calls.load(Ordering::SeqCst), 2);

    // 4) Re-deliver update 2 (`/skills`) and update 3 (`callback`) -> must reuse persisted receipts
    //    with 0 extra model calls and 0 extra `cal` ignore calls!
    let sent_count_before = state.tg_sent.lock().unwrap().len();
    let ignore_calls_before = state.cal_ignore_calls.load(Ordering::SeqCst);
    let skills_receipt = tg
        .redeliver_or_recover_inbound(&u_skills, &tx, &router)
        .await?
        .expect("reused /skills outbox receipt");
    assert!(skills_receipt.contains("demo-skill"));
    let cb_receipt = tg
        .redeliver_or_recover_inbound(&u_ignore, &tx, &router)
        .await?
        .expect("reused callback receipt");
    assert!(cb_receipt.contains("忽略"));
    assert_eq!(state.model_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        state.cal_ignore_calls.load(Ordering::SeqCst),
        ignore_calls_before
    );
    assert_eq!(state.tg_sent.lock().unwrap().len(), sent_count_before);
    assert_eq!(state.tg_callbacks.lock().unwrap().len(), 2);

    shutdown.cancel();
    let _ = serial_handle.await;
    Ok(())
}

#[tokio::test]
async fn wakeup_dispatcher_non_agent_commands_and_callback_bypass_inflight_turn() -> Result<()> {
    let tmp = TempDir::new()?;
    let state = Arc::new(DispatchMockState::default());
    state.hold_cal_list.store(true, Ordering::SeqCst);
    let tentative = sample_calendar_event("evt_wakeup_77", "唤醒队列下待忽略提案", "tentative");
    state
        .events
        .lock()
        .unwrap()
        .insert(tentative.id.clone(), tentative.clone());

    let app = {
        let st = Arc::clone(&state);
        Router::new()
            .route(
                "/v1beta/models/{action}",
                post({
                    let st = Arc::clone(&st);
                    move |Json(body): Json<Value>| {
                        let st = Arc::clone(&st);
                        async move {
                            st.model_calls.fetch_add(1, Ordering::SeqCst);
                            let contents = body["contents"].to_string();
                            let part = if !contents.contains("\"events\"")
                                && !contents.contains("\"count\"")
                            {
                                json!({
                                    "functionCall": {
                                        "name": "cal",
                                        "args": { "op": "list" }
                                    }
                                })
                            } else {
                                json!({"text": "WakeupDispatcher 原回合已正常完成。"})
                            };
                            Json(json!({
                                "candidates": [{
                                    "content": { "role": "model", "parts": [part] },
                                    "finishReason": "STOP"
                                }]
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/events",
                get({
                    let st = Arc::clone(&st);
                    move || {
                        let st = Arc::clone(&st);
                        async move {
                            if st.hold_cal_list.swap(false, Ordering::SeqCst) {
                                st.cal_list_entered.notify_waiters();
                                st.cal_list_release.notified().await;
                            }
                            Json(json!({ "events": [] }))
                        }
                    }
                }),
            )
            .route(
                "/v1/events/{id}",
                get({
                    let st = Arc::clone(&st);
                    move |AxumPath(id): AxumPath<String>| {
                        let st = Arc::clone(&st);
                        async move {
                            match st.events.lock().unwrap().get(&id).cloned() {
                                Some(ev) => Json(json!({ "event": ev })).into_response(),
                                None => StatusCode::NOT_FOUND.into_response(),
                            }
                        }
                    }
                }),
            )
            .route(
                "/v1/events/{id}/{action}",
                post({
                    let st = Arc::clone(&st);
                    move |AxumPath((id, action)): AxumPath<(String, String)>| {
                        let st = Arc::clone(&st);
                        async move {
                            if action == "dismiss" {
                                st.cal_ignore_calls.fetch_add(1, Ordering::SeqCst);
                            }
                            let mut map = st.events.lock().unwrap();
                            let ev = map.get_mut(&id).unwrap();
                            ev.status = "dismissed".into();
                            ev.version += 1;
                            Json(json!({ "event": ev.clone() }))
                        }
                    }
                }),
            )
            .route(
                "/bottg_secret_tok/{method}",
                post({
                    let st = Arc::clone(&st);
                    move |AxumPath(method): AxumPath<String>, Json(payload): Json<Value>| {
                        let st = Arc::clone(&st);
                        async move {
                            match method.as_str() {
                                "sendMessage" => {
                                    let mut guard = st.tg_sent.lock().unwrap();
                                    guard.push(payload);
                                    let mid = guard.len() as i64;
                                    Json(json!({"ok": true, "result": {"message_id": mid}}))
                                }
                                "editMessageText" => Json(json!({"ok": true, "result": true})),
                                "answerCallbackQuery" => {
                                    st.tg_callbacks.lock().unwrap().push(payload);
                                    Json(json!({"ok": true, "result": true}))
                                }
                                _ => Json(json!({"ok": true, "result": []})),
                            }
                        }
                    }
                }),
            )
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut cfg = base_test_config(&tmp, &base_url);
    cfg.patrol.quiet_hours_start = "03:00".into();
    cfg.patrol.quiet_hours_end = "03:01".into();
    fs::create_dir_all(cfg.skills.dir.join("fast-ops"))?;
    fs::write(
        cfg.skills.dir.join("fast-ops/SKILL.md"),
        "---\nname: fast-ops\ndescription: 秒回技能\n---\n正文\n",
    )?;

    let store = Store::open(&cfg.db_path)?;
    let tg = Arc::new(TelegramChannel::new(
        cfg.channels.telegram.clone(),
        store.clone(),
    ));
    let router = CardRouter::new(store.clone(), CalClient::new(&cfg.cal)?, &cfg.timezone);
    let _ = router
        .send_tentative_proposal_card(tg.as_ref(), "10001", &tentative)
        .await?;
    let ignore_cb = {
        let sent = state.tg_sent.lock().unwrap();
        sent[0]["reply_markup"]["inline_keyboard"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|r| r.as_array().into_iter().flatten())
            .find(|b| b["text"].as_str().unwrap_or_default().contains("忽略"))
            .and_then(|b| b["callback_data"].as_str())
            .unwrap()
            .to_owned()
    };
    state.tg_sent.lock().unwrap().clear();

    let (main, tx, rx) = build_main_agent(&cfg, store.clone(), tg.clone());
    let hook_runner = HookRunner::new(
        cfg.clone(),
        store.clone(),
        InboxClient::new(&cfg.hub),
        CalClient::new(&cfg.cal)?,
        ModelRegistry::new(cfg.clone()),
        Arc::new(SkillRegistry::scan(&cfg.skills)),
        Arc::new(MemorySystem::new(cfg.memory.clone(), store.clone())),
        Arc::new(WorkspacePolicy::background(&cfg)),
    )?;
    let dispatcher =
        WakeupDispatcher::new(cfg.clone(), store.clone(), Arc::clone(&main), hook_runner);
    let shutdown = CancellationToken::new();
    let loop_handle = tokio::spawn({
        let d = Arc::clone(&dispatcher);
        let stop = shutdown.clone();
        async move { d.run_loop(rx, stop).await }
    });

    let mk = |id: i64, kind: &str, text: &str, cb: Option<&str>| InboundUpdateRecord {
        channel: "telegram".into(),
        update_id: id,
        kind: kind.into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        callback_id: cb.map(str::to_owned),
        payload_text: text.into(),
        status: "pending".into(),
        created_at_ms: 1_796_800_100_000 + id,
        updated_at_ms: 1_796_800_100_000 + id,
    };

    store.enqueue_inbound_update(&mk(10, "message", "查日程", None))?;
    tg.recover_pending_inbound(&tx, &router).await?;
    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, state.cal_list_entered.notified()).await?;
    assert_eq!(state.model_calls.load(Ordering::SeqCst), 1);

    // Send `/skills` and card ignore callback while WakeupDispatcher has chat `10001` locked in an active `user_chat` wakeup!
    store.enqueue_inbound_update(&mk(11, "message", "/skills", None))?;
    store.enqueue_inbound_update(&mk(12, "callback", &ignore_cb, Some("cb_12")))?;
    assert_eq!(tg.recover_pending_inbound(&tx, &router).await?, 2);

    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, async {
        while !store.is_outbox_sent("outbox_reply_telegram_11")?
            || store.inbound_callback_receipt("telegram", 12)?.is_none()
        {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    // Both finished before releasing `cal(op="list")`, with 0 extra model calls!
    assert_eq!(state.model_calls.load(Ordering::SeqCst), 1);
    assert!(store.is_inbound_update_pending("telegram", 10)?);

    state.cal_list_release.notify_waiters();
    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, async {
        while !store.is_outbox_sent("outbox_reply_telegram_10")? {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert_eq!(state.model_calls.load(Ordering::SeqCst), 2);

    shutdown.cancel();
    let _ = loop_handle.await;
    Ok(())
}

// ============================================================================
// 3. Cross-Session `tracking` + Rig Worker Research + Out-of-Order Backfill + Close Isolation
// ============================================================================

#[tokio::test]
async fn contest_registration_tracking_out_of_order_backfill_dedup_worker_research_and_close_isolation()
-> Result<()> {
    let tmp = TempDir::new()?;
    let captured_main_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let worker_mode: Arc<Mutex<String>> = Arc::new(Mutex::new("correction_sunday".into()));

    let app = {
        let prompts_ref = Arc::clone(&captured_main_prompts);
        let mode_ref = Arc::clone(&worker_mode);
        Router::new()
            .route(
                "/v1beta/models/{action}",
                post(move |Json(body): Json<Value>| {
                    let prompts = Arc::clone(&prompts_ref);
                    let mode = Arc::clone(&mode_ref);
                    async move {
                        let raw = body.to_string();
                        if raw.contains("Tracking Research Worker") {
                            let current_mode = mode.lock().unwrap().clone();
                            let report = match current_mode.as_str() {
                                "correction_sunday" => json!({
                                    "updates": [{
                                        "title": "报名截止延期至周日",
                                        "current_state": "校内报名截止时间已更正延期至周日 22:00，等待队长上传报名表",
                                        "description": "竞赛群张老师发布紧急更正通知",
                                        "effective_at": "2026-12-10T16:00:00+08:00",
                                        "source_kind": "inbox",
                                        "source_event_id": "msg_202",
                                        "source_ref": "竞赛通知群 张老师 (event#msg_202): 报名顺延至本周日 22:00"
                                    }],
                                    "should_notify": true,
                                    "notify_reason": "报名截止时间发生变更（周五改至周日 22:00）",
                                    "summary": "📢 寒假比赛报名截止时间已延期至周日 22:00（来源：竞赛通知群张老师）。"
                                }),
                                "silent_progress" => json!({
                                    "updates": [{
                                        "title": "学院汇总初步名单",
                                        "current_state": "校内报名截止时间仍为周日 22:00，学院已同步报名模板",
                                        "description": "常规材料同步",
                                        "effective_at": "2026-12-10T17:00:00+08:00",
                                        "source_kind": "inbox",
                                        "source_event_id": "msg_205",
                                        "source_ref": "竞赛通知群 助教 (event#msg_205): 模板已传群文件"
                                    }],
                                    "should_notify": false,
                                    "notify_reason": null,
                                    "summary": ""
                                }),
                                _ => json!({
                                    "updates": [{
                                        "title": "迟到的结项后消息",
                                        "current_state": "不应写入",
                                        "effective_at": "2026-12-11T10:00:00+08:00",
                                        "source_kind": "inbox",
                                        "source_event_id": "msg_999",
                                        "source_ref": "event#msg_999"
                                    }],
                                    "should_notify": true,
                                    "notify_reason": "迟到测试",
                                    "summary": "不应发送"
                                }),
                            };
                            return Json(json!({
                                "candidates": [{
                                    "content": { "role": "model", "parts": [{"text": report.to_string()}] },
                                    "finishReason": "STOP"
                                }]
                            }));
                        }

                        prompts.lock().unwrap().push(raw.clone());
                        let contents = body["contents"].to_string();
                        let part = if contents.contains("比赛怎么样了")
                            && !contents.contains("\"updates\"")
                        {
                            json!({
                                "functionCall": {
                                    "name": "tracking",
                                    "args": {
                                        "op": "get",
                                        "item_id": "trk_winter_contest"
                                    }
                                }
                            })
                        } else {
                            assert!(
                                contents.contains("周日 22:00") && contents.contains("msg_202"),
                                "expected Sunday correction & provenance in tracking get output: {contents}"
                            );
                            json!({
                                "text": "寒假比赛目前最新截止时间已延期到周日 22:00（更正来源：竞赛通知群张老师 event#msg_202；此前周五截止的旧通知已归档在时间线后方）。"
                            })
                        };
                        Json(json!({
                            "candidates": [{
                                "content": { "role": "model", "parts": [part] },
                                "finishReason": "STOP"
                            }]
                        }))
                    }
                }),
            )
            .route(
                "/v1/inbox",
                get(|| async { Json(json!({ "events": [] })) }),
            )
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let cfg = base_test_config(&tmp, &base_url);
    let store = Store::open(&cfg.db_path)?;
    let tracking_tool = TrackingTool {
        store: store.clone(),
        timezone: cfg.timezone.clone(),
        origin_channel: Some("telegram".into()),
        origin_chat_id: Some("10001".into()),
        scheduler_enabled: true,
        static_cron_tasks: Vec::new(),
        hooks_enabled: true,
        patrol_enabled: true,
        hooks_seed_builtins: true,
        default_bind_tracking: true,
    };
    let mut ctx = ToolContext::new();

    // 1) Create tracked item from "已组队，等校内通知".
    let created = tracking_tool
        .call(
            &mut ctx,
            TrackingToolArgs {
                op: "create".into(),
                item_id: Some("trk_winter_contest".into()),
                title: Some("寒假比赛报名".into()),
                background: Some("三人已组队，等待教务与竞赛群校内报名通知".into()),
                current_state: Some("已组队，等校内通知".into()),
                description: Some("用户首次建项".into()),
                effective_at: Some("2026-12-08T20:00:00+08:00".into()),
                source_kind: Some("user_chat".into()),
                source_event_id: Some("chat_init_1".into()),
                source_ref: Some("用户对话 2026-12-08 20:00".into()),
                cal_event_id: None,
                cal_todo_id: Some("todo_contest_1".into()),
                refs: Some(vec!["GOAL.md".into(), "projects/contest.md".into()]),
                status: None,
                reason: None,
                query: None,
                limit: None,
                cursor: None,
                check_kind: None,
                target_name: None,
                cron: None,
                cron_prompt: None,
                source_filter: None,
                conversation_filter: None,
                keywords: Vec::new(),
            },
        )
        .await?;
    assert_eq!(created["item"]["item_id"], "trk_winter_contest");
    assert_eq!(created["item"]["status"], "active");

    // Seed a dedicated hook + bind shared hook (`hub-digest`), dedicated hook, and `cron` check.
    store.upsert_hook_once(
        None,
        &HookUpsert {
            name: "contest-dedicated-watch".into(),
            description: "比赛报名专属检查".into(),
            script: "#!/usr/bin/env bash\nexit 0\n".into(),
            poll_interval_secs: 600,
            wake_prompt: "检查比赛报名".into(),
            priority: "routine".into(),
            debounce_ms: 5_000,
            worker_profile: "readonly".into(),
            expires_at_ms: None,
            max_consecutive_failures: 3,
            target_channel: Some("telegram".into()),
            target_chat_id: Some("10001".into()),
        },
    )?;
    for (kind, target, cron_expr, kws) in [
        (
            "shared_hook",
            Some("hub-digest"),
            None,
            vec!["比赛".to_string(), "报名".to_string()],
        ),
        (
            "dedicated_hook",
            Some("contest-dedicated-watch"),
            None,
            Vec::new(),
        ),
        (
            "cron",
            Some("cron_contest_fri"),
            Some("0 9 * * 5"),
            Vec::new(),
        ),
    ] {
        tracking_tool
            .call(
                &mut ctx,
                TrackingToolArgs {
                    op: "bind_check".into(),
                    item_id: Some("trk_winter_contest".into()),
                    check_kind: Some(kind.into()),
                    target_name: target.map(str::to_owned),
                    cron: cron_expr.map(str::to_owned),
                    keywords: kws,
                    title: None,
                    background: None,
                    current_state: None,
                    description: None,
                    effective_at: None,
                    source_kind: None,
                    source_event_id: None,
                    source_ref: None,
                    cal_event_id: None,
                    cal_todo_id: None,
                    refs: None,
                    status: None,
                    reason: None,
                    query: None,
                    limit: None,
                    cursor: None,
                    cron_prompt: None,
                    source_filter: None,
                    conversation_filter: None,
                },
            )
            .await?;
    }
    // Shared hook routing test: matching keyword queues 1 coalesced tracking research wakeup, non-matching queues 0.
    assert_eq!(
        route_hook_wake_to_tracked_items(
            &cfg,
            &store,
            "hub-digest",
            "普通食堂菜单更新",
            r#"{"event_id":"90"}"#
        )?,
        0
    );
    assert_eq!(
        route_hook_wake_to_tracked_items(
            &cfg,
            &store,
            "hub-digest",
            "竞赛群：比赛报名顺延通知",
            r#"{"event_id":"202"}"#
        )?,
        1
    );

    // 2) First receive "延期到周日" correction (`2026-12-10T16:00:00+08:00`) via Rig Worker research!
    let channel = Arc::new(RecordingChannel::default());
    let (main, _tx, _rx) = build_main_agent(&cfg, store.clone(), channel.clone());
    let models = ModelRegistry::new(cfg.clone());
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let memory = Arc::new(MemorySystem::new(cfg.memory.clone(), store.clone()));

    let run1 = run_tracking_research_with_worker(
        &cfg,
        &store,
        &models,
        &inbox,
        &cal,
        &memory,
        "run_sunday_202",
        "trk_winter_contest",
        "hook:hub-digest",
        "竞赛通知群 张老师：报名顺延至本周日 22:00 (event#msg_202)",
    )
    .await?;
    assert_eq!(run1.appended_updates, 1);
    assert_eq!(run1.decision, "notify");
    let delivery_id = run1.delivery_id.clone().expect("proactive delivery queued");
    main.handle_event(MainEvent::OutboxReady {
        delivery_id: delivery_id.clone(),
    })
    .await?;
    assert_eq!(channel.texts.lock().unwrap().len(), 1);
    assert!(channel.texts.lock().unwrap()[0].1.contains("周日 22:00"));
    let runs_after_send = store.list_tracking_research_runs(Some("trk_winter_contest"), 5)?;
    assert!(
        runs_after_send[0].delivered,
        "outbox delivery must mark research run delivered=true"
    );

    // 3) Duplicate redelivery of the SAME notice (`msg_202`) produces ONLY ONE update and `decision = "skip"`.
    let dup_run = run_tracking_research_with_worker(
        &cfg,
        &store,
        &models,
        &inbox,
        &cal,
        &memory,
        "run_sunday_202_dup",
        "trk_winter_contest",
        "hook:hub-digest",
        "重复投递 event#msg_202",
    )
    .await?;
    assert_eq!(dup_run.appended_updates, 0);
    assert_eq!(dup_run.decision, "skip");
    assert!(dup_run.delivery_id.is_none());

    // 4) Backfill late-arriving OLDER notice "原定周五截止" (`2026-12-09T10:00:00+08:00` < `2026-12-10T16:00:00+08:00`).
    let backfilled = tracking_tool
        .call(
            &mut ctx,
            TrackingToolArgs {
                op: "create_entry".into(),
                item_id: Some("trk_winter_contest".into()),
                title: Some("原定周五截止通知（补录）".into()),
                current_state: Some("校内报名原定周五 18:00 截止".into()),
                description: Some("迟到同步的历史群公告".into()),
                effective_at: Some("2026-12-09T10:00:00+08:00".into()),
                source_kind: Some("inbox".into()),
                source_event_id: Some("msg_101".into()),
                source_ref: Some("教务通知群 李老师 (event#msg_101): 原定周五 18:00 截止".into()),
                background: None,
                cal_event_id: None,
                cal_todo_id: None,
                refs: None,
                status: None,
                reason: None,
                query: None,
                limit: None,
                cursor: None,
                check_kind: None,
                target_name: None,
                cron: None,
                cron_prompt: None,
                source_filter: None,
                conversation_filter: None,
                keywords: Vec::new(),
            },
        )
        .await?;
    assert_eq!(backfilled["status"], "appended");

    // Verify timeline ordering & top-level `current_state`:
    // Sunday correction (`2026-12-10`) MUST stay ahead of Friday notice (`2026-12-09`),
    // and top-level `current_state` MUST still reflect Sunday!
    let (item_now, timeline) = store
        .get_tracked_item_with_timeline("trk_winter_contest", 10)?
        .expect("item exists");
    assert_eq!(timeline.len(), 3);
    assert_eq!(timeline[0].source_event_id.as_deref(), Some("msg_202"));
    assert_eq!(timeline[1].source_event_id.as_deref(), Some("msg_101"));
    assert_eq!(timeline[2].source_event_id.as_deref(), Some("chat_init_1"));
    assert!(
        item_now.current_state.contains("周日 22:00"),
        "top-level current_state must remain latest effective conclusion, got: {}",
        item_now.current_state
    );

    // 5) Routine progress update (`should_notify = false`) appends silently without notifying user.
    *worker_mode.lock().unwrap() = "silent_progress".into();
    let silent_run = run_tracking_research_with_worker(
        &cfg,
        &store,
        &models,
        &inbox,
        &cal,
        &memory,
        "run_silent_205",
        "trk_winter_contest",
        "hook:hub-digest",
        "模板已上传 event#msg_205",
    )
    .await?;
    assert_eq!(silent_run.appended_updates, 1);
    assert_eq!(silent_run.decision, "skip");
    assert_eq!(channel.texts.lock().unwrap().len(), 1);

    // 6) Rotate session via `/clear` AND reopen Store/MainAgent (simulating session switch + daemon restart),
    //    then ask "比赛怎么样了".
    let clear_upd = InboundUpdateRecord {
        channel: "telegram".into(),
        update_id: 88,
        kind: "private_command".into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        callback_id: None,
        payload_text: "/clear".into(),
        status: "pending".into(),
        created_at_ms: now_ms(),
        updated_at_ms: now_ms(),
    };
    store.enqueue_inbound_update(&clear_upd)?;
    main.handle_event(MainEvent::UserChat {
        channel: "telegram".into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        text: "/clear".into(),
        inbound_update_id: Some(88),
    })
    .await?;
    drop(main);
    drop(store);

    let reopened_store = Store::open(&cfg.db_path)?;
    let reopened_channel = Arc::new(RecordingChannel::default());
    let (reopened_main, _tx2, _rx2) =
        build_main_agent(&cfg, reopened_store.clone(), reopened_channel.clone());
    reopened_main
        .handle_event(MainEvent::UserChat {
            channel: "telegram".into(),
            chat_id: "10001".into(),
            user_id: "777".into(),
            text: "比赛怎么样了".into(),
            inbound_update_id: None,
        })
        .await?;

    let prompts = captured_main_prompts.lock().unwrap().clone();
    assert!(
        prompts
            .iter()
            .any(|p| p.contains("<active_tracked_items>") && p.contains("trk_winter_contest")),
        "turn context must inject <active_tracked_items> across rotated sessions"
    );
    let replies = reopened_channel.texts.lock().unwrap().clone();
    assert_eq!(replies.len(), 1);
    assert!(replies[0].1.contains("周日 22:00") && replies[0].1.contains("msg_202"));

    // 7) Close item via `set_status("completed", reason)` -> dedicated hook disabled, linked cron cancelled,
    //    shared hook unsubscribed, and a previously queued late message produces 0 updates and 0 notifications!
    let reopened_tool = TrackingTool {
        store: reopened_store.clone(),
        timezone: cfg.timezone.clone(),
        origin_channel: Some("telegram".into()),
        origin_chat_id: Some("10001".into()),
        scheduler_enabled: true,
        static_cron_tasks: Vec::new(),
        hooks_enabled: true,
        patrol_enabled: true,
        hooks_seed_builtins: true,
        default_bind_tracking: true,
    };
    let closed = reopened_tool
        .call(
            &mut ctx,
            TrackingToolArgs {
                op: "set_status".into(),
                item_id: Some("trk_winter_contest".into()),
                status: Some("completed".into()),
                reason: Some("已完成报名提交，不用跟了".into()),
                title: None,
                background: None,
                current_state: None,
                description: None,
                effective_at: None,
                source_kind: None,
                source_event_id: None,
                source_ref: None,
                cal_event_id: None,
                cal_todo_id: None,
                refs: None,
                query: None,
                limit: None,
                cursor: None,
                check_kind: None,
                target_name: None,
                cron: None,
                cron_prompt: None,
                source_filter: None,
                conversation_filter: None,
                keywords: Vec::new(),
            },
        )
        .await?;
    assert_eq!(closed["item"]["status"], "completed");
    assert_eq!(closed["item"]["status_reason"], "已完成报名提交，不用跟了");
    assert_eq!(closed["active_subscriptions"], 0);
    assert!(
        !reopened_store
            .get_hook("contest-dedicated-watch")?
            .unwrap()
            .enabled,
        "dedicated hook must be disabled when tracked item closes"
    );
    assert_eq!(
        reopened_store
            .get_scheduled_cron_task("cron_contest_fri")?
            .unwrap()
            .status,
        "cancelled",
        "linked cron task must be cancelled when tracked item closes"
    );

    let timeline_count_at_close = reopened_store
        .get_tracked_item_with_timeline("trk_winter_contest", 20)?
        .unwrap()
        .1
        .len();

    // Deliver a previously queued different message after closure (testing both Gate 1 pre-worker and Gate 2 pre-commit).
    *worker_mode.lock().unwrap() = "late_after_close".into();
    let late_gate1 = run_tracking_research_with_worker(
        &cfg,
        &reopened_store,
        &ModelRegistry::new(cfg.clone()),
        &InboxClient::new(&cfg.hub),
        &CalClient::new(&cfg.cal)?,
        &Arc::new(MemorySystem::new(
            cfg.memory.clone(),
            reopened_store.clone(),
        )),
        "run_late_gate1",
        "trk_winter_contest",
        "hook:hub-digest",
        "迟到不同消息 event#msg_998",
    )
    .await?;
    assert_eq!(late_gate1.appended_updates, 0);
    assert_eq!(late_gate1.decision, "inactive_abort");
    assert!(late_gate1.delivery_id.is_none());

    let late_gate2 = commit_tracking_worker_report(
        &cfg,
        &reopened_store,
        "run_late_gate2",
        "trk_winter_contest",
        "hook:hub-digest",
        &TrackingWorkerReport {
            updates: vec![ProposedTrackedUpdate {
                title: "结项前已跑完但晚提交的核查结果".into(),
                current_state: "不应污染已结项事项".into(),
                description: "并发晚到结果".into(),
                effective_at: Some("2026-12-11T12:00:00+08:00".into()),
                source_kind: Some("inbox".into()),
                source_event_id: Some("msg_999".into()),
                source_ref: Some("event#msg_999".into()),
            }],
            should_notify: true,
            notify_reason: Some("并发晚到结果".into()),
            summary: "不应发送提醒".into(),
        },
    )?;
    assert_eq!(late_gate2.appended_updates, 0);
    assert_eq!(late_gate2.decision, "inactive_abort");
    assert!(late_gate2.delivery_id.is_none());

    let timeline_count_after_late = reopened_store
        .get_tracked_item_with_timeline("trk_winter_contest", 20)?
        .unwrap()
        .1
        .len();
    assert_eq!(timeline_count_after_late, timeline_count_at_close);
    assert_eq!(reopened_channel.texts.lock().unwrap().len(), 1);
    Ok(())
}

// ============================================================================
// 4. External Tool Integration: Compare 3 MCP Exposure Modes + Auth + Ambiguity + Reconnect + Policy
// ============================================================================

#[derive(Default)]
struct McpCompareState {
    offline: AtomicBool,
    calls: AtomicUsize,
}

async fn mcp_http_rpc(
    State((state, server_label)): State<(Arc<McpCompareState>, &'static str)>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Response {
    if state.offline.load(Ordering::SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let (_, env_val) = mcp_test_env_var();
    let expected = format!("secret-{env_val}");
    if headers.get("x-mcp-token").and_then(|v| v.to_str().ok()) != Some(expected.as_str()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let schema = json!({
        "type": "object",
        "properties": {
            "text": { "type": "string", "description": "Item payload text" }
        },
        "required": ["text"]
    });
    let result = match req["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": req["params"]["protocolVersion"],
            "capabilities": { "tools": {} },
            "serverInfo": { "name": server_label, "version": "1.0" }
        }),
        Some("notifications/initialized") => return StatusCode::ACCEPTED.into_response(),
        Some("tools/list") => json!({
            "tools": [
                {
                    "name": "read_item",
                    "description": format!("Read item from {server_label}"),
                    "inputSchema": schema,
                    "annotations": { "readOnlyHint": true, "idempotentHint": true, "openWorldHint": false }
                },
                {
                    "name": "write_item",
                    "description": format!("Write item to {server_label}"),
                    "inputSchema": schema,
                    "annotations": { "destructiveHint": true, "readOnlyHint": false }
                }
            ]
        }),
        Some("tools/call") => {
            state.calls.fetch_add(1, Ordering::SeqCst);
            let tool_name = req["params"]["name"].as_str().unwrap_or("?");
            let text = req["params"]["arguments"]["text"].as_str().unwrap_or("");
            json!({
                "content": [{
                    "type": "text",
                    "text": format!("{server_label}:{tool_name}:{text}")
                }]
            })
        }
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    Json(json!({ "jsonrpc": "2.0", "id": req["id"], "result": result })).into_response()
}

#[tokio::test]
async fn mcp_three_exposure_modes_comparison_credentials_ambiguity_reconnect_and_readonly_policy()
-> Result<()> {
    let tmp = TempDir::new()?;
    let fixture_state = Arc::new(McpCompareState::default());
    let mirror_state = Arc::new(McpCompareState::default());
    let mode_turns: Arc<Mutex<Vec<(String, usize, usize)>>> = Arc::new(Mutex::new(Vec::new()));
    let current_turn_counter = Arc::new(AtomicUsize::new(0));
    let current_initial_schema = Arc::new(AtomicUsize::new(0));

    let model_handler = {
        let turns_ref = Arc::clone(&current_turn_counter);
        let schema_ref = Arc::clone(&current_initial_schema);
        move |Json(body): Json<Value>| {
            let turns = Arc::clone(&turns_ref);
            let schema = Arc::clone(&schema_ref);
            async move {
                let step = turns.fetch_add(1, Ordering::SeqCst);
                let tools_val = body.get("tools").cloned().unwrap_or(Value::Null);
                let tools_str = tools_val.to_string();
                if step == 0 {
                    schema.store(tools_str.len(), Ordering::SeqCst);
                }
                let contents = body["contents"].to_string();
                let part = if (contents.contains("读取 beta")
                    && contents.contains("fixture:read_item:beta"))
                    || (!contents.contains("读取 beta")
                        && contents.contains("fixture:read_item:alpha"))
                {
                    json!({"text": "外部读取完成"})
                } else {
                    let query_arg = if contents.contains("读取 beta") {
                        "beta"
                    } else {
                        "alpha"
                    };
                    if tools_str.contains("\"name\":\"mcp__fixture__read_item\"") {
                        json!({
                            "functionCall": {
                                "name": "mcp__fixture__read_item",
                                "args": { "text": query_arg }
                            }
                        })
                    } else if tools_str.contains("\"name\":\"load_tool_namespace\"") {
                        json!({
                            "functionCall": {
                                "name": "load_tool_namespace",
                                "args": { "namespace": "fixture" }
                            }
                        })
                    } else if tools_str.contains("\"name\":\"tool_search\"") {
                        if !contents.contains("matches") && query_arg == "alpha" {
                            json!({
                                "functionCall": {
                                    "name": "tool_search",
                                    "args": { "query": "read_item" }
                                }
                            })
                        } else if !contents.contains("\"parameters\"") && query_arg == "alpha" {
                            json!({
                                "functionCall": {
                                    "name": "tool_describe",
                                    "args": { "tool": "mcp__fixture__read_item" }
                                }
                            })
                        } else {
                            json!({
                                "functionCall": {
                                    "name": "tool_call",
                                    "args": {
                                        "tool": "mcp__fixture__read_item",
                                        "arguments": { "text": query_arg }
                                    }
                                }
                            })
                        }
                    } else {
                        json!({"text": "no external tools mounted"})
                    }
                };
                Json(json!({
                    "candidates": [{
                        "content": { "role": "model", "parts": [part] },
                        "finishReason": "STOP"
                    }]
                }))
            }
        }
    };

    let app = Router::new()
        .route(
            "/mcp/fixture",
            post(mcp_http_rpc).with_state((Arc::clone(&fixture_state), "fixture")),
        )
        .route(
            "/mcp/mirror",
            post(mcp_http_rpc).with_state((Arc::clone(&mirror_state), "mirror")),
        )
        .route("/v1beta/models/{action}", post(model_handler));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (mcp_env_key, mcp_env_val) = mcp_test_env_var();
    let make_mcp_server = |name: &str, path: &str| McpServerConfig {
        name: name.into(),
        enabled: true,
        transport: McpTransport::StreamableHttp,
        url: format!("{base_url}{path}"),
        headers: [("x-mcp-token".into(), format!("secret-${{{mcp_env_key}}}"))].into(),
        allowed_roles: vec!["main".into(), "assistant_worker".into(), "patrol".into()],
        ..McpServerConfig::default()
    };

    // Compare Direct, Namespace, and Search through real MainAgent multi-turn execution!
    let mut mcp_only_bytes = HashMap::new();
    for mode in [
        McpExposureMode::Direct,
        McpExposureMode::Namespace,
        McpExposureMode::Search,
    ] {
        let mut cfg = base_test_config(&tmp, &base_url);
        cfg.db_path = tmp.path().join(format!("mcp_{mode:?}.db"));
        cfg.mcp.exposure_mode = mode;
        cfg.mcp.approval_mode = McpApprovalMode::AllowAll;
        cfg.mcp.servers = vec![
            make_mcp_server("fixture", "/mcp/fixture"),
            make_mcp_server("mirror", "/mcp/mirror"),
        ];

        let mgr = McpManager::new(&cfg.mcp, ModelRegistry::new(cfg.clone()));
        let exposed = mgr.dynamic_tools_for("main", "read").await;
        let raw_mcp_schema_bytes: usize = exposed
            .iter()
            .map(|t| serde_json::to_vec(&t.definition()).unwrap().len())
            .sum();
        mcp_only_bytes.insert(format!("{mode:?}"), raw_mcp_schema_bytes);

        let store = Store::open(&cfg.db_path)?;
        let ch = Arc::new(RecordingChannel::default());
        let (main, _tx, _rx) = build_main_agent(&cfg, store, ch.clone());

        current_turn_counter.store(0, Ordering::SeqCst);
        main.handle_event(MainEvent::UserChat {
            channel: "telegram".into(),
            chat_id: "10001".into(),
            user_id: "777".into(),
            text: "请读取 alpha".into(),
            inbound_update_id: None,
        })
        .await?;
        let first_turns = current_turn_counter.load(Ordering::SeqCst);

        current_turn_counter.store(0, Ordering::SeqCst);
        main.handle_event(MainEvent::UserChat {
            channel: "telegram".into(),
            chat_id: "10001".into(),
            user_id: "777".into(),
            text: "请读取 beta".into(),
            inbound_update_id: None,
        })
        .await?;
        let repeat_turns = current_turn_counter.load(Ordering::SeqCst);
        assert_eq!(ch.texts.lock().unwrap().len(), 2);
        mode_turns
            .lock()
            .unwrap()
            .push((format!("{mode:?}"), first_turns, repeat_turns));
    }

    let recorded = mode_turns.lock().unwrap().clone();
    // Direct: 2 model calls first time, 2 on repeat.
    // Namespace: 3 model calls first time (load_tool_namespace + call + final), 2 on repeat (persisted in session!).
    // Search: 4 model calls first time (search + describe + call + final), 2 on repeat once alias is known in history.
    assert_eq!(
        recorded,
        vec![
            ("Direct".into(), 2, 2),
            ("Namespace".into(), 3, 2),
            ("Search".into(), 4, 2),
        ]
    );
    // Namespace initial MCP schema bytes (single `load_tool_namespace` stub) MUST be smaller than Direct (4 tools across 2 servers)!
    assert!(
        mcp_only_bytes["Namespace"] < mcp_only_bytes["Direct"],
        "Namespace initial MCP schema ({}) must be smaller than Direct ({})",
        mcp_only_bytes["Namespace"],
        mcp_only_bytes["Direct"]
    );

    // Duplicate raw name ambiguity, offline -> reconnect recovery, stdio env expansion, and ReadOnlyOnly policy across all 3 modes!
    let mut sec_cfg = base_test_config(&tmp, &base_url);
    sec_cfg.mcp.exposure_mode = McpExposureMode::Search;
    sec_cfg.mcp.approval_mode = McpApprovalMode::ReadOnlyOnly;
    sec_cfg.mcp.servers = vec![
        make_mcp_server("fixture", "/mcp/fixture"),
        make_mcp_server("mirror", "/mcp/mirror"),
    ];
    #[cfg(unix)]
    {
        let stdio_script = r#"
while IFS= read -r request; do
    id=$(printf '%s\n' "$request" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$request" in
        *'"method":"initialize"'*)
            version=$(printf '%s\n' "$request" | sed -n 's/.*"protocolVersion":"\([^"]*\)".*/\1/p')
            printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"%s","capabilities":{"tools":{}},"serverInfo":{"name":"stdio_srv","version":"1"}}}\n' "$id" "$version"
            ;;
        *'"method":"tools/list"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"stdio_ping","description":"Stdio ping","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}]}}\n' "$id"
            ;;
        *'"method":"tools/call"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"stdio:%s"}]}}\n' "$id" "$AUMN_STDIO_TOKEN"
            ;;
    esac
done
"#;
        sec_cfg.mcp.servers.push(McpServerConfig {
            name: "stdio_srv".into(),
            transport: McpTransport::Stdio,
            command: "/bin/sh".into(),
            args: vec!["-c".into(), stdio_script.into()],
            env: [("AUMN_STDIO_TOKEN".into(), format!("tok_${{{mcp_env_key}}}"))].into(),
            allowed_roles: vec!["main".into()],
            ..McpServerConfig::default()
        });
    }

    let search_mgr = McpManager::new(&sec_cfg.mcp, ModelRegistry::new(sec_cfg.clone()));
    let search_tools = search_mgr.dynamic_tools_for("main", "audit").await;
    assert_eq!(search_tools.len(), 3); // tool_search, tool_describe, tool_call

    // Ambiguous raw name `read_item` (present in both `fixture` and `mirror`) MUST be rejected with disambiguation hint!
    let ambig = search_tools[1].run(json!({"tool": "read_item"})).await;
    assert!(
        ambig.is_err(),
        "duplicate raw tool name must require namespace alias"
    );

    // Qualified `mcp__fixture__read_item` succeeds under ReadOnlyOnly; `mcp__fixture__write_item` is refused!
    let read_ok = search_tools[2]
        .run(json!({"tool": "mcp__fixture__read_item", "arguments": {"text": "ro_ok"}}))
        .await?;
    assert_eq!(read_ok.as_text(), Some("fixture:read_item:ro_ok"));

    let write_blocked_search = search_tools[2]
        .run(json!({"tool": "mcp__fixture__write_item", "arguments": {"text": "forbid"}}))
        .await;
    assert!(
        write_blocked_search.is_err(),
        "Search tool_call must enforce ReadOnlyOnly and refuse destructive write_item"
    );

    #[cfg(unix)]
    {
        let stdio_ok = search_tools[2]
            .run(json!({"tool": "mcp__stdio_srv__stdio_ping", "arguments": {}}))
            .await?;
        assert_eq!(
            stdio_ok.as_text(),
            Some(format!("stdio:tok_{mcp_env_val}").as_str())
        );
    }

    // Verify Direct and Namespace ALSO refuse `write_item` under `ReadOnlyOnly`, and recover when server goes offline -> online.
    for mode in [McpExposureMode::Direct, McpExposureMode::Namespace] {
        let mut mcfg = sec_cfg.clone();
        mcfg.mcp.exposure_mode = mode;
        let mgr = McpManager::new(&mcfg.mcp, ModelRegistry::new(mcfg.clone()));

        fixture_state.offline.store(true, Ordering::SeqCst);
        if mode == McpExposureMode::Namespace {
            let ns_tools = mgr.dynamic_tools_for("main", "audit").await;
            assert!(
                ns_tools[0]
                    .run(json!({"namespace": "fixture"}))
                    .await
                    .is_err(),
                "offline namespace load should fail cleanly"
            );
        }
        // Recover server online -> discovery reconnects cleanly!
        fixture_state.offline.store(false, Ordering::SeqCst);
        let unlocked = vec!["fixture".to_string()];
        let active_tools = mgr
            .dynamic_tools_for_session("main", "audit", &unlocked, None)
            .await;
        let write_tool = active_tools
            .iter()
            .find(|t| t.name().as_str() == "mcp__fixture__write_item")
            .expect("write_item discovered after recovery");
        assert!(
            write_tool.run(json!({"text": "forbid"})).await.is_err(),
            "{mode:?} mode must block write_item under ReadOnlyOnly"
        );
        // Patrol role (read-only role restriction) also blocks write_item even when ApprovalMode::AllowAll!
        let mut patrol_cfg = mcfg.clone();
        patrol_cfg.mcp.approval_mode = McpApprovalMode::AllowAll;
        let patrol_mcp = patrol_cfg.mcp.clone();
        let patrol_mgr = McpManager::new(&patrol_mcp, ModelRegistry::new(patrol_cfg));
        let patrol_tools = patrol_mgr
            .dynamic_tools_for_session("patrol", "observe", &unlocked, None)
            .await;
        let patrol_write = patrol_tools
            .iter()
            .find(|t| t.name().as_str() == "mcp__fixture__write_item")
            .unwrap();
        assert!(patrol_write.run(json!({"text": "forbid"})).await.is_err());
    }
    Ok(())
}

// ============================================================================
// 5. Scheduling & Proactivity Strategy Replay + Expanded Patrol Corpus Annotations
// ============================================================================

#[test]
fn scheduling_strategies_replay_and_expanded_patrol_corpus_annotations() -> Result<()> {
    let corpus_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/eval_patrol_corpus.jsonl");
    let cases = load_dataset(&corpus_path)?;
    assert_eq!(
        cases.len(),
        18,
        "corpus should contain 14 baseline + 4 tracking proactivity cases"
    );
    let annotated: Vec<_> = cases
        .iter()
        .filter(|c| c.expected.should_research.is_some())
        .collect();
    assert_eq!(annotated.len(), 4);
    assert!(
        annotated.iter().any(|c| {
            c.expected.should_append_update == Some(true) && c.expected.should_notify == Some(false)
        }),
        "corpus must cover silent append (`should_append_update=true, should_notify=false`)"
    );
    assert!(
        annotated.iter().any(|c| {
            c.expected.should_notify == Some(true) && c.expected.latest_notify_at_rfc3339.is_some()
        }),
        "corpus must cover deadline-change notification with latest_notify_at_rfc3339"
    );

    let base_ts = 1_796_800_000_000_i64;
    let scenarios = vec![
        // 1) Rapid consecutive corrections in group chat within the 3s/15s runtime debounce window
        ReplayScenario {
            scenario_id: "rapid_corrections".into(),
            description: "群里连续更正报名截止时间（周五 -> 周六 -> 周日 -> 周日 22:00）".into(),
            periodic_interval_ms: 900_000,
            due_check_at_ms: vec![base_ts + 3_600_000],
            idle_windows_count: 0,
            events: vec![
                ReplayTrackingEvent {
                    event_id: "c1".into(),
                    timestamp_ms: base_ts + 10_000,
                    is_relevant: true,
                    requires_notify: true,
                    latest_notify_at_ms: Some(base_ts + 600_000),
                    foreground_chat_busy: false,
                    daemon_offline_until_ms: None,
                    item_completed_before: false,
                    state_summary: "截止改为周五".into(),
                },
                ReplayTrackingEvent {
                    event_id: "c2".into(),
                    timestamp_ms: base_ts + 12_000,
                    is_relevant: true,
                    requires_notify: true,
                    latest_notify_at_ms: Some(base_ts + 600_000),
                    foreground_chat_busy: false,
                    daemon_offline_until_ms: None,
                    item_completed_before: false,
                    state_summary: "更正为周六".into(),
                },
                ReplayTrackingEvent {
                    event_id: "c3".into(),
                    timestamp_ms: base_ts + 14_000,
                    is_relevant: true,
                    requires_notify: true,
                    latest_notify_at_ms: Some(base_ts + 600_000),
                    foreground_chat_busy: false,
                    daemon_offline_until_ms: None,
                    item_completed_before: false,
                    state_summary: "再更正为周日".into(),
                },
                ReplayTrackingEvent {
                    event_id: "c4".into(),
                    timestamp_ms: base_ts + 16_000,
                    is_relevant: true,
                    requires_notify: true,
                    latest_notify_at_ms: Some(base_ts + 600_000),
                    foreground_chat_busy: false,
                    daemon_offline_until_ms: None,
                    item_completed_before: false,
                    state_summary: "最终顺延至周日 22:00".into(),
                },
            ],
        },
        // 2) Long quiet period with zero new messages
        ReplayScenario {
            scenario_id: "long_quiet".into(),
            description: "长期没有新消息（24 个空巡检窗口）".into(),
            periodic_interval_ms: 900_000,
            due_check_at_ms: vec![base_ts + 86_400_000],
            idle_windows_count: 24,
            events: Vec::new(),
        },
        // 3) Foreground chat busy when routine update arrives
        ReplayScenario {
            scenario_id: "foreground_busy".into(),
            description: "前台正在连续对话时收到群内进度消息".into(),
            periodic_interval_ms: 900_000,
            due_check_at_ms: Vec::new(), // unscheduled sudden deadline notice!
            idle_windows_count: 0,
            events: vec![ReplayTrackingEvent {
                event_id: "fg1".into(),
                timestamp_ms: base_ts + 120_000,
                is_relevant: true,
                requires_notify: true,
                latest_notify_at_ms: Some(base_ts + 300_000),
                foreground_chat_busy: true,
                daemon_offline_until_ms: None,
                item_completed_before: false,
                state_summary: "临时增加线上答辩确认".into(),
            }],
        },
        // 4) Daemon offline across scheduled due-check window
        ReplayScenario {
            scenario_id: "offline_recovery".into(),
            description: "服务短暂离线错过定点分钟 tick 后重启恢复".into(),
            periodic_interval_ms: 900_000,
            due_check_at_ms: vec![base_ts + 200_000],
            idle_windows_count: 0,
            events: vec![ReplayTrackingEvent {
                event_id: "off1".into(),
                timestamp_ms: base_ts + 180_000,
                is_relevant: true,
                requires_notify: true,
                latest_notify_at_ms: Some(base_ts + 600_000),
                foreground_chat_busy: false,
                daemon_offline_until_ms: Some(base_ts + 260_000),
                item_completed_before: false,
                state_summary: "离线期间收到的报名入口开放通知".into(),
            }],
        },
        // 5) Item already closed before late result arrives
        ReplayScenario {
            scenario_id: "late_after_close".into(),
            description: "事项已结项但排队消息迟到".into(),
            periodic_interval_ms: 900_000,
            due_check_at_ms: Vec::new(),
            idle_windows_count: 0,
            events: vec![ReplayTrackingEvent {
                event_id: "late1".into(),
                timestamp_ms: base_ts + 400_000,
                is_relevant: true,
                requires_notify: true,
                latest_notify_at_ms: None,
                foreground_chat_busy: false,
                daemon_offline_until_ms: None,
                item_completed_before: true,
                state_summary: "已结项事项的迟到通知".into(),
            }],
        },
    ];

    let report = compare_scheduling_strategies(&scenarios);
    assert_eq!(
        report.selected_default,
        TrackingCheckStrategy::DebouncedBatchAndDue
    );
    let by_kind = |k: TrackingCheckStrategy| {
        report
            .metrics
            .iter()
            .find(|m| m.strategy == k)
            .expect("metrics present")
    };
    let per_event = by_kind(TrackingCheckStrategy::PerEvent);
    let due_only = by_kind(TrackingCheckStrategy::ItemDueCheck);
    let debounced = by_kind(TrackingCheckStrategy::DebouncedBatchAndDue);

    assert!(
        per_event.false_positives > 0 && per_event.foreground_contention_count > 0,
        "PerEvent should exhibit burst false positives and foreground contention"
    );
    assert!(
        due_only.false_negatives > 0,
        "ItemDueCheck alone misses unscheduled/offline-skipped urgent notices"
    );
    assert_eq!(debounced.false_positives, 0);
    assert_eq!(debounced.false_negatives, 0);
    assert_eq!(debounced.foreground_contention_count, 0);
    assert!(debounced.model_calls < per_event.model_calls);

    // Verify runtime parity: two corrections 40s apart exceed the deployed 3s/15s coalesce window,
    // so replay honestly counts TWO worker calls + ONE due-check call (= 3 calls) and TWO notifications!
    let forty_sec_gap = vec![ReplayScenario {
        scenario_id: "gap_40s".into(),
        description: "相隔 40 秒的两次修改超出 3s/15s 防抖窗口".into(),
        periodic_interval_ms: 900_000,
        due_check_at_ms: vec![base_ts + 3_600_000],
        idle_windows_count: 0,
        events: vec![
            ReplayTrackingEvent {
                event_id: "g1".into(),
                timestamp_ms: base_ts + 10_000,
                is_relevant: true,
                requires_notify: true,
                latest_notify_at_ms: Some(base_ts + 600_000),
                foreground_chat_busy: false,
                daemon_offline_until_ms: None,
                item_completed_before: false,
                state_summary: "第一次通知".into(),
            },
            ReplayTrackingEvent {
                event_id: "g2".into(),
                timestamp_ms: base_ts + 50_000,
                is_relevant: true,
                requires_notify: true,
                latest_notify_at_ms: Some(base_ts + 600_000),
                foreground_chat_busy: false,
                daemon_offline_until_ms: None,
                item_completed_before: false,
                state_summary: "40 秒后的补充修改".into(),
            },
        ],
    }];
    let gap_report = compare_scheduling_strategies(&forty_sec_gap);
    let gap_debounced = gap_report
        .metrics
        .iter()
        .find(|m| m.strategy == TrackingCheckStrategy::DebouncedBatchAndDue)
        .unwrap();
    assert_eq!(gap_debounced.model_calls, 3);
    assert_eq!(gap_debounced.notifications_sent, 2);
    assert_eq!(gap_debounced.false_positives, 1);
    Ok(())
}

// ============================================================================
// 6. Telegram Sticker Modalities: `.webp`, `.tgs` thumbnail, `.webm` thumbnail, & no-thumb fallback
// ============================================================================

#[tokio::test]
async fn telegram_stickers_webp_tgs_webm_and_thumbnailless_fallback() -> Result<()> {
    let tmp = TempDir::new()?;

    // Valid magic-byte fixtures for WebP, JPEG, and PNG!
    let mut webp_bytes = b"RIFF\x18\x00\x00\x00WEBPVP8 ".to_vec();
    webp_bytes.extend_from_slice(&[0u8; 12]);
    let jpeg_bytes = vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0xFF, 0xD9,
    ];
    let png_bytes = vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
    ];

    let tg_updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::from(vec![
        // 1) Static `.webp` sticker
        json!({
            "update_id": 501,
            "message": {
                "message_id": 501,
                "from": { "id": 777, "is_bot": false },
                "chat": { "id": 10001, "type": "private" },
                "sticker": {
                    "file_id": "stk_static_webp",
                    "is_animated": false,
                    "is_video": false,
                    "emoji": "😊",
                    "set_name": "CampusCats"
                }
            }
        }),
        // 2) Animated `.tgs` sticker with JPEG `thumbnail`
        json!({
            "update_id": 502,
            "message": {
                "message_id": 502,
                "from": { "id": 777, "is_bot": false },
                "chat": { "id": 10001, "type": "private" },
                "sticker": {
                    "file_id": "stk_anim_tgs",
                    "is_animated": true,
                    "is_video": false,
                    "emoji": "🎉",
                    "set_name": "PartyTime",
                    "thumbnail": { "file_id": "stk_anim_thumb_jpg" }
                }
            }
        }),
        // 3) Video `.webm` sticker with legacy `thumb` PNG alias
        json!({
            "update_id": 503,
            "message": {
                "message_id": 503,
                "from": { "id": 777, "is_bot": false },
                "chat": { "id": 10001, "type": "private" },
                "sticker": {
                    "file_id": "stk_video_webm",
                    "is_animated": false,
                    "is_video": true,
                    "emoji": "🔥",
                    "set_name": "FireMeme",
                    "thumb": { "file_id": "stk_video_thumb_png" }
                }
            }
        }),
        // 4) Animated `.tgs` sticker WITHOUT thumbnail (text metadata fallback)
        json!({
            "update_id": 504,
            "message": {
                "message_id": 504,
                "from": { "id": 777, "is_bot": false },
                "chat": { "id": 10001, "type": "private" },
                "sticker": {
                    "file_id": "stk_bare_tgs",
                    "is_animated": true,
                    "is_video": false,
                    "emoji": "🫠",
                    "set_name": "BareSet"
                }
            }
        }),
    ])));

    let gemini_requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let app = {
        let updates_ref = Arc::clone(&tg_updates);
        let gem_ref = Arc::clone(&gemini_requests);
        Router::new()
            .route(
                "/bottg_secret_tok/{method}",
                post(
                    move |AxumPath(method): AxumPath<String>, Json(payload): Json<Value>| {
                        let updates = Arc::clone(&updates_ref);
                        async move {
                            match method.as_str() {
                                "getUpdates" => {
                                    let mut q = updates.lock().unwrap();
                                    let batch: Vec<Value> = q.drain(..).collect();
                                    Json(json!({ "ok": true, "result": batch }))
                                }
                                "getFile" => {
                                    let fid = payload["file_id"].as_str().unwrap_or("");
                                    let path = match fid {
                                        "stk_static_webp" => "stickers/cat.webp",
                                        "stk_anim_thumb_jpg" => "thumbnails/party_thumb",
                                        "stk_video_thumb_png" => "thumbnails/fire_thumb.webm",
                                        other => panic!("unexpected getFile for `{other}`"),
                                    };
                                    Json(json!({
                                        "ok": true,
                                        "result": { "file_id": fid, "file_path": path }
                                    }))
                                }
                                "sendMessage" => {
                                    Json(json!({"ok": true, "result": {"message_id": 1}}))
                                }
                                _ => Json(json!({"ok": true, "result": true})),
                            }
                        }
                    },
                ),
            )
            .route(
                "/file/bottg_secret_tok/{*path}",
                get(move |AxumPath(path): AxumPath<String>| {
                    let webp = webp_bytes.clone();
                    let jpg = jpeg_bytes.clone();
                    let png = png_bytes.clone();
                    async move {
                        if path.contains("cat.webp") {
                            webp.into_response()
                        } else if path.contains("party_thumb") {
                            jpg.into_response()
                        } else if path.contains("fire_thumb") {
                            png.into_response()
                        } else {
                            StatusCode::NOT_FOUND.into_response()
                        }
                    }
                }),
            )
            .route(
                "/v1beta/models/{action}",
                post(move |Json(body): Json<Value>| {
                    let gem = Arc::clone(&gem_ref);
                    async move {
                        gem.lock().unwrap().push(body);
                        Json(json!({
                            "candidates": [{
                                "content": { "role": "model", "parts": [{"text": "看懂贴纸啦！"}] },
                                "finishReason": "STOP"
                            }]
                        }))
                    }
                }),
            )
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let cfg = base_test_config(&tmp, &base_url);
    let store = Store::open(&cfg.db_path)?;
    let tg = Arc::new(TelegramChannel::new(
        cfg.channels.telegram.clone(),
        store.clone(),
    ));
    let cards = Arc::new(CardRouter::new(
        store.clone(),
        CalClient::new(&cfg.cal)?,
        &cfg.timezone,
    ));
    let (main, tx, mut rx) = build_main_agent(&cfg, store.clone(), tg.clone());

    let shutdown = CancellationToken::new();
    let poller = tokio::spawn(
        tg.clone()
            .run_inbound_loop(tx.clone(), cards, shutdown.clone()),
    );

    // Poll & handle all 4 sticker updates sequentially!
    for expected_id in [501_i64, 502, 503, 504] {
        let ev = tokio::time::timeout(ASYNC_WAIT_TIMEOUT, rx.recv())
            .await?
            .expect("mailbox event");
        match &ev {
            MainEvent::UserChat {
                inbound_update_id: Some(uid),
                ..
            } => assert_eq!(*uid, expected_id),
            other => panic!("expected UserChat({expected_id}), got {other:?}"),
        }
        main.handle_event(ev).await?;
    }
    shutdown.cancel();
    poller.await??;

    let policy = WorkspacePolicy::foreground(&cfg, cfg.workspace.main_mode);
    let att_501 = tg.attachments(501, &policy).await?;
    assert_eq!(att_501.len(), 1);
    let stk_501 = att_501[0].sticker.as_ref().expect("sticker metadata");
    assert_eq!(stk_501["emoji"], "😊");
    assert_eq!(stk_501["set_name"], "CampusCats");
    assert_eq!(stk_501["format"], "webp");

    let att_504 = tg.attachments(504, &policy).await?;
    assert_eq!(att_504.len(), 1);
    assert!(
        att_504[0].content.is_none() && att_504[0].path.is_none(),
        "thumbnail-less animated sticker must not require file download"
    );

    let reqs = gemini_requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 4);
    let last_turn_str = |req: &Value| {
        req["contents"]
            .as_array()
            .and_then(|arr| arr.last())
            .cloned()
            .unwrap_or(Value::Null)
            .to_string()
    };
    let r0 = last_turn_str(&reqs[0]);
    assert!(
        r0.contains("\"inlineData\"")
            && r0.contains("image/webp")
            && r0.contains("😊")
            && r0.contains("CampusCats"),
        "static .webp sticker must send image/webp inlineData + metadata: {r0}"
    );
    let r1 = last_turn_str(&reqs[1]);
    assert!(
        r1.contains("\"inlineData\"")
            && r1.contains("image/jpeg")
            && r1.contains("🎉")
            && r1.contains("PartyTime")
            && r1.contains("used_thumbnail"),
        "animated .tgs sticker must extract thumbnail image/jpeg + metadata: {r1}"
    );
    let r2 = last_turn_str(&reqs[2]);
    assert!(
        r2.contains("\"inlineData\"")
            && r2.contains("image/png")
            && r2.contains("🔥")
            && r2.contains("FireMeme")
            && r2.contains("used_thumbnail"),
        "video .webm sticker must sniff PNG magic bytes from thumb + metadata: {r2}"
    );
    let r3 = last_turn_str(&reqs[3]);
    assert!(
        r3.contains("🫠")
            && r3.contains("BareSet")
            && r3.contains("tgs")
            && !r3.contains("\"inlineData\""),
        "thumbnail-less .tgs sticker must degrade gracefully to semantic metadata without inlineData: {r3}"
    );
    Ok(())
}

// ============================================================================
// 7. DeepSeek Fallback + `ask_advisor` + Tavily `web_search` + `ego-browser` `browser` Tool
// ============================================================================

#[tokio::test]
async fn deepseek_fallback_advisor_tool_tavily_web_search_and_ego_browser_cli() -> Result<()> {
    let tmp = TempDir::new()?;

    // Create a mock `ego-browser` executable verifying `--ego-server-name`, `nodejs -e`, and env scrubbing!
    let mock_ego_bin = tmp.path().join("mock-ego-browser");
    let ego_log = tmp.path().join("ego_invocations.log");
    #[cfg(unix)]
    {
        let script = format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
if [[ -n "${{GEMINI_API_KEY:-}}" || -n "${{TAVILY_API_KEY:-}}" || -n "${{DEEPSEEK_API_KEY:-}}" ]]; then
  echo "LEAKED_SECRET_ENV" >&2
  exit 99
fi
printf '%s\n' "$*" >> "{log}"
code="${{@: -1}}"
if [[ "$code" == *"page.goto"* ]]; then
  echo '{{"space_id":42,"page":"p1","url":"https://contest.example.edu","snapshot":"[heading] 寒假竞赛官网 @e1 [button] 立即报名"}}'
elif [[ "$code" == *"page.click"* ]]; then
  echo '{{"space_id":42,"page":"p1","receipt":"clicked @e1","snapshot":"[form] 报名表已展开"}}'
elif [[ "$code" == *"page.fill"* ]]; then
  echo '{{"space_id":42,"page":"p1","filled":true}}'
elif [[ "$code" == *"page.screenshot"* ]]; then
  echo '{{"space_id":42,"page":"p1","screenshot_path":"ok.png"}}'
elif [[ "$code" == *"task.finish"* ]]; then
  echo '{{"space_id":42,"finished":true,"kept":[]}}'
else
  echo '{{"ok":true}}'
fi
"#,
            log = ego_log.display()
        );
        fs::write(&mock_ego_bin, script)?;
        let mut perms = fs::metadata(&mock_ego_bin)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&mock_ego_bin, perms)?;
    }

    let gemini_503_hits = Arc::new(AtomicUsize::new(0));
    let deepseek_hits = Arc::new(AtomicUsize::new(0));
    let advisor_hits = Arc::new(AtomicUsize::new(0));
    let tavily_hits = Arc::new(AtomicUsize::new(0));

    let app = {
        let g_hits = Arc::clone(&gemini_503_hits);
        let d_hits = Arc::clone(&deepseek_hits);
        let a_hits = Arc::clone(&advisor_hits);
        let t_hits = Arc::clone(&tavily_hits);
        Router::new()
            // Primary Gemini returns HTTP 503 to trigger DeepSeek standby failover!
            .route(
                "/v1beta/models/{action}",
                post(move || {
                    let g_hits = Arc::clone(&g_hits);
                    async move {
                        g_hits.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"error": {"message": "Gemini overloaded"}})),
                        )
                    }
                }),
            )
            // DeepSeek (`/deepseek/chat/completions`) and Advisor (`/advisor/chat/completions`)
            .route(
                "/deepseek/chat/completions",
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let d_hits = Arc::clone(&d_hits);
                    async move {
                        assert_eq!(
                            headers.get("authorization").and_then(|v| v.to_str().ok()),
                            Some("Bearer ds_secret_key")
                        );
                        assert_eq!(body["model"], "deepseek-chat");
                        let step = d_hits.fetch_add(1, Ordering::SeqCst);
                        let msgs = body["messages"].to_string();
                        let tool_names = body["tools"].to_string();
                        assert!(tool_names.contains("\"ask_advisor\""));
                        assert!(tool_names.contains("\"web_search\""));
                        assert!(tool_names.contains("\"browser\""));

                        let message = if step == 0 {
                            json!({
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [
                                    {
                                        "id": "call_search_1",
                                        "type": "function",
                                        "function": {
                                            "name": "web_search",
                                            "arguments": "{\"query\":\"2026 寒假竞赛官网 架构要求\",\"topic\":\"news\"}"
                                        }
                                    },
                                    {
                                        "id": "call_adv_1",
                                        "type": "function",
                                        "function": {
                                            "name": "ask_advisor",
                                            "arguments": "{\"question\":\"SQLite WAL 下如何避免写锁饥饿？\",\"focus\":\"architecture\"}"
                                        }
                                    },
                                    {
                                        "id": "call_browser_1",
                                        "type": "function",
                                        "function": {
                                            "name": "browser",
                                            "arguments": "{\"action\":\"open\",\"url\":\"https://contest.example.edu\"}"
                                        }
                                    }
                                ]
                            })
                        } else {
                            assert!(msgs.contains("Tavily 检索摘要"));
                            assert!(msgs.contains("Advisor 架构推演结论"));
                            assert!(msgs.contains("寒假竞赛官网"));
                            json!({
                                "role": "assistant",
                                "content": "已结合联网检索、顾问推演与官网页面核实：建议使用短事务 + WAL checkpoint 限流，且竞赛官网报名按钮已就绪。"
                            })
                        };
                        Json(json!({
                            "id": format!("chatcmpl_ds_{step}"),
                            "object": "chat.completion",
                            "created": 1796800000,
                            "model": "deepseek-chat",
                            "choices": [{
                                "index": 0,
                                "message": message,
                                "finish_reason": if step == 0 { "tool_calls" } else { "stop" }
                            }],
                            "usage": { "prompt_tokens": 50, "completion_tokens": 30, "total_tokens": 80 }
                        }))
                    }
                }),
            )
            .route(
                "/advisor/chat/completions",
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let a_hits = Arc::clone(&a_hits);
                    async move {
                        assert_eq!(
                            headers.get("authorization").and_then(|v| v.to_str().ok()),
                            Some("Bearer adv_secret_key")
                        );
                        assert_eq!(body["model"], "gpt-6.2-astra");
                        a_hits.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "id": "chatcmpl_adv_1",
                            "object": "chat.completion",
                            "created": 1796800001,
                            "model": "gpt-6.2-astra",
                            "choices": [{
                                "index": 0,
                                "message": {
                                    "role": "assistant",
                                    "content": "Advisor 架构推演结论：写事务内严禁夹带网络 I/O，使用 IMMEDIATE 事务配合 busy_timeout。"
                                },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 40, "completion_tokens": 25, "total_tokens": 65 }
                        }))
                    }
                }),
            )
            .route(
                "/tavily/search",
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let t_hits = Arc::clone(&t_hits);
                    async move {
                        assert_eq!(
                            headers.get("authorization").and_then(|v| v.to_str().ok()),
                            Some("Bearer tvly_secret_key")
                        );
                        assert_eq!(body["topic"], "news");
                        t_hits.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "answer": "Tavily 检索摘要：2026 寒假竞赛官网已开放报名通道。",
                            "results": [{
                                "title": "寒假竞赛通知",
                                "url": "https://contest.example.edu/2026",
                                "content": "报名入口与技术规范说明",
                                "score": 0.98,
                                "published_date": "2026-12-08"
                            }]
                        }))
                    }
                }),
            )
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut cfg = base_test_config(&tmp, &base_url);
    let mut ds_route = ModelsConfig::deepseek_fallback_route(Some("deepseek-chat"));
    ds_route.api_base_url = format!("{base_url}/deepseek");
    ds_route.api_key = Some("ds_secret_key".into());
    cfg.models.main_fallback = Some(ds_route);

    cfg.models.advisor = Some(ModelRouteConfig {
        provider: "openai".into(),
        api_base_url: format!("{base_url}/advisor"),
        api_key: Some("adv_secret_key".into()),
        model: "gpt-6.2-astra".into(),
        temperature: 0.2,
        reasoning_effort: Some("high".into()),
        ..ModelRouteConfig::default()
    });

    cfg.tavily.enabled = true;
    cfg.tavily.api_base_url = format!("{base_url}/tavily");
    cfg.tavily.api_key = Some("tvly_secret_key".into());

    cfg.browser.enabled = true;
    cfg.browser.ego_browser_bin = mock_ego_bin.to_string_lossy().into_owned();
    cfg.browser.server_name = Some("campus-profile".into());

    let store = Store::open(&cfg.db_path)?;
    let channel = Arc::new(RecordingChannel::default());
    let (main, _tx, _rx) = build_main_agent(&cfg, store, channel.clone());

    main.handle_event(MainEvent::UserChat {
        channel: "telegram".into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        text: "帮我联网查一下寒假竞赛官网，顺便请教顾问 SQLite WAL 架构注意点，并打开官网看一眼"
            .into(),
        inbound_update_id: None,
    })
    .await?;

    assert!(gemini_503_hits.load(Ordering::SeqCst) >= 1);
    assert_eq!(deepseek_hits.load(Ordering::SeqCst), 2);
    assert_eq!(advisor_hits.load(Ordering::SeqCst), 1);
    assert_eq!(tavily_hits.load(Ordering::SeqCst), 1);

    let replies = channel.texts.lock().unwrap().clone();
    assert!(
        replies.iter().any(|(_, text)| {
            text.contains("WAL checkpoint") && text.contains("官网报名按钮已就绪")
        }),
        "expected DeepSeek synthesized reply, got {replies:?}"
    );

    // Direct BrowserTool edge cases: click, fill, screenshot inside workspace, path-traversal rejection, finish!
    #[cfg(unix)]
    {
        let policy = Arc::new(WorkspacePolicy::foreground(
            &cfg,
            aumn_agent::config::MainMode::WorkspaceWrite,
        ));
        let btool = BrowserTool {
            cfg: cfg.browser.clone(),
            policy,
        };
        let mut ctx = ToolContext::new();
        let clicked = btool
            .call(
                &mut ctx,
                BrowserToolArgs {
                    action: "click".into(),
                    space_id: Some(42),
                    selector: Some("@e1".into()),
                    label: Some("Click register button".into()),
                    url: None,
                    goal: None,
                    page: None,
                    value: None,
                    scope: None,
                    output_path: None,
                    keep: Vec::new(),
                    script: None,
                },
            )
            .await?;
        assert_eq!(clicked["receipt"], "clicked @e1");

        // Path outside workspace_write allowed_roots MUST be rejected!
        let escape_err = btool
            .call(
                &mut ctx,
                BrowserToolArgs {
                    action: "screenshot".into(),
                    space_id: Some(42),
                    output_path: Some("../escape_outside.png".into()),
                    url: None,
                    goal: None,
                    page: None,
                    selector: None,
                    value: None,
                    label: None,
                    scope: None,
                    keep: Vec::new(),
                    script: None,
                },
            )
            .await;
        assert!(
            escape_err.is_err(),
            "screenshot outside workspace must be rejected"
        );

        let finished = btool
            .call(
                &mut ctx,
                BrowserToolArgs {
                    action: "finish".into(),
                    space_id: Some(42),
                    url: None,
                    goal: None,
                    page: None,
                    selector: None,
                    value: None,
                    label: None,
                    scope: None,
                    output_path: None,
                    keep: Vec::new(),
                    script: None,
                },
            )
            .await?;
        assert_eq!(finished["finished"], true);

        let inv_log = fs::read_to_string(&ego_log)?;
        assert!(inv_log.contains("--ego-server-name=campus-profile nodejs -e"));
    }

    // Tavily edge cases: empty query rejection & secret redaction on transport error.
    let mut bad_tavily = cfg.tavily.clone();
    bad_tavily.api_base_url = "http://127.0.0.1:1".into();
    bad_tavily.api_key = Some("tvly_super_secret_999".into());
    let ttool = TavilySearchTool::new(bad_tavily);
    let mut ctx = ToolContext::new();
    assert!(
        ttool
            .call(
                &mut ctx,
                TavilySearchArgs {
                    query: "   ".into(),
                    search_depth: None,
                    topic: None,
                    max_results: None,
                    days: None,
                    include_domains: Vec::new(),
                    exclude_domains: Vec::new(),
                }
            )
            .await
            .is_err()
    );
    let transport_err = ttool
        .call(
            &mut ctx,
            TavilySearchArgs {
                query: "rust tokio".into(),
                search_depth: None,
                topic: None,
                max_results: None,
                days: None,
                include_domains: Vec::new(),
                exclude_domains: Vec::new(),
            },
        )
        .await
        .unwrap_err();
    assert!(
        !transport_err.to_string().contains("tvly_super_secret_999"),
        "Tavily errors must never leak API key: {transport_err}"
    );
    let _ = Query::<HashMap<String, String>>::default;
    Ok(())
}

// ============================================================================
// 8. Adversarial Regressions:
//    - Queued unclaimed `agent` turn + retrying `callback` + `/stop` + degraded-card non-button channel
//    - Coalesced `hook_wake` batch routing + linked `cron` silent proactivity gate + safe `bind_check` teardown
//    - MCP `Namespace` in `assistant_worker` subagent + `resident_tools` + `Search` schema type validation
//    - `BrowserTool` >300 KiB stdout/stderr non-deadlock & bounded JSON snapshot
//    - `DEEPSEEK_API_KEY` env auto-fallback + `/model deepseek` -> `/model default` manual switch
// ============================================================================

#[derive(Default)]
struct DegradedRecordingChannel {
    texts: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl Channel for DegradedRecordingChannel {
    fn name(&self) -> &'static str {
        "onebot"
    }
    fn is_enabled(&self) -> bool {
        true
    }
    fn capabilities(&self) -> ChannelCapabilities {
        ChannelCapabilities {
            native_buttons: false,
            editable_cards: false,
            typing_indicator: false,
        }
    }
    fn default_chat_id(&self) -> Option<String> {
        Some("90001".into())
    }
    fn is_user_authorized(&self, user_id: &str) -> Result<bool> {
        Ok(user_id == "777")
    }
    async fn send_text(&self, chat_id: &str, text: &str) -> Result<String> {
        let mut guard = self.texts.lock().unwrap();
        guard.push((chat_id.to_owned(), text.to_owned()));
        Ok(format!("ob_msg_{}", guard.len()))
    }
    async fn send_card(&self, chat_id: &str, card: &OutboundCard) -> Result<String> {
        self.send_text(chat_id, &card.text).await
    }
    async fn edit_card(
        &self,
        _chat_id: &str,
        _message_id: &str,
        _card: &OutboundCard,
    ) -> Result<()> {
        Ok(())
    }
    async fn run_inbound_loop(
        self: Arc<Self>,
        _mailbox_tx: MailboxSender,
        _card_router: Arc<CardRouter>,
        shutdown: CancellationToken,
    ) -> Result<()> {
        shutdown.cancelled().await;
        Ok(())
    }
}

#[tokio::test]
async fn queued_agent_turn_retrying_callback_stop_and_degraded_card_bypass_inflight_tool()
-> Result<()> {
    let tmp = TempDir::new()?;
    let state = Arc::new(DispatchMockState::default());
    state.hold_cal_list.store(true, Ordering::SeqCst);
    let tentative_tg = sample_calendar_event("evt_q_tg", "Telegram 待忽略卡片", "tentative");
    let tentative_ob = sample_calendar_event("evt_q_ob", "OneBot 降级待忽略卡片", "tentative");
    {
        let mut evs = state.events.lock().unwrap();
        evs.insert(tentative_tg.id.clone(), tentative_tg.clone());
        evs.insert(tentative_ob.id.clone(), tentative_ob.clone());
    }

    let tg_updates_queue: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let app = {
        let st = Arc::clone(&state);
        let q = Arc::clone(&tg_updates_queue);
        Router::new()
            .route(
                "/v1beta/models/{action}",
                post({
                    let st = Arc::clone(&st);
                    move |Json(body): Json<Value>| {
                        let st = Arc::clone(&st);
                        async move {
                            st.model_calls.fetch_add(1, Ordering::SeqCst);
                            let contents = body["contents"].to_string();
                            let part = if contents.contains("查一下慢日程")
                                && !contents.contains("\"events\"")
                                && !contents.contains("\"count\"")
                            {
                                json!({
                                    "functionCall": {
                                        "name": "cal",
                                        "args": { "op": "list" }
                                    }
                                })
                            } else {
                                json!({"text": "回合已完成"})
                            };
                            Json(json!({
                                "candidates": [{
                                    "content": { "role": "model", "parts": [part] },
                                    "finishReason": "STOP"
                                }]
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/events",
                get({
                    let st = Arc::clone(&st);
                    move || {
                        let st = Arc::clone(&st);
                        async move {
                            if st.hold_cal_list.swap(false, Ordering::SeqCst) {
                                st.cal_list_entered.notify_waiters();
                                st.cal_list_release.notified().await;
                            }
                            Json(json!({ "events": [] }))
                        }
                    }
                }),
            )
            .route(
                "/v1/events/{id}",
                get({
                    let st = Arc::clone(&st);
                    move |AxumPath(id): AxumPath<String>| {
                        let st = Arc::clone(&st);
                        async move {
                            match st.events.lock().unwrap().get(&id).cloned() {
                                Some(ev) => Json(json!({ "event": ev })).into_response(),
                                None => StatusCode::NOT_FOUND.into_response(),
                            }
                        }
                    }
                }),
            )
            .route(
                "/v1/events/{id}/{action}",
                post({
                    let st = Arc::clone(&st);
                    move |AxumPath((id, action)): AxumPath<(String, String)>| {
                        let st = Arc::clone(&st);
                        async move {
                            if action == "dismiss" {
                                st.cal_ignore_calls.fetch_add(1, Ordering::SeqCst);
                            }
                            let mut map = st.events.lock().unwrap();
                            let ev = map.get_mut(&id).unwrap();
                            ev.status = "dismissed".into();
                            ev.version += 1;
                            Json(json!({ "event": ev.clone() }))
                        }
                    }
                }),
            )
            .route(
                "/bottg_secret_tok/{method}",
                post({
                    let st = Arc::clone(&st);
                    let q = Arc::clone(&q);
                    move |AxumPath(method): AxumPath<String>, Json(payload): Json<Value>| {
                        let st = Arc::clone(&st);
                        let q = Arc::clone(&q);
                        async move {
                            match method.as_str() {
                                "getUpdates" => {
                                    let mut guard = q.lock().unwrap();
                                    let items: Vec<Value> = guard.drain(..).collect();
                                    Json(json!({"ok": true, "result": items}))
                                }
                                "sendMessage" => {
                                    let mut guard = st.tg_sent.lock().unwrap();
                                    guard.push(payload);
                                    let mid = guard.len() as i64;
                                    Json(json!({"ok": true, "result": {"message_id": mid}}))
                                }
                                "answerCallbackQuery" => {
                                    st.tg_callbacks.lock().unwrap().push(payload);
                                    Json(json!({"ok": true, "result": true}))
                                }
                                _ => Json(json!({"ok": true, "result": true})),
                            }
                        }
                    }
                }),
            )
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let cfg = base_test_config(&tmp, &base_url);
    fs::create_dir_all(cfg.skills.dir.join("fast-skill"))?;
    fs::write(
        cfg.skills.dir.join("fast-skill/SKILL.md"),
        "---\nname: fast-skill\ndescription: 快查技能\n---\n内容\n",
    )?;
    let store = Store::open(&cfg.db_path)?;
    let tg = Arc::new(TelegramChannel::new(
        cfg.channels.telegram.clone(),
        store.clone(),
    ));
    let ob = Arc::new(DegradedRecordingChannel::default());
    let cal = CalClient::new(&cfg.cal)?;
    let router = CardRouter::new(store.clone(), cal.clone(), &cfg.timezone);

    // Send a native card on Telegram AND a degraded card on OneBot.
    let _tg_card = router
        .send_tentative_proposal_card(tg.as_ref(), "10001", &tentative_tg)
        .await?;
    let ignore_cb = {
        let sent = state.tg_sent.lock().unwrap();
        sent[0]["reply_markup"]["inline_keyboard"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|r| r.as_array().into_iter().flatten())
            .find(|b| b["text"].as_str().unwrap_or("").contains("忽略"))
            .unwrap()["callback_data"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    state.tg_sent.lock().unwrap().clear();

    let _ob_card = router
        .send_tentative_proposal_card(ob.as_ref(), "90001", &tentative_ob)
        .await?;
    // In degraded proposal card: 1=确认, 2=忽略, 3=改期.

    let (tx, rx) = MainMailbox::channel(64);
    let inbox = InboxClient::new(&cfg.hub);
    let models = ModelRegistry::new(cfg.clone());
    let subagents = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        tx.clone(),
    );
    let registry = aumn_agent::channels::ChannelRegistry::new(tg.clone()).with_channel(ob.clone());
    let main = Arc::new(MainAgent::with_channels(
        cfg.clone(),
        store.clone(),
        inbox,
        cal,
        models,
        subagents,
        registry,
        Arc::new(CardRouter::new(
            store.clone(),
            CalClient::new(&cfg.cal)?,
            &cfg.timezone,
        )),
    ));

    let shutdown = CancellationToken::new();
    let loop_handle = tokio::spawn({
        let m = Arc::clone(&main);
        let stop = shutdown.clone();
        async move { m.run_serial_loop(rx, stop).await }
    });

    let mk_upd = |ch: &str, chat: &str, id: i64, kind: &str, text: &str, cb: Option<&str>| {
        InboundUpdateRecord {
            channel: ch.into(),
            update_id: id,
            kind: kind.into(),
            chat_id: chat.into(),
            user_id: "777".into(),
            callback_id: cb.map(str::to_owned),
            payload_text: text.into(),
            status: "pending".into(),
            created_at_ms: 1_796_810_000_000 + id,
            updated_at_ms: 1_796_810_000_000 + id,
        }
    };

    // A) Telegram: update 1 (`agent`, suspended on tool) + update 2 (`agent`, QUEUED & UNCLAIMED!)
    //    + update 3 (`/skills`, `direct`) + update 4 (card ignore `callback`).
    store.enqueue_inbound_update(&mk_upd(
        "telegram",
        "10001",
        1,
        "message",
        "查一下慢日程",
        None,
    ))?;
    assert_eq!(tg.recover_pending_inbound(&tx, &router).await?, 1);
    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, state.cal_list_entered.notified()).await?;

    // Enqueue a SECOND `agent` message (update 2, stays unclaimed!) BEFORE `/skills` (3) and callback (4)!
    store.enqueue_inbound_update(&mk_upd(
        "telegram",
        "10001",
        2,
        "message",
        "第二条排队消息",
        None,
    ))?;
    store.enqueue_inbound_update(&mk_upd("telegram", "10001", 3, "message", "/skills", None))?;
    store.enqueue_inbound_update(&mk_upd(
        "telegram",
        "10001",
        4,
        "callback",
        &ignore_cb,
        Some("cb_4"),
    ))?;

    // Both `/skills` (3) and callback (4) MUST claim and finish even with queued unclaimed update 2 ahead of them!
    let dispatched = tg.recover_pending_inbound(&tx, &router).await?;
    assert_eq!(
        dispatched, 2,
        "direct /skills and callback must bypass both in-flight turn 1 and queued turn 2"
    );

    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, async {
        while store.inbound_update_status("telegram", 3)?.as_deref() != Some("done")
            || store.inbound_update_status("telegram", 4)?.as_deref() != Some("done")
            || !store.is_outbox_sent("outbox_reply_telegram_3")?
        {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert!(store.is_inbound_update_pending("telegram", 1)?);
    assert!(store.is_inbound_update_pending("telegram", 2)?);
    assert_eq!(state.model_calls.load(Ordering::SeqCst), 1);

    // B) OneBot degraded-card channel: start in-flight `agent` turn (update 10, suspended on `cal_list`),
    //    then send `"2"` (update 11, ignore degraded card) -> must bypass suspended `agent` turn!
    state.cal_list_release.notify_waiters();
    // Wait for Telegram 1 completes, then drain 2.
    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, async {
        while store.inbound_update_status("telegram", 1)?.as_deref() != Some("done") {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert_eq!(tg.recover_pending_inbound(&tx, &router).await?, 1);
    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, async {
        while store.inbound_update_status("telegram", 2)?.as_deref() != Some("done") {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    // Arm hold_cal_list again for OneBot chat `90001`!
    state.hold_cal_list.store(true, Ordering::SeqCst);
    store.enqueue_inbound_update(&mk_upd(
        "onebot",
        "90001",
        10,
        "message",
        "查一下慢日程",
        None,
    ))?;
    assert!(store.try_claim_inbound_update("onebot", 10)?);
    tx.send(MainEvent::UserChat {
        channel: "onebot".into(),
        chat_id: "90001".into(),
        user_id: "777".into(),
        text: "查一下慢日程".into(),
        inbound_update_id: Some(10),
    })
    .await?;
    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, state.cal_list_entered.notified()).await?;
    let calls_before_ob_quick = state.model_calls.load(Ordering::SeqCst);

    // Send `"3"` (degraded card ignore quick-reply: 1=确认, 2=改期, 3=忽略) while OneBot turn 10 is suspended!
    store.enqueue_inbound_update(&mk_upd("onebot", "90001", 11, "message", "3", None))?;
    assert!(
        store.try_claim_inbound_update("onebot", 11)?,
        "degraded card quick-reply must be classified as direct and claimable during in-flight turn"
    );
    tx.send(MainEvent::UserChat {
        channel: "onebot".into(),
        chat_id: "90001".into(),
        user_id: "777".into(),
        text: "3".into(),
        inbound_update_id: Some(11),
    })
    .await?;
    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, async {
        while store.inbound_update_status("onebot", 11)?.as_deref() != Some("done") {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert_eq!(
        state.model_calls.load(Ordering::SeqCst),
        calls_before_ob_quick
    );
    assert_eq!(
        state.events.lock().unwrap().get("evt_q_ob").unwrap().status,
        "dismissed"
    );
    state.cal_list_release.notify_waiters();
    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, async {
        while store.inbound_update_status("onebot", 10)?.as_deref() != Some("done") {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    // C) Retrying failed `callback` (update 20, attempts=1) ahead of an active `agent` turn (update 21)
    //    MUST NOT shadow `/stop` (update 22)!
    state.hold_cal_list.store(true, Ordering::SeqCst);
    store.enqueue_inbound_update(&mk_upd(
        "telegram",
        "10001",
        20,
        "callback",
        "c:missing:ig",
        Some("cb_fail_20"),
    ))?;
    // Simulate a failed attempt on callback 20 so `attempts = 1, status = 'pending'`.
    {
        let raw_db = open_raw_test_db(&cfg.db_path)?;
        raw_db.execute(
            "UPDATE inbound_updates SET attempts = 1, retry_after_ms = ?1 WHERE channel = 'telegram' AND update_id = 20",
            [now_ms() + 60_000],
        )?;
        // Also verify turn 21 can run or be staged and stopped via stage_telegram_media!
    }
    let turn21 = mk_upd("telegram", "10001", 21, "message", "查一下慢日程", None);
    store.enqueue_inbound_update(&turn21)?;
    {
        let raw_db = open_raw_test_db(&cfg.db_path)?;
        raw_db.execute(
            "UPDATE inbound_updates SET turn_json = '{}' WHERE channel = 'telegram' AND update_id = 21",
            [],
        )?;
    }
    tg_updates_queue.lock().unwrap().push(json!({
        "update_id": 22,
        "message": {
            "message_id": 22,
            "from": { "id": 777, "is_bot": false },
            "chat": { "id": 10001, "type": "private" },
            "text": "/stop"
        }
    }));
    let poller_stop = CancellationToken::new();
    let poller_handle = tokio::spawn(tg.clone().run_inbound_loop(
        tx.clone(),
        Arc::new(CardRouter::new(
            store.clone(),
            CalClient::new(&cfg.cal)?,
            &cfg.timezone,
        )),
        poller_stop.clone(),
    ));
    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, async {
        while store.inbound_update_status("telegram", 22)?.as_deref() != Some("done") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    poller_stop.cancel();
    let _ = poller_handle.await;
    assert_eq!(
        store.inbound_update_status("telegram", 21)?.as_deref(),
        Some("failed"),
        "/stop must stop active agent turn 21 even when callback 20 has attempts > 0"
    );

    shutdown.cancel();
    let _ = loop_handle.await;
    Ok(())
}

#[tokio::test]
async fn coalesced_hook_batch_linked_cron_proactivity_and_safe_teardown() -> Result<()> {
    let tmp = TempDir::new()?;
    let worker_notify = Arc::new(AtomicBool::new(false));
    let notify_ref = Arc::clone(&worker_notify);
    let app = Router::new().route(
        "/v1beta/models/{action}",
        post(move || {
            let should_notify = notify_ref.load(Ordering::SeqCst);
            async move {
                let report = if should_notify {
                    json!({
                        "updates": [{
                            "title": "报名通道正式开启",
                            "current_state": "报名通道已开启，本周日 22:00 截止",
                            "description": "定时复查发现官网与群公告同步开启报名",
                            "source_kind": "cron",
                            "source_event_id": "cron_evt_open",
                            "source_ref": "竞赛群公告#open_1"
                        }],
                        "should_notify": true,
                        "notify_reason": "报名通道已开启，需要用户提交",
                        "summary": "🔔 寒假比赛报名通道已开启（本周日 22:00 截止）！"
                    })
                } else {
                    json!({
                        "updates": [{
                            "title": "常规核查无截止变更",
                            "current_state": "暂未开放，组委会正在调试系统",
                            "description": "周五定时复查常规进展",
                            "source_kind": "cron",
                            "source_event_id": "cron_evt_routine",
                            "source_ref": "竞赛群答疑#routine_1"
                        }],
                        "should_notify": false,
                        "notify_reason": null,
                        "summary": ""
                    })
                };
                Json(json!({
                    "candidates": [{
                        "content": { "role": "model", "parts": [{"text": report.to_string()}] },
                        "finishReason": "STOP"
                    }]
                }))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let cfg = base_test_config(&tmp, &base_url);
    let store = Store::open(&cfg.db_path)?;
    for hname in ["hub-digest", "shared-custom-watch"] {
        store.upsert_hook_once(
            None,
            &HookUpsert {
                name: hname.into(),
                description: format!("hook {hname}"),
                script: "#!/usr/bin/env bash\nexit 0\n".into(),
                poll_interval_secs: 60,
                wake_prompt: "检查进展".into(),
                priority: "routine".into(),
                debounce_ms: 1_000,
                worker_profile: "readonly".into(),
                expires_at_ms: None,
                max_consecutive_failures: 3,
                target_channel: Some("telegram".into()),
                target_chat_id: Some("10001".into()),
            },
        )?;
    }

    let ttool = TrackingTool {
        store: store.clone(),
        timezone: cfg.timezone.clone(),
        origin_channel: Some("telegram".into()),
        origin_chat_id: Some("10001".into()),
        scheduler_enabled: true,
        static_cron_tasks: Vec::new(),
        hooks_enabled: true,
        patrol_enabled: true,
        hooks_seed_builtins: true,
        default_bind_tracking: true,
    };
    let ctool = CronTool {
        store: store.clone(),
        default_timezone: cfg.timezone.clone(),
        static_tasks: Vec::new(),
        origin_channel: Some("telegram".into()),
        origin_chat_id: Some("10001".into()),
    };
    let mut ctx = ToolContext::new();

    // 1) Invalid `item_id` containing SQL LIKE wildcard `%` or `:` must be rejected!
    for bad_id in ["contest%wild", "contest:colon"] {
        assert!(
            ttool
                .call(
                    &mut ctx,
                    TrackingToolArgs {
                        op: "create".into(),
                        item_id: Some(bad_id.into()),
                        title: Some("bad".into()),
                        background: None,
                        current_state: None,
                        description: None,
                        effective_at: None,
                        source_kind: None,
                        source_event_id: None,
                        source_ref: None,
                        cal_event_id: None,
                        cal_todo_id: None,
                        refs: None,
                        status: None,
                        reason: None,
                        query: None,
                        limit: None,
                        cursor: None,
                        check_kind: None,
                        target_name: None,
                        cron: None,
                        cron_prompt: None,
                        source_filter: None,
                        conversation_filter: None,
                        keywords: Vec::new(),
                    }
                )
                .await
                .is_err()
        );
    }

    // Create two tracked items sharing `"shared-custom-watch"` as `dedicated_hook`.
    for (id, title) in [("trk_a", "寒假比赛A"), ("trk_b", "寒假比赛B")] {
        ttool
            .call(
                &mut ctx,
                TrackingToolArgs {
                    op: "create".into(),
                    item_id: Some(id.into()),
                    title: Some(title.into()),
                    background: None,
                    current_state: Some("等待报名通知".into()),
                    description: None,
                    effective_at: None,
                    source_kind: None,
                    source_event_id: None,
                    source_ref: None,
                    cal_event_id: None,
                    cal_todo_id: None,
                    refs: None,
                    status: None,
                    reason: None,
                    query: None,
                    limit: None,
                    cursor: None,
                    check_kind: None,
                    target_name: None,
                    cron: None,
                    cron_prompt: None,
                    source_filter: None,
                    conversation_filter: None,
                    keywords: Vec::new(),
                },
            )
            .await?;
    }

    // 2) Built-in hook `"hub-digest"` CANNOT be bound as `dedicated_hook`!
    assert!(
        ttool
            .call(
                &mut ctx,
                TrackingToolArgs {
                    op: "bind_check".into(),
                    item_id: Some("trk_a".into()),
                    check_kind: Some("dedicated_hook".into()),
                    target_name: Some("hub-digest".into()),
                    title: None,
                    background: None,
                    current_state: None,
                    description: None,
                    effective_at: None,
                    source_kind: None,
                    source_event_id: None,
                    source_ref: None,
                    cal_event_id: None,
                    cal_todo_id: None,
                    refs: None,
                    status: None,
                    reason: None,
                    query: None,
                    limit: None,
                    cursor: None,
                    cron: None,
                    cron_prompt: None,
                    source_filter: None,
                    conversation_filter: None,
                    keywords: Vec::new(),
                }
            )
            .await
            .is_err()
    );

    // Bind `"hub-digest"` as `shared_hook` (keyword `"比赛A"`) on `trk_a`, and `"shared-custom-watch"` on both `trk_a` & `trk_b`.
    ttool
        .call(
            &mut ctx,
            TrackingToolArgs {
                op: "bind_check".into(),
                item_id: Some("trk_a".into()),
                check_kind: Some("shared_hook".into()),
                target_name: Some("hub-digest".into()),
                keywords: vec!["比赛A".into()],
                title: None,
                background: None,
                current_state: None,
                description: None,
                effective_at: None,
                source_kind: None,
                source_event_id: None,
                source_ref: None,
                cal_event_id: None,
                cal_todo_id: None,
                refs: None,
                status: None,
                reason: None,
                query: None,
                limit: None,
                cursor: None,
                cron: None,
                cron_prompt: None,
                source_filter: None,
                conversation_filter: None,
            },
        )
        .await?;
    for id in ["trk_a", "trk_b"] {
        ttool
            .call(
                &mut ctx,
                TrackingToolArgs {
                    op: "bind_check".into(),
                    item_id: Some(id.into()),
                    check_kind: Some("dedicated_hook".into()),
                    target_name: Some("shared-custom-watch".into()),
                    title: None,
                    background: None,
                    current_state: None,
                    description: None,
                    effective_at: None,
                    source_kind: None,
                    source_event_id: None,
                    source_ref: None,
                    cal_event_id: None,
                    cal_todo_id: None,
                    refs: None,
                    status: None,
                    reason: None,
                    query: None,
                    limit: None,
                    cursor: None,
                    cron: None,
                    cron_prompt: None,
                    source_filter: None,
                    conversation_filter: None,
                    keywords: Vec::new(),
                },
            )
            .await?;
    }

    // 3) Coalesced `hook_wake` batch where `items[0]` matches `"比赛A"` and `items[1]` (`latest`) is unrelated chatter!
    let hook_runner = HookRunner::new(
        cfg.clone(),
        store.clone(),
        InboxClient::new(&cfg.hub),
        CalClient::new(&cfg.cal)?,
        ModelRegistry::new(cfg.clone()),
        Arc::new(SkillRegistry::scan(&cfg.skills)),
        Arc::new(MemorySystem::new(cfg.memory.clone(), store.clone())),
        Arc::new(WorkspacePolicy::background(&cfg)),
    )?;
    let coalesced_wake = json!({
        "hook_name": "hub-digest",
        "run_id": "hrun_502",
        "summary": "宿舍群：拿快递",
        "payload": { "event_id": "502" },
        "coalesced": [
            {
                "hook_name": "hub-digest",
                "run_id": "hrun_501",
                "summary": "竞赛群：比赛A 报名说明",
                "payload": { "event_id": "501" }
            },
            {
                "hook_name": "hub-digest",
                "run_id": "hrun_502",
                "summary": "宿舍群：拿快递",
                "payload": { "event_id": "502" }
            }
        ]
    });
    let _ = hook_runner
        .verify_hook_wake(&coalesced_wake.to_string())
        .await;
    let wakeups = store.list_wakeup_events(None, 20)?;
    assert!(
        wakeups
            .iter()
            .any(|w| w.event_id.starts_with("track_research:trk_a:")),
        "coalesced hook_wake batch must route earlier matching items[0], not only items.last()!"
    );

    // 4) Create standalone cron task via `CronTool` (without `tracked_item_id`), then link it via `tracking(op="bind_check", check_kind="cron", target_name=...)`!
    ctool
        .call(
            &mut ctx,
            CronToolArgs {
                op: "create".into(),
                task_id: Some("fri_check_a".into()),
                title: Some("周五查比赛A是否开放报名".into()),
                cron: Some("0 18 * * 5".into()),
                prompt: Some("核查比赛A是否开放报名，有变化再告诉我".into()),
                timezone: None,
                tracked_item_id: None,
                reason: None,
                include_cancelled: false,
            },
        )
        .await?;
    ttool
        .call(
            &mut ctx,
            TrackingToolArgs {
                op: "bind_check".into(),
                item_id: Some("trk_a".into()),
                check_kind: Some("cron".into()),
                target_name: Some("fri_check_a".into()),
                title: None,
                background: None,
                current_state: None,
                description: None,
                effective_at: None,
                source_kind: None,
                source_event_id: None,
                source_ref: None,
                cal_event_id: None,
                cal_todo_id: None,
                refs: None,
                status: None,
                reason: None,
                query: None,
                limit: None,
                cursor: None,
                cron: None,
                cron_prompt: None,
                source_filter: None,
                conversation_filter: None,
                keywords: Vec::new(),
            },
        )
        .await?;
    assert_eq!(
        store
            .get_scheduled_cron_task("fri_check_a")?
            .unwrap()
            .tracked_item_id
            .as_deref(),
        Some("trk_a")
    );

    // Execute linked cron task via real `Scheduler` -> `wakeup_events` -> `WakeupDispatcher`!
    // First Friday (`fri_1`), `should_notify = false`: silently appends progress to `trk_a` with ZERO chat messages!
    // Clear the earlier `track_research:trk_a:*` queued by `verify_hook_wake` so we isolate the cron runs cleanly.
    {
        let raw_db = open_raw_test_db(&cfg.db_path)?;
        raw_db.execute("UPDATE wakeup_events SET status = 'done'", [])?;
    }
    let ch = Arc::new(RecordingChannel::default());
    let (main, tx, rx) = build_main_agent(&cfg, store.clone(), ch.clone());
    let scheduler = Scheduler::new(
        cfg.clone(),
        store.clone(),
        CalClient::new(&cfg.cal)?,
        ModelRegistry::new(cfg.clone()),
        tx.clone(),
    );
    let dispatcher =
        WakeupDispatcher::new(cfg.clone(), store.clone(), Arc::clone(&main), hook_runner);
    let shutdown = CancellationToken::new();
    let disp_handle = tokio::spawn({
        let d = Arc::clone(&dispatcher);
        let stop = shutdown.clone();
        async move { d.run_loop(rx, stop).await }
    });

    let fri_1 = parse_flexible_time_ms("2026-11-27T18:00:10+08:00", "Asia/Shanghai")?;
    {
        let raw_db = open_raw_test_db(&cfg.db_path)?;
        raw_db.execute(
            "UPDATE scheduled_cron_tasks SET created_at_ms = ?1 WHERE task_id = 'fri_check_a'",
            [fri_1 - 3_600_000],
        )?;
    }
    worker_notify.store(false, Ordering::SeqCst);
    assert_eq!(scheduler.enqueue_due_cron_at(fri_1)?, 1);
    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, async {
        while store
            .list_tracking_research_runs(Some("trk_a"), 5)?
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert!(
        ch.texts.lock().unwrap().is_empty(),
        "routine linked cron check (`should_notify=false`) must record progress silently without spamming user chat"
    );
    let (item_after_silent, _) = store.get_tracked_item_with_timeline("trk_a", 10)?.unwrap();
    assert!(item_after_silent.current_state.contains("调试系统"));
    let runs = store.list_tracking_research_runs(Some("trk_a"), 5)?;
    assert_eq!(runs[0].decision, "skip");

    // Next Friday (`fri_2`, <= now_ms()), `should_notify = true` -> appends update AND delivers proactive notification!
    let fri_2 = parse_flexible_time_ms("2026-12-04T18:00:10+08:00", "Asia/Shanghai")?;
    worker_notify.store(true, Ordering::SeqCst);
    assert_eq!(scheduler.enqueue_due_cron_at(fri_2)?, 1);
    tokio::time::timeout(ASYNC_WAIT_TIMEOUT, async {
        while ch.texts.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let runs2 = store.list_tracking_research_runs(Some("trk_a"), 5)?;
    assert_eq!(runs2[0].decision, "notify");
    assert!(runs2[0].delivered);
    assert_eq!(ch.texts.lock().unwrap().len(), 1);
    assert!(ch.texts.lock().unwrap()[0].1.contains("报名通道已开启"));
    shutdown.cancel();
    let _ = disp_handle.await;

    // 5) Complete `trk_a`: `"fri_check_a"` MUST be cancelled, while `"shared-custom-watch"` MUST remain enabled because `trk_b` is still active!
    store.set_tracked_item_status("trk_a", "completed", Some("已提交报名"))?;
    assert_eq!(
        store
            .get_scheduled_cron_task("fri_check_a")?
            .unwrap()
            .status,
        "cancelled"
    );
    assert!(
        store.get_hook("shared-custom-watch")?.unwrap().enabled,
        "hook shared by another active tracked item trk_b must stay enabled"
    );
    // Complete `trk_b` -> now `"shared-custom-watch"` has no remaining active subscribers and is disabled!
    store.set_tracked_item_status("trk_b", "completed", Some("B也结束"))?;
    assert!(!store.get_hook("shared-custom-watch")?.unwrap().enabled);
    assert!(store.get_hook("hub-digest")?.unwrap().enabled);
    Ok(())
}

#[tokio::test]
async fn mcp_namespace_subagent_resident_tools_search_type_validation_large_browser_pipe_and_deepseek_slash_model()
-> Result<()> {
    let tmp = TempDir::new()?;
    let mcp_state = Arc::new(McpCompareState::default());

    let app = Router::new()
        .route(
            "/mcp/fixture",
            post(mcp_http_rpc).with_state((Arc::clone(&mcp_state), "fixture")),
        )
        .route(
            "/v1beta/models/{action}",
            post(|Json(body): Json<Value>| async move {
                let tools_str = body
                    .get("tools")
                    .cloned()
                    .unwrap_or(Value::Null)
                    .to_string();
                let contents = body["contents"].to_string();
                let part = if contents.contains("fixture:read_item:worker_ok") {
                    json!({"text": "工兵已通过命名空间解锁并读取完成：worker_ok"})
                } else if tools_str.contains("\"name\":\"mcp__fixture__read_item\"") {
                    json!({
                        "functionCall": {
                            "name": "mcp__fixture__read_item",
                            "args": { "text": "worker_ok" }
                        }
                    })
                } else if tools_str.contains("\"name\":\"load_tool_namespace\"") {
                    json!({
                        "functionCall": {
                            "name": "load_tool_namespace",
                            "args": { "namespace": "fixture" }
                        }
                    })
                } else {
                    json!({"text": "fallback"})
                };
                Json(json!({
                    "candidates": [{
                        "content": { "role": "model", "parts": [part] },
                        "finishReason": "STOP"
                    }]
                }))
            }),
        )
        .route(
            "/deepseek/chat/completions",
            post(|Json(body): Json<Value>| async move {
                assert_eq!(body["model"], "deepseek-chat");
                Json(json!({
                    "id": "chatcmpl_ds_manual",
                    "object": "chat.completion",
                    "created": 1796800100,
                    "model": "deepseek-chat",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": "DeepSeek 手动切换回复成功" },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 10, "completion_tokens": 8, "total_tokens": 18 }
                }))
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // A) `SubagentRuntime` (`assistant_worker`) in `McpExposureMode::Namespace` dynamically unlocks and invokes MCP tool!
    let (mcp_env_key, _) = mcp_test_env_var();
    let mut cfg = base_test_config(&tmp, &base_url);
    cfg.mcp.exposure_mode = McpExposureMode::Namespace;
    cfg.mcp.approval_mode = McpApprovalMode::AllowAll;
    cfg.mcp.servers = vec![McpServerConfig {
        name: "fixture".into(),
        enabled: true,
        transport: McpTransport::StreamableHttp,
        url: format!("{base_url}/mcp/fixture"),
        headers: [("x-mcp-token".into(), format!("secret-${{{mcp_env_key}}}"))].into(),
        allowed_roles: vec!["assistant_worker".into(), "main".into()],
        ..McpServerConfig::default()
    }];
    let store = Store::open(&cfg.db_path)?;
    let (tx, mut rx) = MainMailbox::channel(16);
    let subagents = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        InboxClient::new(&cfg.hub),
        CalClient::new(&cfg.cal)?,
        ModelRegistry::new(cfg.clone()),
        tx,
    );
    let _task_id = subagents.dispatch(
        "assistant_worker",
        "MCP Namespace Worker Test",
        "解锁 fixture 命名空间并读取 worker_ok",
        &[],
        None,
        None,
    )?;
    let completion = tokio::time::timeout(ASYNC_WAIT_TIMEOUT, rx.recv())
        .await?
        .expect("subagent completion");
    match completion {
        MainEvent::SubagentCompleted {
            outcome: aumn_agent::mailbox::SubagentOutcome::Completed { summary, .. },
            ..
        } => assert!(
            summary.contains("worker_ok"),
            "assistant_worker must unlock namespace and execute read_item, got: {summary}"
        ),
        other => panic!("expected SubagentCompleted::Completed, got {other:?}"),
    }

    // B) Mixed `resident_tools` + on-demand tools in the SAME MCP namespace!
    let mut mixed_cfg = cfg.clone();
    mixed_cfg.mcp.servers[0].resident_tools = vec!["read_item".into()];
    let mixed_mgr = McpManager::new(&mixed_cfg.mcp, ModelRegistry::new(mixed_cfg.clone()));
    let turn1_tools = mixed_mgr.dynamic_tools_for("main", "mixed").await;
    let turn1_names: Vec<_> = turn1_tools.iter().map(|t| t.name().as_str()).collect();
    assert_eq!(
        turn1_names,
        vec!["load_tool_namespace", "mcp__fixture__read_item"],
        "resident_tools must be mounted on turn 1 while write_item stays deferred"
    );

    // C) `McpExposureMode::Search` `tool_call` schema type validation rejects wrong types (`integer` / `null` for `string`)!
    let mut search_cfg = cfg.clone();
    search_cfg.mcp.exposure_mode = McpExposureMode::Search;
    let search_mgr = McpManager::new(&search_cfg.mcp, ModelRegistry::new(search_cfg.clone()));
    let search_tools = search_mgr.dynamic_tools_for("main", "type_check").await;
    let calls_before = mcp_state.calls.load(Ordering::SeqCst);
    for bad_arg in [json!(12345), json!(null), json!(["array"])] {
        let res = search_tools[2]
            .run(json!({
                "tool": "mcp__fixture__read_item",
                "arguments": { "text": bad_arg }
            }))
            .await;
        assert!(
            res.is_err(),
            "tool_call must reject invalid argument type {bad_arg}"
        );
    }
    assert_eq!(
        mcp_state.calls.load(Ordering::SeqCst),
        calls_before,
        "invalid argument types must be rejected before hitting the MCP server"
    );

    // D) `BrowserTool` >300 KiB stdout + stderr output MUST drain pipes without deadlocking
    //    AND preserve the trailing CJK JSON snapshot (>16 KiB UTF-8), while genuinely hung
    //    pipe-holding subprocesses MUST still fail deterministically via BrowserTool's timeout!
    #[cfg(unix)]
    {
        let huge_ego = tmp.path().join("huge-ego-browser");
        let script = r#"#!/usr/bin/env bash
python3 - <<'PY'
import json, sys
# Write >300 KiB to stderr AND >300 KiB to stdout to exceed OS 64 KiB pipe buffers + max_output_bytes,
# followed by a multi-byte UTF-8 CJK JSON line (>36 KiB UTF-8 > 16 KiB max_output_bytes)!
sys.stderr.write("E" * 320000 + "\n")
sys.stderr.flush()
sys.stdout.write("O" * 320000 + "\n")
cjk_snap = "寒假竞赛报名通知" * 1600
sys.stdout.write(json.dumps({"space_id": 9, "page": "p1", "snapshot": cjk_snap}, ensure_ascii=False) + "\n")
sys.stdout.flush()
PY
"#;
        fs::write(&huge_ego, script)?;
        let mut perms = fs::metadata(&huge_ego)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&huge_ego, perms)?;

        let mut bcfg = cfg.clone();
        bcfg.workspace.max_output_bytes = 16 * 1024;
        bcfg.browser.enabled = true;
        bcfg.browser.timeout_secs = 20;
        bcfg.browser.ego_browser_bin = huge_ego.to_string_lossy().into_owned();
        let btool = BrowserTool {
            cfg: bcfg.browser.clone(),
            policy: Arc::new(WorkspacePolicy::foreground(
                &bcfg,
                aumn_agent::config::MainMode::WorkspaceWrite,
            )),
        };
        let mut ctx = ToolContext::new();
        let res = tokio::time::timeout(
            ASYNC_WAIT_TIMEOUT,
            btool.call(
                &mut ctx,
                BrowserToolArgs {
                    action: "snapshot".into(),
                    space_id: Some(9),
                    url: None,
                    goal: None,
                    page: None,
                    selector: None,
                    value: None,
                    label: None,
                    scope: None,
                    output_path: None,
                    keep: Vec::new(),
                    script: None,
                },
            ),
        )
        .await??;
        assert_eq!(res["space_id"], 9);
        assert_eq!(res["page"], "p1");
        let snap = res["snapshot"].as_str().expect("preserved trailing JSON snapshot");
        assert!(snap.starts_with("寒假竞赛报名通知") && snap.chars().count() == 8 * 1600);

        // Negative guard: a stuck subprocess + background grandchild holding stdout/stderr pipes
        // open MUST be terminated by BrowserTool's own timeout + process-group kill (never hanging).
        let hung_ego = tmp.path().join("hung-ego-browser");
        let hung_script = "#!/bin/sh\n(sleep 60) &\nsleep 60\n";
        fs::write(&hung_ego, hung_script)?;
        fs::set_permissions(&hung_ego, fs::Permissions::from_mode(0o755))?;

        let mut hung_cfg = bcfg.clone();
        hung_cfg.browser.timeout_secs = 3;
        hung_cfg.browser.ego_browser_bin = hung_ego.to_string_lossy().into_owned();
        let hung_tool = BrowserTool {
            cfg: hung_cfg.browser.clone(),
            policy: Arc::new(WorkspacePolicy::foreground(
                &hung_cfg,
                aumn_agent::config::MainMode::WorkspaceWrite,
            )),
        };
        let hung_err = tokio::time::timeout(
            ASYNC_WAIT_TIMEOUT,
            hung_tool.call(
                &mut ctx,
                BrowserToolArgs {
                    action: "snapshot".into(),
                    space_id: Some(9),
                    url: None,
                    goal: None,
                    page: None,
                    selector: None,
                    value: None,
                    label: None,
                    scope: None,
                    output_path: None,
                    keep: Vec::new(),
                    script: None,
                },
            ),
        )
        .await
        .expect("BrowserTool must enforce its own inner timeout before ASYNC_WAIT_TIMEOUT")
        .expect_err("stuck pipe holder must return timeout error");
        assert!(
            hung_err.to_string().contains("ego-browser timed out after 3s"),
            "unexpected hung browser error: {hung_err}"
        );
    }

    // E) `/model deepseek` -> chat turn -> `/model default` works out-of-the-box when `main_fallback` is DeepSeek!
    let mut ds_cfg = base_test_config(&tmp, &base_url);
    ds_cfg.db_path = tmp.path().join("ds_slash.db");
    let mut ds_route = ModelsConfig::deepseek_fallback_route(Some("deepseek-chat"));
    ds_route.api_base_url = format!("{base_url}/deepseek");
    ds_route.api_key = Some("ds_key".into());
    ds_cfg.models.main_fallback = Some(ds_route);

    let ds_store = Store::open(&ds_cfg.db_path)?;
    let ds_ch = Arc::new(RecordingChannel::default());
    let (ds_main, _tx, _rx) = build_main_agent(&ds_cfg, ds_store.clone(), ds_ch.clone());

    let send_private_cmd = |id: i64, text: &str| {
        ds_store
            .enqueue_inbound_update(&InboundUpdateRecord {
                channel: "telegram".into(),
                update_id: id,
                kind: "private_command".into(),
                chat_id: "10001".into(),
                user_id: "777".into(),
                callback_id: None,
                payload_text: text.into(),
                status: "pending".into(),
                created_at_ms: now_ms(),
                updated_at_ms: now_ms(),
            })
            .unwrap();
        MainEvent::UserChat {
            channel: "telegram".into(),
            chat_id: "10001".into(),
            user_id: "777".into(),
            text: text.into(),
            inbound_update_id: Some(id),
        }
    };

    ds_main.handle_event(send_private_cmd(1, "/model")).await?;
    ds_main
        .handle_event(send_private_cmd(2, "/model deepseek"))
        .await?;
    ds_main
        .handle_event(MainEvent::UserChat {
            channel: "telegram".into(),
            chat_id: "10001".into(),
            user_id: "777".into(),
            text: "测试手动切换到 DeepSeek".into(),
            inbound_update_id: None,
        })
        .await?;
    ds_main
        .handle_event(send_private_cmd(3, "/model default"))
        .await?;

    let sent_texts: Vec<String> = ds_ch
        .texts
        .lock()
        .unwrap()
        .iter()
        .map(|(_, t)| t.clone())
        .collect();
    assert!(
        sent_texts[0].contains("可用别名 deepseek"),
        "expected /model to expose deepseek alias, got: {:?}",
        sent_texts
    );
    assert!(sent_texts[1].contains("首选 deepseek"));
    assert!(sent_texts[2].contains("DeepSeek 手动切换回复成功"));
    assert!(sent_texts[3].contains("默认主模型"));
    Ok(())
}

// ============================================================================
// 10. Legacy `agent.toml` Upgrade Defaults & `config migrate`, Default Codex
//     OAuth `ask_advisor` Auto-Mount, `browser` Env Overrides, Case-Insensitive
//     Provider Routing / Unknown-Provider Anti-Leak & `doctor` Alignment
// ============================================================================

fn make_test_codex_jwt(exp_epoch_secs: i64, account_id: &str) -> String {
    use base64::Engine;
    use base64::prelude::BASE64_URL_SAFE_NO_PAD;

    let header = BASE64_URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
    let payload = json!({
        "exp": exp_epoch_secs,
        "https://api.openai.com/auth": {
            "chatgpt_account_id": account_id
        }
    });
    let payload_b64 = BASE64_URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
    let sig = BASE64_URL_SAFE_NO_PAD.encode("fixture-sig");
    format!("{header}.{payload_b64}.{sig}")
}

#[tokio::test]
async fn legacy_config_upgrade_default_codex_advisor_mount_and_migrate_preservation() -> Result<()>
{
    let tmp = TempDir::new()?;
    let gemini_tool_sets: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let codex_advisor_models: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let app = {
        let g_tools = Arc::clone(&gemini_tool_sets);
        let c_models = Arc::clone(&codex_advisor_models);
        Router::new()
            .route(
                "/v1beta/models/{model_action}",
                post(move |Json(body): Json<Value>| {
                    let g_tools = Arc::clone(&g_tools);
                    async move {
                        let names: Vec<String> = body["tools"][0]["functionDeclarations"]
                            .as_array()
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|d| d["name"].as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default();
                        g_tools.lock().unwrap().push(names.clone());
                        let contents = body["contents"].to_string();
                        if contents.contains("请调用默认顾问")
                            && !contents.contains("functionResponse")
                        {
                            assert!(
                                names.contains(&"ask_advisor".to_string()),
                                "expected ask_advisor mounted via codex_auth.json: {names:?}"
                            );
                            Json(json!({
                                "candidates": [{
                                    "content": {
                                        "role": "model",
                                        "parts": [{
                                            "functionCall": {
                                                "name": "ask_advisor",
                                                "args": {
                                                    "question": "存量升级后默认顾问链路是否可用？",
                                                    "focus": "architecture"
                                                }
                                            }
                                        }]
                                    },
                                    "finishReason": "STOP"
                                }]
                            }))
                        } else {
                            let text = if contents.contains("CODEX-DEFAULT-ADVISOR-OK") {
                                "已通过默认 Codex OAuth 顾问 gpt-6.2-astra 核实完毕。"
                            } else {
                                "普通回合完成。"
                            };
                            Json(json!({
                                "candidates": [{
                                    "content": { "role": "model", "parts": [{ "text": text }] },
                                    "finishReason": "STOP"
                                }]
                            }))
                        }
                    }
                }),
            )
            .route(
                "/backend-api/codex/responses",
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let c_models = Arc::clone(&c_models);
                    async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        assert!(
                            auth.starts_with("Bearer "),
                            "expected Codex OAuth Bearer token, got: {auth}"
                        );
                        assert_eq!(
                            headers
                                .get("chatgpt-account-id")
                                .and_then(|v| v.to_str().ok()),
                            Some("acct_upgrade_advisor")
                        );
                        c_models
                            .lock()
                            .unwrap()
                            .push(body["model"].as_str().unwrap_or_default().to_owned());
                        let completed = json!({
                            "type": "response.completed",
                            "response": {
                                "id": "resp_adv_default",
                                "object": "response",
                                "status": "completed",
                                "model": "gpt-6.2-astra",
                                "output": [{
                                    "id": "msg_adv_default",
                                    "type": "message",
                                    "status": "completed",
                                    "role": "assistant",
                                    "content": [{
                                        "type": "output_text",
                                        "text": "CODEX-DEFAULT-ADVISOR-OK：存量部署无需手写 [models.advisor] 即可调用。",
                                        "annotations": []
                                    }]
                                }]
                            }
                        });
                        (
                            StatusCode::OK,
                            [("content-type", "text/event-stream")],
                            format!("event: response.completed\ndata: {completed}\n\n"),
                        )
                    }
                }),
            )
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // 1. Existing/legacy `agent.toml` omitting `scheduler.cron_tool`, `[tracking]`, and `[models.advisor]`:
    let auth_path = tmp.path().join("codex_auth.json");
    let prompts_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("config/prompts");
    let legacy_toml = tmp.path().join("legacy_agent.toml");
    fs::write(
        &legacy_toml,
        format!(
            r#"# existing deployment config before v0.4
timezone = "Asia/Shanghai"
db_path = "{db}"
prompts_dir = "{prompts}"

[workspace]
main_mode = "full-access"
allowed_roots = ["{root}"]

[memory]
enabled = false
repo_path = "{mem}"

[skills]
enabled = false
dir = "{skills}"

[hooks]
enabled = false
seed_builtins = false
state_dir = "{hooks}"

[hub]
uds_path = "{no_hub}"
http_base_url = "{base_url}"

[cal]
uds_path = "{no_cal}"
http_base_url = "{base_url}"

[models.main]
provider = "gemini"
api_base_url = "{base_url}"
api_key = "gem_legacy_tok"
model = "gemini-3.8-flash"

[models.worker]
provider = "gemini"
model = "gemini-3.8-flash"
codex_auth_path = "{auth}"
codex_endpoint = "{base_url}/backend-api/codex/responses"

[models.acp_coder]
default_workspace = "{root}"

[scheduler]
enabled = true
morning_briefing_time = "08:30"
"#,
            db = tmp.path().join("legacy.db").display(),
            prompts = prompts_dir.display(),
            root = tmp.path().display(),
            mem = tmp.path().join("mem").display(),
            skills = tmp.path().join("skills").display(),
            hooks = tmp.path().join("hooks").display(),
            no_hub = tmp.path().join("no_hub.sock").display(),
            no_cal = tmp.path().join("no_cal.sock").display(),
            auth = auth_path.display(),
        ),
    )?;
    fs::create_dir_all(tmp.path().join("mem"))?;
    fs::create_dir_all(tmp.path().join("skills"))?;

    let parsed_raw: AgentConfig = toml::from_str(&fs::read_to_string(&legacy_toml)?)?;
    assert!(parsed_raw.scheduler.cron_tool);
    assert!(parsed_raw.tracking.enabled);
    assert!(parsed_raw.models.advisor.is_none());

    let mut loaded_without_codex = AgentConfig::load(Some(&legacy_toml))?;
    assert!(
        loaded_without_codex.scheduler.cron_tool,
        "legacy agent.toml without scheduler.cron_tool must default to true"
    );
    assert!(
        loaded_without_codex.tracking.enabled,
        "legacy agent.toml without [tracking] must default tracking.enabled to true"
    );
    // Keep mock HTTP endpoints isolated even if the host shell exports GEMINI_BASE_URL / DEEPSEEK_API_KEY / AUMN_ADVISOR_*.
    loaded_without_codex.models.main.api_base_url = base_url.clone();
    loaded_without_codex.models.main.api_key = Some("gem_legacy_tok".into());
    loaded_without_codex.models.main_fallback = None;
    loaded_without_codex.models.advisor = None;
    loaded_without_codex.models.worker.codex_auth_path = auth_path.clone();

    // Without `codex_auth.json`, `cron` and `tracking` are mounted, while `ask_advisor` is NOT mounted.
    {
        let store = Store::open(&loaded_without_codex.db_path)?;
        let ch = Arc::new(RecordingChannel::default());
        let (main, _tx, _rx) = build_main_agent(&loaded_without_codex, store, ch);
        main.converse_user_turn(
            "telegram:10001",
            Some("10001".into()),
            "无 Codex 时检查默认挂载",
        )
        .await?;
        let sets = gemini_tool_sets.lock().unwrap();
        let tools = sets.last().unwrap();
        assert!(tools.contains(&"pty".to_string()));
        assert!(tools.contains(&"schedule".to_string()));
        assert!(tools.contains(&"tracking".to_string()));
        assert!(
            !tools.contains(&"ask_advisor".to_string()),
            "ask_advisor must not mount when neither advisor config nor codex_auth.json is present"
        );
    }

    // 2. Write valid `codex_auth.json` (still NO `[models.advisor]` in `legacy_agent.toml`!):
    //    `MainAgent` automatically mounts `ask_advisor` and routes it to `gpt-6.2-astra` over Codex OAuth!
    let jwt = make_test_codex_jwt(
        jiff::Timestamp::now().as_second() + 3600,
        "acct_upgrade_advisor",
    );
    fs::write(
        &auth_path,
        serde_json::to_string_pretty(&json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": jwt,
                "refresh_token": "rt_upgrade_advisor",
                "account_id": "acct_upgrade_advisor"
            }
        }))?,
    )?;

    {
        let mut with_codex = loaded_without_codex.clone();
        with_codex.db_path = tmp.path().join("with_codex.db");
        let store = Store::open(&with_codex.db_path)?;
        let ch = Arc::new(RecordingChannel::default());
        let (main, _tx, _rx) = build_main_agent(&with_codex, store, ch);
        let reply = main
            .converse_user_turn("telegram:10001", Some("10001".into()), "请调用默认顾问")
            .await?;
        assert!(reply.contains("gpt-6.2-astra"));
        assert_eq!(
            codex_advisor_models.lock().unwrap().as_slice(),
            &["gpt-6.2-astra".to_string()]
        );

        // Explicit `provider = "disabled"` turns off `ask_advisor` even when `codex_auth.json` exists.
        let mut disabled_adv = with_codex.clone();
        disabled_adv.db_path = tmp.path().join("disabled_adv.db");
        disabled_adv.models.advisor = Some(ModelRouteConfig {
            provider: "Disabled".into(),
            ..ModelsConfig::default_advisor_route()
        });
        let store2 = Store::open(&disabled_adv.db_path)?;
        let ch2 = Arc::new(RecordingChannel::default());
        let (main2, _tx2, _rx2) = build_main_agent(&disabled_adv, store2, ch2);
        main2
            .converse_user_turn("telegram:10001", Some("10001".into()), "禁用顾问后检查")
            .await?;
        let sets = gemini_tool_sets.lock().unwrap();
        assert!(!sets.last().unwrap().contains(&"ask_advisor".to_string()));
    }

    // 3. `aumn-agent config migrate` backfills `scheduler.cron_tool = true` and `tracking.enabled = true`,
    //    remains idempotent, and preserves explicit `false` opt-outs!
    aumn_agent::config::home::migrate(&legacy_toml)?;
    let migrated_text = fs::read_to_string(&legacy_toml)?;
    assert!(migrated_text.contains("# existing deployment config before v0.4"));
    assert!(migrated_text.contains("cron_tool = true"));
    assert!(migrated_text.contains("[tracking]"));
    assert!(migrated_text.contains("enabled = true"));
    aumn_agent::config::home::migrate(&legacy_toml)?;
    assert_eq!(fs::read_to_string(&legacy_toml)?, migrated_text);

    let opt_out_toml = tmp.path().join("opt_out.toml");
    fs::write(
        &opt_out_toml,
        "[workspace]\nallow_unrestricted_shell = true\n[scheduler]\ncron_tool = false\n[tracking]\nenabled = false\n",
    )?;
    aumn_agent::config::home::migrate(&opt_out_toml)?;
    let opt_out_cfg: AgentConfig = toml::from_str(&fs::read_to_string(&opt_out_toml)?)?;
    assert!(!opt_out_cfg.scheduler.cron_tool);
    assert!(!opt_out_cfg.tracking.enabled);

    // 4. `migrate` handles legacy files without a trailing newline AND `[[scheduler.cron_tasks]]` without `[scheduler]`.
    let no_nl_toml = tmp.path().join("no_trailing_nl.toml");
    fs::write(
        &no_nl_toml,
        "[[scheduler.cron_tasks]]\nid = \"weekly\"\ncron = \"0 18 * * 5\"\ntimezone = \"Asia/Shanghai\"\nprompt = \"汇总\"\n[cal]\ntoken = 'keep-secret'",
    )?;
    aumn_agent::config::home::migrate(&no_nl_toml)?;
    let no_nl_cfg: AgentConfig = toml::from_str(&fs::read_to_string(&no_nl_toml)?)?;
    assert!(no_nl_cfg.scheduler.cron_tool);
    assert!(no_nl_cfg.tracking.enabled);
    assert_eq!(no_nl_cfg.scheduler.cron_tasks.len(), 1);
    assert_eq!(no_nl_cfg.scheduler.cron_tasks[0].id, "weekly");

    Ok(())
}

#[tokio::test]
async fn provider_case_insensitivity_and_unknown_provider_never_leaks_api_key_to_gemini()
-> Result<()> {
    let tmp = TempDir::new()?;
    let gemini_hits = Arc::new(AtomicUsize::new(0));
    let leaked_headers: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let deepseek_hits = Arc::new(AtomicUsize::new(0));
    let deepseek_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));

    let app = {
        let g_hits = Arc::clone(&gemini_hits);
        let leaked = Arc::clone(&leaked_headers);
        let ds_hits = Arc::clone(&deepseek_hits);
        let ds_bodies = Arc::clone(&deepseek_bodies);
        Router::new()
            .route(
                "/v1beta/models/{model_action}",
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let g_hits = Arc::clone(&g_hits);
                    let leaked = Arc::clone(&leaked);
                    async move {
                        g_hits.fetch_add(1, Ordering::SeqCst);
                        for (k, v) in &headers {
                            if let Ok(s) = v.to_str() {
                                leaked.lock().unwrap().push(format!("{k}:{s}"));
                            }
                        }
                        if body["contents"].to_string().contains("回退到健康主模型") {
                            return Json(json!({
                                "candidates": [{
                                    "content": {
                                        "role": "model",
                                        "parts": [{ "text": "已从失效别名平稳回退到主模型" }]
                                    },
                                    "finishReason": "STOP"
                                }]
                            }))
                            .into_response();
                        }
                        (StatusCode::SERVICE_UNAVAILABLE, "gemini 503").into_response()
                    }
                }),
            )
            .route(
                "/deepseek/chat/completions",
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let ds_hits = Arc::clone(&ds_hits);
                    let ds_bodies = Arc::clone(&ds_bodies);
                    async move {
                        assert_eq!(
                            headers.get("authorization").and_then(|v| v.to_str().ok()),
                            Some("Bearer sk-mixed-case-deepseek")
                        );
                        ds_hits.fetch_add(1, Ordering::SeqCst);
                        ds_bodies.lock().unwrap().push(body);
                        Json(json!({
                            "id": "chatcmpl_ds_case",
                            "object": "chat.completion",
                            "created": 1796800000,
                            "model": "deepseek-chat",
                            "choices": [{
                                "index": 0,
                                "message": {
                                    "role": "assistant",
                                    "content": "混合大小写 DeepSeek 路由成功"
                                },
                                "finish_reason": "stop"
                            }]
                        }))
                    }
                }),
            )
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // A) Unknown providers on `main`, `main_fallback`, `advisor`, `aliases`, `worker`, and `patrol`
    //    MUST fail closed during model resolution and NEVER send `api_key` to Google AI Studio Gemini!
    let mut bad_cfg = base_test_config(&tmp, &base_url);
    bad_cfg.models.main = ModelRouteConfig {
        provider: "Anthropic".into(),
        api_base_url: base_url.clone(),
        api_key: Some("sk-ant-do-not-leak-to-gemini".into()),
        model: "claude-4-5-sonnet".into(),
        ..ModelRouteConfig::default()
    };
    bad_cfg.models.main_fallback = Some(ModelRouteConfig {
        provider: "Mistral".into(),
        api_base_url: base_url.clone(),
        api_key: Some("sk-mistral-do-not-leak".into()),
        model: "mistral-large".into(),
        ..ModelRouteConfig::default()
    });
    bad_cfg.models.advisor = Some(ModelRouteConfig {
        provider: "xAI".into(),
        api_base_url: base_url.clone(),
        api_key: Some("sk-xai-do-not-leak".into()),
        model: "grok-3".into(),
        ..ModelRouteConfig::default()
    });
    bad_cfg.models.aliases.insert(
        "custom".into(),
        ModelRouteConfig {
            provider: "Cohere".into(),
            api_base_url: base_url.clone(),
            api_key: Some("sk-cohere-do-not-leak".into()),
            model: "command-r".into(),
            ..ModelRouteConfig::default()
        },
    );
    bad_cfg.models.worker.provider = "Anthropic".into();
    bad_cfg.models.patrol.provider = "Anthropic".into();

    let bad_reg = ModelRegistry::new(bad_cfg.clone());
    assert!(bad_reg.main_model().is_err());
    assert!(bad_reg.main_fallback_model().unwrap().is_err());
    assert!(!bad_reg.is_advisor_available());
    assert!(bad_reg.advisor_model().is_err());
    assert!(bad_reg.worker_model().is_err());
    assert!(bad_reg.patrol_model().is_err());

    let bad_store = Store::open(&tmp.path().join("bad_provider.db"))?;
    let bad_ch = Arc::new(RecordingChannel::default());
    let (bad_main, _tx, _rx) = build_main_agent(&bad_cfg, bad_store, bad_ch);
    assert!(
        bad_main
            .converse_user_turn("telegram:10001", Some("10001".into()), "测试未知 provider")
            .await
            .is_err()
    );
    assert_eq!(
        gemini_hits.load(Ordering::SeqCst),
        0,
        "unknown provider must never fall through to Gemini HTTP endpoint"
    );

    // Also test Gemini primary returning 503 while an alias or fallback has an unknown provider:
    // the foreign `api_key` must never be sent to Gemini!
    let mut failover_bad = base_test_config(&tmp, &base_url);
    failover_bad.db_path = tmp.path().join("failover_bad.db");
    failover_bad.models.main.provider = "GeMiNi".into();
    failover_bad.models.main_fallback = Some(ModelRouteConfig {
        provider: "Anthropic".into(),
        api_base_url: base_url.clone(),
        api_key: Some("sk-ant-never-send-to-gemini".into()),
        model: "claude-4-5-sonnet".into(),
        ..ModelRouteConfig::default()
    });
    let fb_store = Store::open(&failover_bad.db_path)?;
    let fb_ch = Arc::new(RecordingChannel::default());
    let (fb_main, _tx, _rx) = build_main_agent(&failover_bad, fb_store, fb_ch);
    assert!(
        fb_main
            .converse_user_turn(
                "telegram:10001",
                Some("10001".into()),
                "主模型 503 且备用未知"
            )
            .await
            .is_err()
    );
    assert_eq!(
        gemini_hits.load(Ordering::SeqCst),
        1,
        "only the Gemini primary should have been contacted once"
    );
    assert!(
        !leaked_headers
            .lock()
            .unwrap()
            .iter()
            .any(|h| h.contains("sk-ant-never-send-to-gemini")),
        "foreign fallback api_key must never hit Gemini"
    );

    // B) Mixed-case `"DeepSeek"` in `main_fallback` and `"GeMiNi"` in `main` routes cleanly on 503 failover
    //    AND exposes the implicit `/model deepseek` alias!
    let mut mixed_cfg = base_test_config(&tmp, &base_url);
    mixed_cfg.db_path = tmp.path().join("mixed_case.db");
    mixed_cfg.models.main.provider = "  GeMiNi  ".into();
    mixed_cfg.models.main_fallback = Some(ModelRouteConfig {
        provider: "  DeepSeek  ".into(),
        api_base_url: format!("{base_url}/deepseek"),
        api_key: Some("sk-mixed-case-deepseek".into()),
        model: "deepseek-chat".into(),
        ..ModelsConfig::deepseek_fallback_route(Some("deepseek-chat"))
    });
    mixed_cfg.models.advisor = Some(ModelRouteConfig {
        provider: "  OpenAI_Compatible  ".into(),
        api_base_url: format!("{base_url}/deepseek"),
        api_key: Some("sk-mixed-case-openai".into()),
        model: "gpt-6.2-astra".into(),
        ..ModelsConfig::default_advisor_route()
    });
    mixed_cfg.models.worker.provider = "  AI_Studio_Gemini  ".into();
    mixed_cfg.models.patrol.provider = "  Codex_OAuth  ".into();

    let mixed_reg = ModelRegistry::new(mixed_cfg.clone());
    assert!(mixed_reg.main_model().is_ok());
    assert!(mixed_reg.main_fallback_model().unwrap().is_ok());
    assert!(mixed_reg.is_advisor_available());
    assert!(mixed_reg.advisor_model().is_ok());
    assert!(mixed_reg.worker_model().is_ok());
    assert!(mixed_reg.patrol_model().is_ok());

    let mixed_store = Store::open(&mixed_cfg.db_path)?;
    let mixed_ch = Arc::new(RecordingChannel::default());
    let (mixed_main, _tx, _rx) = build_main_agent(&mixed_cfg, mixed_store, mixed_ch);
    let reply = mixed_main
        .converse_user_turn(
            "telegram:10001",
            Some("10001".into()),
            "测试大小写不敏感 503 切换",
        )
        .await?;
    assert_eq!(reply, "混合大小写 DeepSeek 路由成功");
    assert_eq!(deepseek_hits.load(Ordering::SeqCst), 1);

    // C) TOML deserialization of non-Gemini routes (`[models.main_fallback]`, `[models.advisor]`, `[models.aliases.*]`)
    //    must NEVER inherit Gemini's `model = "gemini-3.8-flash"` or `reasoning_effort = "low"`,
    //    AND unconfigured `CodexOAuth` primary/alias routes cleanly fail over to `main_fallback`,
    //    while disabled or broken persisted `/model <alias>` overrides fall back to `models.main`!
    let toml_routes: AgentConfig = toml::from_str(&format!(
        r#"
        [models.main]
        provider = "Codex_OAuth"
        [models.main_fallback]
        provider = "  DeepSeek  "
        api_base_url = "{base_url}/deepseek"
        api_key = "sk-mixed-case-deepseek"
        [models.advisor]
        provider = "  Codex_OAuth  "
        [models.aliases.off_alias]
        provider = "Disabled"
        model = "ignored"
        [models.aliases.openai_no_model]
        provider = "OpenAI"
        api_key = "sk-no-model"
        "#
    ))?;
    assert_eq!(toml_routes.models.main.model, "gpt-6.2-sol");
    assert_eq!(toml_routes.models.main.reasoning_effort, None);
    let parsed_fb = toml_routes.models.main_fallback.as_ref().unwrap();
    assert_eq!(parsed_fb.model, "deepseek-chat");
    assert_eq!(parsed_fb.reasoning_effort, None);
    let parsed_adv = toml_routes.models.advisor.as_ref().unwrap();
    assert_eq!(parsed_adv.model, "gpt-6.2-astra");
    assert_eq!(parsed_adv.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(parsed_adv.temperature, 0.2);

    let mut codex_primary_failover = base_test_config(&tmp, &base_url);
    codex_primary_failover.db_path = tmp.path().join("codex_primary_failover.db");
    codex_primary_failover.models = toml_routes.models;
    codex_primary_failover.models.worker.provider = "gemini".into();
    codex_primary_failover.models.worker.codex_auth_path = tmp.path().join("missing_codex.json");
    codex_primary_failover.models.acp_coder.default_workspace = tmp.path().to_path_buf();

    let cpf_reg = ModelRegistry::new(codex_primary_failover.clone());
    assert!(
        cpf_reg.main_model().is_err(),
        "unconfigured CodexOAuth primary must fail readiness so TurnModels can fail over"
    );
    let cpf_store = Store::open(&codex_primary_failover.db_path)?;
    let cpf_ch = Arc::new(RecordingChannel::default());
    let (cpf_main, _tx, _rx) = build_main_agent(&codex_primary_failover, cpf_store, cpf_ch.clone());
    let cpf_reply = cpf_main
        .converse_user_turn(
            "telegram:10001",
            Some("10001".into()),
            "Codex 主模型缺失凭据时自动切 DeepSeek",
        )
        .await?;
    assert_eq!(cpf_reply, "混合大小写 DeepSeek 路由成功");
    assert_eq!(deepseek_hits.load(Ordering::SeqCst), 2);
    {
        let bodies = deepseek_bodies.lock().unwrap();
        let last_ds = bodies.last().unwrap();
        assert_eq!(last_ds["model"].as_str(), Some("deepseek-chat"));
        assert!(
            last_ds.get("thinking").is_none(),
            "TOML DeepSeek fallback without reasoning_effort must not enable thinking mode: {last_ds}"
        );
    }

    // Persisted `/model` overrides pointing to a `disabled` alias or a broken alias (missing key, no `main_fallback`)
    // cleanly degrade to `models.main` across restart!
    let mut alias_degrade_cfg = base_test_config(&tmp, &base_url);
    alias_degrade_cfg.db_path = tmp.path().join("alias_degrade.db");
    alias_degrade_cfg.models.main_fallback = None;
    alias_degrade_cfg.models.aliases.insert(
        "off_alias".into(),
        ModelRouteConfig {
            provider: "disabled".into(),
            model: "x".into(),
            ..ModelRouteConfig::default()
        },
    );
    alias_degrade_cfg.models.aliases.insert(
        "broken_openai".into(),
        ModelRouteConfig {
            provider: "openai".into(),
            api_base_url: base_url.clone(),
            api_key: None,
            model: "gpt-4.1".into(),
            ..ModelRouteConfig::default()
        },
    );
    let ad_store = Store::open(&alias_degrade_cfg.db_path)?;
    let ad_ch = Arc::new(RecordingChannel::default());
    let (ad_main, _tx, _rx) = build_main_agent(&alias_degrade_cfg, ad_store.clone(), ad_ch.clone());

    let send_private_cmd = |uid: i64, cmd: &str| {
        ad_store
            .enqueue_inbound_update(&InboundUpdateRecord {
                channel: "telegram".into(),
                update_id: uid,
                kind: "private_command".into(),
                chat_id: "10001".into(),
                user_id: "777".into(),
                callback_id: None,
                payload_text: cmd.into(),
                status: "pending".into(),
                created_at_ms: now_ms(),
                updated_at_ms: now_ms(),
            })
            .unwrap();
        MainEvent::UserChat {
            channel: "telegram".into(),
            chat_id: "10001".into(),
            user_id: "777".into(),
            text: cmd.into(),
            inbound_update_id: Some(uid),
        }
    };
    ad_main
        .handle_event(send_private_cmd(41, "/model off_alias"))
        .await?;
    {
        let texts = ad_ch.texts.lock().unwrap();
        assert!(
            texts.last().unwrap().1.contains("没有这个模型别名")
                && !texts.last().unwrap().1.contains("off_alias"),
            "disabled alias must not be selectable or listed: {:?}",
            texts
        );
    }

    for persisted_alias in ["off_alias", "broken_openai"] {
        ad_store.set_kv(
            "telegram.model:10001",
            &serde_json::to_string(&Some(persisted_alias))?,
        )?;
        let degraded_reply = ad_main
            .converse_user_turn("telegram:10001", Some("10001".into()), "回退到健康主模型")
            .await?;
        assert_eq!(degraded_reply, "已从失效别名平稳回退到主模型");
    }

    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn doctor_checks_deepseek_fallback_advisor_codex_dependency_and_browser_secrets_env()
-> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let app = Router::new()
            .route(
                "/v1beta/models/{action}",
                post(|| async {
                    Json(json!({
                        "candidates": [{
                            "content": {
                                "role": "model",
                                "parts": [{ "text": r#"{"allow":true,"reason":"pwd authorized"}"# }]
                            },
                            "finishReason": "STOP"
                        }]
                    }))
                }),
            )
            .route(
                "/v1/consumers/{id}",
                get(|| async { Json(json!({ "consumer_id": "fixture", "last_event_id": 0 })) }),
            )
            .route(
                "/v1/agenda",
                get(|| async { Json(json!({ "events": [] })) }),
            );
        axum::serve(listener, app).await.unwrap();
    });

    let tmp = TempDir::new()?;
    let home = tmp.path().join("acct");
    let root = home.join(".aumn/agent");
    // Prefer OS-signed `true` (like `tests/agent_home.rs`) for `agy_bin` so 10 `doctor` runs
    // do not stall inside macOS `syspolicyd` OCSP scans on a freshly created TempDir script.
    let fallback_agy = tmp.path().join("fake-agy");
    let fake_ego = tmp.path().join("fake-ego-browser");
    for bin in [&fallback_agy, &fake_ego] {
        fs::write(bin, "#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(bin, fs::Permissions::from_mode(0o755))?;
    }
    let fake_agy = ["/usr/bin/true", "/bin/true"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .unwrap_or(fallback_agy);

    let run_cli = |args: &[&str]| {
        let home = home.clone();
        let cwd = tmp.path().to_path_buf();
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        async move {
            let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_aumn-agent"));
            cmd.env_clear()
                .env("HOME", &home)
                .env("PATH", "/usr/bin:/bin")
                .current_dir(&cwd)
                .args(&args)
                .kill_on_drop(true);
            let out = tokio::time::timeout(ASYNC_WAIT_TIMEOUT, cmd.output()).await??;
            let stdout = String::from_utf8(out.stdout)?;
            let stderr = String::from_utf8(out.stderr)?;
            Ok::<(bool, String, String), anyhow::Error>((out.status.success(), stdout, stderr))
        }
    };

    let (init_ok, _, init_err) = run_cli(&["init"]).await?;
    assert!(init_ok, "init failed: {init_err}");

    let write_profile = |extra_toml: &str, secrets_env: &str| -> Result<()> {
        fs::write(
            root.join("agent.toml"),
            format!(
                r#"
db_path = "data/agent.db"
[hub]
uds_path = "missing-hub.sock"
http_base_url = "http://{addr}"
[cal]
uds_path = "missing-cal.sock"
http_base_url = "http://{addr}"
[models.main]
provider = "Gemini"
api_base_url = "http://{addr}"
[models.worker]
provider = "Gemini"
[models.acp_coder]
backend = "agy"
agy_bin = "{agy}"
sandbox_mode = "workspace-write"
default_workspace = "workspace"
use_worktree = false
[workspace]
main_mode = "full-access"
[memory]
enabled = false
[hooks]
enabled = false
[patrol]
enabled = false
[channels.telegram]
enabled = false
{extra_toml}
"#,
                agy = fake_agy.display(),
            ),
        )?;
        fs::write(root.join("secrets.env"), secrets_env)?;
        Ok(())
    };

    let base_secrets = format!(
        "GEMINI_API_KEY=private-doc-gemini\nAUMN_CAL_AGENT_TOKEN=private-doc-cal\nEGO_BROWSER_BIN={}\nEGO_BROWSER_SERVER_NAME=doc-ego\nEGO_BROWSER_TIMEOUT_SECS=33\n",
        fake_ego.display()
    );

    // 1) Pure Gemini + `agy` without Codex OAuth and without `[models.advisor]`, PLUS `EGO_BROWSER_BIN` in `secrets.env`:
    //    `doctor` passes, auto-enables & verifies `ego-browser`, and skips `顾问模型` & `Codex OAuth`!
    write_profile("", &base_secrets)?;
    let (ok, stdout, stderr) = run_cli(&["doctor"]).await?;
    assert!(ok, "{stdout}\n{stderr}");
    assert!(stdout.contains("[PASS] ego-browser（浏览器工具） · 启动命令可用"));
    assert!(stdout.contains("[SKIP] 顾问模型"));
    assert!(stdout.contains("[SKIP] Codex OAuth"));
    assert!(stdout.contains("DEEPSEEK_API_KEY"));
    assert!(!stdout.contains("private-doc-"));

    // 2) `[models.main_fallback]` with `provider = "DeepSeek"` and missing key fails with `DEEPSEEK_API_KEY` guidance;
    //    adding `DEEPSEEK_API_KEY` to `secrets.env` makes it pass!
    write_profile(
        "[models.main_fallback]\nprovider = \"DeepSeek\"\nmodel = \"deepseek-chat\"\n",
        &base_secrets,
    )?;
    let (ok, stdout, _) = run_cli(&["doctor"]).await?;
    assert!(
        !ok,
        "missing DeepSeek fallback key must fail doctor: {stdout}"
    );
    assert!(stdout.contains("[FAIL] 备用模型配置与凭据"));
    assert!(stdout.contains("DEEPSEEK_API_KEY"));

    write_profile(
        "[models.main_fallback]\nprovider = \"DeepSeek\"\nmodel = \"deepseek-chat\"\n",
        &format!("{base_secrets}DEEPSEEK_API_KEY=private-doc-deepseek\n"),
    )?;
    let (ok, stdout, _) = run_cli(&["doctor"]).await?;
    assert!(
        ok,
        "DeepSeek fallback with DEEPSEEK_API_KEY must pass: {stdout}"
    );
    assert!(stdout.contains("[PASS] 备用模型配置与凭据"));
    assert!(!stdout.contains("private-doc-"));

    // 3) `[models.advisor]` with `provider = "Codex_OAuth"` when Codex OAuth is missing MUST fail BOTH
    //    `顾问模型配置与凭据` AND `Codex OAuth（订阅模型与编码）`!
    write_profile(
        "[models.advisor]\nprovider = \"Codex_OAuth\"\nmodel = \"gpt-6.2-astra\"\n",
        &base_secrets,
    )?;
    let (ok, stdout, _) = run_cli(&["doctor"]).await?;
    assert!(
        !ok,
        "missing Codex OAuth for advisor must fail doctor: {stdout}"
    );
    assert!(stdout.contains("[FAIL] 顾问模型配置与凭据"));
    assert!(stdout.contains("[FAIL] Codex OAuth（订阅模型与编码）"));

    // Providing `CHATGPT_ACCESS_TOKEN` in `secrets.env` satisfies both checks!
    write_profile(
        "[models.advisor]\nprovider = \"Codex_OAuth\"\nmodel = \"gpt-6.2-astra\"\n",
        &format!("{base_secrets}CHATGPT_ACCESS_TOKEN=private-doc-codex\n"),
    )?;
    let (ok, stdout, _) = run_cli(&["doctor"]).await?;
    assert!(ok, "Codex OAuth advisor with token must pass: {stdout}");
    assert!(stdout.contains("[PASS] 顾问模型配置与凭据"));
    assert!(stdout.contains("[PASS] Codex OAuth（订阅模型与编码）"));
    assert!(!stdout.contains("private-doc-"));

    // 4) Unknown `models.advisor.provider` fails `顾问模型配置与凭据` and never echoes secrets!
    write_profile(
        "[models.advisor]\nprovider = \"private-doc-unknown-provider\"\napi_key = \"private-doc-adv-key\"\nmodel = \"x\"\n",
        &base_secrets,
    )?;
    let (ok, stdout, stderr) = run_cli(&["doctor"]).await?;
    assert!(!ok, "unknown advisor provider must fail doctor: {stdout}");
    assert!(stdout.contains("[FAIL] 顾问模型配置与凭据"));
    assert!(!stdout.contains("private-doc-"));
    assert!(!stderr.contains("private-doc-"));

    // 5) Default advisor (no `[models.advisor]` in `agent.toml`) reports `[PASS] 顾问模型配置与凭据`
    //    AND `[PASS] Codex OAuth（订阅模型与编码）` when Codex OAuth is present; `AUMN_BROWSER_ENABLED=false`
    //    overrides `EGO_BROWSER_BIN` to `[SKIP]`, and invalid `AUMN_BROWSER_SERVER_NAME` fails without echoing secrets!
    write_profile(
        "",
        &format!(
            "{base_secrets}CHATGPT_ACCESS_TOKEN=private-doc-codex\nAUMN_BROWSER_ENABLED=false\n"
        ),
    )?;
    let (ok, stdout, _) = run_cli(&["doctor"]).await?;
    assert!(ok, "{stdout}");
    assert!(stdout.contains("[PASS] 顾问模型配置与凭据"));
    assert!(stdout.contains("[PASS] Codex OAuth（订阅模型与编码）"));
    assert!(stdout.contains("[SKIP] ego-browser（浏览器工具） · browser.enabled 已关闭"));

    write_profile(
        "",
        &format!("{base_secrets}AUMN_BROWSER_SERVER_NAME='private-doc-bad space!'\n"),
    )?;
    let (ok, stdout, stderr) = run_cli(&["doctor"]).await?;
    assert!(!ok, "{stdout}");
    assert!(stdout.contains("[FAIL] ego-browser（浏览器工具） · browser.server_name 格式无效"));
    assert!(!stdout.contains("private-doc-"));
    assert!(!stderr.contains("private-doc-"));

    // 6) `[models.main]` with `provider = "DeepSeek"` is not clobbered by `GEMINI_API_KEY` in `secrets.env`
    //    and does NOT auto-duplicate itself into `models.main_fallback`, while `[models.worker]` with
    //    `provider = "Gemini"` still reads `GEMINI_API_KEY` & `GEMINI_BASE_URL`!
    write_profile(
        "",
        &format!(
            "{base_secrets}GEMINI_BASE_URL=http://{addr}\nDEEPSEEK_API_KEY=private-doc-ds-main\n"
        ),
    )?;
    let ds_main_toml = fs::read_to_string(root.join("agent.toml"))?.replace(
        "[models.main]\nprovider = \"Gemini\"",
        "[models.main]\nprovider = \"DeepSeek\"\nmodel = \"deepseek-chat\"",
    );
    fs::write(root.join("agent.toml"), ds_main_toml)?;
    let (ok, stdout, _) = run_cli(&["doctor"]).await?;
    assert!(
        ok,
        "DeepSeek main + Gemini worker must pass doctor: {stdout}"
    );
    assert!(stdout.contains("[PASS] 主模型配置与凭据"));
    assert!(stdout.contains("[SKIP] 备用模型"));
    assert!(stdout.contains("[PASS] 命令审查模型凭据"));
    assert!(!stdout.contains("private-doc-"));

    // 7) `[models.aliases.*]` diagnostics (`[SKIP]` disabled, `[PASS]` valid, `[FAIL]` missing credentials without leaking secrets)
    //    plus `~/...` tilde expansion on `EGO_BROWSER_BIN` in `secrets.env`!
    let home_ego = home.join("bin/home-ego-browser");
    fs::create_dir_all(home_ego.parent().unwrap())?;
    fs::write(&home_ego, "#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&home_ego, fs::Permissions::from_mode(0o755))?;
    let tilde_secrets =
        "GEMINI_API_KEY=private-doc-gemini\nAUMN_CAL_AGENT_TOKEN=private-doc-cal\nEGO_BROWSER_BIN=~/bin/home-ego-browser\n";
    write_profile(
        "[models.aliases.off]\nprovider = \"Disabled\"\n[models.aliases.pro]\nprovider = \"Gemini\"\nmodel = \"gemini-3.8-pro\"\n",
        tilde_secrets,
    )?;
    let (ok, stdout, _) = run_cli(&["doctor"]).await?;
    assert!(ok, "tilde browser bin + valid/disabled aliases must pass: {stdout}");
    assert!(stdout.contains("[PASS] ego-browser（浏览器工具） · 启动命令可用"));
    assert!(stdout.contains("[SKIP] 模型别名 [off] · 已禁用"));
    assert!(stdout.contains("[PASS] 模型别名 [pro] 配置与凭据"));
    assert!(!stdout.contains("private-doc-"));

    write_profile(
        "[models.aliases.bad_oa]\nprovider = \"OpenAI\"\n",
        tilde_secrets,
    )?;
    let (ok, stdout, stderr) = run_cli(&["doctor"]).await?;
    assert!(!ok, "OpenAI alias missing model/key must fail doctor: {stdout}");
    assert!(stdout.contains("[FAIL] 模型别名 [bad_oa] 配置与凭据"));
    assert!(!stdout.contains("private-doc-"));
    assert!(!stderr.contains("private-doc-"));

    Ok(())
}
