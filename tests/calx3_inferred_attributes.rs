use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use aumn_agent::cal_client::{
    CALX3_TODO_FIELDS, CalClient, CalTodo, canonicalize_inferred_fields, canonicalize_repeat_rule,
    validate_todo_difficulty, validate_todo_size,
};
use aumn_agent::channels::{CardRouter, Channel, ChannelCapabilities, OutboundCard};
use aumn_agent::config::CalConfig;
use aumn_agent::mailbox::MailboxSender;
use aumn_agent::store::Store;
use aumn_agent::tools::{CalTool, CalendarQuickActTool};
use axum::extract::{Path as AxumPath, Query};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rig_core::tool::{Tool, ToolContext};
use serde::Deserialize;
use serde_json::{Value, json};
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

#[test]
fn cal_tool_schema_and_validation_cover_calx3_attributes_and_inferred_fields() -> Result<()> {
    let store = Store::open_in_memory()?;
    let cal = CalClient::new(&CalConfig {
        enabled: true,
        http_base_url: "http://127.0.0.1:18082".into(),
        uds_path: None,
        token: None,
        reminder_hook: None,
    })?;
    let tool = build_cal_tool(&store, &cal);

    let desc = tool.description();
    for expected in [
        "important",
        "urgent",
        "size",
        "difficulty",
        "repeat_rule",
        "inferred_fields",
        "flow",
        "daily_done_todo",
        "daily_skip_todo",
        "backfilled",
    ] {
        assert!(
            desc.contains(expected),
            "CalTool description missing `{expected}`: {desc}"
        );
    }

    let schema = tool.parameters();
    let props = schema["properties"]
        .as_object()
        .expect("CalArgs schema properties");
    for field in [
        "important",
        "urgent",
        "size",
        "difficulty",
        "repeat_rule",
        "inferred_fields",
        "date",
    ] {
        let prop = props
            .get(field)
            .unwrap_or_else(|| panic!("missing schema property `{field}`"));
        assert!(
            prop.get("description")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty()),
            "schema property `{field}` should have a non-empty description"
        );
    }

    // Serialization backward compatibility on CalTodo:
    // 1.x response omits 3.0 fields -> deserializes as None and re-serializes without 3.0 keys.
    let calx1_todo: CalTodo = serde_json::from_value(json!({
        "id": "todo_1",
        "title": "买牛奶",
        "status": "todo",
        "version": 1
    }))?;
    assert_eq!(calx1_todo.important, None);
    assert_eq!(calx1_todo.inferred_fields, None);
    let reserialized = serde_json::to_value(&calx1_todo)?;
    for field in CALX3_TODO_FIELDS {
        assert!(
            reserialized.get(*field).is_none(),
            "CalTodo re-serialization should omit unset `{field}`"
        );
    }

    // 3.0 response roundtrips all new attributes cleanly.
    let calx3_todo: CalTodo = serde_json::from_value(json!({
        "id": "todo_3",
        "title": "写架构文档",
        "status": "todo",
        "version": 2,
        "important": true,
        "urgent": false,
        "size": "long",
        "difficulty": "hard",
        "repeat_rule": "weekdays",
        "daily_done_date": "2026-12-28",
        "daily_skipped_date": null,
        "inferred_fields": ["difficulty", "size"]
    }))?;
    assert_eq!(calx3_todo.important, Some(true));
    assert_eq!(calx3_todo.urgent, Some(false));
    assert_eq!(calx3_todo.size.as_deref(), Some("long"));
    assert_eq!(calx3_todo.difficulty.as_deref(), Some("hard"));
    assert_eq!(calx3_todo.repeat_rule.as_deref(), Some("weekdays"));
    assert_eq!(calx3_todo.daily_done_date.as_deref(), Some("2026-12-28"));
    assert_eq!(
        calx3_todo.inferred_fields,
        Some(vec!["difficulty".into(), "size".into()])
    );

    // Validation & canonicalization helpers.
    assert_eq!(validate_todo_size(" medium ")?, "medium");
    assert!(validate_todo_size("huge").is_err());
    assert_eq!(validate_todo_difficulty(" hard ")?, "hard");
    assert!(validate_todo_difficulty("medium").is_err());
    assert_eq!(canonicalize_repeat_rule("workdays")?, "workdays");
    assert_eq!(canonicalize_repeat_rule("[5, 1, 3, 1]")?, "[1,3,5]");
    assert!(canonicalize_repeat_rule("[]").is_err());
    assert!(canonicalize_repeat_rule("[0, 8]").is_err());
    assert!(canonicalize_repeat_rule("monthly").is_err());
    assert_eq!(
        canonicalize_inferred_fields(&[
            "size".into(),
            "important".into(),
            "size".into(),
            " repeat_rule ".into()
        ])?,
        vec!["important", "repeat_rule", "size"]
    );
    assert!(canonicalize_inferred_fields(&["title".into()]).is_err());

    let assistant_prompt = include_str!("../config/prompts/assistant.md");
    let worker_prompt = include_str!("../config/prompts/worker_calendar.md");
    for (name, content) in [
        ("assistant.md", assistant_prompt),
        ("worker_calendar.md", worker_prompt),
    ] {
        for needle in [
            "important",
            "urgent",
            "size",
            "difficulty",
            "repeat_rule",
            "inferred_fields",
        ] {
            assert!(
                content.contains(needle),
                "{name} prompt missing Calx 3.0 guidance for `{needle}`"
            );
        }
    }

    Ok(())
}

/// Strict Calx 1.x DTOs using `#[serde(deny_unknown_fields)]` to mirror production `amn` instances.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct StrictCalx1NewTodo {
    title: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    list_slug: Option<String>,
    #[serde(default)]
    parent_id: Option<String>,
    #[serde(default)]
    due_date: Option<String>,
    #[serde(default)]
    due_at_ms: Option<i64>,
    #[serde(default)]
    scheduled_event_id: Option<String>,
    #[serde(default)]
    goal_id: Option<String>,
    #[serde(default)]
    tracked_item_id: Option<String>,
    #[serde(default)]
    priority: Option<u8>,
    #[serde(default)]
    source_ref: Option<String>,
    #[serde(default)]
    external_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct StrictCalx1PatchTodo {
    version: i64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    list_slug: Option<String>,
    #[serde(default)]
    parent_id: Option<Option<String>>,
    #[serde(default)]
    due_date: Option<Option<String>>,
    #[serde(default)]
    due_at_ms: Option<Option<i64>>,
    #[serde(default)]
    scheduled_event_id: Option<Option<String>>,
    #[serde(default)]
    goal_id: Option<Option<String>>,
    #[serde(default)]
    tracked_item_id: Option<Option<String>>,
    #[serde(default)]
    priority: Option<u8>,
}

#[derive(Default)]
struct Calx1MockState {
    add_attempts: AtomicUsize,
    propose_attempts: AtomicUsize,
    patch_attempts: AtomicUsize,
    seen_bodies: Mutex<Vec<Value>>,
    todos: Mutex<Vec<Value>>,
}

fn reject_calx1_json(err: serde_json::Error) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": {
                "code": "invalid_request",
                "message": format!("Failed to deserialize the JSON body into the target type: {err}")
            }
        })),
    )
        .into_response()
}

#[tokio::test]
async fn calx1_deny_unknown_fields_triggers_transparent_fallback_for_add_propose_and_patch()
-> Result<()> {
    let state = Arc::new(Calx1MockState::default());

    let app = Router::new()
        .route(
            "/v1/todos",
            post({
                let st = Arc::clone(&state);
                move |Json(raw): Json<Value>| async move {
                    st.add_attempts.fetch_add(1, Ordering::SeqCst);
                    st.seen_bodies.lock().unwrap().push(raw.clone());
                    let parsed: std::result::Result<StrictCalx1NewTodo, _> =
                        serde_json::from_value(raw);
                    match parsed {
                        Ok(req) => {
                            if req.title.trim().is_empty() {
                                return (
                                    StatusCode::BAD_REQUEST,
                                    Json(json!({"error":{"code":"invalid_request","message":"title cannot be empty"}})),
                                )
                                    .into_response();
                            }
                            let mut todos = st.todos.lock().unwrap();
                            let id = format!("todo_{}", todos.len() + 1);
                            let todo = json!({
                                "id": id,
                                "title": req.title,
                                "notes": req.notes,
                                "list_slug": req.list_slug.unwrap_or_else(|| "inbox".into()),
                                "due_date": req.due_date,
                                "priority": req.priority.unwrap_or(2),
                                "status": "todo",
                                "version": 1
                            });
                            todos.push(todo.clone());
                            (StatusCode::CREATED, Json(todo)).into_response()
                        }
                        Err(err) => reject_calx1_json(err),
                    }
                }
            }),
        )
        .route(
            "/v1/todos/proposals",
            post({
                let st = Arc::clone(&state);
                move |Json(raw): Json<Value>| async move {
                    st.propose_attempts.fetch_add(1, Ordering::SeqCst);
                    st.seen_bodies.lock().unwrap().push(raw.clone());
                    let parsed: std::result::Result<StrictCalx1NewTodo, _> =
                        serde_json::from_value(raw);
                    match parsed {
                        Ok(req) => {
                            let mut todos = st.todos.lock().unwrap();
                            let id = format!("todo_{}", todos.len() + 1);
                            let todo = json!({
                                "id": id,
                                "title": req.title,
                                "notes": req.notes,
                                "list_slug": req.list_slug.unwrap_or_else(|| "inbox".into()),
                                "priority": req.priority.unwrap_or(2),
                                "status": "tentative",
                                "version": 1
                            });
                            todos.push(todo.clone());
                            (StatusCode::CREATED, Json(todo)).into_response()
                        }
                        Err(err) => reject_calx1_json(err),
                    }
                }
            }),
        )
        .route(
            "/v1/todos/{id}",
            get({
                let st = Arc::clone(&state);
                move |AxumPath(id): AxumPath<String>| async move {
                    let todos = st.todos.lock().unwrap();
                    match todos.iter().find(|t| t["id"] == id).cloned() {
                        Some(todo) => Json(todo).into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            })
            .patch({
                let st = Arc::clone(&state);
                move |AxumPath(id): AxumPath<String>, Json(raw): Json<Value>| async move {
                    st.patch_attempts.fetch_add(1, Ordering::SeqCst);
                    st.seen_bodies.lock().unwrap().push(raw.clone());
                    let parsed: std::result::Result<StrictCalx1PatchTodo, _> =
                        serde_json::from_value(raw);
                    match parsed {
                        Ok(patch_req) => {
                            let mut todos = st.todos.lock().unwrap();
                            let todo = todos.iter_mut().find(|t| t["id"] == id).unwrap();
                            let mut changed = false;
                            if let Some(title) = patch_req.title {
                                todo["title"] = json!(title);
                                changed = true;
                            }
                            if let Some(notes) = patch_req.notes {
                                todo["notes"] = json!(notes);
                                changed = true;
                            }
                            if let Some(priority) = patch_req.priority {
                                todo["priority"] = json!(priority);
                                changed = true;
                            }
                            if changed {
                                todo["version"] =
                                    json!(todo["version"].as_i64().unwrap_or(1) + 1);
                            }
                            Json(todo.clone()).into_response()
                        }
                        Err(err) => reject_calx1_json(err),
                    }
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let cal = CalClient::new(&CalConfig {
        enabled: true,
        http_base_url: format!("http://{addr}"),
        uds_path: None,
        token: Some("agent-test".into()),
        reminder_hook: None,
    })?;
    let store = Store::open_in_memory()?;
    let tool = build_cal_tool(&store, &cal);
    let mut ctx = ToolContext::new();

    // 1. add_todo WITHOUT 3.0 fields must NOT send any 3.0 keys at all (succeeds on 1st attempt).
    let plain = tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "add_todo",
                "title": "纯 1.x 待办"
            }))?,
        )
        .await?;
    assert_eq!(plain["title"], "纯 1.x 待办");
    assert_eq!(state.add_attempts.load(Ordering::SeqCst), 1);

    // 2. add_todo WITH Calx 3.0 fields hits 400 on strict 1.x server, strips 3.0 fields, retries once and succeeds!
    let created = tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "add_todo",
                "title": "整理季度总结",
                "notes": "含 OKR 复盘",
                "due": "2027-03-31",
                "priority": 3,
                "important": true,
                "urgent": true,
                "size": "long",
                "difficulty": "hard",
                "repeat_rule": "[5, 1]",
                "inferred_fields": ["size", "difficulty"]
            }))?,
        )
        .await?;
    let tid = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["title"], "整理季度总结");
    assert_eq!(created["notes"], "含 OKR 复盘");
    assert_eq!(created["due_date"], "2027-03-31");
    assert_eq!(state.add_attempts.load(Ordering::SeqCst), 3);

    // 3. propose_todo WITH Calx 3.0 fields transparently falls back and sends confirmation card!
    let proposed = tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "propose_todo",
                "title": "核对实验数据",
                "size": "medium",
                "inferred_fields": ["size"]
            }))?,
        )
        .await?;
    assert_eq!(proposed["todo"]["title"], "核对实验数据");
    assert_eq!(proposed["todo"]["status"], "tentative");
    assert!(
        proposed["confirmation_card_id"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "expected non-empty confirmation_card_id, got {proposed}"
    );
    assert_eq!(state.propose_attempts.load(Ordering::SeqCst), 2);

    // 4. update_todo WITH mixed 1.x + 3.0 fields falls back and preserves the 1.x update!
    let patched = tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "update_todo",
                "todo_id": tid,
                "title": "整理季度总结 v2",
                "important": true,
                "inferred_fields": ["important"]
            }))?,
        )
        .await?;
    assert_eq!(patched["title"], "整理季度总结 v2");
    assert_eq!(patched["version"], 2);
    assert_eq!(state.patch_attempts.load(Ordering::SeqCst), 2);

    // 5. update_todo WITH ONLY 3.0 fields against Calx 1.x also falls back cleanly (no-op returning existing todo).
    let only3 = tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "update_todo",
                "todo_id": tid,
                "difficulty": "easy",
                "inferred_fields": ["difficulty"]
            }))?,
        )
        .await?;
    assert_eq!(only3["title"], "整理季度总结 v2");
    assert_eq!(only3["version"], 2);
    assert_eq!(state.patch_attempts.load(Ordering::SeqCst), 4);

    // 6. Genuine non-3.0 400 Bad Request must NOT retry!
    let before = state.add_attempts.load(Ordering::SeqCst);
    let err = cal
        .add_todo(&json!({ "title": "", "important": true }))
        .await
        .unwrap_err();
    // 1st call fails on `unknown field important` -> retries without `important` -> 2nd call fails on `title cannot be empty` (no 3rd retry!).
    assert_eq!(state.add_attempts.load(Ordering::SeqCst), before + 2);
    assert!(err.to_string().contains("title cannot be empty"));

    let before_plain = state.add_attempts.load(Ordering::SeqCst);
    let err_plain = cal
        .add_todo(&json!({ "title": "", "bogus_field": 1 }))
        .await
        .unwrap_err();
    assert_eq!(
        state.add_attempts.load(Ordering::SeqCst),
        before_plain + 1,
        "unknown non-Calx-3.0 field must not trigger fallback retry"
    );
    assert!(err_plain.to_string().contains("bogus_field"));

    server.abort();
    Ok(())
}

#[tokio::test]
async fn calx3_full_roundtrip_attributes_inferred_fields_daily_habits_and_flow() -> Result<()> {
    let recorded_creates: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_patches: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_daily: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_flow_dates: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let todos: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));

    let app = Router::new()
        .route(
            "/v1/flow",
            get({
                let dates = Arc::clone(&recorded_flow_dates);
                move |Query(q): Query<std::collections::HashMap<String, String>>| async move {
                    dates.lock().unwrap().push(q.get("date").cloned());
                    Json(json!({
                        "date": q.get("date").cloned().unwrap_or_else(|| "2026-12-28".into()),
                        "session": { "mode": "free" },
                        "queue": []
                    }))
                }
            }),
        )
        .route(
            "/v1/todos",
            post({
                let creates = Arc::clone(&recorded_creates);
                let todos = Arc::clone(&todos);
                move |Json(mut body): Json<Value>| async move {
                    creates.lock().unwrap().push(body.clone());
                    let mut list = todos.lock().unwrap();
                    body["id"] = json!(format!("todo_{}", list.len() + 1));
                    body["status"] = json!("todo");
                    body["version"] = json!(1);
                    list.push(body.clone());
                    (StatusCode::CREATED, Json(body))
                }
            }),
        )
        .route(
            "/v1/todos/{id}",
            get({
                let todos = Arc::clone(&todos);
                move |AxumPath(id): AxumPath<String>| async move {
                    let list = todos.lock().unwrap();
                    Json(list.iter().find(|t| t["id"] == id).cloned().unwrap())
                }
            })
            .patch({
                let patches = Arc::clone(&recorded_patches);
                let todos = Arc::clone(&todos);
                move |AxumPath(id): AxumPath<String>, Json(body): Json<Value>| async move {
                    patches.lock().unwrap().push(body.clone());
                    let mut list = todos.lock().unwrap();
                    let todo = list.iter_mut().find(|t| t["id"] == id).unwrap();
                    for (k, v) in body.as_object().unwrap() {
                        if k != "version" {
                            todo[k] = v.clone();
                        }
                    }
                    todo["version"] = json!(todo["version"].as_i64().unwrap_or(1) + 1);
                    Json(todo.clone())
                }
            }),
        )
        .route(
            "/v1/todos/{id}/daily-done",
            post({
                let daily = Arc::clone(&recorded_daily);
                let todos = Arc::clone(&todos);
                move |AxumPath(id): AxumPath<String>, Json(body): Json<Value>| async move {
                    daily.lock().unwrap().push(("daily-done".into(), body.clone()));
                    let mut list = todos.lock().unwrap();
                    let todo = list.iter_mut().find(|t| t["id"] == id).unwrap();
                    todo["daily_done_date"] =
                        json!(body.get("date").and_then(Value::as_str).unwrap_or("2026-12-28"));
                    todo["version"] = json!(todo["version"].as_i64().unwrap_or(1) + 1);
                    Json(todo.clone())
                }
            }),
        )
        .route(
            "/v1/todos/{id}/daily-skip",
            post({
                let daily = Arc::clone(&recorded_daily);
                let todos = Arc::clone(&todos);
                move |AxumPath(id): AxumPath<String>, Json(body): Json<Value>| async move {
                    daily.lock().unwrap().push(("daily-skip".into(), body.clone()));
                    let mut list = todos.lock().unwrap();
                    let todo = list.iter_mut().find(|t| t["id"] == id).unwrap();
                    todo["daily_skipped_date"] =
                        json!(body.get("date").and_then(Value::as_str).unwrap_or("2026-12-28"));
                    todo["version"] = json!(todo["version"].as_i64().unwrap_or(1) + 1);
                    Json(todo.clone())
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let cal = CalClient::new(&CalConfig {
        enabled: true,
        http_base_url: format!("http://{addr}"),
        uds_path: None,
        token: Some("agent-test".into()),
        reminder_hook: None,
    })?;
    let store = Store::open_in_memory()?;
    let tool = build_cal_tool(&store, &cal);
    let mut ctx = ToolContext::new();

    let created = tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "add_todo",
                "title": "晨跑 5 公里",
                "important": true,
                "urgent": false,
                "size": "medium",
                "difficulty": "easy",
                "repeat_rule": "[5, 1, 3]",
                "inferred_fields": ["difficulty", "important", "size"]
            }))?,
        )
        .await?;
    let tid = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["repeat_rule"], "[1,3,5]");
    assert_eq!(
        created["inferred_fields"],
        json!(["difficulty", "important", "size"])
    );

    let done_res = tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "daily_done_todo",
                "todo_id": tid,
                "date": "2026-12-28"
            }))?,
        )
        .await?;
    assert_eq!(done_res["daily_done_date"], "2026-12-28");

    let skip_res = tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "daily_skip_todo",
                "todo_id": tid,
                "date": "2026-12-29"
            }))?,
        )
        .await?;
    assert_eq!(skip_res["daily_skipped_date"], "2026-12-29");

    // Backfill/update clearing repeat_rule with "" and clearing inferred_fields with []
    let cleared = tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "update_todo",
                "todo_id": tid,
                "repeat_rule": "",
                "inferred_fields": []
            }))?,
        )
        .await?;
    assert!(cleared.get("repeat_rule").is_none());
    assert_eq!(cleared["inferred_fields"], json!([]));
    let last_patch = recorded_patches.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last_patch["repeat_rule"], Value::Null);
    assert_eq!(last_patch["inferred_fields"], json!([]));

    let flow_res = tool
        .call(
            &mut ctx,
            serde_json::from_value(json!({
                "op": "flow",
                "date": "2026-12-28"
            }))?,
        )
        .await?;
    assert_eq!(flow_res["session"]["mode"], "free");
    assert_eq!(
        recorded_flow_dates.lock().unwrap().as_slice(),
        &[Some("2026-12-28".into())]
    );

    server.abort();
    Ok(())
}
