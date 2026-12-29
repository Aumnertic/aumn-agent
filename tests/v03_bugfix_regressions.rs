use std::collections::HashMap;
use std::convert::Infallible;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use rig_core::tool::{Tool, ToolContext};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::{TcpListener, UnixStream};

use aumn_agent::cal_client::{CalClient, CalTodo, CalendarEvent, ProposalCalendarRequest};
use aumn_agent::channels::{
    CardRouter, Channel, ChannelCapabilities, ChannelRegistry, OutboundCard,
};
use aumn_agent::config::{AgentConfig, CalConfig};
use aumn_agent::hooks::{HookProbeOutcome, HookRunner, HookWakePayload};
use aumn_agent::inbox_client::{InboxClient, InboxEvent};
use aumn_agent::mailbox::{ConflictUpdateItem, MainEvent, MainMailbox};
use aumn_agent::main_agent::MainAgent;
use aumn_agent::scheduler::Scheduler;
use aumn_agent::skills::SkillRegistry;
use aumn_agent::store::{
    HookUpsert, InboundUpdateRecord, NewWakeupEvent, OutboundDeliveryRecord, PRIORITY_OUTBOX,
    Store, now_ms,
};
use aumn_agent::subagents::SubagentRuntime;
use aumn_agent::subagents::providers::ModelRegistry;
use aumn_agent::tools::workspace::ShellArgs;
use aumn_agent::tools::{ShellTool, WorkspacePolicy};
use aumn_agent::wakeup::WakeupDispatcher;

fn make_fake_jwt(exp_epoch_secs: i64, account_id: &str) -> String {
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

fn sse_text_reply(text: &str) -> String {
    let item = json!({
        "id": "msg_bugfix",
        "type": "message",
        "status": "completed",
        "role": "assistant",
        "content": [{
            "type": "output_text",
            "text": text,
            "annotations": []
        }]
    });
    let completed = json!({
        "type": "response.completed",
        "response": {
            "id": "resp_bugfix",
            "object": "response",
            "status": "completed",
            "model": "gpt-6.2-sol",
            "output": [item],
            "usage": { "input_tokens": 10, "output_tokens": 10, "total_tokens": 20 }
        }
    });
    format!("event: response.completed\ndata: {completed}\n\n")
}

fn sse_function_call(call_id: &str, name: &str, args: Value) -> String {
    let item = json!({
        "id": format!("fc_{call_id}"),
        "type": "function_call",
        "status": "completed",
        "call_id": call_id,
        "name": name,
        "arguments": serde_json::to_string(&args).unwrap()
    });
    let completed = json!({
        "type": "response.completed",
        "response": {
            "id": "resp_fc_bugfix",
            "object": "response",
            "status": "completed",
            "model": "gpt-6.2-sol",
            "output": [item]
        }
    });
    format!("event: response.completed\ndata: {completed}\n\n")
}

#[derive(Default)]
struct RecordingChannel {
    channel_name: &'static str,
    caps: ChannelCapabilities,
    default_chat: Option<String>,
    fail_on_substring: Mutex<Option<String>>,
    sent_texts: Mutex<Vec<(String, String)>>,
    sent_cards: Mutex<Vec<(String, OutboundCard)>>,
    edited_cards: Mutex<Vec<(String, String, OutboundCard)>>,
}

impl RecordingChannel {
    fn new(
        channel_name: &'static str,
        caps: ChannelCapabilities,
        default_chat: Option<&str>,
    ) -> Self {
        Self {
            channel_name,
            caps,
            default_chat: default_chat.map(ToString::to_string),
            fail_on_substring: Mutex::new(None),
            sent_texts: Mutex::new(Vec::new()),
            sent_cards: Mutex::new(Vec::new()),
            edited_cards: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Channel for RecordingChannel {
    fn name(&self) -> &'static str {
        self.channel_name
    }

    fn capabilities(&self) -> ChannelCapabilities {
        self.caps
    }

    fn default_chat_id(&self) -> Option<String> {
        self.default_chat.clone()
    }

    async fn keep_typing(&self, _chat_id: &str) -> Infallible {
        std::future::pending().await
    }

    async fn send_text(&self, chat_id: &str, text: &str) -> Result<String> {
        if let Some(sub) = self.fail_on_substring.lock().unwrap().as_deref()
            && text.contains(sub)
        {
            bail!("simulated send_text failure on `{sub}`");
        }
        let mut sent = self.sent_texts.lock().unwrap();
        sent.push((chat_id.to_string(), text.to_string()));
        Ok(format!("{}-msg-{}", self.channel_name, sent.len()))
    }

    async fn send_card(&self, chat_id: &str, card: &OutboundCard) -> Result<String> {
        if let Some(sub) = self.fail_on_substring.lock().unwrap().as_deref()
            && card.text.contains(sub)
        {
            bail!("simulated send_card failure on `{sub}`");
        }
        let mut sent = self.sent_cards.lock().unwrap();
        sent.push((chat_id.to_string(), card.clone()));
        Ok(format!("{}-card-{}", self.channel_name, sent.len()))
    }

    async fn edit_card(&self, chat_id: &str, message_id: &str, card: &OutboundCard) -> Result<()> {
        self.edited_cards.lock().unwrap().push((
            chat_id.to_string(),
            message_id.to_string(),
            card.clone(),
        ));
        Ok(())
    }

    async fn run_inbound_loop(
        self: Arc<Self>,
        _mailbox_tx: aumn_agent::mailbox::MailboxSender,
        _card_router: Arc<CardRouter>,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        shutdown.cancelled().await;
        Ok(())
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct MockTodoRecord {
    todo: CalTodo,
    external_id: Option<String>,
}

#[derive(Default, Clone)]
struct BugfixMockState {
    gemini_mode: Arc<Mutex<String>>,
    gemini_requests: Arc<Mutex<Vec<Value>>>,
    codex_mode: Arc<Mutex<String>>,
    hub_mode: Arc<Mutex<String>>,
    cal_mode: Arc<Mutex<String>>,
    inbox: Arc<Mutex<Vec<InboxEvent>>>,
    calendar: Arc<Mutex<Vec<CalendarEvent>>>,
    todos: Arc<Mutex<Vec<MockTodoRecord>>>,
    due_reminders: Arc<Mutex<Vec<Value>>>,
    remaining_todo_503s: Arc<AtomicUsize>,
    post_todo_calls: Arc<AtomicUsize>,
    patch_bodies: Arc<Mutex<Vec<Value>>>,
}

async fn start_bugfix_mock_server(state: BugfixMockState) -> Result<String> {
    let app = Router::new()
        .route(
            "/v1beta/models/{action}",
            post(
                |State(st): State<BugfixMockState>, Json(body): Json<Value>| async move {
                    st.gemini_requests.lock().unwrap().push(body.clone());
                    let mode = st.gemini_mode.lock().unwrap().clone();
                    let contents = serde_json::to_string(&body["contents"]).unwrap_or_default();
                    if contents.contains("<untrusted_background_data>") {
                        return Json(json!({
                            "candidates": [{
                                "content": { "role": "model", "parts": [{ "text": "后台通知：触发已核实完成。" }] },
                                "finishReason": "STOP"
                            }]
                        }));
                    }
                    let last_text = body["contents"]
                        .as_array()
                        .and_then(|arr| arr.last())
                        .map(|v| serde_json::to_string(v).unwrap_or_default())
                        .unwrap_or_default();

                    if mode == "p1_2_add_todo_retry" {
                        if !last_text.contains("functionResponse") {
                            return Json(json!({
                                "candidates": [{
                                    "content": {
                                        "role": "model",
                                        "parts": [{ "functionCall": { "name": "cal", "args": { "op": "add_todo", "title": "提交周报" } } }]
                                    },
                                    "finishReason": "STOP"
                                }]
                            }));
                        }
                        if last_text.contains("\"error\"") && !contents.contains("\"notes\":\"重试\"") {
                            return Json(json!({
                                "candidates": [{
                                    "content": {
                                        "role": "model",
                                        "parts": [{ "functionCall": { "name": "cal", "args": { "op": "add_todo", "title": "提交周报", "notes": "重试" } } }]
                                    },
                                    "finishReason": "STOP"
                                }]
                            }));
                        }
                        return Json(json!({
                            "candidates": [{
                                "content": { "role": "model", "parts": [{ "text": "已为您记录待办：提交周报。" }] },
                                "finishReason": "STOP"
                            }]
                        }));
                    }

                    if mode == "p1_4_create_hook" {
                        if !last_text.contains("functionResponse") {
                            return Json(json!({
                                "candidates": [{
                                    "content": {
                                        "role": "model",
                                    "parts": [{ "functionCall": {
                                        "name": "manage_hooks",
                                        "args": {
                                            "op": "upsert",
                                            "name": "sub-chat-8",
                                            "description": "Notify origin chat 8",
                                            "script": "source \"$AUMN_HOOK_RUNTIME\"\nwake \"聊天8专属告警\" '{\"item\":1}'",
                                            "poll_interval_secs": 30,
                                            "wake_prompt": "Check chat 8 event",
                                            "priority": "urgent",
                                            "debounce_ms": 0,
                                            "worker_profile": "propose"
                                        }
                                    }}]
                                    },
                                    "finishReason": "STOP"
                                }]
                            }));
                        }
                        return Json(json!({
                            "candidates": [{
                                "content": { "role": "model", "parts": [{ "text": "已为当前聊天创建监控订阅 sub-chat-8。" }] },
                                "finishReason": "STOP"
                            }]
                        }));
                    }

                    if mode == "p2_2_skill_checkpoint" {
                        if !last_text.contains("functionResponse") && !contents.contains("demo_ping") {
                            return Json(json!({
                                "candidates": [{
                                    "content": {
                                        "role": "model",
                                        "parts": [{ "functionCall": { "name": "load_skill", "args": { "name": "demo-cli" } } }]
                                    },
                                    "finishReason": "STOP"
                                }]
                            }));
                        }
                        if last_text.contains("\"name\":\"load_skill\"") {
                            return Json(json!({
                                "candidates": [{
                                    "content": {
                                        "role": "model",
                                        "parts": [{ "functionCall": { "name": "demo_ping", "args": { "msg": "checkpoint-ok" } } }]
                                    },
                                    "finishReason": "STOP"
                                }]
                            }));
                        }
                        if last_text.contains("\"name\":\"demo_ping\"") {
                            return Json(json!({
                                "candidates": [{
                                    "content": { "role": "model", "parts": [{ "text": format!("恢复执行成功：{last_text}") }] },
                                    "finishReason": "STOP"
                                }]
                            }));
                        }
                    }

                    Json(json!({
                        "candidates": [{
                            "content": { "role": "model", "parts": [{ "text": "bugfix fixture ok" }] },
                            "finishReason": "STOP"
                        }]
                    }))
                },
            ),
        )
        .route(
            "/backend-api/codex/responses",
            post(
                |State(st): State<BugfixMockState>, Json(body): Json<Value>| async move {
                    let mode = st.codex_mode.lock().unwrap().clone();
                    let input_str = serde_json::to_string(&body["input"]).unwrap_or_default();
                    let sse = if body["instructions"].to_string().contains("independently review") {
                        sse_text_reply(r#"{"allow":true,"reason":"fixture hook authorized"}"#)
                    } else if mode == "handoff_with_proposal" {
                        if !input_str.contains("call_prop_1") {
                            sse_function_call(
                                "call_prop_1",
                                "calendar_propose",
                                json!({
                                    "title": "聊天8确认日程",
                                    "start_at": "2026-12-20 15:00",
                                    "end_at": "2026-12-20 16:00"
                                }),
                            )
                        } else if !input_str.contains("call_verdict_1") {
                            sse_function_call(
                                "call_verdict_1",
                                "submit_hook_verdict",
                                json!({ "decision": "handoff", "summary": "请确认聊天8的待办日程" }),
                            )
                        } else {
                            sse_text_reply("handoff submitted")
                        }
                    } else {
                        sse_text_reply("codex ok")
                    };
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(sse))
                        .unwrap()
                },
            ),
        )
        .route(
            "/v1/consumers/{name}",
            get(|State(st): State<BugfixMockState>, AxumPath(name): AxumPath<String>| async move {
                let mode = st.hub_mode.lock().unwrap().clone();
                if mode == "503" {
                    return (StatusCode::SERVICE_UNAVAILABLE, "upstream unavailable").into_response();
                }
                if mode == "bad_json" {
                    return (StatusCode::OK, "not-valid-json").into_response();
                }
                Json(json!({ "consumer_id": name, "last_event_id": 0 })).into_response()
            }),
        )
        .route("/v1/agenda", get(|| async { Json(json!({ "events": [] })) }))
        .route(
            "/v1/inbox",
            get(|State(st): State<BugfixMockState>, Query(q): Query<HashMap<String, String>>| async move {
                let mode = st.hub_mode.lock().unwrap().clone();
                if mode == "503" {
                    return (StatusCode::SERVICE_UNAVAILABLE, "upstream unavailable").into_response();
                }
                if mode == "bad_json" {
                    return (StatusCode::OK, Json(json!({ "events": "wrong-type" }))).into_response();
                }
                let after = q.get("after_id").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
                let items: Vec<InboxEvent> = st
                    .inbox
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| e.id > after)
                    .cloned()
                    .collect();
                Json(json!({ "events": items })).into_response()
            }),
        )
        .route(
            "/v1/reminders/due",
            get(|State(st): State<BugfixMockState>| async move {
                let mode = st.cal_mode.lock().unwrap().clone();
                if mode == "503" {
                    return (StatusCode::SERVICE_UNAVAILABLE, "cal unavailable").into_response();
                }
                let reminders = st.due_reminders.lock().unwrap().clone();
                Json(json!({ "reminders": reminders })).into_response()
            }),
        )
        .route(
            "/v1/events",
            get(|State(st): State<BugfixMockState>| async move {
                let mode = st.cal_mode.lock().unwrap().clone();
                if mode == "503" {
                    return (StatusCode::SERVICE_UNAVAILABLE, "cal unavailable").into_response();
                }
                if mode == "wire_reminders" {
                    return Json(json!({"events": [{"id":"explicit", "version":1,
                        "start_at_ms": now_ms() + 60_000, "reminders":[0]}]})).into_response();
                }
                let events = st.calendar.lock().unwrap().clone();
                Json(json!({ "events": events })).into_response()
            }),
        )
        .route(
            "/v1/events/proposals",
            post(|State(st): State<BugfixMockState>, Json(body): Json<Value>| async move {
                let mut cal = st.calendar.lock().unwrap();
                let ev = CalendarEvent {
                    id: format!("ev_bug_{}", cal.len() + 1),
                    ics_uid: format!("uid_bug_{}@aumn", cal.len() + 1),
                    source: "agent".into(),
                    external_id: body.get("external_id").and_then(Value::as_str).map(ToString::to_string),
                    title: body["title"].as_str().unwrap_or("提案").to_string(),
                    description: String::new(),
                    location: body.get("location").and_then(Value::as_str).map(ToString::to_string),
                    category: "general".into(),
                    event_kind: "span".into(),
                    all_day: body.get("all_day").and_then(Value::as_bool).unwrap_or(false),
                    start_at_ms: body["start_at_ms"].as_i64().unwrap_or(0),
                    end_at_ms: body["end_at_ms"].as_i64().unwrap_or(0),
                    start_date: body.get("start_date").and_then(Value::as_str).map(ToString::to_string),
                    end_date: body.get("end_date").and_then(Value::as_str).map(ToString::to_string),
                    timezone: body
                        .get("timezone")
                        .and_then(Value::as_str)
                        .unwrap_or("Asia/Shanghai")
                        .to_string(),
                    rrule: None,
                    status: "tentative".into(),
                    priority: 2,
                    confidence: Some(0.95),
                    source_inbox_id: None,
                    source_ref: body.get("source_ref").and_then(Value::as_str).map(ToString::to_string),
                    reminders_minutes: vec![15],
                    created_by: "agent".into(),
                    version: 1,
                    created_at_ms: now_ms(),
                    updated_at_ms: now_ms(),
                };
                cal.push(ev.clone());
                Json(json!({ "event": ev }))
            }),
        )
        .route(
            "/v1/events/{id}",
            get(|State(st): State<BugfixMockState>, AxumPath(id): AxumPath<String>| async move {
                let cal = st.calendar.lock().unwrap();
                match cal.iter().find(|e| e.id == id) {
                    Some(ev) => (StatusCode::OK, Json(json!({ "event": ev }))).into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            })
            .patch(
                |State(st): State<BugfixMockState>,
                 AxumPath(id): AxumPath<String>,
                 Json(body): Json<Value>| async move {
                    st.patch_bodies.lock().unwrap().push(body.clone());
                    let mut cal = st.calendar.lock().unwrap();
                    let ev = cal.iter_mut().find(|e| e.id == id).expect("event exists");
                    if let Some(t) = body.get("title").and_then(Value::as_str) {
                        ev.title = t.to_string();
                    }
                    if let Some(sd) = body.get("start_date").and_then(Value::as_str) {
                        ev.start_date = Some(sd.to_string());
                    }
                    if let Some(ed) = body.get("end_date").and_then(Value::as_str) {
                        ev.end_date = Some(ed.to_string());
                    }
                    if let Some(s) = body.get("start_at_ms").and_then(Value::as_i64) {
                        ev.start_at_ms = s;
                    }
                    if let Some(e) = body.get("end_at_ms").and_then(Value::as_i64) {
                        ev.end_at_ms = e;
                    }
                    ev.version += 1;
                    Json(json!({ "event": ev.clone() }))
                },
            ),
        )
        .route(
            "/v1/events/{id}/{action}",
            post(
                |State(st): State<BugfixMockState>,
                 AxumPath((id, action)): AxumPath<(String, String)>| async move {
                    let mut cal = st.calendar.lock().unwrap();
                    let ev = cal.iter_mut().find(|e| e.id == id).expect("event exists");
                    ev.status = match action.as_str() {
                        "confirm" => "confirmed".into(),
                        "dismiss" => "dismissed".into(),
                        "cancel" => "cancelled".into(),
                        "restore" => "tentative".into(),
                        _ => ev.status.clone(),
                    };
                    ev.version += 1;
                    Json(json!({ "event": ev.clone() }))
                },
            ),
        )
        .route(
            "/v1/todos",
            get(
                |State(st): State<BugfixMockState>,
                 Query(q): Query<HashMap<String, String>>| async move {
                    let left = st.remaining_todo_503s.load(Ordering::SeqCst);
                    if left > 0 {
                        st.remaining_todo_503s.fetch_sub(1, Ordering::SeqCst);
                        return (StatusCode::SERVICE_UNAVAILABLE, "simulated proxy 503")
                            .into_response();
                    }
                    let ext = q.get("external_id").cloned();
                    let rows: Vec<CalTodo> = st
                        .todos
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|r| ext.as_ref().is_none_or(|k| r.external_id.as_ref() == Some(k)))
                        .map(|r| r.todo.clone())
                        .collect();
                    (StatusCode::OK, Json(json!({ "todos": rows }))).into_response()
                },
            )
            .post(|State(st): State<BugfixMockState>, Json(body): Json<Value>| async move {
                st.post_todo_calls.fetch_add(1, Ordering::SeqCst);
                let mut todos = st.todos.lock().unwrap();
                let ext = body
                    .get("external_id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                if let Some(existing) = ext.as_ref().and_then(|k| {
                    todos.iter().find(|r| r.external_id.as_ref() == Some(k))
                }) {
                    let left = st.remaining_todo_503s.load(Ordering::SeqCst);
                    if left > 0 {
                        st.remaining_todo_503s.fetch_sub(1, Ordering::SeqCst);
                        return (StatusCode::SERVICE_UNAVAILABLE, "simulated proxy 503")
                            .into_response();
                    }
                    return (StatusCode::OK, Json(existing.todo.clone())).into_response();
                }
                let todo = CalTodo {
                    id: format!("todo_{}", todos.len() + 1),
                    title: body["title"].as_str().unwrap_or("待办").to_string(),
                    notes: body
                        .get("notes")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    due_date: body
                        .get("due_date")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    due_at_ms: body.get("due_at_ms").and_then(Value::as_i64),
                    list_slug: body
                        .get("list_slug")
                        .and_then(Value::as_str)
                        .unwrap_or("inbox")
                        .to_string(),
                    parent_id: None,
                    scheduled_event_id: None,
                    goal_id: body
                        .get("goal_id")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    tracked_item_id: body
                        .get("tracked_item_id")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    priority: 2,
                    important: None,
                    urgent: None,
                    size: None,
                    difficulty: None,
                    repeat_rule: None,
                    daily_done_date: None,
                    daily_skipped_date: None,
                    inferred_fields: None,
                    status: "todo".into(),
                    completed_at_ms: None,
                    version: 1,
                };
                todos.push(MockTodoRecord {
                    todo: todo.clone(),
                    external_id: ext,
                });
                let left = st.remaining_todo_503s.load(Ordering::SeqCst);
                if left > 0 {
                    st.remaining_todo_503s.fetch_sub(1, Ordering::SeqCst);
                    return (StatusCode::SERVICE_UNAVAILABLE, "simulated proxy 503")
                        .into_response();
                }
                (StatusCode::CREATED, Json(todo)).into_response()
            }),
        )
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Ok(url)
}

fn make_bugfix_cfg(tmp: &TempDir, base_url: &str) -> Result<AgentConfig> {
    let auth_path = tmp.path().join("codex_auth.json");
    let jwt = make_fake_jwt(jiff::Timestamp::now().as_second() + 3600, "acct_bugfix");
    fs::write(
        &auth_path,
        serde_json::to_string_pretty(&json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": jwt,
                "refresh_token": "rt_bugfix_parent",
                "account_id": "acct_bugfix"
            }
        }))?,
    )?;
    let mut cfg = AgentConfig {
        db_path: tmp.path().join("agent.db"),
        prompts_dir: std::path::PathBuf::from("./config/prompts"),
        ..AgentConfig::default()
    };
    cfg.channels.telegram.enabled = true;
    cfg.models.acp_coder.default_workspace = tmp.path().to_owned();
    cfg.hub.uds_path = Some(tmp.path().join("no_hub.sock"));
    cfg.hub.http_base_url = base_url.to_string();
    cfg.cal.uds_path = Some(tmp.path().join("no_cal.sock"));
    cfg.cal.http_base_url = base_url.to_string();
    cfg.memory.repo_path = tmp.path().join("memory-repo");
    fs::create_dir_all(&cfg.memory.repo_path)?;
    cfg.hooks.state_dir = tmp.path().join("hooks");
    cfg.hooks.enabled = false;
    cfg.hooks.seed_builtins = false;
    cfg.workspace.allowed_roots = vec![tmp.path().to_path_buf()];
    cfg.models.main.provider = "gemini".into();
    cfg.models.main.api_key = Some("bugfix-gemini-key".into());
    cfg.models.main.api_base_url = base_url.to_string();
    cfg.models.main.model = "gemini-3.8-flash".into();
    cfg.models.worker.provider = "codex_oauth".into();
    cfg.models.worker.model = "gpt-6.2-sol".into();
    cfg.models.worker.codex_auth_path = auth_path;
    cfg.models.worker.codex_endpoint = format!("{base_url}/backend-api/codex/responses");
    Ok(cfg)
}

fn find_aumn_cal_bin() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("AUMN_CAL_TEST_BIN") {
        let p = PathBuf::from(raw);
        if p.is_file() {
            return p.canonicalize().ok();
        }
    }
    let fallback = Path::new(env!("CARGO_MANIFEST_DIR")).join("../aumn-cal/target/debug/aumn-cal");
    fallback
        .is_file()
        .then(|| fallback.canonicalize().ok())
        .flatten()
}

struct AumnCalDaemon {
    child: Child,
    socket: PathBuf,
}

impl Drop for AumnCalDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn spawn_real_aumn_cal(bin: &Path, dir: &Path) -> Result<AumnCalDaemon> {
    let socket = dir.join("cal.sock");
    let cfg_path = dir.join("cal.toml");
    fs::write(
        &cfg_path,
        format!(
            "listen = \"127.0.0.1:0\"\nsocket = {:?}\ndatabase = {:?}\n",
            socket.to_str().unwrap(),
            dir.join("cal.db").to_str().unwrap()
        ),
    )?;
    let mut child = Command::new(bin)
        .arg("--config")
        .arg(&cfg_path)
        .arg("serve")
        .env("AUMN_CAL_AGENT_TOKEN", "agent-test")
        .stdout(Stdio::null())
        .spawn()?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !socket.exists() {
            assert!(child.try_wait().unwrap().is_none(), "aumn-cal exited early");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(AumnCalDaemon { child, socket })
}

async fn start_uds_cal_503_proxy(
    sock: PathBuf,
    remaining_503s: Arc<AtomicUsize>,
    post_todo_calls: Arc<AtomicUsize>,
) -> Result<String> {
    #[derive(Clone)]
    struct ProxyState {
        sock: PathBuf,
        remaining_503s: Arc<AtomicUsize>,
        post_todo_calls: Arc<AtomicUsize>,
    }

    let st = ProxyState {
        sock,
        remaining_503s,
        post_todo_calls,
    };

    let handler = |State(st): State<ProxyState>, req: Request<Body>| async move {
        let method = req.method().clone();
        let uri = req.uri().clone();
        let path_q = uri
            .path_and_query()
            .map(|pq| pq.as_str().to_string())
            .unwrap_or_else(|| "/".to_string());
        if method == Method::POST && uri.path() == "/v1/todos" {
            st.post_todo_calls.fetch_add(1, Ordering::SeqCst);
        }
        let headers = req.headers().clone();
        let body_bytes = req
            .into_body()
            .collect()
            .await
            .map(|b| b.to_bytes())
            .unwrap_or_default();

        let stream = UnixStream::connect(&st.sock).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let mut builder = hyper::Request::builder()
            .method(method.clone())
            .uri(&path_q)
            .header(hyper::header::HOST, "localhost");
        for name in [
            hyper::header::AUTHORIZATION,
            hyper::header::CONTENT_TYPE,
            hyper::header::HeaderName::from_static("idempotency-key"),
        ] {
            if let Some(val) = headers.get(&name) {
                builder = builder.header(name, val);
            }
        }
        let fwd_req = builder.body(Full::new(body_bytes)).unwrap();
        let fwd_resp = sender.send_request(fwd_req).await.unwrap();
        let status = fwd_resp.status();
        let resp_bytes = fwd_resp.into_body().collect().await.unwrap().to_bytes();

        if uri.path().starts_with("/v1/todos") {
            let left = st.remaining_503s.load(Ordering::SeqCst);
            if left > 0 {
                st.remaining_503s.fetch_sub(1, Ordering::SeqCst);
                return Response::builder()
                    .status(StatusCode::SERVICE_UNAVAILABLE)
                    .body(Body::from("proxy 503 after upstream"))
                    .unwrap();
            }
        }

        Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(Body::from(resp_bytes))
            .unwrap()
    };

    let app = Router::new()
        .route("/v1/todos", get(handler).post(handler))
        .route("/v1/todos/{id}", get(handler))
        .route("/v1/events", get(handler).post(handler))
        .route("/v1/events/{id}", get(handler).patch(handler))
        .route("/v1/events/{id}/{action}", post(handler))
        .route("/v1/events/proposals", post(handler))
        .with_state(st);

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Ok(url)
}

#[tokio::test]
async fn p1_1_leased_outbox_defers_wakeup_until_lease_expires_and_delivers() -> Result<()> {
    let state = BugfixMockState::default();
    let url = start_bugfix_mock_server(state).await?;
    let tmp = TempDir::new()?;
    let cfg = make_bugfix_cfg(&tmp, &url)?;
    let store = Store::open(&cfg.db_path)?;
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let models = ModelRegistry::new(cfg.clone());
    let (tx, _rx) = MainMailbox::channel(16);
    let workers = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        tx,
    );
    let channel = Arc::new(RecordingChannel::new(
        "telegram",
        ChannelCapabilities::default(),
        Some("10001"),
    ));
    let cards = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
    let runner = HookRunner::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        Arc::clone(workers.skills()),
        Arc::clone(workers.memory()),
        Arc::new(WorkspacePolicy::new(&cfg)),
    )?;
    let main = Arc::new(
        MainAgent::new(
            cfg.clone(),
            store.clone(),
            inbox,
            cal,
            models,
            workers,
            channel.clone(),
            cards,
        )
        .with_hook_runner(Arc::clone(&runner)),
    );
    let dispatcher = WakeupDispatcher::new(cfg.clone(), store.clone(), Arc::clone(&main), runner);

    let delivery_id = "out_lease_p1_1";
    store.insert_outbound_delivery(&OutboundDeliveryRecord {
        delivery_id: delivery_id.into(),
        kind: "chat_reply".into(),
        payload_json: json!({ "chat_id": "10001", "text": "租约到期后应投递" }).to_string(),
        status: "pending".into(),
        created_at_ms: now_ms(),
        updated_at_ms: now_ms(),
    })?;
    store.enqueue_wakeup_event(&NewWakeupEvent {
        event_id: format!("outbox:{delivery_id}"),
        source_kind: "outbox_delivery".into(),
        priority: PRIORITY_OUTBOX,
        channel: Some("telegram".into()),
        chat_id: Some("10001".into()),
        coalesce_key: None,
        respect_quiet: false,
        payload_json: json!({ "delivery_id": delivery_id }).to_string(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(now_ms()),
    })?;

    // Old crashed process still holds a 150ms lease on the outbox delivery.
    {
        let raw = rusqlite::Connection::open(&cfg.db_path)?;
        let lease_until = now_ms() + 150;
        let updated = raw.execute(
            "UPDATE outbound_deliveries SET claim_token = 'crashed-proc-token', claim_until_ms = ?2 WHERE delivery_id = ?1",
            rusqlite::params![delivery_id, lease_until],
        )?;
        assert_eq!(updated, 1);
    }

    // New process runs dispatcher while lease is still active: must DEFER, NOT mark done!
    assert!(dispatcher.process_one_due_for_test(now_ms(), false).await?);
    assert!(channel.sent_texts.lock().unwrap().is_empty());
    assert!(store.is_outbox_pending(delivery_id)?);
    let wk = store
        .get_wakeup_event(&format!("outbox:{delivery_id}"))?
        .expect("wakeup present");
    assert_eq!(wk.status, "pending");
    assert!(wk.available_at_ms >= now_ms());

    // Wait until the 150ms lease expires, then process due wakeup.
    tokio::time::sleep(Duration::from_millis(180)).await;
    assert!(
        dispatcher
            .process_one_due_for_test(now_ms() + 1_000, false)
            .await?
    );
    assert!(store.is_outbox_sent(delivery_id)?);
    assert!(!store.is_outbox_pending(delivery_id)?);
    assert_eq!(
        store
            .get_wakeup_event(&format!("outbox:{delivery_id}"))?
            .unwrap()
            .status,
        "done"
    );
    assert_eq!(channel.sent_texts.lock().unwrap().len(), 1);

    // Re-enqueuing an already sent outbox must not re-arm or duplicate.
    assert!(!store.enqueue_wakeup_event(&NewWakeupEvent {
        event_id: format!("outbox:{delivery_id}"),
        source_kind: "outbox_delivery".into(),
        priority: PRIORITY_OUTBOX,
        channel: Some("telegram".into()),
        chat_id: Some("10001".into()),
        coalesce_key: None,
        respect_quiet: false,
        payload_json: json!({ "delivery_id": delivery_id }).to_string(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(now_ms()),
    })?);
    Ok(())
}

#[tokio::test]
async fn p1_2_todo_retry_within_same_inbound_turn_creates_only_one_todo() -> Result<()> {
    let state = BugfixMockState::default();
    *state.gemini_mode.lock().unwrap() = "p1_2_add_todo_retry".into();
    let llm_url = start_bugfix_mock_server(state.clone()).await?;
    let tmp = TempDir::new()?;

    // Exercise real aumn-cal behind our 503 proxy when available, or mock /v1/todos otherwise.
    let remaining_503s = Arc::new(AtomicUsize::new(2));
    let post_todo_calls = Arc::new(AtomicUsize::new(0));
    let (_real_cal_guard, cal_url) = if let Some(bin) = find_aumn_cal_bin() {
        let cal_dir = TempDir::new_in("/tmp")?;
        let daemon = spawn_real_aumn_cal(&bin, cal_dir.path()).await?;
        let proxy_url = start_uds_cal_503_proxy(
            daemon.socket.clone(),
            Arc::clone(&remaining_503s),
            Arc::clone(&post_todo_calls),
        )
        .await?;
        (Some((daemon, cal_dir)), proxy_url)
    } else {
        state.remaining_todo_503s.store(2, Ordering::SeqCst);
        (None, llm_url.clone())
    };

    let mut cfg = make_bugfix_cfg(&tmp, &llm_url)?;
    cfg.cal = CalConfig {
        http_base_url: cal_url,
        uds_path: None,
        token: Some("agent-test".into()),
        ..CalConfig::default()
    };

    let store = Store::open(&cfg.db_path)?;
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let models = ModelRegistry::new(cfg.clone());
    let (tx, _rx) = MainMailbox::channel(16);
    let workers = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        tx,
    );
    let channel = Arc::new(RecordingChannel::new(
        "telegram",
        ChannelCapabilities::default(),
        Some("10001"),
    ));
    let cards = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
    let main = MainAgent::new(
        cfg,
        store.clone(),
        inbox,
        cal.clone(),
        models,
        workers,
        channel,
        cards,
    );

    store.enqueue_inbound_update(&InboundUpdateRecord {
        channel: "telegram".into(),
        update_id: 201,
        kind: "message".into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        callback_id: None,
        payload_text: "记一下待办：提交周报".into(),
        status: "pending".into(),
        created_at_ms: now_ms(),
        updated_at_ms: now_ms(),
    })?;

    main.handle_event(MainEvent::UserChat {
        channel: "telegram".into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        text: "记一下待办：提交周报".into(),
        inbound_update_id: Some(201),
    })
    .await?;

    // Turn 1 wrote todo before proxy returned 503; turn 2 retried add_todo and reconciled via external_id!
    let listed = cal.list_todos(None, None).await?;
    let todos = listed["todos"].as_array().expect("todos list");
    assert_eq!(todos.len(), 1, "expected exactly 1 Todo, got: {listed}");
    assert_eq!(todos[0]["title"], "提交周报");
    let posts = if state.todos.lock().unwrap().is_empty() {
        post_todo_calls.load(Ordering::SeqCst)
    } else {
        state.post_todo_calls.load(Ordering::SeqCst)
    };
    assert_eq!(
        posts, 1,
        "retrying add_todo after uncertain 503 must reconcile instead of POSTing twice"
    );
    Ok(())
}

#[tokio::test]
async fn a_legacy_todo_checkpoint_recovers_the_original_write_and_confirmation_card() -> Result<()>
{
    use rig_agent::run::{AgentRun, AgentRunStep, ModelTurn, TurnPolicy};
    use rig_core::completion::Usage;
    use rig_core::message::{AssistantContent, AssistantMessage};

    let state = BugfixMockState::default();
    let url = start_bugfix_mock_server(state.clone()).await?;
    let tmp = TempDir::new()?;
    let cfg = make_bugfix_cfg(&tmp, &url)?;
    let store = Store::open(&cfg.db_path)?;
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let models = ModelRegistry::new(cfg.clone());
    let (tx, _rx) = MainMailbox::channel(8);
    let workers = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        tx,
    );
    let channel = Arc::new(RecordingChannel::new(
        "telegram",
        ChannelCapabilities::default(),
        Some("10001"),
    ));
    let cards = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
    let db = cfg.db_path.clone();
    let main = MainAgent::new(
        cfg,
        store.clone(),
        inbox,
        cal,
        models,
        workers,
        channel.clone(),
        cards,
    );

    for (id, op, status, pending_card) in [
        (211, "add_todo", "todo", false),
        (212, "propose_todo", "tentative", true),
        (213, "propose_todo", "tentative", false),
    ] {
        let title = format!("Legacy todo {id}");
        let mut run = AgentRun::new(title.as_str()).max_turns(4);
        assert!(matches!(run.next_step()?, AgentRunStep::CallModel { .. }));
        run.model_response(ModelTurn::new(
            AssistantMessage::default(),
            vec![AssistantContent::tool_call(
                "original-call",
                "cal".try_into()?,
                json!({"op": op, "title": title}),
            )],
            Usage::default(),
            TurnPolicy::new(["cal".into()].into(), None, None)?,
            json!({}),
        ))?;
        let position = format!("inbound:telegram:{id}:turn:{}:tool:0", run.turn());
        let todo: CalTodo = serde_json::from_value(
            json!({"id":format!("existing-{id}"), "title":title, "status":status}),
        )?;
        state.todos.lock().unwrap().push(MockTodoRecord {
            todo: todo.clone(),
            external_id: Some(position.clone()),
        });
        store.enqueue_inbound_update(&InboundUpdateRecord {
            channel: "telegram".into(),
            update_id: id,
            kind: "message".into(),
            chat_id: "10001".into(),
            user_id: "777".into(),
            callback_id: None,
            payload_text: title.clone(),
            status: "pending".into(),
            created_at_ms: now_ms(),
            updated_at_ms: now_ms(),
        })?;
        let checkpoint = json!({"user_input":title, "run":run, "next_tool":0}).to_string();
        rusqlite::Connection::open(&db)?.execute(
            "UPDATE inbound_updates SET turn_json=?1 WHERE channel='telegram' AND update_id=?2",
            rusqlite::params![checkpoint, id],
        )?;
        let pending = format!("pending_todo_card:{position}");
        if pending_card {
            store.set_kv(
                &pending,
                &json!({"chat_id":"10001", "todo":todo}).to_string(),
            )?;
        }
        main.handle_event(MainEvent::UserChat {
            channel: "telegram".into(),
            chat_id: "10001".into(),
            user_id: "777".into(),
            text: title,
            inbound_update_id: Some(id),
        })
        .await?;
        assert!(!store.is_inbound_update_pending("telegram", id)?);
        assert!(store.get_kv(&pending)?.is_none());
        assert!(
            state
                .gemini_requests
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .to_string()
                .contains(&format!("existing-{id}"))
        );
    }
    assert_eq!(state.post_todo_calls.load(Ordering::SeqCst), 0);
    assert_eq!(channel.sent_cards.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn p1_3_cross_timezone_all_day_conflict_card_matches_patched_dates() -> Result<()> {
    let state = BugfixMockState::default();
    let mock_url = start_bugfix_mock_server(state.clone()).await?;
    let tmp = TempDir::new()?;

    let (_real_cal_guard, cal_url) = if let Some(bin) = find_aumn_cal_bin() {
        let cal_dir = TempDir::new_in("/tmp")?;
        let daemon = spawn_real_aumn_cal(&bin, cal_dir.path()).await?;
        let proxy_url = start_uds_cal_503_proxy(
            daemon.socket.clone(),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        )
        .await?;
        (Some((daemon, cal_dir)), proxy_url)
    } else {
        (None, mock_url.clone())
    };

    let mut cfg = make_bugfix_cfg(&tmp, &mock_url)?;
    cfg.timezone = "Asia/Shanghai".into();
    cfg.cal = CalConfig {
        http_base_url: cal_url.clone(),
        uds_path: None,
        token: Some("agent-test".into()),
        ..CalConfig::default()
    };

    let store = Store::open(&cfg.db_path)?;
    let cal = CalClient::new(&cfg.cal)?;
    let channel = Arc::new(RecordingChannel::new(
        "telegram",
        ChannelCapabilities::default(),
        Some("10001"),
    ));
    let cards = CardRouter::new(store.clone(), cal.clone(), &cfg.timezone);
    let (tx, _rx) = MainMailbox::channel(8);

    // Seed an all-day confirmed event in America/Los_Angeles (2026-12-10 -> 2026-12-11).
    let la_tz = jiff::tz::TimeZone::get("America/Los_Angeles")?;
    let la_start = jiff::civil::date(2026, 12, 10)
        .at(0, 0, 0, 0)
        .to_zoned(la_tz.clone())?
        .timestamp()
        .as_millisecond();
    let la_end = jiff::civil::date(2026, 12, 11)
        .at(0, 0, 0, 0)
        .to_zoned(la_tz)?
        .timestamp()
        .as_millisecond();

    let created_ev = if find_aumn_cal_bin().is_some() {
        cal.create_direct_event(&aumn_agent::cal_client::DirectCalendarRequest {
            external_id: Some("la-allday-1".into()),
            title: "LA 全体假期".into(),
            description: None,
            location: None,
            category: "personal".into(),
            event_kind: "span".into(),
            all_day: true,
            start_at_ms: la_start,
            end_at_ms: la_end,
            timezone: "America/Los_Angeles".into(),
            reminders_minutes: vec![],
        })
        .await?
    } else {
        let ev = CalendarEvent {
            id: "ev_la_1".into(),
            ics_uid: "la1@aumn".into(),
            source: "agent".into(),
            external_id: Some("la-allday-1".into()),
            title: "LA 全体假期".into(),
            description: String::new(),
            location: None,
            category: "personal".into(),
            event_kind: "span".into(),
            all_day: true,
            start_at_ms: la_start,
            end_at_ms: la_end,
            start_date: Some("2026-12-10".into()),
            end_date: Some("2026-12-11".into()),
            timezone: "America/Los_Angeles".into(),
            rrule: None,
            status: "confirmed".into(),
            priority: 2,
            confidence: None,
            source_inbox_id: None,
            source_ref: None,
            reminders_minutes: vec![],
            created_by: "agent".into(),
            version: 1,
            created_at_ms: now_ms(),
            updated_at_ms: now_ms(),
        };
        state.calendar.lock().unwrap().push(ev.clone());
        ev
    };

    let conflict = ConflictUpdateItem {
        existing_event_id: created_ev.id.clone(),
        existing_title: created_ev.title.clone(),
        proposed_change: "调整为 12月12日全天".into(),
        source_inbox_id: None,
        new_title: None,
        new_location: None,
        new_start_at_rfc3339: Some("2026-12-12T00:00:00+08:00".into()),
        new_end_at_rfc3339: Some("2026-12-13T00:00:00+08:00".into()),
        cancel_event: false,
    };

    let _card_id = cards
        .send_conflict_update_card(channel.as_ref(), "10001", "la-conflict", &conflict)
        .await?;
    let (cb, card_text) = {
        let sent = channel.sent_cards.lock().unwrap();
        (
            sent[0].1.rows[0][0].callback_data.clone(),
            sent[0].1.text.clone(),
        )
    };
    assert!(
        card_text.contains("新日期 2026-12-12 — 2026-12-13"),
        "preview card must show 新日期 2026-12-12 — 2026-12-13, got:\n{card_text}"
    );

    let toast = cards
        .handle_callback(channel.as_ref(), "777", &cb, &tx)
        .await?;
    assert_eq!(toast, "已应用日程变更");

    let updated = cal.get_event(&created_ev.id).await?;
    assert_eq!(updated.start_date.as_deref(), Some("2026-12-12"));
    assert_eq!(updated.end_date.as_deref(), Some("2026-12-13"));
    let edited_text = channel.edited_cards.lock().unwrap()[0].2.text.clone();
    assert!(edited_text.contains("2026-12-12 — 2026-12-13（全天）"));
    Ok(())
}

#[tokio::test]
async fn p1_4_custom_hook_routes_handoff_and_cards_to_origin_chat() -> Result<()> {
    let state = BugfixMockState::default();
    *state.gemini_mode.lock().unwrap() = "p1_4_create_hook".into();
    *state.codex_mode.lock().unwrap() = "handoff_with_proposal".into();
    let url = start_bugfix_mock_server(state).await?;
    let tmp = TempDir::new()?;
    let mut cfg = make_bugfix_cfg(&tmp, &url)?;
    cfg.hooks.enabled = true;
    cfg.patrol.quiet_hours_start = "00:00".into();
    cfg.patrol.quiet_hours_end = "00:00".into();

    let store = Store::open(&cfg.db_path)?;
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let models = ModelRegistry::new(cfg.clone());
    let (tx, _rx) = MainMailbox::channel(16);
    let workers = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        tx,
    );
    // Default chat is "7", while subscription is created from chat "8"!
    let channel = Arc::new(RecordingChannel::new(
        "telegram",
        ChannelCapabilities::default(),
        Some("7"),
    ));
    let cards = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
    let runner = HookRunner::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        Arc::clone(workers.skills()),
        Arc::clone(workers.memory()),
        Arc::new(WorkspacePolicy::new(&cfg)),
    )?;
    let main = Arc::new(
        MainAgent::new(
            cfg.clone(),
            store.clone(),
            inbox,
            cal,
            models,
            workers,
            channel.clone(),
            cards,
        )
        .with_hook_runner(Arc::clone(&runner)),
    );
    let dispatcher =
        WakeupDispatcher::new(cfg, store.clone(), Arc::clone(&main), Arc::clone(&runner));

    store.enqueue_inbound_update(&InboundUpdateRecord {
        channel: "telegram".into(),
        update_id: 401,
        kind: "message".into(),
        chat_id: "8".into(),
        user_id: "777".into(),
        callback_id: None,
        payload_text: "请帮我创建聊天8监控".into(),
        status: "pending".into(),
        created_at_ms: now_ms(),
        updated_at_ms: now_ms(),
    })?;
    main.handle_event(MainEvent::UserChat {
        channel: "telegram".into(),
        chat_id: "8".into(),
        user_id: "777".into(),
        text: "请帮我创建聊天8监控".into(),
        inbound_update_id: Some(401),
    })
    .await?;

    let hook = store.get_hook("sub-chat-8")?.expect("hook persisted");
    assert!(!hook.builtin);
    assert_eq!(hook.target_channel.as_deref(), Some("telegram"));
    assert_eq!(hook.target_chat_id.as_deref(), Some("8"));

    let run = runner.run_hook_once("sub-chat-8", true).await?;
    let wake_id = run.enqueued_wakeup_id.expect("hook_wake enqueued");
    let wake_row = store.get_wakeup_event(&wake_id)?.unwrap();
    assert_eq!(wake_row.channel.as_deref(), Some("telegram"));
    assert_eq!(wake_row.chat_id.as_deref(), Some("8"));

    // Process hook_wake -> worker_handoff -> deliver to chat 8 (NOT default chat 7!)
    assert!(
        dispatcher
            .process_one_due_for_test(now_ms() + 1_000, false)
            .await?
    );
    let handoff_row = store
        .get_wakeup_event(&format!("handoff:{}", run.run_id))?
        .expect("worker_handoff enqueued");
    assert_eq!(handoff_row.channel.as_deref(), Some("telegram"));
    assert_eq!(handoff_row.chat_id.as_deref(), Some("8"));

    assert!(
        dispatcher
            .process_one_due_for_test(now_ms() + 2_000, false)
            .await?
    );
    let texts = channel.sent_texts.lock().unwrap();
    let sent_cards = channel.sent_cards.lock().unwrap();
    assert!(texts.iter().all(|(cid, _)| cid == "8"));
    assert!(texts.iter().any(|(cid, _)| cid == "8"));
    assert_eq!(sent_cards.len(), 1);
    assert_eq!(sent_cards[0].0, "8");
    Ok(())
}

#[tokio::test]
async fn p1_5_workspace_default_roots_custom_hook_sandbox_and_token_scrubbing() -> Result<()> {
    const CHILD: &str = "AUMN_TEST_WORKSPACE_TOKEN_SCRUBBING_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let out = tokio::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "p1_5_workspace_default_roots_custom_hook_sandbox_and_token_scrubbing",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("AUMN_CAL_AGENT_TOKEN", "sentinel-cal-agent-token")
            .env("TELEGRAM_BOT_TOKEN", "sentinel-telegram-token")
            .output()
            .await?;
        assert!(
            out.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return Ok(());
    }
    assert_eq!(
        std::env::var("AUMN_CAL_AGENT_TOKEN")?,
        "sentinel-cal-agent-token"
    );
    assert_eq!(
        std::env::var("TELEGRAM_BOT_TOKEN")?,
        "sentinel-telegram-token"
    );
    let state = BugfixMockState::default();
    let url = start_bugfix_mock_server(state).await?;
    let tmp = TempDir::new()?;
    let skills_dir = tmp.path().join("skills");
    let skill_dir = skills_dir.join("env-probe");
    fs::create_dir_all(&skill_dir)?;
    let skill_script = skill_dir.join("probe.sh");
    fs::write(
        &skill_script,
        "#!/bin/bash\nset -eu\nprintf '{\"agent_tok\":\"%s\",\"tg_tok\":\"%s\"}' \"${AUMN_CAL_AGENT_TOKEN:-}\" \"${TELEGRAM_BOT_TOKEN:-}\"\n",
    )?;
    fs::set_permissions(&skill_script, fs::Permissions::from_mode(0o755))?;
    fs::write(
        skill_dir.join("SKILL.md"),
        r#"---
name: env-probe
description: Probe scrubbed subprocess env
allowed_roles: [main]
tools:
  - name: env_probe
    description: Print env tokens if present
    script: probe.sh
    parameters:
      type: object
      properties: {}
---
Use `env_probe`.
"#,
    )?;

    let mut cfg = make_bugfix_cfg(&tmp, &url)?;
    // Explicitly test default derived roots when BOTH allowed_roots lists are empty and unrestricted shell is false!
    cfg.workspace.allowed_roots = Vec::new();
    cfg.inspect.allowed_roots = Vec::new();
    cfg.workspace.main_mode = aumn_agent::config::MainMode::WorkspaceWrite;
    cfg.skills.dir = skills_dir;
    cfg.hub.token = Some("hub-secret-token".into());
    cfg.cal.token = Some("cal-secret-token".into());

    let store = Store::open(&cfg.db_path)?;
    // Touch db_path so it exists for read-denial check.
    let db_canon = cfg.db_path.canonicalize()?;
    let policy = Arc::new(WorkspacePolicy::new(&cfg));
    let shell = ShellTool {
        policy: Arc::clone(&policy),
        store: Some(store.clone()),
    };
    let mut ctx = ToolContext::new();

    // 1. Default-root sandbox denies reading private db_path and scrubs AUMN_CAL_AGENT_TOKEN.
    let out = shell
        .call(
            &mut ctx,
            ShellArgs {
                command: format!(
                    "printf 'TOK=%s|%s;' \"${{AUMN_CAL_AGENT_TOKEN:-}}\" \"${{TELEGRAM_BOT_TOKEN:-}}\"; cat {:?}",
                    db_canon
                ),
                cwd: None,
                timeout_secs: Some(5),
            },
        )
        .await?;
    assert_eq!(out["stdout"], "TOK=|;");
    assert_ne!(
        out["exit_code"].as_i64().unwrap_or(0),
        0,
        "default derived roots must still enforce sandbox against private db_path: {out}"
    );

    // 2. Executable Skill subprocess ALSO scrubs AUMN_CAL_AGENT_TOKEN and TELEGRAM_BOT_TOKEN.
    let skills = Arc::new(SkillRegistry::scan(&cfg.skills));
    let dyn_tool = skills.build_dynamic_tool("env-probe", "env_probe")?;
    let skill_out = dyn_tool.run(json!({})).await?;
    let parsed_skill = skill_out.as_json().expect("json output");
    assert_eq!(parsed_skill["agent_tok"], "");
    assert_eq!(parsed_skill["tg_tok"], "");

    // 3. Custom non-builtin Hook runs inside sandbox without Hub/Cal tokens & can still wake over FD 3 + state file.
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let models = ModelRegistry::new(cfg.clone());
    let (tx, _rx) = MainMailbox::channel(8);
    let workers = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        tx,
    );
    let runner = HookRunner::new(
        cfg.clone(),
        store.clone(),
        inbox,
        cal,
        models,
        skills,
        Arc::clone(workers.memory()),
        policy,
    )?;
    store.upsert_hook_once(
        None,
        &HookUpsert {
            name: "custom-sandbox-test".into(),
            description: "Check sandbox + scrubbed env".into(),
            script: format!(
                "source \"$AUMN_HOOK_RUNTIME\"\n\
                 if cat {:?} >/dev/null 2>&1; then\n\
                   echo 'SECURITY_BREACH' >&2; exit 1\n\
                 fi\n\
                 echo ok > \"$AUMN_HOOK_STATE_FILE\"\n\
                 PAYLOAD=$(python3 -c 'import json,os; print(json.dumps({{\"agent\":os.environ.get(\"AUMN_CAL_AGENT_TOKEN\",\"\"),\"cal\":os.environ.get(\"AUMN_CAL_TOKEN\",\"\"),\"hub\":os.environ.get(\"AUMN_HUB_TOKEN\",\"\")}}))')\n\
                 wake \"sandbox-checked\" \"$PAYLOAD\"",
                db_canon
            ),
            poll_interval_secs: 60,
            wake_prompt: "verify".into(),
            priority: "routine".into(),
            debounce_ms: 0,
            worker_profile: "readonly".into(),
            expires_at_ms: None,
            max_consecutive_failures: 3,
            target_channel: None,
            target_chat_id: None,
        },
    )?;

    let res = runner.run_hook_once("custom-sandbox-test", true).await?;
    let HookProbeOutcome::Wake { payload, .. } = res.outcome else {
        panic!(
            "expected Wake from custom sandboxed hook, got {:?}",
            res.outcome
        );
    };
    assert_eq!(payload["agent"], "");
    assert_eq!(payload["cal"], "");
    assert_eq!(payload["hub"], "");
    assert_eq!(
        fs::read_to_string(runner.state_file_for("custom-sandbox-test"))?.trim(),
        "ok"
    );
    Ok(())
}

#[tokio::test]
async fn p2_1_degraded_card_retry_same_inbound_id_does_not_reverse_action() -> Result<()> {
    let state = BugfixMockState::default();
    let url = start_bugfix_mock_server(state.clone()).await?;
    let tmp = TempDir::new()?;
    let cfg = make_bugfix_cfg(&tmp, &url)?;
    let store = Store::open(&cfg.db_path)?;
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let models = ModelRegistry::new(cfg.clone());
    let (tx, _rx) = MainMailbox::channel(8);
    let workers = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        tx,
    );
    let channel = Arc::new(RecordingChannel::new(
        "onebot",
        ChannelCapabilities {
            native_buttons: false,
            editable_cards: false,
            typing_indicator: false,
        },
        Some("qq-888"),
    ));
    let channels = ChannelRegistry::new(channel.clone() as Arc<dyn Channel>);
    let cards = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
    let main = MainAgent::with_channels(
        cfg,
        store.clone(),
        inbox,
        cal.clone(),
        models,
        workers,
        channels,
        Arc::clone(&cards),
    );

    let proposal = cal
        .propose_event(&ProposalCalendarRequest {
            external_id: Some("p2-1-proposal".into()),
            title: "项目对齐会".into(),
            description: None,
            location: Some("Zoom".into()),
            category: "meeting".into(),
            event_kind: "span".into(),
            all_day: false,
            start_at_ms: now_ms() + 3_600_000,
            end_at_ms: now_ms() + 7_200_000,
            timezone: "Asia/Shanghai".into(),
            confidence: Some(0.9),
            source_inbox_id: None,
        })
        .await?;
    cards
        .send_tentative_proposal_card(channel.as_ref(), "qq-888", &proposal)
        .await?;
    assert_eq!(channel.sent_texts.lock().unwrap().len(), 1);

    // Fail delivery ONLY when sending the confirmation receipt ("已确认入日历") so DB reaches confirmed v2
    // while inbound_update 501 remains pending for retry!
    *channel.fail_on_substring.lock().unwrap() = Some("已确认入日历".into());
    store.enqueue_inbound_update(&InboundUpdateRecord {
        channel: "onebot".into(),
        update_id: 501,
        kind: "message".into(),
        chat_id: "qq-888".into(),
        user_id: "u1".into(),
        callback_id: None,
        payload_text: "1".into(),
        status: "pending".into(),
        created_at_ms: now_ms(),
        updated_at_ms: now_ms(),
    })?;
    let first_err = main
        .handle_event(MainEvent::UserChat {
            channel: "onebot".into(),
            chat_id: "qq-888".into(),
            user_id: "u1".into(),
            text: "1".into(),
            inbound_update_id: Some(501),
        })
        .await;
    assert!(first_err.is_err());
    let mid = cal.get_event(&proposal.id).await?;
    assert_eq!(mid.status, "confirmed");
    assert_eq!(mid.version, 2);
    assert!(store.is_inbound_update_pending("onebot", 501)?);

    // Clear send failure and retry the SAME inbound_update_id 501 ("1").
    // Must send the confirmed receipt and KEEP confirmed v2 (NOT undo to tentative v3!).
    *channel.fail_on_substring.lock().unwrap() = None;
    main.handle_event(MainEvent::UserChat {
        channel: "onebot".into(),
        chat_id: "qq-888".into(),
        user_id: "u1".into(),
        text: "1".into(),
        inbound_update_id: Some(501),
    })
    .await?;

    let final_ev = cal.get_event(&proposal.id).await?;
    assert_eq!(final_ev.status, "confirmed");
    assert_eq!(final_ev.version, 2);
    assert!(!store.is_inbound_update_pending("onebot", 501)?);
    let sent = channel.sent_texts.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(sent[1].1.contains("已确认入日历"));
    Ok(())
}

#[tokio::test]
async fn p2_2_resumed_checkpoint_after_4h_keeps_session_and_unlocked_skill_then_rotates_next_turn()
-> Result<()> {
    let state = BugfixMockState::default();
    *state.gemini_mode.lock().unwrap() = "p2_2_skill_checkpoint".into();
    let url = start_bugfix_mock_server(state.clone()).await?;
    let tmp = TempDir::new()?;
    let skills_dir = tmp.path().join("skills");
    let skill_dir = skills_dir.join("demo-cli");
    fs::create_dir_all(&skill_dir)?;
    let started_flag = tmp.path().join("ping.started");
    let wait_flag = tmp.path().join("ping.wait");
    fs::write(&wait_flag, "1")?;
    let script_path = skill_dir.join("ping.sh");
    fs::write(
        &script_path,
        format!(
            "#!/bin/bash\nset -eu\ntouch {started:?}\nif [ -f {wait:?} ]; then\n  sleep 10\nfi\nprintf '{{\"pong\":\"resumed\"}}'\n",
            wait = wait_flag,
            started = started_flag,
        ),
    )?;
    fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))?;
    fs::write(
        skill_dir.join("SKILL.md"),
        r#"---
name: demo-cli
description: Checkpoint resume skill
allowed_roles: [main]
tools:
  - name: demo_ping
    description: Ping tool
    script: ping.sh
    parameters:
      type: object
      properties:
        msg:
          type: string
      required: [msg]
---
Use `demo_ping`.
"#,
    )?;

    let mut cfg = make_bugfix_cfg(&tmp, &url)?;
    cfg.skills.dir = skills_dir;
    cfg.models.main.session_idle_rotation_secs = 4 * 3600;
    let store = Store::open(&cfg.db_path)?;

    let build_agent = |store_clone: Store| -> Result<Arc<MainAgent>> {
        let inbox = InboxClient::new(&cfg.hub);
        let cal = CalClient::new(&cfg.cal)?;
        let models = ModelRegistry::new(cfg.clone());
        let (tx, _rx) = MainMailbox::channel(16);
        let workers = SubagentRuntime::new(
            cfg.clone(),
            store_clone.clone(),
            inbox.clone(),
            cal.clone(),
            models.clone(),
            tx,
        );
        let channel = Arc::new(RecordingChannel::new(
            "telegram",
            ChannelCapabilities::default(),
            Some("10001"),
        ));
        let cards = Arc::new(CardRouter::new(
            store_clone.clone(),
            cal.clone(),
            &cfg.timezone,
        ));
        Ok(Arc::new(MainAgent::new(
            cfg.clone(),
            store_clone,
            inbox,
            cal,
            models,
            workers,
            channel,
            cards,
        )))
    };

    // Enqueue inbound 701 and simulate daemon stopping WHILE demo_ping (an unlocked Skill tool) is mid-execution!
    store.enqueue_inbound_update(&InboundUpdateRecord {
        channel: "telegram".into(),
        update_id: 701,
        kind: "message".into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        callback_id: None,
        payload_text: "请执行技能".into(),
        status: "pending".into(),
        created_at_ms: now_ms(),
        updated_at_ms: now_ms(),
    })?;

    let main1 = build_agent(store.clone())?;
    let turn_fut = tokio::spawn(async move {
        main1
            .handle_event(MainEvent::UserChat {
                channel: "telegram".into(),
                chat_id: "10001".into(),
                user_id: "777".into(),
                text: "请执行技能".into(),
                inbound_update_id: Some(701),
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !started_flag.exists() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await?;
    turn_fut.abort();
    let _ = turn_fut.await;
    fs::remove_file(&wait_flag)?;
    fs::remove_file(&started_flag)?;
    store.release_inbound_update_claim("telegram", 701)?;

    // Simulate >4 hours downtime before daemon restarts.
    let stale_ms = now_ms() - 5 * 3_600_000;
    {
        let raw = rusqlite::Connection::open(&cfg.db_path)?;
        raw.execute(
            "UPDATE chat_sessions SET last_active_at_ms = ?1",
            [stale_ms],
        )?;
        raw.execute(
            "UPDATE inbound_updates SET created_at_ms = ?1 WHERE channel = 'telegram' AND update_id = 701",
            [stale_ms],
        )?;
    }

    // Resume the same session and report the interrupted script without starting it again.
    let main2 = build_agent(store.clone())?;
    main2
        .handle_event(MainEvent::UserChat {
            channel: "telegram".into(),
            chat_id: "10001".into(),
            user_id: "777".into(),
            text: "请执行技能".into(),
            inbound_update_id: Some(701),
        })
        .await?;
    assert_eq!(
        store.current_active_session_key("telegram:10001")?,
        "telegram:10001"
    );
    let turns = store.load_recent_chat_turns("telegram:10001", 10)?;
    assert!(
        turns
            .iter()
            .any(|(_, text)| text.contains("interrupted_before_completion"))
    );
    assert!(!started_flag.exists());

    // Now the NEXT new message (702) rotates cleanly to #s1 and resets unlocked tools.
    store.enqueue_inbound_update(&InboundUpdateRecord {
        channel: "telegram".into(),
        update_id: 702,
        kind: "message".into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        callback_id: None,
        payload_text: "下一条新消息".into(),
        status: "pending".into(),
        created_at_ms: now_ms(),
        updated_at_ms: now_ms(),
    })?;
    main2
        .handle_event(MainEvent::UserChat {
            channel: "telegram".into(),
            chat_id: "10001".into(),
            user_id: "777".into(),
            text: "下一条新消息".into(),
            inbound_update_id: Some(702),
        })
        .await?;
    assert_eq!(
        store.current_active_session_key("telegram:10001")?,
        "telegram:10001#s1"
    );
    let sess = store.get_chat_session("telegram:10001")?.unwrap();
    assert!(sess.unlocked_tools.is_empty());
    Ok(())
}

#[tokio::test]
async fn p2_3_disabling_cal_reminders_hook_suppresses_reminder_delivery() -> Result<()> {
    let state = BugfixMockState::default();
    let now = now_ms();
    state.due_reminders.lock().unwrap().push(json!({
        "id": "rem_1",
        "key": "todo:rem_1:1:due",
        "kind": "todo",
        "title": "交房租",
        "start_at_ms": now,
        "trigger_at_ms": now - 1_000,
        "location": null,
        "version": 1
    }));
    let url = start_bugfix_mock_server(state).await?;
    let tmp = TempDir::new()?;
    let mut cfg = make_bugfix_cfg(&tmp, &url)?;
    cfg.hooks.enabled = true;
    cfg.hooks.seed_builtins = true;
    cfg.scheduler.enabled = true;
    // This test observes the reminder mailbox, including when run in a daily briefing window.
    cfg.scheduler.morning_briefing_time.clear();
    cfg.scheduler.evening_briefing_time.clear();

    let store = Store::open(&cfg.db_path)?;
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let models = ModelRegistry::new(cfg.clone());
    let (tx, mut rx) = MainMailbox::channel(16);
    let workers = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        tx.clone(),
    );
    let scheduler = Scheduler::new(cfg.clone(), store.clone(), cal.clone(), models.clone(), tx);
    let runner = HookRunner::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        Arc::clone(workers.skills()),
        Arc::clone(workers.memory()),
        Arc::new(WorkspacePolicy::new(&cfg)),
    )?
    .with_scheduler(Arc::clone(&scheduler));

    runner.seed_builtin_hooks()?;
    store.set_hook_enabled_once(None, "cal-reminders", false)?;

    // With hooks enabled & cal-reminders disabled: scheduler.tick_once, startup recovery,
    // and even a stale cal-reminders hook_wake all produce ZERO reminders!
    scheduler.tick_once().await?;
    runner.recover_startup_reminders_if_enabled().await?;
    let stale_wake = serde_json::to_string(&HookWakePayload {
        hook_name: "cal-reminders".into(),
        run_id: "stale_run_1".into(),
        summary: "stale".into(),
        payload: json!({}),
    })?;
    assert!(runner.verify_hook_wake(&stale_wake).await?.is_none());
    assert!(
        rx.try_recv().is_err(),
        "disabled cal-reminders must emit 0 reminder events"
    );

    // Enabling cal-reminders resumes delivery cleanly via hook_wake -> MainAgent.
    store.set_hook_enabled_once(None, "cal-reminders", true)?;
    let res = runner.run_hook_once("cal-reminders", true).await?;
    assert!(matches!(res.outcome, HookProbeOutcome::Wake { .. }));

    let channel = Arc::new(RecordingChannel::new(
        "telegram",
        ChannelCapabilities::default(),
        Some("10001"),
    ));
    let cards = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
    let main = Arc::new(
        MainAgent::new(
            cfg.clone(),
            store.clone(),
            inbox,
            cal,
            models,
            workers,
            channel.clone(),
            cards,
        )
        .with_hook_runner(Arc::clone(&runner)),
    );
    let dispatcher =
        WakeupDispatcher::new(cfg, store.clone(), Arc::clone(&main), Arc::clone(&runner));
    assert!(
        dispatcher
            .process_one_due_for_test(now_ms() + 1_000, false)
            .await?
    );
    let ev = rx.try_recv()?;
    *channel.fail_on_substring.lock().unwrap() = Some("交房租".into());
    assert!(main.handle_event(ev).await.is_err());
    *channel.fail_on_substring.lock().unwrap() = None;
    assert!(matches!(
        runner.run_hook_once("cal-reminders", true).await?.outcome,
        HookProbeOutcome::Silent { .. }
    ));
    assert!(store.try_claim_reminder("todo:rem_1:1:due", 1, now - 1000, now - 60_000, 0)?);
    store.set_hook_enabled_once(None, "cal-reminders", false)?;
    scheduler.tick_once().await?;
    assert!(rx.try_recv().is_err());
    store.set_hook_enabled_once(None, "cal-reminders", true)?;
    scheduler.tick_once().await?;
    main.handle_event(rx.try_recv()?).await?;
    assert!(store.is_reminder_sent("todo:rem_1:1:due", 1, now - 1000)?);
    assert_eq!(channel.sent_texts.lock().unwrap().len(), 1);
    assert!(channel.sent_texts.lock().unwrap()[0].1.contains("交房租"));
    Ok(())
}

#[tokio::test]
async fn startup_reminders_can_exceed_mailbox_capacity() -> Result<()> {
    let state = BugfixMockState::default();
    let now = now_ms();
    for id in ["first", "second"] {
        state.due_reminders.lock().unwrap().push(json!({
            "id": id, "key": id, "kind": "todo", "title": id, "version": 1,
            "start_at_ms": now, "trigger_at_ms": now - 1000
        }));
    }
    let url = start_bugfix_mock_server(state).await?;
    let tmp = TempDir::new()?;
    let mut cfg = make_bugfix_cfg(&tmp, &url)?;
    cfg.hooks.enabled = true;
    cfg.hooks.seed_builtins = true;
    cfg.scheduler.enabled = true;
    cfg.patrol.enabled = false;
    let store = Store::open(&cfg.db_path)?;
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let models = ModelRegistry::new(cfg.clone());
    let (tx, rx) = MainMailbox::channel(1);
    let workers = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        tx.clone(),
    );
    let scheduler = Scheduler::new(cfg.clone(), store.clone(), cal.clone(), models.clone(), tx);
    let runner = HookRunner::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        Arc::clone(workers.skills()),
        Arc::clone(workers.memory()),
        Arc::new(WorkspacePolicy::new(&cfg)),
    )?
    .with_scheduler(scheduler);
    let channel = Arc::new(RecordingChannel::new(
        "telegram",
        ChannelCapabilities::default(),
        Some("10001"),
    ));
    let cards = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
    let main = Arc::new(
        MainAgent::new(
            cfg.clone(),
            store.clone(),
            inbox,
            cal,
            models,
            workers,
            channel,
            cards,
        )
        .with_hook_runner(Arc::clone(&runner)),
    );
    let dispatcher = WakeupDispatcher::new(cfg, store.clone(), main, runner);
    let shutdown = tokio_util::sync::CancellationToken::new();
    let task = tokio::spawn(dispatcher.run_loop(rx, shutdown.clone()));
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        while !store.is_reminder_sent("first", 1, now - 1000)?
            || !store.is_reminder_sent("second", 1, now - 1000)?
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await;
    shutdown.cancel();
    if result.is_err() {
        task.abort();
    }
    result??;
    task.await??;
    Ok(())
}

#[tokio::test]
async fn p2_4_upstream_503_and_bad_payload_record_fault_and_trip_circuit_breaker() -> Result<()> {
    let state = BugfixMockState::default();
    let url = start_bugfix_mock_server(state.clone()).await?;
    let tmp = TempDir::new()?;
    let mut cfg = make_bugfix_cfg(&tmp, &url)?;
    cfg.hooks.enabled = true;
    cfg.hooks.seed_builtins = true;
    cfg.hooks.max_consecutive_failures = 3;

    let store = Store::open(&cfg.db_path)?;
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let models = ModelRegistry::new(cfg.clone());
    let (tx, _rx) = MainMailbox::channel(8);
    let workers = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        tx,
    );
    let runner = HookRunner::new(
        cfg.clone(),
        store.clone(),
        inbox,
        cal,
        models,
        Arc::clone(workers.skills()),
        Arc::clone(workers.memory()),
        Arc::new(WorkspacePolicy::new(&cfg)),
    )?;
    runner.seed_builtin_hooks()?;

    // 1. Hub returning 503 three times records Fault each time and opens circuit breaker!
    *state.hub_mode.lock().unwrap() = "503".into();
    for attempt in 1..=3 {
        let res = runner.run_hook_once("hub-urgent", true).await?;
        assert!(matches!(res.outcome, HookProbeOutcome::Fault { .. }));
        assert_eq!(res.hook.consecutive_failures, attempt);
        assert_eq!(res.circuit_tripped, attempt == 3);
    }
    let broken_hub = store.get_hook("hub-urgent")?.unwrap();
    assert_eq!(broken_hub.circuit_state, "open");
    assert!(!broken_hub.enabled);
    let wakeups = store.list_wakeup_events(None, 10)?;
    let [alert] = wakeups.as_slice() else {
        panic!("expected one circuit alert");
    };
    assert!(alert.event_id.starts_with("wake_circuit_"));
    assert!(alert.payload_json.contains("doctor --services-only"));
    assert!(alert.payload_json.contains("manage_hooks"));

    // 2. Hub returning malformed JSON records Fault on hub-digest.
    *state.hub_mode.lock().unwrap() = "bad_json".into();
    let bad_digest = runner.run_hook_once("hub-digest", true).await?;
    assert!(matches!(bad_digest.outcome, HookProbeOutcome::Fault { .. }));
    assert_eq!(bad_digest.hook.consecutive_failures, 1);

    // 3. Cal returning 503 records Fault on cal-reminders.
    *state.cal_mode.lock().unwrap() = "503".into();
    let cal_fault = runner.run_hook_once("cal-reminders", true).await?;
    assert!(matches!(cal_fault.outcome, HookProbeOutcome::Fault { .. }));
    assert_eq!(cal_fault.hook.consecutive_failures, 1);

    // 4. Healthy empty responses record Silent and reset consecutive_failures back to 0.
    *state.hub_mode.lock().unwrap() = "ok".into();
    *state.cal_mode.lock().unwrap() = "ok".into();
    let ok_digest = runner.run_hook_once("hub-digest", true).await?;
    assert!(matches!(ok_digest.outcome, HookProbeOutcome::Silent { .. }));
    assert_eq!(ok_digest.hook.consecutive_failures, 0);
    let ok_cal = runner.run_hook_once("cal-reminders", true).await?;
    assert!(matches!(ok_cal.outcome, HookProbeOutcome::Silent { .. }));
    assert_eq!(ok_cal.hook.consecutive_failures, 0);
    *state.cal_mode.lock().unwrap() = "wire_reminders".into();
    let explicit = runner.run_hook_once("cal-reminders", true).await?;
    assert!(matches!(explicit.outcome, HookProbeOutcome::Silent { .. }));

    // A healthy read-only probe reports the earlier trip without changing the breaker.
    let config = tmp.path().join("diagnostic.toml");
    fs::write(&config, toml::to_string(&cfg)?)?;
    let doctor = async || {
        tokio::process::Command::new(env!("CARGO_BIN_EXE_aumn-agent"))
            .env_clear()
            .current_dir(tmp.path())
            .arg("--config")
            .arg(&config)
            .args(["doctor", "--services-only"])
            .kill_on_drop(true)
            .output()
            .await
    };
    let output = doctor().await?;
    let stdout = String::from_utf8(output.stdout)?;
    assert!(!output.status.success(), "{stdout}");
    assert!(stdout.contains("[PASS] aumn-hub"), "{stdout}");
    assert!(stdout.contains("[PASS] aumn-cal"), "{stdout}");
    assert!(
        stdout
            .contains("[FAIL] Hook hub-urgent · 熔断 open · 停用 · 连续失败 3/3 · 最近结果 fault"),
        "{stdout}"
    );
    assert!(
        stdout.contains("[PASS] Hook hub-digest · 熔断 closed"),
        "{stdout}"
    );
    let still_open = store.get_hook("hub-urgent")?.unwrap();
    assert!(!still_open.enabled && still_open.circuit_state == "open");
    assert_eq!(still_open.consecutive_failures, 3);
    assert_eq!(still_open.updated_at_ms, broken_hub.updated_at_ms);
    assert_eq!(store.list_hook_runs(Some("hub-urgent"), 10)?.len(), 3);
    assert_eq!(store.list_wakeup_events(None, 10)?.len(), 1);

    store.set_hook_enabled_once(None, "hub-urgent", true)?;
    let output = doctor().await?;
    let stdout = String::from_utf8(output.stdout)?;
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("[PASS] Hook hub-urgent · 熔断 closed · 启用 · 连续失败 0/3"));
    Ok(())
}
