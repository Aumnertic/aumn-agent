use std::convert::Infallible;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use async_trait::async_trait;
use aumn_agent::cal_client::{CalClient, CalMilestone};
use aumn_agent::channels::{CardRouter, Channel, ChannelCapabilities, OutboundCard};
use aumn_agent::config::CalConfig;
use aumn_agent::mailbox::MailboxSender;
use aumn_agent::store::{HookUpsert, Store};
use aumn_agent::tools::{CalTool, CalendarQuickActTool, TrackingTool, TrackingToolArgs};
use axum::extract::{Path as AxumPath, Query};
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use reqwest::Method;
use rig_core::tool::{Tool, ToolContext};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct NoopChannel;

#[async_trait]
impl Channel for NoopChannel {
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
    fn is_user_authorized(&self, _user_id: &str) -> Result<bool> {
        Ok(true)
    }
    async fn keep_typing(&self, _chat_id: &str) -> Infallible {
        std::future::pending().await
    }
    async fn send_text(&self, _chat_id: &str, _text: &str) -> Result<String> {
        Ok("msg_1".into())
    }
    async fn send_card(&self, _chat_id: &str, _card: &OutboundCard) -> Result<String> {
        Ok("card_1".into())
    }
    async fn edit_card(&self, _chat_id: &str, _msg_id: &str, _card: &OutboundCard) -> Result<()> {
        Ok(())
    }
    async fn run_inbound_loop(
        self: Arc<Self>,
        _tx: MailboxSender,
        _router: Arc<CardRouter>,
        shutdown: CancellationToken,
    ) -> Result<()> {
        shutdown.cancelled().await;
        Ok(())
    }
}

fn build_cal_tool(store: &Store, cal: &CalClient) -> CalTool {
    let channel: Arc<dyn Channel> = Arc::new(NoopChannel);
    let card_router = Arc::new(CardRouter::new(
        store.clone(),
        cal.clone(),
        "Asia/Shanghai",
    ));
    CalTool(CalendarQuickActTool::new(
        cal.clone(),
        "Asia/Shanghai",
        card_router,
        channel,
        Some("10001".into()),
    ))
}

fn build_tracking_tool(store: &Store) -> TrackingTool {
    TrackingTool {
        store: store.clone(),
        timezone: "Asia/Shanghai".into(),
        origin_channel: Some("telegram".into()),
        origin_chat_id: Some("10001".into()),
        scheduler_enabled: true,
        static_cron_tasks: Vec::new(),
        hooks_enabled: true,
        patrol_enabled: true,
        hooks_seed_builtins: true,
    }
}

#[derive(Default)]
struct MockCalState {
    clock: i64,
    goals: Vec<Value>,
    todos: Vec<Value>,
    tracked_items: Vec<Value>,
    tracked_updates: Vec<Value>,
}

#[tokio::test]
async fn in_process_cal_goal_todo_and_bidirectional_tracking_coordination() -> Result<()> {
    let state = Arc::new(Mutex::new(MockCalState::default()));
    let app = Router::new()
        .route(
            "/v1/goals",
            get({
                let st = Arc::clone(&state);
                move || async move {
                    let g = st.lock().unwrap().goals.clone();
                    Json(json!({ "goals": g }))
                }
            })
            .post({
                let st = Arc::clone(&state);
                move |Json(mut body): Json<Value>| async move {
                    let mut guard = st.lock().unwrap();
                    guard.clock += 1;
                    let id = body
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("goal_mock_1")
                        .to_owned();
                    let milestones = body
                        .get("milestones")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .enumerate()
                        .map(|(i, mut m)| {
                            if m.get("id")
                                .and_then(Value::as_str)
                                .is_none_or(|s| s.is_empty())
                            {
                                m["id"] = json!(format!("ms_{}", i + 1));
                            }
                            m
                        })
                        .collect::<Vec<_>>();
                    body["id"] = json!(id);
                    body["milestones"] = json!(milestones);
                    body["status"] = json!("active");
                    body["version"] = json!(1);
                    body["updated_at_ms"] = json!(guard.clock);
                    body["stats"] = json!({
                        "milestones_done": 0,
                        "milestones_total": body["milestones"].as_array().unwrap().len(),
                        "todos_done": 0,
                        "todos_total": 0,
                        "tracking_completed": 0,
                        "tracking_total": 0,
                        "computed_progress_pct": 0
                    });
                    guard.goals.push(body.clone());
                    (StatusCode::CREATED, Json(body))
                }
            }),
        )
        .route(
            "/v1/goals/{id}",
            get({
                let st = Arc::clone(&state);
                move |AxumPath(id): AxumPath<String>| async move {
                    let guard = st.lock().unwrap();
                    let g = guard
                        .goals
                        .iter()
                        .find(|g| g["id"] == id)
                        .cloned()
                        .unwrap();
                    Json(g)
                }
            })
            .patch({
                let st = Arc::clone(&state);
                move |AxumPath(id): AxumPath<String>, Json(patch_body): Json<Value>| async move {
                    let mut guard = st.lock().unwrap();
                    guard.clock += 1;
                    let now_clock = guard.clock;
                    let g = guard.goals.iter_mut().find(|g| g["id"] == id).unwrap();
                    if let Some(obj) = patch_body.as_object() {
                        for (k, v) in obj {
                            if k != "version" {
                                g[k] = v.clone();
                            }
                        }
                    }
                    g["version"] = json!(g["version"].as_i64().unwrap_or(1) + 1);
                    g["updated_at_ms"] = json!(now_clock);
                    Json(g.clone())
                }
            }),
        )
        .route(
            "/v1/goals/{id}/{action}",
            post({
                let st = Arc::clone(&state);
                move |AxumPath((id, action)): AxumPath<(String, String)>,
                      Json(req): Json<Value>| async move {
                    let mut guard = st.lock().unwrap();
                    guard.clock += 1;
                    let now_clock = guard.clock;
                    let g = guard.goals.iter_mut().find(|g| g["id"] == id).unwrap();
                    if action == "toggle_milestone" {
                        let mid = req["milestone_id"].as_str().unwrap();
                        let arr = g["milestones"].as_array_mut().unwrap();
                        for m in arr.iter_mut() {
                            if m["id"] == mid {
                                m["done"] = json!(!m["done"].as_bool().unwrap_or(false));
                            }
                        }
                        let done = arr
                            .iter()
                            .filter(|m| m["done"].as_bool().unwrap_or(false))
                            .count();
                        let total = arr.len();
                        g["stats"]["milestones_done"] = json!(done);
                        g["stats"]["computed_progress_pct"] = json!((done * 100) / total.max(1));
                    } else if action == "complete" {
                        g["status"] = json!("completed");
                        g["stats"]["computed_progress_pct"] = json!(100);
                    }
                    g["version"] = json!(g["version"].as_i64().unwrap_or(1) + 1);
                    g["updated_at_ms"] = json!(now_clock);
                    Json(g.clone())
                }
            }),
        )
        .route(
            "/v1/todos",
            get({
                let st = Arc::clone(&state);
                move || async move { Json(json!({ "todos": st.lock().unwrap().todos })) }
            })
            .post({
                let st = Arc::clone(&state);
                move |Json(mut body): Json<Value>| async move {
                    let mut guard = st.lock().unwrap();
                    guard.clock += 1;
                    let id = format!("todo_{}", guard.todos.len() + 1);
                    body["id"] = json!(id);
                    body["status"] = json!("todo");
                    body["version"] = json!(1);
                    guard.todos.push(body.clone());
                    (StatusCode::CREATED, Json(body))
                }
            }),
        )
        .route(
            "/v1/todos/{id}",
            get({
                let st = Arc::clone(&state);
                move |AxumPath(id): AxumPath<String>| async move {
                    let guard = st.lock().unwrap();
                    Json(
                        guard
                            .todos
                            .iter()
                            .find(|t| t["id"] == id)
                            .cloned()
                            .unwrap(),
                    )
                }
            }),
        )
        .route(
            "/v1/todos/{id}",
            patch({
                let st = Arc::clone(&state);
                move |AxumPath(id): AxumPath<String>, Json(patch_body): Json<Value>| async move {
                    let mut guard = st.lock().unwrap();
                    let t = guard.todos.iter_mut().find(|t| t["id"] == id).unwrap();
                    for (k, v) in patch_body.as_object().unwrap() {
                        if k != "version" {
                            t[k] = v.clone();
                        }
                    }
                    t["version"] = json!(t["version"].as_i64().unwrap_or(1) + 1);
                    Json(t.clone())
                }
            }),
        )
        .route(
            "/v1/tracking/sync",
            post({
                let st = Arc::clone(&state);
                move |Json(payload): Json<Value>| async move {
                    let mut guard = st.lock().unwrap();
                    guard.clock += 1;
                    let clock = guard.clock;
                    let mut item = payload["item"].clone();
                    item["id"] = item["item_id"].clone();
                    item["updated_at_ms"] = json!(clock);
                    let id = item["id"].as_str().unwrap().to_owned();
                    if let Some(pos) = guard.tracked_items.iter().position(|x| x["id"] == id) {
                        guard.tracked_items[pos] = item.clone();
                    } else {
                        guard.tracked_items.push(item.clone());
                    }
                    if let Some(upds) = payload["updates"].as_array() {
                        for mut u in upds.iter().cloned() {
                            u["id"] = u["update_id"].clone();
                            u["item_id"] = json!(id);
                            u["updated_at_ms"] = json!(clock);
                            if !guard
                                .tracked_updates
                                .iter()
                                .any(|existing| existing["id"] == u["id"])
                            {
                                guard.tracked_updates.push(u);
                            }
                        }
                    }
                    Json(json!({ "item": item, "updates": [], "changed": true }))
                }
            }),
        )
        .route(
            "/v1/sync",
            get({
                let st = Arc::clone(&state);
                move |Query(q): Query<std::collections::HashMap<String, String>>| async move {
                    let since: i64 = q
                        .get("updated_since_ms")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    let guard = st.lock().unwrap();
                    let items: Vec<Value> = guard
                        .tracked_items
                        .iter()
                        .filter(|i| i["updated_at_ms"].as_i64().unwrap_or(0) > since)
                        .cloned()
                        .collect();
                    let upds: Vec<Value> = guard
                        .tracked_updates
                        .iter()
                        .filter(|u| u["updated_at_ms"].as_i64().unwrap_or(0) > since)
                        .cloned()
                        .collect();
                    Json(json!({
                        "cursor_ms": guard.clock,
                        "events": [],
                        "todos": [],
                        "goals": [],
                        "tracked_items": items,
                        "tracked_updates": upds,
                        "recurrence_overrides": {}
                    }))
                }
            }),
        )
        .with_state(());

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let cal = CalClient::new(&CalConfig {
        http_base_url: format!("http://{addr}"),
        uds_path: None,
        token: Some("agent-test".into()),
        reminder_hook: None,
    })?;
    let store = Store::open_in_memory()?;
    store.attach_cal_client(cal.clone());

    let cal_tool = build_cal_tool(&store, &cal);
    let tracking_tool = build_tracking_tool(&store);
    let mut ctx = ToolContext::new();

    // 1. Add goal with milestones & toggle milestone via CalTool
    let goal = cal_tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "add_goal",
                "title": "v0.4 调度与面板打通",
                "horizon": "quarter",
                "target_date": "2027-01-31",
                "milestones": [
                    CalMilestone { id: "ms_1".into(), title: "落地 Goal API".into(), done: false, target_date: None },
                    CalMilestone { id: "ms_2".into(), title: "落地 Tracking 面板".into(), done: false, target_date: None }
                ]
            }))?,
        )
        .await?;
    let gid = goal["id"].as_str().unwrap().to_owned();
    let toggled = cal_tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "toggle_goal_milestone",
                "goal_id": gid,
                "milestone_id": "ms_1"
            }))?,
        )
        .await?;
    assert_eq!(toggled["stats"]["computed_progress_pct"], 50);

    // 2. Add & update a linked Todo via CalTool
    let todo = cal_tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "add_todo",
                "title": "联调双向同步",
                "goal_id": gid,
                "priority": 3
            }))?,
        )
        .await?;
    let tid = todo["id"].as_str().unwrap().to_owned();
    assert_eq!(todo["goal_id"], gid);

    let patched_todo = cal_tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "update_todo",
                "todo_id": tid,
                "title": "联调双向同步与 UDS",
                "due": "2027-01-15"
            }))?,
        )
        .await?;
    assert_eq!(patched_todo["title"], "联调双向同步与 UDS");
    assert_eq!(patched_todo["due_date"], "2027-01-15");

    // 3. Create tracked item in aumn-agent -> mirrors automatically to aumn-cal!
    let created_trk = tracking_tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "create",
                "item_id": "trk_bridge_1",
                "title": "联调进度跟踪",
                "current_state": "已完成 API 对接",
                "goal_id": gid,
                "cal_todo_id": tid
            }))?,
        )
        .await?;
    assert_eq!(created_trk["item"]["item_id"], "trk_bridge_1");
    {
        let guard = state.lock().unwrap();
        assert_eq!(guard.tracked_items.len(), 1);
        assert_eq!(guard.tracked_items[0]["goal_id"], gid);
    }

    // 4. Simulate closing the tracked item in the aumn-cal Web UI with a newer timestamp -> pulled into aumn-agent!
    {
        let mut guard = state.lock().unwrap();
        guard.clock = aumn_agent::store::now_ms() + 5_000;
        let ts = guard.clock;
        guard.tracked_items[0]["status"] = json!("completed");
        guard.tracked_items[0]["status_reason"] = json!("已在 Cal 网页面板结项");
        guard.tracked_items[0]["updated_at_ms"] = json!(ts);
    }

    let fetched = tracking_tool
        .call(
            &mut ctx,
            TrackingToolArgs {
                op: "get".into(),
                item_id: Some("trk_bridge_1".into()),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(fetched["item"]["status"], "completed");
    assert_eq!(fetched["item"]["status_reason"], "已在 Cal 网页面板结项");

    server_task.abort();
    Ok(())
}

struct DaemonGuard(Child);
impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn real_aumn_cal_uds_daemon_bidirectional_roundtrip() -> Result<()> {
    let sibling_bin = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../aumn-cal/target/debug/aumn-cal");
    if !sibling_bin.exists() {
        // Standalone CI checkouts do not include sibling `../aumn-cal`; covered by the in-process suite above.
        return Ok(());
    }

    let tmp = TempDir::new()?;
    let socket = tmp.path().join("cald.sock");
    let db_path = tmp.path().join("cal.db");
    let cfg_path = tmp.path().join("cal.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "listen = \"127.0.0.1:0\"\nsocket = {:?}\ndatabase = {:?}\ntimezone = \"Asia/Shanghai\"\n",
            socket.to_str().unwrap(),
            db_path.to_str().unwrap()
        ),
    )?;

    let _daemon = DaemonGuard(
        Command::new(&sibling_bin)
            .arg("--config")
            .arg(&cfg_path)
            .arg("serve")
            .env("AUMN_CAL_HUMAN_TOKEN", "human-secret")
            .env("AUMN_CAL_AGENT_TOKEN", "agent-secret")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(Instant::now() <= deadline, "aumn-cal UDS did not start");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let agent_cal = CalClient::new(&CalConfig {
        http_base_url: "http://127.0.0.1:18082".into(),
        uds_path: Some(socket.clone()),
        token: Some("agent-secret".into()),
        reminder_hook: None,
    })?;
    let human_cal = CalClient::new(&CalConfig {
        http_base_url: "http://127.0.0.1:18082".into(),
        uds_path: Some(socket.clone()),
        token: Some("human-secret".into()),
        reminder_hook: None,
    })?;
    assert!(agent_cal.healthz().await?);

    let store = Store::open_in_memory()?;
    store.attach_cal_client(agent_cal.clone());
    let cal_tool = build_cal_tool(&store, &agent_cal);
    let tracking_tool = build_tracking_tool(&store);
    let mut ctx = ToolContext::new();

    // 1. Agent creates a Goal + linked Todo + subtask over real UDS!
    let goal = cal_tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "add_goal",
                "title": "准备秋季夏令营申请",
                "category": "class",
                "horizon": "semester",
                "target_date": "2027-06-30",
                "milestones": [
                    {"id": "ms_cv", "title": "中英文简历定稿", "done": false}
                ]
            }))?,
        )
        .await?;
    let gid = goal["id"].as_str().unwrap().to_owned();

    let parent_todo = cal_tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "add_todo",
                "title": "联系三位推荐信导师",
                "goal_id": gid,
                "priority": 3
            }))?,
        )
        .await?;
    let parent_tid = parent_todo["id"].as_str().unwrap().to_owned();

    let child_todo = cal_tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "add_todo",
                "title": "给王老师发成绩单附件",
                "parent_id": parent_tid,
                "goal_id": gid
            }))?,
        )
        .await?;
    assert_eq!(child_todo["parent_id"], parent_tid);

    // 2. Agent creates a TrackedItem linked to `gid` + binds a dedicated hook & cron schedule!
    tracking_tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "create",
                "item_id": "trk_camp_2027",
                "title": "各校夏令营报名通知跟进",
                "background": "关注清华、浙大计算机系报名截止日",
                "current_state": "等待 5 月初官网开网",
                "goal_id": gid,
                "cal_todo_id": parent_tid
            }))?,
        )
        .await?;

    store.upsert_hook_once(
        None,
        &HookUpsert {
            name: "camp-custom-probe".into(),
            description: "Dedicated camp probe".into(),
            script: "#!/bin/sh\nexit 0".into(),
            poll_interval_secs: 300,
            wake_prompt: "check camp updates".into(),
            priority: "routine".into(),
            debounce_ms: 0,
            worker_profile: "readonly".into(),
            expires_at_ms: None,
            max_consecutive_failures: 3,
            target_channel: Some("telegram".into()),
            target_chat_id: Some("10001".into()),
        },
    )?;
    tracking_tool
        .call(
            &mut ctx,
            TrackingToolArgs {
                op: "bind_check".into(),
                item_id: Some("trk_camp_2027".into()),
                check_kind: Some("dedicated_hook".into()),
                target_name: Some("camp-custom-probe".into()),
                ..Default::default()
            },
        )
        .await?;
    tracking_tool
        .call(
            &mut ctx,
            TrackingToolArgs {
                op: "bind_check".into(),
                item_id: Some("trk_camp_2027".into()),
                check_kind: Some("cron".into()),
                target_name: Some("cron_camp_weekly".into()),
                cron: Some("0 9 * * 1".into()),
                ..Default::default()
            },
        )
        .await?;

    // Verify `aumn-cal` received the mirrored TrackedItem and included it in Goal stats!
    let cal_goal_detail = human_cal.get_goal(&gid).await?;
    assert_eq!(cal_goal_detail["stats"]["tracking_total"], 1);
    assert_eq!(cal_goal_detail["tracked_items"][0]["id"], "trk_camp_2027");

    // 3. Human pauses `trk_camp_2027` in `aumn-cal` Web UI:
    //    - Agent metadata update must preserve non-goal `refs` AND must NOT un-pause `trk_camp_2027` in `aumn-cal`!
    //    - `enqueue_tracking_research` must skip enqueuing while paused, without destroying hooks/cron!
    let pre_detail = human_cal
        .call_json(Method::GET, "/v1/tracking/trk_camp_2027", None)
        .await?;
    let paused_in_cal = human_cal
        .call_json(
            Method::POST,
            "/v1/tracking/trk_camp_2027/pause",
            Some(&json!({
                "version": pre_detail["version"],
                "reason": "期末考试周暂停盯梢"
            })),
        )
        .await?;
    assert_eq!(paused_in_cal["status"], "paused");

    tracking_tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "update_meta",
                "item_id": "trk_camp_2027",
                "refs": ["GOAL.md", format!("goal:{gid}")]
            }))?,
        )
        .await?;

    // Changing only `goal_id` via `update_meta` must preserve `"GOAL.md"` AND keep `status == "paused"` in `aumn-cal`!
    let meta_keep_refs = tracking_tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "update_meta",
                "item_id": "trk_camp_2027",
                "goal_id": gid
            }))?,
        )
        .await?;
    let refs_arr = meta_keep_refs["item"]["refs"].as_array().unwrap();
    assert!(refs_arr.iter().any(|r| r == "GOAL.md"));
    assert!(refs_arr.iter().any(|r| r == &format!("goal:{gid}")));

    let still_paused = human_cal
        .call_json(Method::GET, "/v1/tracking/trk_camp_2027", None)
        .await?;
    assert_eq!(still_paused["status"], "paused");
    assert_eq!(still_paused["goal_id"], gid);
    assert!(store.get_hook("camp-custom-probe")?.unwrap().enabled);

    let mut agent_cfg = aumn_agent::config::AgentConfig::default();
    agent_cfg.tracking.enabled = true;
    assert!(!aumn_agent::tracking::enqueue_tracking_research(
        &agent_cfg,
        &store,
        &aumn_agent::tracking::TrackingResearchPayload {
            item_id: "trk_camp_2027".into(),
            trigger_kind: "hook".into(),
            source_kind: Some("inbox".into()),
            source_event_id: Some("ev_paused_1".into()),
            candidate_context: "paused check".into(),
        },
    )?);

    // Human resumes (`reopen`), appends a timeline entry, AND closes `trk_camp_2027` directly in `aumn-cal`!
    let resumed_in_cal = human_cal
        .call_json(
            Method::POST,
            "/v1/tracking/trk_camp_2027/reopen",
            Some(&json!({"version": still_paused["version"]})),
        )
        .await?;
    assert_eq!(resumed_in_cal["status"], "active");

    let appended = human_cal
        .call_json(
            Method::POST,
            "/v1/tracking/trk_camp_2027/updates",
            Some(&json!({
                "title": "全部志愿提交完毕",
                "current_state": "已完成两校系统填报并拿到回执",
                "source_ref": "网页面板手动记录"
            })),
        )
        .await?;
    let ver = appended["item"]["version"].as_i64().unwrap();
    human_cal
        .call_json(
            Method::POST,
            "/v1/tracking/trk_camp_2027/complete",
            Some(&json!({"version": ver, "reason": "申请材料均已确认收悉"})),
        )
        .await?;

    // 4. Write-before-read guard: Agent calls `create_entry` directly WITHOUT calling `list`/`get` first!
    //    Must pull Web UI completion first, return `inactive_ignored`, tear down hook & cron, and NOT resurrect in `aumn-cal`!
    let late_write = tracking_tool
        .call(
            &mut ctx,
            TrackingToolArgs {
                op: "create_entry".into(),
                item_id: Some("trk_camp_2027".into()),
                current_state: Some("不应复活已结项事项".into()),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(late_write["status"], "inactive_ignored");
    let cal_after_late = human_cal
        .call_json(Method::GET, "/v1/tracking/trk_camp_2027", None)
        .await?;
    assert_eq!(cal_after_late["status"], "completed");

    let inspected = tracking_tool
        .call(
            &mut ctx,
            TrackingToolArgs {
                op: "get".into(),
                item_id: Some("trk_camp_2027".into()),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(inspected["item"]["status"], "completed");
    assert_eq!(inspected["item"]["status_reason"], "申请材料均已确认收悉");
    assert_eq!(
        inspected["item"]["current_state"],
        "已完成两校系统填报并拿到回执"
    );
    assert!(!store.get_hook("camp-custom-probe")?.unwrap().enabled);
    assert_eq!(
        store
            .get_scheduled_cron_task("cron_camp_weekly")?
            .unwrap()
            .status,
        "cancelled"
    );

    // 5. Human creates a brand-new UUIDv7 tracked item in `aumn-cal` Web UI linked to `gid`,
    //    completes it before agent pulls, and later reopens it -> zero duplicate fake timeline updates,
    //    `goal:<gid>` synced into `aumn-agent`, and `goal_id: ""` cleanly unlinks on both sides!
    let web_created = human_cal
        .call_json(
            Method::POST,
            "/v1/tracking",
            Some(&json!({
                "title": "网页端新建机票关注",
                "goal_id": gid,
                "current_state": "关注直飞航班放票"
            })),
        )
        .await?;
    let web_id = web_created["id"].as_str().unwrap().to_owned();
    let web_closed = human_cal
        .call_json(
            Method::POST,
            &format!("/v1/tracking/{web_id}/complete"),
            Some(&json!({"version": web_created["version"], "reason": "先买好去程"})),
        )
        .await?;
    // Pull while closed
    tracking_tool
        .call(
            &mut ctx,
            TrackingToolArgs {
                op: "list".into(),
                status: Some("all".into()),
                ..Default::default()
            },
        )
        .await?;
    // Reopen in Web UI
    human_cal
        .call_json(
            Method::POST,
            &format!("/v1/tracking/{web_id}/reopen"),
            Some(&json!({"version": web_closed["version"]})),
        )
        .await?;

    let web_in_agent = tracking_tool
        .call(
            &mut ctx,
            TrackingToolArgs {
                op: "get".into(),
                item_id: Some(web_id.clone()),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(web_in_agent["item"]["title"], "网页端新建机票关注");
    assert_eq!(web_in_agent["item"]["status"], "active");
    assert_eq!(web_in_agent["updates"].as_array().unwrap().len(), 1);
    assert!(
        web_in_agent["item"]["refs"]
            .as_array()
            .unwrap()
            .contains(&json!(format!("goal:{gid}")))
    );

    // Unlink goal from agent side (`goal_id: ""`) + rapid sub-millisecond complete -> reopen clears `status_reason`!
    tracking_tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "update_meta",
                "item_id": web_id,
                "goal_id": ""
            }))?,
        )
        .await?;
    tracking_tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "set_status",
                "item_id": web_id,
                "status": "completed",
                "reason": "往返全部出票"
            }))?,
        )
        .await?;
    tracking_tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "set_status",
                "item_id": web_id,
                "status": "active"
            }))?,
        )
        .await?;

    let final_in_cal = human_cal
        .call_json(Method::GET, &format!("/v1/tracking/{web_id}"), None)
        .await?;
    assert_eq!(final_in_cal["goal_id"], Value::Null);
    assert_eq!(final_in_cal["status"], "active");
    assert_eq!(final_in_cal["status_reason"], Value::Null);
    assert_eq!(final_in_cal["updates"].as_array().unwrap().len(), 1);

    // 6. Pause with reason -> Complete without reason in `aumn-cal` clears `status_reason` on both sides,
    //    and cross-item `update_id` collision is rejected in `Store::append_tracked_item_update`!
    let paused_web = human_cal
        .call_json(
            Method::POST,
            &format!("/v1/tracking/{web_id}/pause"),
            Some(&json!({"version": final_in_cal["version"], "reason": "临时暂停原因"})),
        )
        .await?;
    let completed_web = human_cal
        .call_json(
            Method::POST,
            &format!("/v1/tracking/{web_id}/complete"),
            Some(&json!({"version": paused_web["version"]})),
        )
        .await?;
    assert_eq!(completed_web["status_reason"], Value::Null);

    let pulled_closed = tracking_tool
        .call(
            &mut ctx,
            TrackingToolArgs {
                op: "get".into(),
                item_id: Some(web_id.clone()),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(pulled_closed["item"]["status"], "completed");
    assert_eq!(pulled_closed["item"]["status_reason"], Value::Null);

    let existing_upd_id = pulled_closed["updates"][0]["update_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let cross_item_err = store.append_tracked_item_update(&aumn_agent::store::NewTrackedItemUpdate {
        update_id: Some(existing_upd_id),
        item_id: "trk_camp_2027".into(),
        title: "跨项冲突".into(),
        current_state: "不应通过去重伪造成功".into(),
        description: String::new(),
        effective_at_ms: None,
        source_kind: None,
        source_event_id: None,
        source_ref: None,
        notified: false,
        require_active: false,
    });
    assert!(cross_item_err.is_err());

    Ok(())
}
