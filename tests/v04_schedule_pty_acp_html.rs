use std::convert::Infallible;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use aumn_agent::cal_client::CalClient;
use aumn_agent::channels::telegram::TelegramChannel;
use aumn_agent::channels::{
    CardRouter, Channel, ChannelCapabilities, ChannelRegistry, OutboundCard,
};
use aumn_agent::config::{AcpCoderBackend, AgentConfig, MainMode, TelegramConfig};
use aumn_agent::hooks::HookRunner;
use aumn_agent::inbox_client::InboxClient;
use aumn_agent::mailbox::{MailboxSender, MainEvent, MainMailbox};
use aumn_agent::main_agent::MainAgent;
use aumn_agent::memory::MemorySystem;
use aumn_agent::scheduler::Scheduler;
use aumn_agent::skills::SkillRegistry;
use aumn_agent::store::{Store, now_ms};
use aumn_agent::subagents::SubagentRuntime;
use aumn_agent::subagents::providers::ModelRegistry;
use aumn_agent::tools::pty::{PtyManager, PtyTool, PtyToolArgs, probe_pty_sandbox};
use aumn_agent::tools::schedule::{ScheduleTool, ScheduleToolArgs};
use aumn_agent::tools::{
    DispatchSubagentArgs, DispatchSubagentTool, ManageSubagentsArgs, ManageSubagentsTool,
    WorkspacePolicy,
};
use aumn_agent::wakeup::WakeupDispatcher;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use rig_core::tool::{Tool, ToolContext};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

struct ToggleableRecordingChannel {
    enabled: AtomicBool,
    texts: Mutex<Vec<(String, String)>>,
    cards: Mutex<Vec<(String, OutboundCard)>>,
}

impl Default for ToggleableRecordingChannel {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            texts: Mutex::new(Vec::new()),
            cards: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Channel for ToggleableRecordingChannel {
    fn name(&self) -> &'static str {
        "telegram"
    }
    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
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

fn base_v04_config(tmp: &TempDir, mock_url: &str) -> AgentConfig {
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
    let ws = tmp.path().join("workspace");
    fs::create_dir_all(&ws).unwrap();
    cfg.workspace.allowed_roots = vec![ws.clone()];
    cfg.models.acp_coder.default_workspace = ws;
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
    cfg.scheduler.enabled = true;
    cfg.scheduler.cron_tool = true;
    cfg.tracking.enabled = true;
    cfg
}

type RuntimeStack = (
    Arc<MainAgent>,
    Arc<Scheduler>,
    Arc<WakeupDispatcher>,
    MailboxSender,
    MainMailbox,
);

fn build_runtime_stack(
    cfg: &AgentConfig,
    store: Store,
    channel: Arc<dyn Channel>,
) -> Result<RuntimeStack> {
    let (tx, rx) = MainMailbox::channel(64);
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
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
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        subagents,
        channel,
        cards,
    ));
    let scheduler = Scheduler::new(
        cfg.clone(),
        store.clone(),
        cal.clone(),
        models.clone(),
        tx.clone(),
    );
    let hook_runner = HookRunner::new(
        cfg.clone(),
        store.clone(),
        inbox,
        cal,
        models,
        Arc::new(SkillRegistry::scan(&cfg.skills)),
        Arc::new(MemorySystem::new(cfg.memory.clone(), store.clone())),
        Arc::new(WorkspacePolicy::background(cfg)),
    )?;
    let dispatcher = WakeupDispatcher::new(cfg.clone(), store, Arc::clone(&main), hook_runner);
    Ok((main, scheduler, dispatcher, tx, rx))
}

// ============================================================================
// 1. ROADMAP 0.4 Step 1 "每日英文" 3-Layer Scheduling + Read-Only Worker +
//    Channel Outage Crash Recovery + MainAgent Context-Aware notify / defer / skip
// ============================================================================

#[tokio::test]
async fn v04_schedule_daily_english_3layer_crash_recovery_defer_and_skip() -> Result<()> {
    let tmp = TempDir::new()?;
    let worker_runs = Arc::new(AtomicUsize::new(0));
    let selector_runs = Arc::new(AtomicUsize::new(0));
    let observed_worker_tools = Arc::new(Mutex::new(Vec::<String>::new()));
    let observed_selector_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    // Modes: 0 => notify, 1 => defer (25m), 2 => skip
    let selector_mode = Arc::new(AtomicUsize::new(0));

    let wr_ref = Arc::clone(&worker_runs);
    let sr_ref = Arc::clone(&selector_runs);
    let wt_ref = Arc::clone(&observed_worker_tools);
    let sp_ref = Arc::clone(&observed_selector_prompts);
    let sm_ref = Arc::clone(&selector_mode);

    let app = Router::new()
        .route(
            "/v1beta/models/{action}",
            post(move |Json(body): Json<Value>| {
                let wr = Arc::clone(&wr_ref);
                let sr = Arc::clone(&sr_ref);
                let wt = Arc::clone(&wt_ref);
                let sp = Arc::clone(&sp_ref);
                let sm = Arc::clone(&sm_ref);
                async move {
                    let sys = body["systemInstruction"]["parts"][0]["text"]
                        .as_str()
                        .unwrap_or("");
                    let contents = body["contents"].to_string();

                    let text_out = if sys.contains("MainAgent Delivery Selector") {
                        sr.fetch_add(1, Ordering::SeqCst);
                        assert!(
                            body.get("tools").is_none() || body["tools"].is_null(),
                            "MainAgent Delivery Selector must run with zero tools"
                        );
                        sp.lock().unwrap().push(contents);
                        match sm.load(Ordering::SeqCst) {
                            1 => json!({
                                "decision": "defer",
                                "reason": "用户正处于深夜安静时段，推迟到早晨发送",
                                "defer_minutes": 25,
                                "defer_condition": "quiet_hours_end"
                            })
                            .to_string(),
                            2 => json!({
                                "decision": "skip",
                                "reason": "候选内容与用户刚讨论的话题完全重复，跳过本次推送"
                            })
                            .to_string(),
                            _ => json!({
                                "decision": "notify",
                                "reason": "避开用户刚读完的量子计算篇，改推 ACM Queue 的 Rust 异步文章",
                                "message": "早～看你刚读完量子计算那篇，今天换一篇 ACM Queue 讲 Rust 异步调度的精读给你：\n\n- **backpressure**：背压\n- **cooperative scheduling**：协作式调度"
                            })
                            .to_string(),
                        }
                    } else if sys.contains("Scheduled Job Worker") {
                        wr.fetch_add(1, Ordering::SeqCst);
                        let tool_names: Vec<String> = body["tools"][0]["functionDeclarations"]
                            .as_array()
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|d| d["name"].as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default();
                        *wt.lock().unwrap() = tool_names;
                        "### 今日英文精读候选\n1. Quantum Computing (The Economist)\n2. Why Rust Async Scales (ACM Queue) — 核心词汇：backpressure, cooperative scheduling".to_string()
                    } else {
                        "ok".to_string()
                    };

                    Json(json!({
                        "candidates": [{
                            "content": { "role": "model", "parts": [{ "text": text_out }] },
                            "finishReason": "STOP"
                        }]
                    }))
                }
            }),
        )
        .route("/v1/events", get(|| async { Json(json!({ "events": [] })) }));

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mock_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let cfg = base_v04_config(&tmp, &mock_url);
    let store = Store::open(&cfg.db_path)?;
    let channel = Arc::new(ToggleableRecordingChannel::default());
    let (_main, scheduler, dispatcher, _tx, _rx) =
        build_runtime_stack(&cfg, store.clone(), channel.clone())?;

    let sched_tool = ScheduleTool {
        store: store.clone(),
        default_timezone: cfg.timezone.clone(),
        static_tasks: Vec::new(),
        origin_channel: Some("telegram".into()),
        origin_chat_id: Some("10001".into()),
        workspace_root: Some(cfg.workspace.allowed_roots[0].clone()),
    };
    let mut ctx = ToolContext::new();
    let created = sched_tool
        .call(
            &mut ctx,
            ScheduleToolArgs {
                op: "create".into(),
                job_id: Some("daily_english".into()),
                title: Some("每日英文精读".into()),
                body: Some("挑选一篇技术英文短文并提炼 2 个核心词汇".into()),
                kind: Some("daily".into()),
                time: Some("08:00".into()),
                timezone: Some("@user.current".into()),
                timing: Some("natural".into()),
                ..Default::default()
            },
        )
        .await?;

    let planned_ms = created["next_planned_at_ms"].as_i64().unwrap();
    let worker_ms = created["next_worker_at_ms"].as_i64().unwrap();
    let deliver_ms = created["next_deliver_at_ms"].as_i64().unwrap();
    assert!(
        worker_ms <= planned_ms,
        "natural timing on :00 boundary prepares worker at or before planned time"
    );
    assert!(
        (20_000..=200_000).contains(&(deliver_ms - planned_ms)),
        "natural timing adds +20s..+200s human delivery jitter, got {}ms",
        deliver_ms - planned_ms
    );

    // Read-only Markdown projection exists on disk and documents its read-only nature
    let proj_path = cfg.workspace.allowed_roots[0]
        .join("schedules")
        .join("daily_english.md");
    let proj_text = fs::read_to_string(&proj_path)?;
    assert!(proj_text.contains("READ-ONLY PROJECTION"));
    assert!(proj_text.contains("每日英文精读"));

    // 1) Clock reaches `worker_ms` (BEFORE `planned_ms` & `deliver_ms`!):
    //    Scheduler queues occurrence -> Independent Read-Only Worker runs and persists report!
    assert_eq!(scheduler.enqueue_due_cron_at(worker_ms)?, 1);
    assert!(dispatcher.process_one_due_for_test(worker_ms, false).await?);
    assert_eq!(worker_runs.load(Ordering::SeqCst), 1);

    // Verify worker had strictly read-only tools (NO shell, pty, write, edit, cal, schedule, dispatch_subagent!)
    {
        let wtools = observed_worker_tools.lock().unwrap().clone();
        assert!(!wtools.is_empty());
        for forbidden in [
            "shell",
            "pty",
            "write",
            "edit",
            "cal",
            "schedule",
            "cron",
            "dispatch_subagent",
            "manage_hooks",
        ] {
            assert!(
                !wtools.iter().any(|t| t == forbidden),
                "read-only scheduled worker must NEVER mount `{forbidden}`, got {wtools:?}"
            );
        }
    }

    // Delivery MUST NOT fire at `planned_ms` because `deliver_not_before_ms` has natural jitter!
    assert!(
        !dispatcher.process_one_due_for_test(planned_ms, false).await?,
        "job_delivery must wait until jittered deliver_not_before_ms"
    );
    assert!(channel.texts.lock().unwrap().is_empty());

    // 2) Target channel goes offline right when `deliver_ms` arrives!
    channel.enabled.store(false, Ordering::SeqCst);
    assert!(dispatcher.process_one_due_for_test(deliver_ms, false).await?);
    assert_eq!(
        selector_runs.load(Ordering::SeqCst),
        0,
        "MainAgent selector must defer before spending tokens when target channel is offline"
    );
    let reports = store.list_job_worker_reports(Some("daily_english"), 5)?;
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].delivery_status, "deferred");
    assert_eq!(
        reports[0].defer_condition.as_deref(),
        Some("channel_available")
    );

    // 3) Simulate full daemon restart: reopen SQLite, seed recent chat turn, re-enable channel,
    //    recover scheduled state, and verify MainAgent delivers the persisted report ONCE without re-running worker!
    drop((_main, scheduler, dispatcher));
    let store2 = Store::open(&cfg.db_path)?;
    let sess = store2.resolve_or_rotate_session("telegram:10001", now_ms(), 14_400_000)?;
    store2.append_chat_message(
        &sess.active_session_key,
        "user",
        "我今天刚看完 The Economist 那篇量子计算文章",
        None,
        None,
    )?;
    store2.recover_scheduled_occurrences_and_reports(now_ms())?;

    let channel2 = Arc::new(ToggleableRecordingChannel::default());
    let (_main2, scheduler2, dispatcher2, _tx2, _rx2) =
        build_runtime_stack(&cfg, store2.clone(), channel2.clone())?;

    let retry_clock = deliver_ms.max(now_ms()) + 30_000;
    while dispatcher2
        .process_one_due_for_test(retry_clock, false)
        .await?
    {}

    assert_eq!(
        worker_runs.load(Ordering::SeqCst),
        1,
        "worker MUST NOT re-run after crash/channel outage when report was already persisted"
    );
    assert_eq!(selector_runs.load(Ordering::SeqCst), 1);
    {
        let prompts = observed_selector_prompts.lock().unwrap();
        assert!(
            prompts[0].contains("量子计算"),
            "MainAgent Delivery Selector must see target chat's recent conversation history"
        );
    }
    let delivered = channel2.texts.lock().unwrap().clone();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].0, "10001");
    assert!(delivered[0].1.contains("ACM Queue"));

    let final_report = store2
        .list_job_worker_reports(Some("daily_english"), 5)?
        .remove(0);
    assert_eq!(final_report.delivery_status, "notified");
    assert_eq!(final_report.decision.as_deref(), Some("notify"));

    let expected_day1_text = "早～看你刚读完量子计算那篇，今天换一篇 ACM Queue 讲 Rust 异步调度的精读给你：\n\n- **backpressure**：背压\n- **cooperative scheduling**：协作式调度";
    let recent_turns = store2.load_recent_chat_turns(&sess.active_session_key, 10)?;
    assert_eq!(
        recent_turns.last().map(|(r, t)| (r.as_str(), t.as_str())),
        Some(("assistant", expected_day1_text)),
        "load_recent_chat_turns must return exact unquoted multi-line scheduled report text without JSON quotes or literal \\n"
    );

    // 4) Next day occurrence: test MainAgent `defer` (25m) -> then `skip`!
    let job_after_day1 = store2.get_scheduled_job("daily_english")?.unwrap();
    let day2_worker_ms = job_after_day1.next_worker_at_ms.unwrap();
    let day2_deliver_ms = job_after_day1.next_deliver_at_ms.unwrap();

    selector_mode.store(1, Ordering::SeqCst); // defer 25m
    assert_eq!(scheduler2.enqueue_due_cron_at(day2_worker_ms)?, 1);
    assert!(
        dispatcher2
            .process_one_due_for_test(day2_worker_ms, false)
            .await?
    );
    assert_eq!(worker_runs.load(Ordering::SeqCst), 2);
    assert!(
        dispatcher2
            .process_one_due_for_test(day2_deliver_ms, false)
            .await?
    );
    let rep_day2 = store2
        .list_job_worker_reports(Some("daily_english"), 5)?
        .into_iter()
        .find(|r| r.occurrence_id != final_report.occurrence_id)
        .unwrap();
    assert_eq!(rep_day2.delivery_status, "deferred");
    assert_eq!(rep_day2.decision.as_deref(), Some("defer"));
    {
        let prompts = observed_selector_prompts.lock().unwrap();
        let day2_prompt_decoded: Value = serde_json::from_str(&prompts[1])?;
        let day2_prompt_text = day2_prompt_decoded[0]["parts"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(
            day2_prompt_text.contains("- [此前后台推送] 早～看你刚读完量子计算那篇"),
            "chat_history fed to Day-2 Delivery Selector must decode unquoted background_summary text, got:\n{day2_prompt_text}"
        );
        assert!(
            !day2_prompt_text.contains("- [此前后台推送] \"早～"),
            "chat_history must not contain raw JSON string quotes around background_summary:\n{day2_prompt_text}"
        );
    }
    let defer_until = rep_day2.defer_until_ms.unwrap();
    assert!(
        !dispatcher2
            .process_one_due_for_test(defer_until - 1_000, false)
            .await?,
        "deferred job_delivery wakeup must stay asleep before defer_until_ms"
    );

    // When `defer_until` arrives, MainAgent re-evaluates and chooses `skip`!
    selector_mode.store(2, Ordering::SeqCst); // skip
    assert!(
        dispatcher2
            .process_one_due_for_test(defer_until + 1_000, false)
            .await?
    );
    let rep_day2_final = store2
        .get_job_worker_report(&rep_day2.occurrence_id)?
        .unwrap();
    assert_eq!(rep_day2_final.delivery_status, "skipped");
    assert_eq!(rep_day2_final.decision.as_deref(), Some("skip"));
    assert!(rep_day2_final.decision_reason.contains("完全重复"));
    assert_eq!(
        channel2.texts.lock().unwrap().len(),
        1,
        "skipped report must send zero outbound messages"
    );

    Ok(())
}

// ============================================================================
// 2. Scheduler Edge Cases: Backlog Superseding (`superseded_by`),
//    `@user.current` Travel Timezone Recompute, Version Bump on Edit, & `once` Grace Expiry
// ============================================================================

#[tokio::test]
async fn v04_schedule_backlog_superseding_timezone_travel_version_edit_and_once_grace()
-> Result<()> {
    let tmp = TempDir::new()?;
    let cfg = base_v04_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path)?;
    let tool = ScheduleTool {
        store: store.clone(),
        default_timezone: "Asia/Shanghai".into(),
        static_tasks: Vec::new(),
        origin_channel: Some("telegram".into()),
        origin_chat_id: Some("10001".into()),
        workspace_root: Some(cfg.workspace.allowed_roots[0].clone()),
    };
    let mut ctx = ToolContext::new();

    // Validation edge cases: past `at` and zero `delay_minutes` must fail cleanly
    assert!(
        tool.call(
            &mut ctx,
            ScheduleToolArgs {
                op: "create".into(),
                kind: Some("once".into()),
                at: Some("2020-01-01 00:00".into()),
                body: Some("past".into()),
                ..Default::default()
            }
        )
        .await
        .is_err()
    );
    assert!(
        tool.call(
            &mut ctx,
            ScheduleToolArgs {
                op: "create".into(),
                kind: Some("once".into()),
                delay_minutes: Some(0),
                body: Some("zero delay".into()),
                ..Default::default()
            }
        )
        .await
        .is_err()
    );

    // A) Backlog superseding: recurring hourly job leaves Hour 1 queued, clock jumps 3 hours ahead ->
    //    Hour 1 is marked `superseded` with `superseded_by` pointing to Hour 3 occurrence!
    let created_hourly = tool
        .call(
            &mut ctx,
            ScheduleToolArgs {
                op: "create".into(),
                job_id: Some("hourly_pulse".into()),
                kind: Some("cron".into()),
                cron: Some("0 * * * *".into()),
                timing: Some("exact".into()),
                body: Some("hourly check".into()),
                ..Default::default()
            },
        )
        .await?;
    let h1_ms = created_hourly["next_planned_at_ms"].as_i64().unwrap();
    let empty_static = std::collections::HashSet::new();
    assert_eq!(
        store.enqueue_due_scheduled_jobs("Asia/Shanghai", &empty_static, h1_ms)?,
        1
    );
    let h3_ms = h1_ms + 2 * 3_600_000;
    assert_eq!(
        store.enqueue_due_scheduled_jobs("Asia/Shanghai", &empty_static, h3_ms)?,
        1
    );
    let occs = store.list_job_occurrences("hourly_pulse", 10)?;
    assert_eq!(occs.len(), 2);
    let latest_occ = &occs[0];
    let older_occ = &occs[1];
    assert_eq!(latest_occ.planned_at_ms, h3_ms);
    assert_eq!(latest_occ.status, "queued");
    assert_eq!(older_occ.planned_at_ms, h1_ms);
    assert_eq!(older_occ.status, "superseded");
    assert_eq!(
        older_occ.superseded_by.as_deref(),
        Some(latest_occ.occurrence_id.as_str())
    );

    // B) Job edit bumps `version` (1 -> 2) and invalidates stale queued `v1` occurrence!
    let updated = tool
        .call(
            &mut ctx,
            ScheduleToolArgs {
                op: "update".into(),
                job_id: Some("hourly_pulse".into()),
                body: Some("updated hourly check v2".into()),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(updated["job"]["version"], 2);
    let stale_after_edit = store
        .get_job_occurrence(&latest_occ.occurrence_id)?
        .unwrap();
    assert_eq!(stale_after_edit.status, "cancelled");
    assert!(
        store
            .claim_job_occurrence_for_worker(&latest_occ.occurrence_id, 60_000, h3_ms + 1_000)?
            .is_none(),
        "cancelled v1 occurrence must not be claimable after v2 edit"
    );

    // C) `@user.current` symbolic timezone travel: Asia/Shanghai (UTC+8) -> Europe/London (UTC+0)
    let travel_job = tool
        .call(
            &mut ctx,
            ScheduleToolArgs {
                op: "create".into(),
                job_id: Some("morning_stretch".into()),
                kind: Some("daily".into()),
                time: Some("08:00".into()),
                timezone: Some("@user.current".into()),
                timing: Some("exact".into()),
                body: Some("晨间拉伸提醒".into()),
                ..Default::default()
            },
        )
        .await?;
    let shanghai_planned = travel_job["next_planned_at_ms"].as_i64().unwrap();
    let tz_res = tool
        .call(
            &mut ctx,
            ScheduleToolArgs {
                op: "set_timezone".into(),
                timezone: Some("Europe/London".into()),
                ..Default::default()
            },
        )
        .await?;
    assert!(tz_res["recomputed_jobs"].as_u64().unwrap() >= 1);
    let london_job = store.get_scheduled_job("morning_stretch")?.unwrap();
    assert_eq!(london_job.next_resolved_tz.as_deref(), Some("Europe/London"));
    assert_ne!(
        london_job.next_planned_at_ms.unwrap(),
        shanghai_planned,
        "08:00 @user.current must shift UTC instant when user travels from Shanghai to London"
    );

    // D) One-shot `once` job with `missed_policy = "grace"` (15 mins) expires cleanly if daemon was down 45 mins
    // An independent store keeps this tick from firing the London or hourly job.
    let store = Store::open_in_memory()?;
    let tool = ScheduleTool {
        store: store.clone(),
        ..tool
    };
    let once = tool
        .call(
            &mut ctx,
            ScheduleToolArgs {
                op: "create".into(),
                job_id: Some(" ephemeral_call ".trim().into()),
                kind: Some("once".into()),
                delay_minutes: Some(10),
                timing: Some("exact".into()),
                missed_policy: Some("grace".into()),
                grace_mins: Some(15),
                body: Some("10分钟后提醒我拨通电话".into()),
                ..Default::default()
            },
        )
        .await?;
    let once_target = once["next_planned_at_ms"].as_i64().unwrap();
    assert_eq!(
        store.enqueue_due_scheduled_jobs(
            "Asia/Shanghai",
            &empty_static,
            once_target + 45 * 60_000
        )?,
        0
    );
    let expired_job = store.get_scheduled_job("ephemeral_call")?.unwrap();
    assert_eq!(expired_job.status, "completed");
    let expired_occs = store.list_job_occurrences("ephemeral_call", 5)?;
    assert_eq!(expired_occs.len(), 1);
    assert_eq!(expired_occs[0].status, "expired");

    Ok(())
}

// ============================================================================
// 3. Interactive Subagents (`agy` ACP Multi-Turn + `session/request_permission` + `close`)
// ============================================================================

#[tokio::test]
async fn v04_interactive_subagent_agy_acp_multiturn_permission_and_close() -> Result<()> {
    let tmp = TempDir::new()?;
    let repo = tmp.path().join("project_acp");
    fs::create_dir_all(&repo)?;
    for args in [
        vec!["init", "-q"],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "init",
        ],
    ] {
        assert!(Command::new("git").args(args).current_dir(&repo).status()?.success());
    }

    let agy_bin = tmp.path().join("fixture-interactive-agy");
    fs::write(
        &agy_bin,
        r#"#!/bin/bash
set -eu
test "$*" = 'acp --sandbox'
IFS= read -r msg
[[ "$msg" == *'"method":"initialize"'* ]]
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'

IFS= read -r msg
[[ "$msg" == *'"method":"session/new"'* ]]
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_v04_live"}}'

# Turn 1: Receive prompt -> request permission -> wait for user approval -> write file -> finish turn 1
IFS= read -r msg
[[ "$msg" == *'"method":"session/prompt"'* && "$msg" == *'"sessionId":"sess_v04_live"'* ]]
printf '%s\n' '{"jsonrpc":"2.0","id":"perm_1","method":"session/request_permission","params":{"sessionId":"sess_v04_live","tool":"write_file","path":"feature.txt","options":[{"kind":"allow_once","optionId":"allow_write"},{"kind":"reject_once","optionId":"deny_write"}]}}'

IFS= read -r perm_reply
[[ "$perm_reply" == *'"id":"perm_1"'* && "$perm_reply" == *'"optionId":"allow_write"'* ]]
echo "turn1_ok" > feature.txt
printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_v04_live","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"第1轮已写入 feature.txt，等待下一步指令"}}}}'
printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'

# Turn 2: Same process & same sessionId! Verify feature.txt from Turn 1 exists, append turn2, and return!
IFS= read -r msg2
[[ "$msg2" == *'"method":"session/prompt"'* && "$msg2" == *'"sessionId":"sess_v04_live"'* && "$msg2" == *'追加第二轮内容'* ]]
test "$(cat feature.txt)" = "turn1_ok"
echo "turn2_ok" >> feature.txt
printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_v04_live","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"第2轮已追加完成（共2行）"}}}}'
printf '%s\n' '{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}'

# Wait for clean stdin EOF on close
while IFS= read -r _extra; do :; done
"#,
    )?;
    fs::set_permissions(&agy_bin, fs::Permissions::from_mode(0o700))?;

    let mut cfg = base_v04_config(&tmp, "http://127.0.0.1:9");
    cfg.models.acp_coder.backend = AcpCoderBackend::Agy;
    cfg.models.acp_coder.sandbox_mode = "workspace-write".into();
    cfg.models.acp_coder.agy_bin = agy_bin.to_string_lossy().into_owned();
    cfg.models.acp_coder.allow_outside_workspace = true;

    let store = Store::open(&cfg.db_path)?;
    let (tx, mut rx) = MainMailbox::channel(16);
    let runtime = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        InboxClient::new(&cfg.hub),
        CalClient::new(&cfg.cal)?,
        ModelRegistry::new(cfg.clone()),
        tx,
    );

    let dispatch_tool = DispatchSubagentTool {
        runtime: Arc::clone(&runtime),
        origin_chat_id: Some("telegram:10001".into()),
    };
    let manage_tool = ManageSubagentsTool {
        runtime: Arc::clone(&runtime),
    };
    let mut ctx = ToolContext::new();

    // 1) Dispatch interactive ACP coder -> pauses on `session/request_permission`!
    let launched = dispatch_tool
        .call(
            &mut ctx,
            DispatchSubagentArgs {
                backend: None,
                role: "acp_coder".into(),
                title: "交互式实现 feature.txt".into(),
                spec: "先创建 feature.txt".into(),
                tags: Vec::new(),
                repo_path: Some(repo.to_string_lossy().into_owned()),
                interactive: true,
                wait_ms: Some(5_000),
            },
        )
        .await?;
    let task_id = launched["task_id"].as_str().unwrap().to_owned();
    assert_eq!(launched["interactive"], true);
    assert_eq!(launched["session"]["state"], "waiting_permission");
    assert_eq!(
        launched["session"]["acp_session_id"],
        "sess_v04_live"
    );
    assert!(launched["session"]["pending_permission"].is_object());

    // Edge case: `send_input` while `waiting_permission` must fail cleanly without breaking the session
    assert!(
        manage_tool
            .call(
                &mut ctx,
                ManageSubagentsArgs {
                    action: "send_input".into(),
                    task_id: Some(task_id.clone()),
                    input: Some("抢跑输入".into()),
                    option_id: None,
                    approve: None,
                    wait_ms: Some(1_000),
                },
            )
            .await
            .is_err()
    );

    // 2) Approve permission -> Turn 1 completes and pauses in `waiting_input`!
    let after_perm = manage_tool
        .call(
            &mut ctx,
            ManageSubagentsArgs {
                action: "respond_permission".into(),
                task_id: Some(task_id.clone()),
                input: None,
                option_id: None,
                approve: Some(true),
                wait_ms: Some(5_000),
            },
        )
        .await?;
    assert_eq!(after_perm["session"]["state"], "waiting_input");
    assert_eq!(after_perm["session"]["turns_completed"], 1);
    assert!(
        after_perm["session"]["latest_reply"]
            .as_str()
            .unwrap()
            .contains("第1轮已写入 feature.txt")
    );

    // Edge case: empty `input` rejected cleanly
    assert!(
        manage_tool
            .call(
                &mut ctx,
                ManageSubagentsArgs {
                    action: "send_input".into(),
                    task_id: Some(task_id.clone()),
                    input: Some("   ".into()),
                    option_id: None,
                    approve: None,
                    wait_ms: Some(1_000),
                },
            )
            .await
            .is_err()
    );

    // 3) Send Turn 2 prompt on the SAME live ACP session & managed worktree!
    let after_turn2 = manage_tool
        .call(
            &mut ctx,
            ManageSubagentsArgs {
                action: "send_input".into(),
                task_id: Some(task_id.clone()),
                input: Some("请继续追加第二轮内容".into()),
                option_id: None,
                approve: None,
                wait_ms: Some(5_000),
            },
        )
        .await?;
    assert_eq!(after_turn2["session"]["state"], "waiting_input");
    assert_eq!(after_turn2["session"]["turns_completed"], 2);
    assert!(
        after_turn2["session"]["latest_reply"]
            .as_str()
            .unwrap()
            .contains("第2轮已追加完成")
    );
    let worktree_dir = PathBuf::from(after_turn2["session"]["workspace"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(worktree_dir.join("feature.txt"))?,
        "turn1_ok\nturn2_ok\n"
    );

    // 4) Inspect shows full 2-turn interactive session transcript; `close` marks task completed cleanly!
    let inspected = manage_tool
        .call(
            &mut ctx,
            ManageSubagentsArgs {
                action: "inspect".into(),
                task_id: Some(task_id.clone()),
                input: None,
                option_id: None,
                approve: None,
                wait_ms: None,
            },
        )
        .await?;
    assert_eq!(
        inspected["interactive_session"]["transcript"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let closed = manage_tool
        .call(
            &mut ctx,
            ManageSubagentsArgs {
                action: "close".into(),
                task_id: Some(task_id.clone()),
                input: None,
                option_id: None,
                approve: None,
                wait_ms: Some(5_000),
            },
        )
        .await?;
    assert_eq!(closed["closed"], true);
    assert_eq!(
        store.get_subagent_task(&task_id)?.unwrap().status,
        "completed"
    );
    assert!(
        rx.try_recv().is_err(),
        "foreground close must complete silently without duplicate mailbox alert"
    );

    Ok(())
}

// ============================================================================
// 4. Interactive Terminal PTY (`openpty` + Sandbox + State Persistence + Prompt +
//    Resize `TIOCSWINSZ` + `ctrl-c` + Cross-Chat Scope Isolation + Session Cap)
// ============================================================================

#[tokio::test]
async fn v04_interactive_pty_tool_repl_state_signals_resize_isolation_and_doctor() -> Result<()> {
    // Enabled out-of-the-box by default so online upgrades immediately gain `pty` without manual config
    let default_cfg = AgentConfig::default();
    assert!(default_cfg.workspace.pty_enabled);

    let tmp = TempDir::new()?;
    let mut cfg = base_v04_config(&tmp, "http://127.0.0.1:9");
    cfg.workspace.max_pty_sessions = 2;
    let ws_root = cfg.workspace.allowed_roots[0].clone();
    fs::create_dir_all(ws_root.join("sub_dir"))?;

    let fg_policy = Arc::new(WorkspacePolicy::foreground(&cfg, MainMode::WorkspaceWrite));
    // Probe real OS sandboxed PTY (`doctor` probe)
    probe_pty_sandbox(&fg_policy, &ws_root).await?;

    let manager = Arc::new(PtyManager::new(2, Duration::from_secs(120)));

    // Security check: foreground PtyTool MUST fail closed when invoked without an authenticated `ReviewCall`!
    let unreviewed_fg_pty = PtyTool {
        manager: Arc::clone(&manager),
        policy: Arc::clone(&fg_policy),
        store: None,
        session_scope: "telegram:chat_A".into(),
    };
    let mut raw_ctx = ToolContext::new();
    let unrev_err = unreviewed_fg_pty
        .call(
            &mut raw_ctx,
            PtyToolArgs {
                action: "spawn".into(),
                session_id: None,
                command: Some("echo nope".into()),
                cwd: None,
                input: None,
                key: None,
                rows: None,
                cols: None,
                wait_ms: Some(300),
                full_tail: false,
            },
        )
        .await
        .unwrap_err();
    assert!(
        unrev_err.0.contains("需要已认证前台回合的命令审批上下文"),
        "foreground PtyTool without ReviewCall must fail closed, got: {unrev_err}"
    );

    let policy = Arc::new(WorkspacePolicy::background(&cfg));

    let pty_chat_a = PtyTool {
        manager: Arc::clone(&manager),
        policy: Arc::clone(&policy),
        store: None,
        session_scope: "telegram:chat_A".into(),
    };
    let pty_chat_b = PtyTool {
        manager: Arc::clone(&manager),
        policy: Arc::clone(&policy),
        store: None,
        session_scope: "telegram:chat_B".into(),
    };
    let mut ctx = ToolContext::new();

    // Out-of-workspace cwd rejected under WorkspaceWrite
    let outside_tmp = TempDir::new()?;
    assert!(
        pty_chat_a
            .call(
                &mut ctx,
                PtyToolArgs {
                    action: "spawn".into(),
                    session_id: None,
                    command: Some("pwd".into()),
                    cwd: Some(outside_tmp.path().to_string_lossy().into_owned()),
                    input: None,
                    key: None,
                    rows: None,
                    cols: None,
                    wait_ms: Some(500),
                    full_tail: false,
                },
            )
            .await
            .is_err()
    );

    // 1) Spawn persistent interactive shell: verify `isatty(0) && isatty(1)`, env scrubbing, multi-step state, resize, and ctrl-c!
    let spawned = pty_chat_a
        .call(
            &mut ctx,
            PtyToolArgs {
                action: "spawn".into(),
                session_id: None,
                command: None,
                cwd: None,
                input: None,
                key: None,
                rows: Some(24),
                cols: Some(80),
                wait_ms: Some(600),
                full_tail: false,
            },
        )
        .await?;
    let sid = spawned["session_id"].as_str().unwrap().to_owned();
    assert_eq!(spawned["running"], true);

    let tty_check = pty_chat_a
        .call(
            &mut ctx,
            PtyToolArgs {
                action: "write".into(),
                session_id: Some(sid.clone()),
                command: None,
                cwd: None,
                input: Some(
                    "if [ -t 0 ] && [ -t 1 ]; then echo TTY_YES:$TERM; else echo TTY_NO; fi; export V04_STATE=kept_across_turns; cd sub_dir\n"
                        .into(),
                ),
                key: None,
                rows: None,
                cols: None,
                wait_ms: Some(1_200),
                full_tail: false,
            },
        )
        .await?;
    assert!(
        tty_check["output"]
            .as_str()
            .unwrap()
            .contains("TTY_YES:xterm-256color"),
        "expected controlling TTY output, got: {}",
        tty_check["output"]
    );

    // Next turn in SAME PTY preserves exported variable and `cd sub_dir`!
    let state_check = pty_chat_a
        .call(
            &mut ctx,
            PtyToolArgs {
                action: "write".into(),
                session_id: Some(sid.clone()),
                command: None,
                cwd: None,
                input: Some("printf 'STATE=%s/%s\\n' \"$V04_STATE\" \"$(basename \"$PWD\")\"\n".into()),
                key: None,
                rows: None,
                cols: None,
                wait_ms: Some(1_200),
                full_tail: false,
            },
        )
        .await?;
    assert!(
        state_check["output"]
            .as_str()
            .unwrap()
            .contains("STATE=kept_across_turns/sub_dir"),
        "expected persisted shell state, got: {}",
        state_check["output"]
    );

    // Resize terminal to 42x132 and verify kernel `TIOCSWINSZ` via `stty size`
    pty_chat_a
        .call(
            &mut ctx,
            PtyToolArgs {
                action: "resize".into(),
                session_id: Some(sid.clone()),
                command: None,
                cwd: None,
                input: None,
                key: None,
                rows: Some(42),
                cols: Some(132),
                wait_ms: None,
                full_tail: false,
            },
        )
        .await?;
    let size_out = pty_chat_a
        .call(
            &mut ctx,
            PtyToolArgs {
                action: "write".into(),
                session_id: Some(sid.clone()),
                command: None,
                cwd: None,
                input: Some("stty size\n".into()),
                key: None,
                rows: None,
                cols: None,
                wait_ms: Some(1_200),
                full_tail: false,
            },
        )
        .await?;
    assert!(
        size_out["output"].as_str().unwrap().contains("42 132"),
        "expected stty size `42 132`, got: {}",
        size_out["output"]
    );

    // Cross-chat isolation: `chat_B` MUST NOT be able to read, write, or kill `chat_A`'s PTY!
    for forbidden_action in ["read", "write", "kill"] {
        assert!(
            pty_chat_b
                .call(
                    &mut ctx,
                    PtyToolArgs {
                        action: forbidden_action.into(),
                        session_id: Some(sid.clone()),
                        command: None,
                        cwd: None,
                        input: Some("echo hi\n".into()),
                        key: None,
                        rows: None,
                        cols: None,
                        wait_ms: Some(200),
                        full_tail: false,
                    },
                )
                .await
                .is_err(),
            "chat_B must not access chat_A's PTY via `{forbidden_action}`"
        );
    }

    // 2) Spawn 2nd interactive prompt session (`read -p` without trailing newline)
    let prompt_sess = pty_chat_a
        .call(
            &mut ctx,
            PtyToolArgs {
                action: "spawn".into(),
                session_id: None,
                command: Some(
                    "printf 'PIN_PROMPT> '; IFS= read -r pin; printf 'PIN_OK<%s>\\n' \"$pin\""
                        .into(),
                ),
                cwd: None,
                input: None,
                key: None,
                rows: None,
                cols: None,
                wait_ms: Some(1_200),
                full_tail: false,
            },
        )
        .await?;
    let sid2 = prompt_sess["session_id"].as_str().unwrap().to_owned();
    assert!(
        prompt_sess["output"]
            .as_str()
            .unwrap()
            .contains("PIN_PROMPT>"),
        "interactive prompt without newline must stream immediately: {}",
        prompt_sess["output"]
    );

    // Max concurrent PTY sessions cap (`max_pty_sessions = 2`) blocks a 3rd concurrent session!
    assert!(
        pty_chat_a
            .call(
                &mut ctx,
                PtyToolArgs {
                    action: "spawn".into(),
                    session_id: None,
                    command: Some("sleep 30".into()),
                    cwd: None,
                    input: None,
                    key: None,
                    rows: None,
                    cols: None,
                    wait_ms: Some(300),
                    full_tail: false,
                },
            )
            .await
            .is_err(),
        "3rd concurrent PTY must be rejected when max_pty_sessions == 2"
    );

    // Answer the interactive prompt using `input` + `key = "enter"` -> process completes cleanly!
    let pin_done = pty_chat_a
        .call(
            &mut ctx,
            PtyToolArgs {
                action: "write".into(),
                session_id: Some(sid2.clone()),
                command: None,
                cwd: None,
                input: Some("8426".into()),
                key: Some("enter".into()),
                rows: None,
                cols: None,
                wait_ms: Some(1_500),
                full_tail: false,
            },
        )
        .await?;
    assert!(
        pin_done["output"]
            .as_str()
            .unwrap()
            .contains("PIN_OK<8426>"),
        "expected PIN_OK<8426>, got: {}",
        pin_done["output"]
    );

    // Send Ctrl-C to interrupt a foreground `sleep 30` in `sid`, then kill `sid`
    pty_chat_a
        .call(
            &mut ctx,
            PtyToolArgs {
                action: "write".into(),
                session_id: Some(sid.clone()),
                command: None,
                cwd: None,
                input: Some("sleep 30\n".into()),
                key: None,
                rows: None,
                cols: None,
                wait_ms: Some(400),
                full_tail: false,
            },
        )
        .await?;
    pty_chat_a
        .call(
            &mut ctx,
            PtyToolArgs {
                action: "write".into(),
                session_id: Some(sid.clone()),
                command: None,
                cwd: None,
                input: None,
                key: Some("ctrl-c".into()),
                rows: None,
                cols: None,
                wait_ms: Some(500),
                full_tail: false,
            },
        )
        .await?;
    let after_ctrl_c = pty_chat_a
        .call(
            &mut ctx,
            PtyToolArgs {
                action: "write".into(),
                session_id: Some(sid.clone()),
                command: None,
                cwd: None,
                input: Some("echo ALIVE_AFTER_SIGINT\n".into()),
                key: None,
                rows: None,
                cols: None,
                wait_ms: Some(1_000),
                full_tail: false,
            },
        )
        .await?;
    assert!(
        after_ctrl_c["output"]
            .as_str()
            .unwrap()
            .contains("ALIVE_AFTER_SIGINT")
    );

    let killed = pty_chat_a
        .call(
            &mut ctx,
            PtyToolArgs {
                action: "kill".into(),
                session_id: Some(sid),
                command: None,
                cwd: None,
                input: None,
                key: None,
                rows: None,
                cols: None,
                wait_ms: None,
                full_tail: false,
            },
        )
        .await?;
    assert_eq!(killed["killed"], true);

    Ok(())
}

// ============================================================================
// 5. Telegram Markdown -> HTML Wire Conversion, >4096-Char Tag-Balanced Split,
//    Entity Rejection Plain-Text Fallback, & Non-Telegram Raw Markdown Isolation
// ============================================================================

#[derive(Default)]
struct RecordingOneBotChannel {
    texts: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl Channel for RecordingOneBotChannel {
    fn name(&self) -> &'static str {
        "onebot"
    }
    fn is_enabled(&self) -> bool {
        true
    }
    fn capabilities(&self) -> ChannelCapabilities {
        ChannelCapabilities::default()
    }
    fn default_chat_id(&self) -> Option<String> {
        Some("999".into())
    }
    fn is_user_authorized(&self, user_id: &str) -> Result<bool> {
        Ok(user_id == "999")
    }
    async fn keep_typing(&self, _chat_id: &str) -> Infallible {
        std::future::pending().await
    }
    async fn send_text(&self, chat_id: &str, text: &str) -> Result<String> {
        let mut guard = self.texts.lock().unwrap();
        guard.push((chat_id.to_owned(), text.to_owned()));
        Ok(format!("ob_{}", guard.len()))
    }
    async fn send_card(&self, _chat_id: &str, _card: &OutboundCard) -> Result<String> {
        Ok("ob_card".into())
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
async fn v04_telegram_markdown_to_html_wire_conversion_long_split_fallback_and_channel_isolation()
-> Result<()> {
    let tmp = TempDir::new()?;
    let tg_requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let reject_next_html_entities = Arc::new(AtomicBool::new(false));
    let model_reply = Arc::new(Mutex::new(String::new()));

    let tg_ref = Arc::clone(&tg_requests);
    let rej_ref = Arc::clone(&reject_next_html_entities);
    let reply_ref = Arc::clone(&model_reply);

    let app = Router::new()
        .route(
            "/bottg_secret_tok/sendMessage",
            post(move |Json(body): Json<Value>| {
                let tg = Arc::clone(&tg_ref);
                let rej = Arc::clone(&rej_ref);
                async move {
                    tg.lock().unwrap().push(body.clone());
                    if body.get("parse_mode").and_then(Value::as_str) == Some("HTML")
                        && rej.swap(false, Ordering::SeqCst)
                    {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "ok": false,
                                "error_code": 400,
                                "description": "Bad Request: can't parse entities: simulated Telegram parser rejection"
                            })),
                        )
                            .into_response();
                    }
                    let mid = tg.lock().unwrap().len();
                    Json(json!({
                        "ok": true,
                        "result": { "message_id": mid }
                    }))
                    .into_response()
                }
            }),
        )
        .route(
            "/v1beta/models/{action}",
            post(move |Json(_body): Json<Value>| {
                let rep = Arc::clone(&reply_ref);
                async move {
                    let text = rep.lock().unwrap().clone();
                    Json(json!({
                        "candidates": [{
                            "content": { "role": "model", "parts": [{ "text": text }] },
                            "finishReason": "STOP"
                        }]
                    }))
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mock_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let cfg = base_v04_config(&tmp, &mock_url);
    let store = Store::open(&cfg.db_path)?;
    let tg_channel = Arc::new(TelegramChannel::new(
        cfg.channels.telegram.clone(),
        store.clone(),
    ));
    let ob_channel = Arc::new(RecordingOneBotChannel::default());
    let mut registry = ChannelRegistry::new(tg_channel.clone());
    registry.register(ob_channel.clone());

    let (tx, _rx) = MainMailbox::channel(32);
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let models = ModelRegistry::new(cfg.clone());
    let subagents = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        tx,
    );
    let cards = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
    let main = MainAgent::with_channels(
        cfg.clone(),
        store.clone(),
        inbox,
        cal,
        models,
        subagents,
        registry,
        cards,
    );

    // 1) Rich Markdown reply -> Telegram receives `parse_mode: "HTML"`, OneBot receives raw Markdown,
    //    and SQLite `chat_messages` stores raw Markdown!
    let rich_md = "\
## 部署摘要

已完成**核心升级**，涉及 `mcp__github__create_issue` 与 snake_case_var：
- [x] 支持 *斜体*、~~废弃项~~ 与 ||剧透细节||
- 详情见 [文档](https://example.com/doc?a=1&b=2) 与恶意 [点击](javascript:alert(1))
- 原始标签转义：<script>alert(1)</script>

> 引用说明：保持幂等

```rust
fn check<T>(v: &Vec<T>) -> bool { !v.is_empty() && v.len() > 0 }
```";
    *model_reply.lock().unwrap() = rich_md.to_string();

    main.handle_event(MainEvent::UserChat {
        channel: "telegram".into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        text: "汇报部署".into(),
        inbound_update_id: None,
    })
    .await?;

    {
        let sent = tg_requests.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["parse_mode"], "HTML");
        let html = sent[0]["text"].as_str().unwrap();
        assert!(html.contains("<b>部署摘要</b>"));
        assert!(html.contains("已完成<b>核心升级</b>"));
        assert!(html.contains("<code>mcp__github__create_issue</code>"));
        assert!(html.contains("snake_case_var"));
        assert!(html.contains("☑ 支持 <i>斜体</i>、<s>废弃项</s> 与 <tg-spoiler>剧透细节</tg-spoiler>"));
        assert!(html.contains("<a href=\"https://example.com/doc?a=1&amp;b=2\">文档</a>"));
        assert!(!html.contains("javascript:alert"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("<blockquote>引用说明：保持幂等</blockquote>"));
        assert!(html.contains("<pre><code class=\"language-rust\">fn check&lt;T&gt;(v: &amp;Vec&lt;T&gt;) -&gt; bool"));
    }

    // Stored chat history in SQLite remains raw Markdown (no HTML pollution in LLM context!)
    let active_tg = store.current_active_session_key("telegram:10001")?;
    let tg_turns = store.load_recent_chat_turns(&active_tg, 4)?;
    assert_eq!(tg_turns.last().unwrap().1, rich_md);

    // Sibling OneBot channel receives raw Markdown untouched!
    main.handle_event(MainEvent::UserChat {
        channel: "onebot".into(),
        chat_id: "999".into(),
        user_id: "999".into(),
        text: "QQ 汇报部署".into(),
        inbound_update_id: None,
    })
    .await?;
    {
        let ob_sent = ob_channel.texts.lock().unwrap();
        assert_eq!(ob_sent.len(), 1);
        let ob_text = &ob_sent[0].1;
        assert!(ob_text.contains("## 部署摘要"));
        assert!(ob_text.contains("```rust"));
        assert!(!ob_text.contains("<b>部署摘要</b>"));
    }

    // 2) >4096-char Markdown with huge fenced code block splits into tag-balanced HTML chunks <= 4096 chars!
    tg_requests.lock().unwrap().clear();
    let mut huge_md = String::from("### 长代码日志\n\n```python\n");
    for i in 0..220 {
        huge_md.push_str(&format!(
            "def handler_{i:03}(x): return x < 100 and x > 0 # row_{i:03}_padding_text\n"
        ));
    }
    huge_md.push_str("```\n\n**尾部总结**完毕。");
    tg_channel.send_text("10001", &huge_md).await?;
    {
        let sent = tg_requests.lock().unwrap();
        assert!(sent.len() >= 3, "expected >= 3 chunks, got {}", sent.len());
        for (idx, req) in sent.iter().enumerate() {
            assert_eq!(req["parse_mode"], "HTML", "chunk {idx} missing HTML mode");
            let chunk = req["text"].as_str().unwrap();
            assert!(
                chunk.chars().count() <= 4096,
                "chunk {idx} exceeded 4096 chars: {}",
                chunk.chars().count()
            );
            assert_eq!(
                chunk.matches("<pre>").count(),
                chunk.matches("</pre>").count(),
                "unbalanced <pre> in chunk {idx}: {chunk}"
            );
            assert_eq!(
                chunk.matches("<code").count(),
                chunk.matches("</code>").count(),
                "unbalanced <code> in chunk {idx}: {chunk}"
            );
        }
        assert!(
            sent.last().unwrap()["text"]
                .as_str()
                .unwrap()
                .contains("<b>尾部总结</b>完毕。")
        );
    }

    // 3) Entity parse error fallback: Telegram rejects HTML -> channel retries plain text without `parse_mode`!
    tg_requests.lock().unwrap().clear();
    reject_next_html_entities.store(true, Ordering::SeqCst);
    tg_channel
        .send_text("10001", "降级测试 **加粗** 与 `<tag>`")
        .await?;
    {
        let sent = tg_requests.lock().unwrap();
        assert_eq!(sent.len(), 2, "expected 1 HTML attempt + 1 plain-text fallback");
        assert_eq!(sent[0]["parse_mode"], "HTML");
        assert!(sent[1].get("parse_mode").is_none());
        assert_eq!(sent[1]["text"], "降级测试 加粗 与 <tag>");
    }

    Ok(())
}

// ============================================================================
// 6. End-to-End MainAgent Foreground `pty` Tool with `ReviewCall` Approval/Denial
//    + `ConfigManager` PTY Keys + `doctor` PTY Pass Check
// ============================================================================

#[tokio::test]
async fn v04_main_agent_foreground_pty_review_approval_and_config_doctor() -> Result<()> {
    let tmp = TempDir::new()?;
    let review_allow = Arc::new(AtomicBool::new(true));
    let allow_ref = Arc::clone(&review_allow);

    let app = Router::new().route(
        "/v1beta/models/{action}",
        post(move |Json(body): Json<Value>| {
            let allow = Arc::clone(&allow_ref);
            async move {
                let sys = body["systemInstruction"]["parts"][0]["text"]
                    .as_str()
                    .unwrap_or("");
                let contents = body["contents"].to_string();

                if sys.contains("independently review ONE foreground process") {
                    let ok = allow.load(Ordering::SeqCst);
                    let verdict = json!({
                        "allow": ok,
                        "reason": if ok { "用户明确请求启动交互终端" } else { "未授权该危险终端输入" }
                    })
                    .to_string();
                    return Json(json!({
                        "candidates": [{
                            "content": { "role": "model", "parts": [{ "text": verdict }] },
                            "finishReason": "STOP"
                        }]
                    }));
                }

                let part = if contents.contains("用 pty 跑一下危险操作")
                    && !contents.contains("未授权该危险终端输入")
                {
                    json!({
                        "functionCall": {
                            "name": "pty",
                            "args": {
                                "action": "spawn",
                                "command": "rm -rf ./danger_tmp && echo SHOULD_NEVER_RUN",
                                "wait_ms": 500
                            }
                        }
                    })
                } else if contents.contains("未授权该危险终端输入") {
                    json!({ "text": "审批已拦截未授权终端操作。" })
                } else if contents.contains("用 pty 跑一下交互检查")
                    && !contents.contains("FG_PTY_REVIEWED_OK")
                {
                    json!({
                        "functionCall": {
                            "name": "pty",
                            "args": {
                                "action": "spawn",
                                "command": "echo FG_PTY_REVIEWED_OK",
                                "wait_ms": 1500
                            }
                        }
                    })
                } else if contents.contains("FG_PTY_REVIEWED_OK") {
                    json!({ "text": "PTY 执行成功：FG_PTY_REVIEWED_OK" })
                } else {
                    json!({ "text": "ok" })
                };

                Json(json!({
                    "candidates": [{
                        "content": { "role": "model", "parts": [part] },
                        "finishReason": "STOP"
                    }]
                }))
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mock_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let cfg = base_v04_config(&tmp, &mock_url);
    let store = Store::open(&cfg.db_path)?;
    let channel = Arc::new(ToggleableRecordingChannel::default());
    let (main, _sched, _disp, _tx, _rx) = build_runtime_stack(&cfg, store, channel.clone())?;

    // 1) Reviewer allows `pty(action="spawn")` -> executes inside sandboxed PTY and returns output!
    review_allow.store(true, Ordering::SeqCst);
    main.handle_event(MainEvent::UserChat {
        channel: "telegram".into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        text: "用 pty 跑一下交互检查".into(),
        inbound_update_id: None,
    })
    .await?;
    {
        let texts = channel.texts.lock().unwrap();
        assert_eq!(texts.len(), 1);
        assert!(texts[0].1.contains("FG_PTY_REVIEWED_OK"));
    }

    // 2) Reviewer denies `pty(action="spawn")` -> blocked before spawning process!
    channel.texts.lock().unwrap().clear();
    review_allow.store(false, Ordering::SeqCst);
    main.handle_event(MainEvent::UserChat {
        channel: "telegram".into(),
        chat_id: "10002".into(),
        user_id: "777".into(),
        text: "用 pty 跑一下危险操作".into(),
        inbound_update_id: None,
    })
    .await?;
    {
        let texts = channel.texts.lock().unwrap();
        assert_eq!(texts.len(), 1);
        assert!(texts[0].1.contains("审批已拦截"));
    }

    // 3) Real CLI `aumn-agent config get/set` & `aumn-agent doctor` verification for PTY!
    let toml_path = tmp.path().join("agent.toml");
    fs::write(&toml_path, toml::to_string(&cfg)?)?;
    let bin = env!("CARGO_BIN_EXE_aumn-agent");

    let get_out = Command::new(bin)
        .args(["--config"])
        .arg(&toml_path)
        .args(["config", "get", "workspace.pty_enabled"])
        .output()?;
    assert!(get_out.status.success());
    assert!(
        String::from_utf8_lossy(&get_out.stdout)
            .trim()
            .contains("true")
    );

    assert!(
        Command::new(bin)
            .args(["--config"])
            .arg(&toml_path)
            .args(["config", "set", "workspace.max_pty_sessions", "6"])
            .status()?
            .success()
    );
    assert!(
        Command::new(bin)
            .args(["--config"])
            .arg(&toml_path)
            .args(["config", "set", "workspace.pty_idle_timeout_secs", "900"])
            .status()?
            .success()
    );

    let reloaded = AgentConfig::load(Some(&toml_path))?;
    assert!(reloaded.workspace.pty_enabled);
    assert_eq!(reloaded.workspace.max_pty_sessions, 6);
    assert_eq!(reloaded.workspace.pty_idle_timeout_secs, 900);

    let doc_out = Command::new(bin)
        .args(["--config"])
        .arg(&toml_path)
        .arg("doctor")
        .output()?;
    let doc_stdout = String::from_utf8_lossy(&doc_out.stdout);
    assert!(
        doc_stdout.contains("[PASS] PTY（交互式终端）"),
        "expected doctor `[PASS] PTY（交互式终端）`, got:\n{doc_stdout}"
    );

    Ok(())
}

// ============================================================================
// 7. PTY Job-Controlled Foreground Child Teardown & Split Multi-Byte UTF-8 Safety
// ============================================================================

#[tokio::test]
async fn v04_pty_kill_reaps_job_controlled_foreground_child_and_preserves_split_utf8() -> Result<()>
{
    let tmp = TempDir::new()?;
    let cfg = base_v04_config(&tmp, "http://127.0.0.1:9");
    let ws_root = cfg.workspace.allowed_roots[0].clone();
    let policy = Arc::new(WorkspacePolicy::background(&cfg));
    let manager = Arc::new(PtyManager::new(4, Duration::from_secs(120)));
    let pty = PtyTool {
        manager: Arc::clone(&manager),
        policy,
        store: None,
        session_scope: "telegram:pty_reap".into(),
    };
    let mut ctx = ToolContext::new();

    // 1) Interactive `bash -i` enables job control and puts `sh -c ... sleep 60` in its OWN PGID.
    //    `pty(action="kill")` MUST kill both `bash -i` and the foreground child PGID cleanly!
    let spawned = pty
        .call(
            &mut ctx,
            PtyToolArgs {
                action: "spawn".into(),
                session_id: None,
                command: None,
                cwd: None,
                input: None,
                key: None,
                rows: None,
                cols: None,
                wait_ms: Some(500),
                full_tail: false,
            },
        )
        .await?;
    let sid = spawned["session_id"].as_str().unwrap().to_owned();
    // Bubblewrap gives the child a separate PID namespace. Use an inherited
    // pipe to observe the real child's lifetime without interpreting its PID.
    use std::io::{ErrorKind, Read};
    use std::os::unix::fs::OpenOptionsExt;
    let fifo = ws_root.join("fg_job.pipe");
    assert!(Command::new("mkfifo").arg(&fifo).status()?.success());
    let mut reader = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(fifo)?;
    pty.call(
        &mut ctx,
        PtyToolArgs {
            action: "write".into(),
            session_id: Some(sid.clone()),
            command: None,
            cwd: None,
            input: Some("sh -c 'printf R; exec sleep 60' > fg_job.pipe\n".into()),
            key: None,
            rows: None,
            cols: None,
            wait_ms: Some(600),
            full_tail: false,
        },
    )
    .await?;
    let mut byte = [0u8];
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match reader.read(&mut byte) {
                Ok(1) => break,
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => panic!("reading child readiness: {e}"),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("foreground child did not start");
    assert_eq!(byte[0], b'R');
    assert_eq!(
        reader.read(&mut byte).unwrap_err().kind(),
        ErrorKind::WouldBlock
    );

    pty.call(
        &mut ctx,
        PtyToolArgs {
            action: "kill".into(),
            session_id: Some(sid),
            command: None,
            cwd: None,
            input: None,
            key: None,
            rows: None,
            cols: None,
            wait_ms: None,
            full_tail: false,
        },
    )
    .await?;

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match reader.read(&mut byte) {
                Ok(0) => break,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                other => panic!("unexpected child pipe read: {other:?}"),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("foreground child still holds the pipe after pty kill");

    // 2) Split 3-byte UTF-8 CJK scalar (`"中"` = `\xe4\xb8\xad`) when `valid_up_to() == 0`!
    let utf8_sess = pty
        .call(
            &mut ctx,
            PtyToolArgs {
                action: "spawn".into(),
                session_id: None,
                command: Some("printf '\\344\\270'; sleep 0.35; printf '\\255\\n'".into()),
                cwd: None,
                input: None,
                key: None,
                rows: None,
                cols: None,
                wait_ms: Some(120),
                full_tail: false,
            },
        )
        .await?;
    let utf8_sid = utf8_sess["session_id"].as_str().unwrap().to_owned();
    let first_chunk = utf8_sess["output"].as_str().unwrap();
    assert!(
        !first_chunk.contains('\u{FFFD}'),
        "incomplete UTF-8 prefix must be held back without replacement char, got: {first_chunk:?}"
    );
    let second_read = pty
        .call(
            &mut ctx,
            PtyToolArgs {
                action: "read".into(),
                session_id: Some(utf8_sid),
                command: None,
                cwd: None,
                input: None,
                key: None,
                rows: None,
                cols: None,
                wait_ms: Some(1_000),
                full_tail: false,
            },
        )
        .await?;
    let combined = format!("{first_chunk}{}", second_read["output"].as_str().unwrap());
    assert!(!combined.contains('\u{FFFD}'), "corrupted UTF-8: {combined:?}");
    assert!(combined.contains('中'), "missing reconstructed CJK char: {combined:?}");

    Ok(())
}

// ============================================================================
// 8. Interactive Subagent `wait_ms` Timeout Wakeup Race, `option_id` Validation,
//    Protected Runtime Path Guard, & Failed Initial Dispatch Status
// ============================================================================

#[tokio::test]
async fn v04_interactive_subagent_timeout_pause_race_option_validation_and_protected_path_guard()
-> Result<()> {
    let tmp = TempDir::new()?;
    let repo = tmp.path().join("repo_race");
    fs::create_dir_all(&repo)?;
    for args in [
        vec!["init", "-q"],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "init",
        ],
    ] {
        assert!(Command::new("git").args(args).current_dir(&repo).status()?.success());
    }

    let mut cfg = base_v04_config(&tmp, "http://127.0.0.1:9");
    cfg.models.acp_coder.backend = AcpCoderBackend::Agy;
    cfg.models.acp_coder.allow_outside_workspace = true;
    let protected_db = cfg.db_path.to_string_lossy().into_owned();

    let agy_bin = tmp.path().join("fixture-race-agy");
    let agy_script = [
        "#!/bin/bash",
        "set -eu",
        "IFS= read -r _init",
        r#"printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'"#,
        "IFS= read -r _new",
        r#"printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_race"}}'"#,
        "IFS= read -r _prompt",
        "sleep 0.25",
        &format!(
            "printf '%s\\n' '{}'",
            json!({
                "jsonrpc": "2.0",
                "id": "perm_prot",
                "method": "session/request_permission",
                "params": {
                    "sessionId": "sess_race",
                    "tool": "read_file",
                    "path": protected_db,
                    "options": [
                        { "kind": "allow_once", "optionId": "allow_db" },
                        { "kind": "reject_once", "optionId": "deny_db" }
                    ]
                }
            })
        ),
        "IFS= read -r perm_reply",
        r#"[[ "$perm_reply" == *'"optionId":"deny_db"'* ]]"#,
        r#"printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_race","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"安全拒绝受保护路径访问"}}}}'"#,
        r#"printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'"#,
        "while IFS= read -r _extra; do :; done",
        "",
    ]
    .join("\n");
    fs::write(&agy_bin, agy_script)?;
    fs::set_permissions(&agy_bin, fs::Permissions::from_mode(0o700))?;
    cfg.models.acp_coder.agy_bin = agy_bin.to_string_lossy().into_owned();

    let store = Store::open(&cfg.db_path)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let runtime = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        InboxClient::new(&cfg.hub),
        CalClient::new(&cfg.cal)?,
        ModelRegistry::new(cfg.clone()),
        tx.clone(),
    );
    let dispatch_tool = DispatchSubagentTool {
        runtime: Arc::clone(&runtime),
        origin_chat_id: Some("telegram:10001".into()),
    };
    let manage_tool = ManageSubagentsTool {
        runtime: Arc::clone(&runtime),
    };
    let mut ctx = ToolContext::new();

    // 1) Short `wait_ms = 20` expires BEFORE `session/request_permission` arrives at 250ms ->
    //    foreground returns `running_turn`, and background pause MUST enqueue `sub_pause:<task_id>:1`!
    let launched = dispatch_tool
        .call(
            &mut ctx,
            DispatchSubagentArgs {
                backend: None,
                role: "acp_coder".into(),
                title: "后台权限唤醒竞态测试".into(),
                spec: "尝试读取文件".into(),
                tags: Vec::new(),
                repo_path: Some(repo.to_string_lossy().into_owned()),
                interactive: true,
                wait_ms: Some(20),
            },
        )
        .await?;
    let task_id = launched["task_id"].as_str().unwrap().to_owned();
    assert_eq!(launched["session"]["state"], "running_turn");

    let mut pause_ev = None;
    for _ in 0..60 {
        pause_ev = store.get_wakeup_event(&format!("sub_pause:{task_id}:1"))?;
        if pause_ev.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let cur_snap = runtime.interactive_snapshot(&task_id);
    assert!(
        pause_ev.is_some(),
        "background permission pause after wait_ms timeout MUST enqueue sub_pause wakeup (snap: {cur_snap:?})"
    );

    // 2) Unknown `option_id` must fail cleanly without leaving `waiting_permission`!
    let bad_opt = manage_tool
        .call(
            &mut ctx,
            ManageSubagentsArgs {
                action: "respond_permission".into(),
                task_id: Some(task_id.clone()),
                input: None,
                option_id: Some("nonexistent_option".into()),
                approve: None,
                wait_ms: Some(500),
            },
        )
        .await;
    assert!(bad_opt.is_err());

    // 3) Approving an ACP permission targeting protected `agent.db` MUST be rejected fail-closed!
    let blocked_approve = manage_tool
        .call(
            &mut ctx,
            ManageSubagentsArgs {
                action: "respond_permission".into(),
                task_id: Some(task_id.clone()),
                input: None,
                option_id: None,
                approve: Some(true),
                wait_ms: Some(500),
            },
        )
        .await;
    assert!(
        blocked_approve.is_err(),
        "approving ACP permission on protected agent.db must fail closed"
    );

    // Rejecting (`approve = false`) succeeds cleanly!
    let denied = manage_tool
        .call(
            &mut ctx,
            ManageSubagentsArgs {
                action: "respond_permission".into(),
                task_id: Some(task_id.clone()),
                input: None,
                option_id: None,
                approve: Some(false),
                wait_ms: Some(3_000),
            },
        )
        .await?;
    assert_eq!(denied["session"]["state"], "waiting_input");
    manage_tool
        .call(
            &mut ctx,
            ManageSubagentsArgs {
                action: "close".into(),
                task_id: Some(task_id),
                input: None,
                option_id: None,
                approve: None,
                wait_ms: Some(2_000),
            },
        )
        .await?;

    // 4) Missing binary during `wait_ms` reports `"status": "failed"` (not `"running"`)!
    let mut bad_cfg = cfg.clone();
    bad_cfg.models.acp_coder.agy_bin = tmp.path().join("no_such_agy").to_string_lossy().into_owned();
    let bad_runtime = SubagentRuntime::new(
        bad_cfg.clone(),
        store,
        InboxClient::new(&bad_cfg.hub),
        CalClient::new(&bad_cfg.cal)?,
        ModelRegistry::new(bad_cfg),
        tx,
    );
    let bad_dispatch = DispatchSubagentTool {
        runtime: bad_runtime,
        origin_chat_id: Some("telegram:10001".into()),
    };
    let failed_launch = bad_dispatch
        .call(
            &mut ctx,
            DispatchSubagentArgs {
                backend: None,
                role: "acp_coder".into(),
                title: "失效二进制".into(),
                spec: "test".into(),
                tags: Vec::new(),
                repo_path: Some(repo.to_string_lossy().into_owned()),
                interactive: true,
                wait_ms: Some(2_000),
            },
        )
        .await?;
    assert_eq!(failed_launch["status"], "failed");

    Ok(())
}

// ============================================================================
// 9. Scheduler High-Frequency Natural Cron, Mid-Window Daily Slot, `max_retries` Cap,
//    `cancel` Report Abort, Tracking `once` Interop, & Multi-Bubble Telegram DND
// ============================================================================

#[tokio::test]
async fn v04_schedule_high_freq_natural_prep_midwindow_daily_max_retries_cancel_abort_and_dnd_multibubble()
-> Result<()> {
    let tmp = TempDir::new()?;
    let tg_payloads = Arc::new(Mutex::new(Vec::<Value>::new()));
    let fail_worker = Arc::new(AtomicBool::new(false));
    let worker_attempts = Arc::new(AtomicUsize::new(0));

    let tg_ref = Arc::clone(&tg_payloads);
    let fw_ref = Arc::clone(&fail_worker);
    let wa_ref = Arc::clone(&worker_attempts);

    let app = Router::new()
        .route(
            "/bottg_secret_tok/sendMessage",
            post(move |Json(body): Json<Value>| {
                let tg = Arc::clone(&tg_ref);
                async move {
                    tg.lock().unwrap().push(body);
                    let mid = tg.lock().unwrap().len();
                    Json(json!({ "ok": true, "result": { "message_id": mid } }))
                }
            }),
        )
        .route(
            "/v1beta/models/{action}",
            post(move |Json(body): Json<Value>| {
                let fw = Arc::clone(&fw_ref);
                let wa = Arc::clone(&wa_ref);
                async move {
                    let sys = body["systemInstruction"]["parts"][0]["text"]
                        .as_str()
                        .unwrap_or("");
                    if sys.contains("MainAgent Delivery Selector") {
                        let out = json!({
                            "decision": "notify",
                            "reason": "分两条气泡安静投递",
                            "message": "第一条气泡 **重点**\n---\n第二条气泡 `详情`"
                        })
                        .to_string();
                        return Json(json!({
                            "candidates": [{
                                "content": { "role": "model", "parts": [{ "text": out }] },
                                "finishReason": "STOP"
                            }]
                        }))
                        .into_response();
                    }
                    if sys.contains("Scheduled Job Worker") {
                        wa.fetch_add(1, Ordering::SeqCst);
                        if fw.load(Ordering::SeqCst) {
                            return (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(json!({ "error": { "message": "simulated worker 503" } })),
                            )
                                .into_response();
                        }
                    }
                    Json(json!({
                        "candidates": [{
                            "content": { "role": "model", "parts": [{ "text": "候选简报内容" }] },
                            "finishReason": "STOP"
                        }]
                    }))
                    .into_response()
                }
            }),
        )
        .route("/v1/events", get(|| async { Json(json!({ "events": [] })) }));

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mock_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let cfg = base_v04_config(&tmp, &mock_url);
    let store = Store::open(&cfg.db_path)?;

    // A) High-frequency `*/2 * * * *` with `timing = "natural"` across `:28 -> :30` MUST NOT let `:30` steal `:28`!
    let base_10_26: i64 = "2026-12-11T02:26:00Z"
        .parse::<jiff::Timestamp>()?
        .as_millisecond();
    let slot_28 = aumn_agent::store::schedule::compute_slot_for_params(
        "fast_cron",
        1,
        "cron",
        "*/2 * * * *",
        "natural",
        0,
        5,
        "Asia/Shanghai",
        base_10_26,
        base_10_26 - 600_000,
    )?
    .unwrap();
    assert_eq!(slot_28.planned_at_ms, base_10_26 + 2 * 60_000);
    let slot_30 = aumn_agent::store::schedule::compute_slot_for_params(
        "fast_cron",
        1,
        "cron",
        "*/2 * * * *",
        "natural",
        0,
        5,
        "Asia/Shanghai",
        slot_28.planned_at_ms,
        base_10_26 - 600_000,
    )?
    .unwrap();
    assert_eq!(slot_30.planned_at_ms, base_10_26 + 4 * 60_000);
    assert!(
        slot_30.worker_dispatch_at_ms > slot_28.planned_at_ms,
        ":30 occurrence worker_dispatch_at_ms ({}) must not precede :28 planned_at_ms ({})",
        slot_30.worker_dispatch_at_ms,
        slot_28.planned_at_ms
    );

    // B) Mid-window `daily` `"00:05-23:55"` evaluated at `00:06` local time picks TODAY if deterministic slot > `00:06`!
    let day_00_06: i64 = "2026-12-11T00:06:00Z"
        .parse::<jiff::Timestamp>()?
        .as_millisecond();
    let day_end: i64 = "2026-12-11T23:59:59Z"
        .parse::<jiff::Timestamp>()?
        .as_millisecond();
    let mut picked_today = false;
    for idx in 0..16 {
        let s = aumn_agent::store::schedule::compute_slot_for_params(
            &format!("midwin_{idx}"),
            1,
            "daily",
            "00:05-23:55",
            "window",
            0,
            0,
            "UTC",
            day_00_06,
            day_00_06,
        )?
        .unwrap();
        if s.planned_at_ms <= day_end {
            picked_today = true;
            break;
        }
    }
    assert!(
        picked_today,
        "daily window created after window start must schedule today whenever today's deterministic slot is still in the future"
    );

    let tg_channel = Arc::new(TelegramChannel::new(
        cfg.channels.telegram.clone(),
        store.clone(),
    ));
    let (_main, scheduler, dispatcher, _tx, _rx) =
        build_runtime_stack(&cfg, store.clone(), tg_channel)?;

    let tool = ScheduleTool {
        store: store.clone(),
        default_timezone: cfg.timezone.clone(),
        static_tasks: Vec::new(),
        origin_channel: Some("telegram".into()),
        origin_chat_id: Some("10001".into()),
        workspace_root: Some(cfg.workspace.allowed_roots[0].clone()),
    };
    let mut ctx = ToolContext::new();

    // C) `max_retries = 1` on a `once` job stops after 1 failed attempt (not 5!) and marks job `completed`!
    fail_worker.store(true, Ordering::SeqCst);
    let created_fail = tool
        .call(
            &mut ctx,
            ScheduleToolArgs {
                op: "create".into(),
                job_id: Some("once_max1".into()),
                kind: Some("once".into()),
                delay_minutes: Some(5),
                timing: Some("exact".into()),
                max_retries: Some(1),
                body: Some("fail once".into()),
                ..Default::default()
            },
        )
        .await?;
    let fail_at = created_fail["next_worker_at_ms"].as_i64().unwrap();
    assert_eq!(scheduler.enqueue_due_cron_at(fail_at)?, 1);
    while dispatcher
        .process_one_due_for_test(fail_at + 120_000, false)
        .await?
    {}
    assert_eq!(
        worker_attempts.load(Ordering::SeqCst),
        1,
        "job with max_retries=1 must stop after 1 attempt"
    );
    let fail_occ = &store.list_job_occurrences("once_max1", 5)?[0];
    assert_eq!(fail_occ.status, "failed");
    assert_eq!(
        store.get_scheduled_job("once_max1")?.unwrap().status,
        "completed"
    );
    fail_worker.store(false, Ordering::SeqCst);

    // D) Tracking interop: `once` job can bind to a tracked item AND `insert_scheduled_cron_task` refuses to overwrite it!
    let (item, _) = store.create_tracked_item(&aumn_agent::store::NewTrackedItem {
        item_id: "trk_once_interop".into(),
        title: "报名入口开放".into(),
        background: "今晚跟进".into(),
        initial_state: "等待开放".into(),
        initial_update_title: None,
        initial_description: None,
        effective_at_ms: None,
        cal_event_id: None,
        cal_todo_id: None,
        refs: Vec::new(),
        origin_channel: Some("telegram".into()),
        origin_chat_id: Some("10001".into()),
        source_kind: None,
        source_event_id: None,
        source_ref: None,
    })?;
    tool.call(
        &mut ctx,
        ScheduleToolArgs {
            op: "create".into(),
            job_id: Some("once_for_track".into()),
            kind: Some("once".into()),
            delay_minutes: Some(30),
            body: Some("核查报名入口".into()),
            ..Default::default()
        },
    )
    .await?;
    store.bind_existing_cron_task_to_tracked_item("once_for_track", &item.item_id, &[])?;
    assert_eq!(
        store
            .get_scheduled_job("once_for_track")?
            .unwrap()
            .tracked_item_id
            .as_deref(),
        Some(item.item_id.as_str())
    );
    assert!(
        store
            .insert_scheduled_cron_task(&aumn_agent::store::ScheduledCronTaskRecord {
                task_id: "once_for_track".into(),
                title: "collision".into(),
                cron_expr: "0 9 * * *".into(),
                timezone: "Asia/Shanghai".into(),
                prompt: "collide".into(),
                target_channel: None,
                target_chat_id: None,
                tracked_item_id: None,
                status: "active".into(),
                cancel_reason: None,
                created_at_ms: now_ms(),
                updated_at_ms: now_ms(),
            })
            .is_err(),
        "insert_scheduled_cron_task must reject collision with existing scheduled_jobs row"
    );

    // E) Multi-bubble (`---`) scheduled delivery honors Telegram `/dnd` (`disable_notification: true` on ALL bubbles)
    //    AND `cancel` aborts pending/deferred reports immediately!
    store.set_kv(
        "telegram.dnd_until:10001",
        &serde_json::to_string(&(now_ms() + 3_600_000))?,
    )?;
    let dnd_job = tool
        .call(
            &mut ctx,
            ScheduleToolArgs {
                op: "create".into(),
                job_id: Some("dnd_multibubble".into()),
                kind: Some("once".into()),
                delay_minutes: Some(10),
                timing: Some("exact".into()),
                body: Some("生成两条气泡简报".into()),
                ..Default::default()
            },
        )
        .await?;
    let dnd_at = dnd_job["next_worker_at_ms"].as_i64().unwrap();
    assert_eq!(scheduler.enqueue_due_cron_at(dnd_at)?, 1);
    while dispatcher.process_one_due_for_test(dnd_at, false).await? {}
    {
        let sent = tg_payloads.lock().unwrap();
        assert_eq!(sent.len(), 2, "expected 2 Telegram bubbles, got: {sent:?}");
        for (idx, bubble) in sent.iter().enumerate() {
            assert_eq!(bubble["parse_mode"], "HTML");
            assert_eq!(
                bubble["disable_notification"],
                true,
                "bubble {idx} bypassed Telegram DND: {bubble}"
            );
        }
    }
    {
        let active_sess = store.current_active_session_key("telegram:10001")?;
        let turns = store.load_recent_chat_turns(&active_sess, 10)?;
        assert_eq!(
            turns.last().map(|(r, t)| (r.as_str(), t.as_str())),
            Some(("assistant", "第一条气泡 **重点**\n\n第二条气泡 `详情`")),
            "multi-bubble scheduled report must decode cleanly in load_recent_chat_turns without surrounding quotes or \\n escapes"
        );
    }

    // Cancel aborts a pending_selection report + job_delivery wakeup immediately
    let cancel_job = tool
        .call(
            &mut ctx,
            ScheduleToolArgs {
                op: "create".into(),
                job_id: Some("cancel_pending_rep".into()),
                kind: Some("daily".into()),
                time: Some("08:00".into()),
                timing: Some("natural".into()),
                body: Some("待取消报告".into()),
                ..Default::default()
            },
        )
        .await?;
    let cw_at = cancel_job["next_worker_at_ms"].as_i64().unwrap();
    assert!(scheduler.enqueue_due_cron_at(cw_at)? >= 1);
    while dispatcher.process_one_due_for_test(cw_at, false).await? {} // worker commits report, delivery waits for jitter!
    assert_eq!(
        store.list_job_worker_reports(Some("cancel_pending_rep"), 5)?[0].delivery_status,
        "pending_selection"
    );
    tool.call(
        &mut ctx,
        ScheduleToolArgs {
            op: "cancel".into(),
            job_id: Some("cancel_pending_rep".into()),
            reason: Some("用户取消".into()),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(
        store.list_job_worker_reports(Some("cancel_pending_rep"), 5)?[0].delivery_status,
        "aborted"
    );

    Ok(())
}

// ============================================================================
// 10. Verification Regression Suite:
//     - Empty `workspace.allowed_roots` Markdown projection fallback via `MainAgent`
//     - Coexisting canonical + legacy fields (`ScheduleToolArgs`, `SchedulerConfig`, `ManageSubagentsArgs`)
//     - Foreground active `user_chat` avoidance for `job_delivery:` wakeups
//     - `ConfigWorkspace` & CLI `config set / get / unset` round-trip for PTY & `schedule_tool`
// ============================================================================

#[tokio::test]
async fn v04_main_agent_schedule_projection_writes_with_empty_allowed_roots() -> Result<()> {
    let tmp = TempDir::new()?;
    let call_step = Arc::new(AtomicUsize::new(0));
    let cs_ref = Arc::clone(&call_step);

    let app = Router::new()
        .route(
            "/v1beta/models/{action}",
            post(move |Json(_body): Json<Value>| {
                let cs = Arc::clone(&cs_ref);
                async move {
                    let step = cs.fetch_add(1, Ordering::SeqCst);
                    if step == 0 {
                        Json(json!({
                            "candidates": [{
                                "content": {
                                    "role": "model",
                                    "parts": [{
                                        "functionCall": {
                                            "name": "schedule",
                                            "args": {
                                                "op": "create",
                                                "job_id": "prod_default_ws_job",
                                                "title": "默认工作区投影测试",
                                                "kind": "daily",
                                                "time": "09:15",
                                                "body": "核查今日待办并汇总"
                                            }
                                        }
                                    }]
                                },
                                "finishReason": "STOP"
                            }]
                        }))
                    } else {
                        Json(json!({
                            "candidates": [{
                                "content": {
                                    "role": "model",
                                    "parts": [{ "text": "已为你创建定时任务 prod_default_ws_job。" }]
                                },
                                "finishReason": "STOP"
                            }]
                        }))
                    }
                }
            }),
        )
        .route("/v1/events", get(|| async { Json(json!({ "events": [] })) }));

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mock_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut cfg = base_v04_config(&tmp, &mock_url);
    let default_ws = cfg.models.acp_coder.default_workspace.clone();
    // Simulate default / production config where `workspace.allowed_roots` is empty (`[]`)!
    cfg.workspace.allowed_roots.clear();
    assert!(cfg.workspace.allowed_roots.is_empty());

    let store = Store::open(&cfg.db_path)?;
    let channel = Arc::new(ToggleableRecordingChannel::default());
    let (main, _scheduler, _dispatcher, _tx, _rx) =
        build_runtime_stack(&cfg, store.clone(), channel)?;

    let reply = main
        .converse_user_turn(
            "telegram:10001",
            Some("10001".into()),
            "帮我创建一个每天 09:15 的待办汇总定时任务",
        )
        .await?;
    assert!(reply.contains("prod_default_ws_job"));

    let proj_path = default_ws.join("schedules").join("prod_default_ws_job.md");
    assert!(
        proj_path.is_file(),
        "schedules/prod_default_ws_job.md must be projected into default_workspace even when workspace.allowed_roots is empty (expected at {})",
        proj_path.display()
    );
    let proj_content = fs::read_to_string(&proj_path)?;
    assert!(proj_content.contains("READ-ONLY PROJECTION"));
    assert!(proj_content.contains("默认工作区投影测试"));
    assert!(proj_content.contains("核查今日待办并汇总"));

    Ok(())
}

#[tokio::test]
async fn v04_coexisting_canonical_and_legacy_fields_deserialize_cleanly() -> Result<()> {
    let tmp = TempDir::new()?;
    let cfg = base_v04_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path)?;
    let tool = ScheduleTool {
        store: store.clone(),
        default_timezone: "Asia/Shanghai".into(),
        static_tasks: Vec::new(),
        origin_channel: Some("telegram".into()),
        origin_chat_id: Some("10001".into()),
        workspace_root: Some(cfg.workspace.allowed_roots[0].clone()),
    };
    let mut ctx = ToolContext::new();

    // 1) Legacy-only payload (`task_id`, `prompt`, `schedule_kind`, `timing_mode`) works
    let legacy_args: ScheduleToolArgs = serde_json::from_value(json!({
        "op": "create",
        "task_id": "coexist_daily",
        "title": "兼容性测试",
        "prompt": "初始旧字段指令",
        "schedule_kind": "daily",
        "time": "08:30",
        "timing_mode": "natural"
    }))?;
    let created = tool.call(&mut ctx, legacy_args).await?;
    assert_eq!(created["job"]["job_id"], "coexist_daily");
    assert_eq!(created["job"]["body"], "初始旧字段指令");
    assert_eq!(created["job"]["timing"], "natural");

    // 2) Copy the full `job` object returned by `get` (which has BOTH `job_id` + `task_id`,
    //    BOTH `body` + `prompt`, BOTH `kind` + `schedule_kind`, plus `schedule_expr` + `cron`),
    //    inject coexisting `timing` + `timing_mode`, update `body`, and deserialize + execute!
    let fetched = tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "get",
                "job_id": "coexist_daily",
                "task_id": "coexist_daily"
            }))?,
        )
        .await?;
    let mut roundtrip_obj = fetched["job"].as_object().unwrap().clone();
    assert!(roundtrip_obj.contains_key("job_id") && roundtrip_obj.contains_key("task_id"));
    assert!(roundtrip_obj.contains_key("body") && roundtrip_obj.contains_key("prompt"));
    assert!(roundtrip_obj.contains_key("kind") && roundtrip_obj.contains_key("schedule_kind"));
    roundtrip_obj.insert("op".into(), json!("update"));
    roundtrip_obj.insert("body".into(), json!("更新后的新指令 v2"));
    // Leave `"prompt": "初始旧字段指令"` in place! Canonical `"body"` must win without duplicate-field error!
    roundtrip_obj.insert("timing".into(), json!("exact"));
    roundtrip_obj.insert("timing_mode".into(), json!("natural"));

    let update_args: ScheduleToolArgs = serde_json::from_value(Value::Object(roundtrip_obj))?;
    let updated = tool.call(&mut ctx, update_args).await?;
    assert_eq!(updated["job"]["version"], 2);
    assert_eq!(updated["job"]["body"], "更新后的新指令 v2");
    assert_eq!(updated["job"]["kind"], "daily");
    assert_eq!(updated["job"]["schedule_expr"], "08:30");
    assert_eq!(updated["job"]["timing"], "exact");

    // 3) Coexisting `include_cancelled` + `include_inactive` on `list`
    let list_args: ScheduleToolArgs = serde_json::from_value(json!({
        "op": "list",
        "include_cancelled": true,
        "include_inactive": false
    }))?;
    assert!(list_args.include_cancelled);
    let legacy_list_args: ScheduleToolArgs = serde_json::from_value(json!({
        "op": "list",
        "include_inactive": true
    }))?;
    assert!(legacy_list_args.include_cancelled);

    // 4) `SchedulerConfig` / `AgentConfig` TOML with legacy `schedule_tool` AND coexisting `cron_tool` + `schedule_tool`
    let legacy_only_cfg: AgentConfig = toml::from_str(
        r#"
[scheduler]
enabled = true
schedule_tool = false
"#,
    )?;
    assert!(!legacy_only_cfg.scheduler.cron_tool);

    let coexisting_cfg: AgentConfig = toml::from_str(
        r#"
[scheduler]
enabled = true
cron_tool = false
schedule_tool = true
"#,
    )?;
    assert!(
        !coexisting_cfg.scheduler.cron_tool,
        "canonical `cron_tool` must win when both `cron_tool` and `schedule_tool` coexist in TOML"
    );

    // 5) `ManageSubagentsArgs` with coexisting `input` + `prompt`
    let sub_args: ManageSubagentsArgs = serde_json::from_value(json!({
        "action": "send_input",
        "task_id": "sub_1",
        "input": "新输入",
        "prompt": "旧输入"
    }))?;
    assert_eq!(sub_args.input.as_deref(), Some("新输入"));

    Ok(())
}

#[test]
fn v04_job_delivery_yields_to_active_foreground_user_chat_on_same_chat() -> Result<()> {
    let store = Store::open_in_memory()?;
    let base_now = now_ms();

    // Enqueue a due `job_delivery:` targeting `chat_A`, plus another targeting `chat_B`
    store.enqueue_wakeup_event(&aumn_agent::store::NewWakeupEvent {
        event_id: "job_delivery:occ:daily_en:100".into(),
        source_kind: "worker_handoff".into(),
        priority: aumn_agent::store::PRIORITY_WORKER_HANDOFF,
        channel: Some("telegram".into()),
        chat_id: Some("chat_A".into()),
        coalesce_key: None,
        respect_quiet: false,
        payload_json: json!({
            "occurrence_id": "occ:daily_en:100",
            "job_id": "daily_en"
        })
        .to_string(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(base_now),
    })?;
    store.enqueue_wakeup_event(&aumn_agent::store::NewWakeupEvent {
        event_id: "job_delivery:occ:other_chat:100".into(),
        source_kind: "worker_handoff".into(),
        priority: aumn_agent::store::PRIORITY_WORKER_HANDOFF,
        channel: Some("telegram".into()),
        chat_id: Some("chat_B".into()),
        coalesce_key: None,
        respect_quiet: false,
        payload_json: json!({
            "occurrence_id": "occ:other_chat:100",
            "job_id": "other_chat"
        })
        .to_string(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(base_now + 10),
    })?;

    // 1) Enqueue & claim a foreground `user_chat` on `chat_A` (now `status = 'processing'`)
    store.enqueue_wakeup_event(&aumn_agent::store::NewWakeupEvent {
        event_id: "user:telegram:501".into(),
        source_kind: "user_chat".into(),
        priority: aumn_agent::store::PRIORITY_USER_CHAT,
        channel: Some("telegram".into()),
        chat_id: Some("chat_A".into()),
        coalesce_key: None,
        respect_quiet: false,
        payload_json: json!({
            "channel": "telegram",
            "chat_id": "chat_A",
            "user_id": "777",
            "text": "我正在和你聊天"
        })
        .to_string(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(base_now),
    })?;
    let fg_claim = store
        .claim_next_wakeup_event(base_now + 20, false, 60_000)?
        .expect("foreground user_chat claimed first");
    assert_eq!(fg_claim.event_id, "user:telegram:501");

    // 2) While `user:telegram:501` is `processing` on `chat_A`:
    //    `job_delivery` for `chat_A` MUST yield, while `job_delivery` for unrelated `chat_B` CAN claim!
    let second_claim = store
        .claim_next_wakeup_event(base_now + 20, false, 60_000)?
        .expect("unrelated chat_B job_delivery should still be claimable");
    assert_eq!(second_claim.event_id, "job_delivery:occ:other_chat:100");
    store.complete_wakeup_event(
        &second_claim.event_id,
        second_claim.claim_token.as_deref().unwrap(),
    )?;

    assert!(
        store
            .claim_next_wakeup_event(base_now + 20, false, 60_000)?
            .is_none(),
        "job_delivery on chat_A MUST yield while foreground user_chat is processing on chat_A"
    );

    // Also test a `job_delivery` with `chat_id = None` (default chat fallback) yields while `user_chat` is active
    store.enqueue_wakeup_event(&aumn_agent::store::NewWakeupEvent {
        event_id: "job_delivery:occ:default_chat:100".into(),
        source_kind: "worker_handoff".into(),
        priority: aumn_agent::store::PRIORITY_WORKER_HANDOFF,
        channel: Some("telegram".into()),
        chat_id: None,
        coalesce_key: None,
        respect_quiet: false,
        payload_json: json!({
            "occurrence_id": "occ:default_chat:100",
            "job_id": "default_chat"
        })
        .to_string(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(base_now),
    })?;
    assert!(
        store
            .claim_next_wakeup_event(base_now + 20, false, 60_000)?
            .is_none(),
        "default-chat (NULL chat_id) job_delivery must also yield while foreground user_chat is active"
    );

    // Complete `user:telegram:501`, then simulate an in-flight claimed `inbound_updates` turn on `chat_A`!
    store.complete_wakeup_event(&fg_claim.event_id, fg_claim.claim_token.as_deref().unwrap())?;
    store.enqueue_inbound_update(&aumn_agent::store::InboundUpdateRecord {
        channel: "telegram".into(),
        update_id: 901,
        kind: "message".into(),
        chat_id: "chat_A".into(),
        user_id: "777".into(),
        callback_id: None,
        payload_text: "紧接着第二句".into(),
        status: "pending".into(),
        created_at_ms: base_now,
        updated_at_ms: base_now,
    })?;
    assert!(store.try_claim_inbound_update("telegram", 901)?);
    assert!(
        store
            .claim_next_wakeup_event(base_now + 30, false, 60_000)?
            .is_none(),
        "job_delivery on chat_A must yield while claimed inbound_updates turn is in-flight on chat_A"
    );

    // 3) Once foreground turn 901 finishes (`done`), both `job_delivery:` events become claimable!
    store.mark_inbound_update_status("telegram", 901, "done")?;
    let claimed_1 = store
        .claim_next_wakeup_event(base_now + 30, false, 60_000)?
        .expect("chat_A job_delivery claimable once foreground turn completes");
    let claimed_2 = store
        .claim_next_wakeup_event(base_now + 30, false, 60_000)?
        .expect("default_chat job_delivery claimable once foreground turn completes");
    let mut claimed_ids = vec![claimed_1.event_id, claimed_2.event_id];
    claimed_ids.sort();
    assert_eq!(
        claimed_ids,
        vec![
            "job_delivery:occ:daily_en:100".to_string(),
            "job_delivery:occ:default_chat:100".to_string()
        ]
    );

    Ok(())
}

#[test]
fn v04_config_workspace_and_cli_pty_set_get_unset_roundtrip() -> Result<()> {
    use aumn_agent::config::manager::{ConfigWorkspace, ValueSource};
    use std::collections::BTreeMap;

    let tmp = TempDir::new()?;
    let profile_dir = tmp.path().join("profile");
    fs::create_dir_all(&profile_dir)?;

    // 1) `ConfigWorkspace` in-process set -> save -> get -> unset -> save -> get round-trip
    let mut ws = ConfigWorkspace::open_profile_root_with_env(&profile_dir, BTreeMap::new())?;
    assert_eq!(
        ws.get_entry("workspace.pty_enabled", false)?.value,
        json!(true)
    );
    assert_eq!(
        ws.get_entry("workspace.pty_enabled", false)?.source,
        ValueSource::Default
    );
    assert_eq!(
        ws.get_entry("workspace.max_pty_sessions", false)?.value,
        json!(8)
    );
    assert_eq!(
        ws.get_entry("workspace.pty_idle_timeout_secs", false)?.value,
        json!(1800)
    );

    // Boundary validation: 0 sessions or 0 timeout must be rejected
    assert!(ws.set_key("workspace.max_pty_sessions", "0").is_err());
    assert!(ws.set_key("workspace.pty_idle_timeout_secs", "0").is_err());

    ws.set_key("workspace.pty_enabled", "false")?;
    ws.set_key("workspace.max_pty_sessions", "16")?;
    ws.set_key("workspace.pty_idle_timeout_secs", "600")?;
    ws.save()?;

    let mut ws2 = ConfigWorkspace::open_profile_root_with_env(&profile_dir, BTreeMap::new())?;
    for (key, expected) in [
        ("workspace.pty_enabled", json!(false)),
        ("workspace.max_pty_sessions", json!(16)),
        ("workspace.pty_idle_timeout_secs", json!(600)),
    ] {
        let entry = ws2.get_entry(key, false)?;
        assert_eq!(entry.value, expected, "mismatch after set+save for {key}");
        assert_eq!(entry.source, ValueSource::AgentToml);
    }

    for key in [
        "workspace.pty_enabled",
        "workspace.max_pty_sessions",
        "workspace.pty_idle_timeout_secs",
    ] {
        let out = ws2.unset_key(key)?;
        assert!(out.removed, "expected unset_key({key}) to remove entry");
        let second = ws2.unset_key(key)?;
        assert!(!second.removed, "second unset_key({key}) should be idempotent");
    }
    ws2.save()?;

    let ws3 = ConfigWorkspace::open_profile_root_with_env(&profile_dir, BTreeMap::new())?;
    for (key, default_val) in [
        ("workspace.pty_enabled", json!(true)),
        ("workspace.max_pty_sessions", json!(8)),
        ("workspace.pty_idle_timeout_secs", json!(1800)),
    ] {
        let entry = ws3.get_entry(key, false)?;
        assert_eq!(entry.value, default_val, "default not restored after unset for {key}");
        assert_eq!(entry.source, ValueSource::Default);
    }

    // 2) Real CLI `aumn-agent --config <path> config set / get / unset` round-trip (plus legacy `schedule_tool`)!
    let custom_toml = tmp.path().join("cli_roundtrip.toml");
    fs::write(
        &custom_toml,
        "[scheduler]\nschedule_tool = false\n",
    )?;
    let bin = env!("CARGO_BIN_EXE_aumn-agent");

    let run_cli = |args: &[&str]| -> Result<String> {
        let out = Command::new(bin)
            .arg("--config")
            .arg(&custom_toml)
            .args(args)
            .output()?;
        anyhow::ensure!(
            out.status.success(),
            "CLI {:?} failed: stdout={}, stderr={}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };

    assert_eq!(run_cli(&["config", "get", "scheduler.schedule_tool"])?, "false");
    run_cli(&["config", "unset", "scheduler.schedule_tool"])?;
    assert_eq!(run_cli(&["config", "get", "scheduler.cron_tool"])?, "true");

    for (key, custom_val, default_val) in [
        ("workspace.pty_enabled", "false", "true"),
        ("workspace.max_pty_sessions", "12", "8"),
        ("workspace.pty_idle_timeout_secs", "450", "1800"),
    ] {
        run_cli(&["config", "set", key, custom_val])?;
        assert_eq!(run_cli(&["config", "get", key])?, custom_val);
        run_cli(&["config", "unset", key])?;
        assert_eq!(run_cli(&["config", "get", key])?, default_val);
    }

    Ok(())
}

// ============================================================================
// 11. Adversarial Reviewer Regression Suite:
//     - High-frequency crons (`* * * * *`, `*/5 * * * *`) across 10h / 3d / 20d outages (> 512 slots)
//     - Standalone `recover_scheduled_occurrences_and_reports` resetting `processing` `job_worker:`
//     - Automatic background `schedules/<job_id>.md` refresh on slot advance & `once` expiry + uncreated default_workspace
//     - Partial `update` with `schedule_expr` (no `kind`), `daily` window `job_view` round-trip without `kind`,
//       `once -> daily` mirror sync, `TrackingToolArgs` coexisting `cursor` + `before_cursor`,
//       late tracking worker abort on paused/cancelled `once`/`daily` jobs, and tracked-item completion report abort
//     - Interactive ACP workspace-relative symlink & `prompts_dir` / `settings_path` permission guard
//     - Telegram empty tag-only bubble filtering (`<blockquote></blockquote>`, `<pre></pre>`)
// ============================================================================

#[tokio::test]
async fn v04_high_freq_cron_long_outage_fast_forward_projection_refresh_and_standalone_worker_recovery()
-> Result<()> {
    let tmp = TempDir::new()?;
    let mut cfg = base_v04_config(&tmp, "http://127.0.0.1:9");
    // Also verify uncreated `default_workspace` with `allowed_roots = []` still resolves projection root!
    let uncreated_ws = tmp.path().join("uncreated_default_ws");
    assert!(!uncreated_ws.exists());
    cfg.workspace.allowed_roots.clear();
    cfg.models.acp_coder.default_workspace = uncreated_ws.clone();

    let store = Store::open(&cfg.db_path)?;
    let channel = Arc::new(ToggleableRecordingChannel::default());
    let (_main, scheduler, _dispatcher, _tx, _rx) =
        build_runtime_stack(&cfg, store.clone(), channel)?;

    let proj_root = aumn_agent::tools::schedule::resolve_schedule_projection_root(&cfg, None)
        .expect("uncreated default_workspace must still resolve schedule projection root");
    let tool = ScheduleTool {
        store: store.clone(),
        default_timezone: "UTC".into(),
        static_tasks: Vec::new(),
        origin_channel: Some("telegram".into()),
        origin_chat_id: Some("10001".into()),
        workspace_root: Some(proj_root.clone()),
    };
    let mut ctx = ToolContext::new();

    // 1) `* * * * *` (`skip` + `exact`) across a 10-hour (600 min > 512) AND 20-day (28,800 min > 512) outage!
    let created_min = tool
        .call(
            &mut ctx,
            ScheduleToolArgs {
                op: "create".into(),
                job_id: Some("every_min_skip".into()),
                kind: Some("cron".into()),
                cron: Some("* * * * *".into()),
                timezone: Some("UTC".into()),
                timing: Some("exact".into()),
                missed_policy: Some("skip".into()),
                body: Some("every minute probe".into()),
                ..Default::default()
            },
        )
        .await?;
    let first_min = created_min["next_planned_at_ms"].as_i64().unwrap();
    let proj_file = uncreated_ws.join("schedules").join("every_min_skip.md");
    assert!(
        proj_file.is_file(),
        "ScheduleTool must create schedules/every_min_skip.md inside uncreated default_workspace"
    );
    let initial_proj = fs::read_to_string(&proj_file)?;

    // Outage 1: 10 hours later (600 slots > 512, < 14 days) at an exact minute boundary
    let after_10h = first_min + 600 * 60_000;
    assert_eq!(
        scheduler.enqueue_due_cron_at(after_10h)?,
        1,
        "* * * * * with missed_policy=skip must fire exact live minute after 10h (600-slot) outage"
    );
    let occ_10h = &store.list_job_occurrences("every_min_skip", 5)?[0];
    assert_eq!(occ_10h.planned_at_ms, after_10h);

    // Verify `Scheduler::enqueue_due_cron_at` automatically refreshed `schedules/every_min_skip.md`!
    let refreshed_proj = fs::read_to_string(&proj_file)?;
    assert_ne!(
        refreshed_proj, initial_proj,
        "schedules/every_min_skip.md must automatically refresh when Scheduler advances next_planned_at_ms"
    );

    // Outage 2: 20 days later (28,800 slots > 512, > 14 days) at an exact minute boundary
    let after_20d = after_10h + 20 * 86_400_000;
    assert_eq!(
        scheduler.enqueue_due_cron_at(after_20d)?,
        1,
        "* * * * * with missed_policy=skip must fire exact live minute after 20-day outage"
    );
    let occ_20d = &store.list_job_occurrences("every_min_skip", 5)?[0];
    assert_eq!(occ_20d.planned_at_ms, after_20d);

    // 2) `*/5 * * * *` (`catch_up_latest` + `exact`) across a 3-day (864 slots > 512) outage!
    let created_5m = tool
        .call(
            &mut ctx,
            ScheduleToolArgs {
                op: "create".into(),
                job_id: Some("every_5m_catchup".into()),
                kind: Some("cron".into()),
                cron: Some("*/5 * * * *".into()),
                timezone: Some("UTC".into()),
                timing: Some("exact".into()),
                missed_policy: Some("catch_up_latest".into()),
                body: Some("every 5m catchup".into()),
                ..Default::default()
            },
        )
        .await?;
    let first_5m = created_5m["next_planned_at_ms"].as_i64().unwrap();
    let after_3d_plus_2m = first_5m + 3 * 86_400_000 + 2 * 60_000;
    let expected_latest_5m = first_5m + 3 * 86_400_000;
    assert_eq!(
        scheduler.enqueue_due_cron_at(after_3d_plus_2m)?,
        1,
        "*/5 * * * * with catch_up_latest must catch up latest due slot after 3-day (864-slot) outage"
    );
    let occ_5m = &store.list_job_occurrences("every_5m_catchup", 5)?[0];
    assert_eq!(occ_5m.planned_at_ms, expected_latest_5m);

    // 3) Standalone `recover_scheduled_occurrences_and_reports` when both `job_occurrences` (`running`)
    //    AND `wakeup_events` (`job_worker:occ:...`, `status = 'processing'`, lease 90s in future) were mid-flight!
    let wk_event_id = format!("job_worker:{}", occ_5m.occurrence_id);
    let claimed_wk = store
        .claim_next_wakeup_event(after_3d_plus_2m, false, 90_000)?
        .expect("claim due worker wakeup");
    // Drain earlier `every_min_skip` worker wakeup if it ordered at same priority
    if claimed_wk.event_id != wk_event_id {
        store.complete_wakeup_event(
            &claimed_wk.event_id,
            claimed_wk.claim_token.as_deref().unwrap(),
        )?;
        let claimed_target = store
            .claim_next_wakeup_event(after_3d_plus_2m, false, 90_000)?
            .expect("claim every_5m_catchup worker wakeup");
        assert_eq!(claimed_target.event_id, wk_event_id);
    }
    let (_job, _occ, _occ_tok) = store
        .claim_job_occurrence_for_worker(&occ_5m.occurrence_id, 180_000, after_3d_plus_2m)?
        .expect("claim occurrence for worker");
    assert_eq!(
        store.get_wakeup_event(&wk_event_id)?.unwrap().status,
        "processing"
    );

    // Simulate crash & standalone `recover_scheduled_occurrences_and_reports` (1 second later, well before 90s lease!)
    store.recover_scheduled_occurrences_and_reports(after_3d_plus_2m + 1_000)?;
    let recovered_wk = store.get_wakeup_event(&wk_event_id)?.unwrap();
    assert_eq!(
        recovered_wk.status, "pending",
        "standalone recover_scheduled_occurrences_and_reports must reset processing job_worker wakeup to pending"
    );
    assert!(recovered_wk.claim_token.is_none());
    assert_eq!(recovered_wk.claim_until_ms, 0);
    let reclaimed = store
        .claim_next_wakeup_event(after_3d_plus_2m + 1_000, false, 90_000)?
        .expect("recovered job_worker wakeup must be immediately claimable without waiting 90s");
    assert_eq!(reclaimed.event_id, wk_event_id);

    Ok(())
}

#[tokio::test]
async fn v04_partial_schedule_expr_update_daily_window_preserve_and_tracking_late_abort()
-> Result<()> {
    use aumn_agent::tools::TrackingToolArgs;

    let tmp = TempDir::new()?;
    let cfg = base_v04_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path)?;
    let tool = ScheduleTool {
        store: store.clone(),
        default_timezone: "Asia/Shanghai".into(),
        static_tasks: Vec::new(),
        origin_channel: Some("telegram".into()),
        origin_chat_id: Some("10001".into()),
        workspace_root: Some(cfg.workspace.allowed_roots[0].clone()),
    };
    let mut ctx = ToolContext::new();

    // 1) Create a `daily` window job (`"08:00-09:30"`), copy `job_view` fields WITHOUT `"kind"`,
    //    and update `body`: MUST preserve `kind == "daily"` and `schedule_expr == "08:00-09:30"`!
    let created_win = tool
        .call(
            &mut ctx,
            ScheduleToolArgs {
                op: "create".into(),
                job_id: Some("daily_win_job".into()),
                kind: Some("daily".into()),
                time: Some("08:00-09:30".into()),
                body: Some("v1".into()),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(created_win["job"]["kind"], "daily");
    assert_eq!(created_win["job"]["schedule_expr"], "08:00-09:30");
    assert_eq!(created_win["job"]["cron"], "0 8 * * *");

    let mut copied_without_kind = created_win["job"].as_object().unwrap().clone();
    copied_without_kind.remove("kind");
    copied_without_kind.remove("schedule_kind");
    copied_without_kind.insert("op".into(), json!("update"));
    copied_without_kind.insert("body".into(), json!("v2_keep_window"));
    let updated_win = tool
        .call(&mut ctx, serde_json::from_value(Value::Object(copied_without_kind))?)
        .await?;
    assert_eq!(
        updated_win["job"]["kind"], "daily",
        "synthesized cron mirror in job_view must not corrupt daily window job into fixed cron"
    );
    assert_eq!(updated_win["job"]["schedule_expr"], "08:00-09:30");

    // 2) Partial `update` passing ONLY `schedule_expr` (no `kind`, no `time`) updates `schedule_expr`!
    let updated_expr = tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "update",
                "job_id": "daily_win_job",
                "schedule_expr": "09:45"
            }))?,
        )
        .await?;
    assert_eq!(updated_expr["job"]["kind"], "daily");
    assert_eq!(
        updated_expr["job"]["schedule_expr"], "09:45",
        "partial update with schedule_expr and no kind must update schedule_expr"
    );

    // 3) Converting a `once` job -> `daily` via `update` upserts the `scheduled_cron_tasks` mirror row!
    tool.call(
        &mut ctx,
        ScheduleToolArgs {
            op: "create".into(),
            job_id: Some("once_to_daily".into()),
            kind: Some("once".into()),
            delay_minutes: Some(30),
            body: Some("one-shot initially".into()),
            ..Default::default()
        },
    )
    .await?;
    assert!(store.get_scheduled_cron_task("once_to_daily")?.is_none());
    tool.call(
        &mut ctx,
        ScheduleToolArgs {
            op: "update".into(),
            job_id: Some("once_to_daily".into()),
            kind: Some("daily".into()),
            time: Some("10:15".into()),
            ..Default::default()
        },
    )
    .await?;
    let mirrored = store
        .get_scheduled_cron_task("once_to_daily")?
        .expect("once -> daily update must upsert scheduled_cron_tasks mirror");
    assert_eq!(mirrored.cron_expr, "15 10 * * *");
    assert_eq!(mirrored.status, "active");

    // 4) `TrackingToolArgs` deserializes coexisting `cursor` + `before_cursor` without duplicate-field failure!
    let trk_args: TrackingToolArgs = serde_json::from_value(json!({
        "op": "get",
        "item_id": "trk_1",
        "cursor": "200:2",
        "before_cursor": "100:1"
    }))?;
    assert_eq!(trk_args.cursor.as_deref(), Some("200:2"));

    // 5) Late tracking research worker commit aborts when linked `once` job is cancelled OR `daily` job is paused,
    //    AND completing a tracked item aborts pending/deferred `job_worker_reports`!
    let (item, _) = store.create_tracked_item(&aumn_agent::store::NewTrackedItem {
        item_id: "trk_late_guard".into(),
        title: "成绩公示".into(),
        background: "追踪官网".into(),
        initial_state: "未出".into(),
        initial_update_title: None,
        initial_description: None,
        effective_at_ms: None,
        cal_event_id: None,
        cal_todo_id: None,
        refs: Vec::new(),
        origin_channel: Some("telegram".into()),
        origin_chat_id: Some("10001".into()),
        source_kind: None,
        source_event_id: None,
        source_ref: None,
    })?;
    tool.call(
        &mut ctx,
        ScheduleToolArgs {
            op: "create".into(),
            job_id: Some("once_trk_cancel".into()),
            kind: Some("once".into()),
            delay_minutes: Some(15),
            tracked_item_id: Some(item.item_id.clone()),
            body: Some("查成绩".into()),
            ..Default::default()
        },
    )
    .await?;
    tool.call(
        &mut ctx,
        ScheduleToolArgs {
            op: "cancel".into(),
            job_id: Some("once_trk_cancel".into()),
            ..Default::default()
        },
    )
    .await?;
    let late_once_run = store.commit_tracking_research_report(
        "cron:once_trk_cancel:1",
        &item.item_id,
        "cron:once_trk_cancel",
        &[],
        true,
        Some("出分提醒"),
        "出分了",
        Some("telegram"),
        Some("10001"),
        Some("once_trk_cancel"),
    )?;
    assert_eq!(
        late_once_run.decision, "inactive_abort",
        "cancelled once job must abort late tracking research worker commit"
    );

    tool.call(
        &mut ctx,
        ScheduleToolArgs {
            op: "create".into(),
            job_id: Some("daily_trk_pause".into()),
            kind: Some("daily".into()),
            time: Some("09:00".into()),
            tracked_item_id: Some(item.item_id.clone()),
            body: Some("每日查成绩".into()),
            ..Default::default()
        },
    )
    .await?;
    tool.call(
        &mut ctx,
        ScheduleToolArgs {
            op: "pause".into(),
            job_id: Some("daily_trk_pause".into()),
            ..Default::default()
        },
    )
    .await?;
    let late_paused_run = store.commit_tracking_research_report(
        "cron:daily_trk_pause:1",
        &item.item_id,
        "cron:daily_trk_pause",
        &[],
        true,
        Some("出分提醒"),
        "出分了",
        Some("telegram"),
        Some("10001"),
        Some("daily_trk_pause"),
    )?;
    assert_eq!(
        late_paused_run.decision, "inactive_abort",
        "paused daily job must abort late tracking research worker commit"
    );

    // Resume `daily_trk_pause`, simulate a `pending_selection` report, then complete the tracked item!
    let resumed = tool
        .call(
            &mut ctx,
            ScheduleToolArgs {
                op: "resume".into(),
                job_id: Some("daily_trk_pause".into()),
                ..Default::default()
            },
        )
        .await?;
    let due_ms = resumed["job"]["next_worker_at_ms"].as_i64().unwrap();
    let empty_static = std::collections::HashSet::new();
    assert_eq!(
        store.enqueue_due_scheduled_jobs("Asia/Shanghai", &empty_static, due_ms)?,
        1
    );
    let occ = &store.list_job_occurrences("daily_trk_pause", 5)?[0];
    let (_j, _o, tok) = store
        .claim_job_occurrence_for_worker(&occ.occurrence_id, 60_000, due_ms)?
        .unwrap();
    assert!(store.submit_job_worker_report(
        &occ.occurrence_id,
        &tok,
        "pending report before item completion",
        due_ms + 100
    )?);
    assert_eq!(
        store
            .get_job_worker_report(&occ.occurrence_id)?
            .unwrap()
            .delivery_status,
        "pending_selection"
    );

    store.set_tracked_item_status(&item.item_id, "completed", Some("已录取"))?;
    let aborted_rep = store.get_job_worker_report(&occ.occurrence_id)?.unwrap();
    assert_eq!(
        aborted_rep.delivery_status, "aborted",
        "completing tracked item must abort pending_selection worker reports"
    );
    assert_eq!(
        store.get_job_occurrence(&occ.occurrence_id)?.unwrap().status,
        "cancelled"
    );

    Ok(())
}

#[tokio::test]
async fn v04_acp_relative_symlink_and_prompts_dir_guard_plus_telegram_empty_bubble_filter()
-> Result<()> {
    let tmp = TempDir::new()?;
    let repo = tmp.path().join("repo_symlink_guard");
    fs::create_dir_all(&repo)?;
    for args in [
        vec!["init", "-q"],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "init",
        ],
    ] {
        assert!(Command::new("git").args(args).current_dir(&repo).status()?.success());
    }

    let mut cfg = base_v04_config(&tmp, "http://127.0.0.1:9");
    cfg.models.acp_coder.backend = AcpCoderBackend::Agy;
    cfg.models.acp_coder.allow_outside_workspace = true;
    // Disable worktree so `repo` itself is the ACP workspace containing a relative symlink `innocent_alias` -> `agent.db`
    cfg.models.acp_coder.use_worktree = false;
    let custom_prompts = tmp.path().join("custom_prompts");
    fs::create_dir_all(&custom_prompts)?;
    fs::write(custom_prompts.join("assistant.md"), "# System Prompt")?;
    cfg.prompts_dir = custom_prompts.clone();
    let custom_settings = tmp.path().join("custom_agent.toml");
    fs::write(&custom_settings, "timezone = \"Asia/Shanghai\"\n")?;
    cfg.settings_path = Some(custom_settings);

    let store = Store::open(&cfg.db_path)?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&cfg.db_path, repo.join("innocent_alias"))?;

    let agy_bin = tmp.path().join("fixture-symlink-agy");
    let prompt_target = custom_prompts.join("assistant.md").to_string_lossy().into_owned();
    let agy_script = [
        "#!/bin/bash",
        "set -eu",
        "IFS= read -r _init",
        r#"printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'"#,
        "IFS= read -r _new",
        r#"printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_sym"}}'"#,
        "IFS= read -r _prompt",
        // Request 1: plain relative filename `innocent_alias` (no `/`, `~/`, or `..`) that symlinks to `agent.db`!
        r#"printf '%s\n' '{"jsonrpc":"2.0","id":"p_sym","method":"session/request_permission","params":{"sessionId":"sess_sym","tool":"read_file","path":"innocent_alias","options":[{"kind":"allow_once","optionId":"allow_sym"},{"kind":"reject_once","optionId":"deny_sym"}]}}'"#,
        "IFS= read -r _r1",
        // Request 2: protected `prompts_dir/assistant.md`!
        &format!(
            "printf '%s\\n' '{}'",
            json!({
                "jsonrpc": "2.0",
                "id": "p_prompt",
                "method": "session/request_permission",
                "params": {
                    "sessionId": "sess_sym",
                    "tool": "write_file",
                    "path": prompt_target,
                    "options": [
                        { "kind": "allow_once", "optionId": "allow_prompt" },
                        { "kind": "reject_once", "optionId": "deny_prompt" }
                    ]
                }
            })
        ),
        "IFS= read -r _r2",
        r#"printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_sym","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"all denied safely"}}}}'"#,
        r#"printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'"#,
        "while IFS= read -r _extra; do :; done",
    ]
    .join("\n");
    fs::write(&agy_bin, agy_script)?;
    fs::set_permissions(&agy_bin, fs::Permissions::from_mode(0o700))?;
    cfg.models.acp_coder.agy_bin = agy_bin.to_string_lossy().into_owned();

    let (tx, _rx) = MainMailbox::channel(16);
    let runtime = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        InboxClient::new(&cfg.hub),
        CalClient::new(&cfg.cal)?,
        ModelRegistry::new(cfg.clone()),
        tx,
    );
    let dispatch_tool = DispatchSubagentTool {
        runtime: Arc::clone(&runtime),
        origin_chat_id: Some("telegram:10001".into()),
    };
    let manage_tool = ManageSubagentsTool {
        runtime: Arc::clone(&runtime),
    };
    let mut ctx = ToolContext::new();
    let started = dispatch_tool
        .call(
            &mut ctx,
            DispatchSubagentArgs {
                backend: None,
                role: "acp_coder".into(),
                title: "Symlink guard check".into(),
                spec: "Inspect workspace".into(),
                tags: Vec::new(),
                repo_path: Some(repo.to_string_lossy().into_owned()),
                interactive: true,
                wait_ms: Some(3_000),
            },
        )
        .await?;
    let tid = started["task_id"].as_str().unwrap().to_owned();
    assert_eq!(started["session"]["state"], "waiting_permission");

    // Attempting to approve `innocent_alias` (relative symlink -> `agent.db`) MUST fail!
    assert!(
        manage_tool
            .call(
                &mut ctx,
                ManageSubagentsArgs {
                    action: "respond_permission".into(),
                    task_id: Some(tid.clone()),
                    input: None,
                    option_id: None,
                    approve: Some(true),
                    wait_ms: Some(1_000),
                },
            )
            .await
            .is_err(),
        "approving workspace-relative symlink to agent.db must be blocked"
    );
    // Rejecting `innocent_alias` succeeds and advances to `p_prompt` (`prompts_dir/assistant.md`)
    let after_deny1 = manage_tool
        .call(
            &mut ctx,
            ManageSubagentsArgs {
                action: "respond_permission".into(),
                task_id: Some(tid.clone()),
                input: None,
                option_id: None,
                approve: Some(false),
                wait_ms: Some(3_000),
            },
        )
        .await?;
    assert_eq!(after_deny1["session"]["state"], "waiting_permission");

    // Attempting to approve `prompts_dir/assistant.md` MUST ALSO fail!
    assert!(
        manage_tool
            .call(
                &mut ctx,
                ManageSubagentsArgs {
                    action: "respond_permission".into(),
                    task_id: Some(tid.clone()),
                    input: None,
                    option_id: None,
                    approve: Some(true),
                    wait_ms: Some(1_000),
                },
            )
            .await
            .is_err(),
        "approving write to prompts_dir/assistant.md must be blocked"
    );
    manage_tool
        .call(
            &mut ctx,
            ManageSubagentsArgs {
                action: "close".into(),
                task_id: Some(tid),
                input: None,
                option_id: None,
                approve: None,
                wait_ms: Some(2_000),
            },
        )
        .await?;

    // Telegram empty HTML-only bubble filter: empty quote (`> `) or empty code block (` ```\n``` `)
    // bubbles must NOT send 0-visible-char HTML payloads to Telegram Bot API!
    let tg_sent = Arc::new(Mutex::new(Vec::<Value>::new()));
    let tg_sent_ref = Arc::clone(&tg_sent);
    let app = Router::new().route(
        "/bottg_secret_tok/sendMessage",
        post(move |Json(body): Json<Value>| {
            let sent = Arc::clone(&tg_sent_ref);
            async move {
                let text = body["text"].as_str().unwrap_or("");
                let stripped = aumn_agent::channels::telegram::html::strip_telegram_html_tags(text);
                if stripped.trim().is_empty() {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "ok": false,
                            "error_code": 400,
                            "description": "Bad Request: message text is empty"
                        })),
                    )
                        .into_response();
                }
                sent.lock().unwrap().push(body);
                let mid = sent.lock().unwrap().len();
                Json(json!({ "ok": true, "result": { "message_id": mid } })).into_response()
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let tg_url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut tg_cfg = cfg.channels.telegram.clone();
    tg_cfg.api_base_url = tg_url;
    let tg_channel = TelegramChannel::new(tg_cfg, store.clone());
    let bubbles = vec![
        "第一条有效消息".to_string(),
        "> ".to_string(),
        "```\n```".to_string(),
        "第二条有效消息".to_string(),
    ];
    store.insert_outbound_delivery(&aumn_agent::store::OutboundDeliveryRecord {
        delivery_id: "outbox_empty_bubble_guard".into(),
        kind: "chat_reply".into(),
        payload_json: json!({ "chat_id": "10001", "messages": bubbles }).to_string(),
        status: "pending".into(),
        created_at_ms: now_ms(),
        updated_at_ms: now_ms(),
    })?;
    tg_channel
        .send_proactive_outbox_texts(&store, "10001", &bubbles, "outbox_empty_bubble_guard")
        .await?;
    let payloads = tg_sent.lock().unwrap();
    assert_eq!(
        payloads.len(),
        2,
        "empty tag-only bubbles must be filtered before Telegram sendMessage"
    );
    assert_eq!(payloads[0]["text"], "第一条有效消息");
    assert_eq!(payloads[1]["text"], "第二条有效消息");

    Ok(())
}

#[tokio::test]
async fn v04_pty_idle_timeout_does_not_need_another_tool_call() -> Result<()> {
    let tmp = TempDir::new()?;
    let cfg = base_v04_config(&tmp, "http://127.0.0.1:9");
    let pty = PtyTool {
        manager: Arc::new(PtyManager::new(1, Duration::from_secs(5))),
        policy: Arc::new(WorkspacePolicy::background(&cfg)),
        store: None,
        session_scope: "telegram:idle".into(),
    };
    let result = pty
        .call(
            &mut ToolContext::new(),
            serde_json::from_value(json!({
                "action":"spawn", "command":"exec sleep 60", "wait_ms":9000
            }))?,
        )
        .await?;
    assert_eq!(result["running"], false, "{result}");
    assert_eq!(result["exit_code"], -1);
    Ok(())
}

#[tokio::test]
async fn v04_worker_setup_error_releases_claim_and_retries() -> Result<()> {
    let tmp = TempDir::new()?;
    let mut cfg = base_v04_config(&tmp, "http://127.0.0.1:9");
    cfg.models.worker.provider = "disabled".into();
    cfg.models.main.provider = "disabled".into();
    let store = Store::open_in_memory()?;
    let (_, _, dispatcher, _tx, _rx) = build_runtime_stack(
        &cfg,
        store.clone(),
        Arc::new(ToggleableRecordingChannel::default()),
    )?;
    let tool = ScheduleTool {
        store: store.clone(),
        default_timezone: "UTC".into(),
        static_tasks: vec![],
        origin_channel: None,
        origin_chat_id: None,
        workspace_root: None,
    };
    let job = tool
        .call(
            &mut ToolContext::new(),
            ScheduleToolArgs {
                op: "create".into(),
                job_id: Some("retry".into()),
                delay_minutes: Some(1),
                max_retries: Some(2),
                body: Some("test".into()),
                ..Default::default()
            },
        )
        .await?;
    let due = job["next_planned_at_ms"].as_i64().unwrap();
    store.enqueue_due_scheduled_jobs("UTC", &Default::default(), due)?;
    for expected in ["queued", "failed"] {
        assert!(dispatcher.process_one_due_for_test(due, false).await?);
        assert_eq!(store.list_job_occurrences("retry", 1)?[0].status, expected);
    }
    Ok(())
}

#[tokio::test]
async fn v04_missing_named_channel_does_not_fall_back_to_primary() -> Result<()> {
    let tmp = TempDir::new()?;
    let cfg = base_v04_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path)?;
    let channel = Arc::new(ToggleableRecordingChannel::default());
    let (main, _, dispatcher, _tx, _rx) =
        build_runtime_stack(&cfg, store.clone(), channel.clone())?;
    let report_id = "onebot_report";
    store.submit_proactivity_report(
        &aumn_agent::store::NewProactivityReport {
            report_id: report_id.into(),
            source_kind: "hook_handoff".into(),
            trigger_kind: "hook:test".into(),
            tracked_item_id: None,
            goal_id: None,
            title: "missing channel".into(),
            report_markdown: "onebot only".into(),
            artifacts_json: "[]".into(),
            proposals_json: "[]".into(),
            appended_updates: 0,
            urgent: true,
            target_channel: Some("onebot".into()),
            target_chat_id: Some("10001".into()),
        },
        true,
        now_ms(),
    )?;
    assert!(
        dispatcher
            .process_one_due_for_test(now_ms() + 1000, false)
            .await?
    );
    let report = store.get_proactivity_report(report_id)?.unwrap();
    assert_eq!(report.defer_condition.as_deref(), Some("channel_available"));
    // A previously selected, single-bubble outbox entry must also wait.
    let delivery_id = store
        .commit_proactivity_report_notify(
            report_id,
            "selected",
            Some("onebot".into()),
            Some("10001".into()),
            None,
            vec!["onebot only".into()],
            true,
            now_ms(),
        )?
        .unwrap();
    assert!(
        main.handle_event(MainEvent::OutboxReady {
            delivery_id: delivery_id.clone()
        })
        .await
        .is_err()
    );
    assert!(store.is_outbox_pending(&delivery_id)?);
    assert!(channel.texts.lock().unwrap().is_empty());
    Ok(())
}
