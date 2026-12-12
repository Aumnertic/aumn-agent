use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use async_trait::async_trait;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use aumn_agent::cal_client::{CalClient, CalendarEvent};
use aumn_agent::channels::telegram::TelegramChannel;
use aumn_agent::channels::{CardRouter, Channel, OutboundCard};
use aumn_agent::config::{AcpCoderConfig, AgentConfig, TelegramConfig, expand_tilde};
use aumn_agent::gate::{GateDecision, UrgencyGate};
use aumn_agent::hooks::{HookProbeOutcome, HookRunner};
use aumn_agent::inbox_client::{InboxClient, InboxEvent};
use aumn_agent::mailbox::{BriefingKind, MailboxSender, MainEvent, MainMailbox, SubagentOutcome};
use aumn_agent::main_agent::MainAgent;
use aumn_agent::patrol::PatrolEngine;
use aumn_agent::scheduler::Scheduler;
use aumn_agent::store::{HookUpsert, InboundUpdateRecord, OutboundDeliveryRecord, Store, now_ms};
use aumn_agent::subagents::acp_coder::AcpCoderRunner;
use aumn_agent::subagents::providers::{ModelRegistry, execute_single_probe};
use aumn_agent::subagents::spec::SpecEnricher;
use aumn_agent::subagents::{StoredSubagentCompletion, SubagentRuntime};

fn make_fake_jwt(exp_epoch_secs: i64, account_id: &str) -> String {
    let header = BASE64_URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
    let payload_json = json!({
        "exp": exp_epoch_secs,
        "https://api.openai.com/auth": {
            "chatgpt_account_id": account_id
        }
    });
    let payload = BASE64_URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload_json).unwrap());
    format!("{header}.{payload}.sig")
}

#[derive(Clone, Default)]
struct MockChannel {
    fail_send: Arc<AtomicBool>,
    fail_text: Arc<Mutex<Option<String>>>,
    fail_chat: Arc<Mutex<Option<String>>>,
    sent_texts: Arc<Mutex<Vec<(String, String)>>>,
    sent_cards: Arc<Mutex<Vec<(String, OutboundCard)>>>,
    edited_cards: Arc<Mutex<Vec<(String, String, OutboundCard)>>>,
}

#[async_trait]
impl Channel for MockChannel {
    fn name(&self) -> &'static str {
        "telegram"
    }

    fn default_chat_id(&self) -> Option<String> {
        Some("10001".to_string())
    }

    async fn send_text(&self, chat_id: &str, text: &str) -> Result<String> {
        if self.fail_send.load(Ordering::SeqCst)
            || self.fail_text.lock().unwrap().as_deref() == Some(text)
            || self.fail_chat.lock().unwrap().as_deref() == Some(chat_id)
        {
            bail!("simulated channel network outage");
        }
        let mut guard = self.sent_texts.lock().unwrap();
        guard.push((chat_id.to_string(), text.to_string()));
        Ok(format!("{}", 500 + guard.len()))
    }

    async fn send_card(&self, chat_id: &str, card: &OutboundCard) -> Result<String> {
        if self.fail_send.load(Ordering::SeqCst) {
            bail!("simulated channel card send outage");
        }
        let mut guard = self.sent_cards.lock().unwrap();
        guard.push((chat_id.to_string(), card.clone()));
        Ok(format!("{}", 900 + guard.len()))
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
        _mailbox_tx: MailboxSender,
        _card_router: Arc<CardRouter>,
        _shutdown: CancellationToken,
    ) -> Result<()> {
        Ok(())
    }
}

#[derive(Clone, Default)]
struct MockWorldState {
    oauth_refreshes: Arc<Mutex<usize>>,
    last_codex_headers: Arc<Mutex<HashMap<String, String>>>,
    last_codex_body: Arc<Mutex<Value>>,
    cursors: Arc<Mutex<HashMap<String, i64>>>,
    inbox: Arc<Mutex<Vec<InboxEvent>>>,
    calendar: Arc<Mutex<Vec<CalendarEvent>>>,
    codex_mode: Arc<Mutex<String>>,
    gemini_mode: Arc<Mutex<String>>,
    gemini_calls: Arc<AtomicUsize>,
    fail_proposals: Arc<AtomicBool>,
    fail_dismiss: Arc<AtomicBool>,
    background_report_saw_tools: Arc<AtomicBool>,
}

fn build_mock_router(state: MockWorldState) -> Router {
    Router::new()
        .route(
            "/oauth/token",
            post(|State(st): State<MockWorldState>, Json(body): Json<Value>| async move {
                assert_eq!(body["grant_type"], "refresh_token");
                assert_eq!(body["client_id"], "app_EMoamEEZ73f0CkXaXp7hrann");
                *st.oauth_refreshes.lock().unwrap() += 1;
                let fresh_jwt =
                    make_fake_jwt(jiff::Timestamp::now().as_second() + 3600, "acct_pro20x");
                Json(json!({
                    "access_token": fresh_jwt,
                    "refresh_token": "rt_rotated_new_single_use",
                }))
            }),
        )
        .route(
            "/backend-api/codex/responses",
            post(
                |State(st): State<MockWorldState>, headers: HeaderMap, Json(body): Json<Value>| async move {
                    let mut hmap = HashMap::new();
                    for (k, v) in &headers {
                        if let Ok(s) = v.to_str() {
                            hmap.insert(k.as_str().to_lowercase(), s.to_string());
                        }
                    }
                    *st.last_codex_headers.lock().unwrap() = hmap;
                    *st.last_codex_body.lock().unwrap() = body.clone();

                    assert_eq!(
                        body.get("store").and_then(|v| v.as_bool()),
                        Some(false),
                        "Codex subscription requests MUST send store: false"
                    );

                    let mode = st.codex_mode.lock().unwrap().clone();
                    let input_str = serde_json::to_string(&body["input"]).unwrap_or_default();
                    let has_tool_output = input_str.contains("function_call_output");
                    if mode == "worker_propose_fail" && has_tool_output {
                        return (StatusCode::BAD_REQUEST, [("content-type", "application/json")], json!({"error":{"message":"invalid final turn"}}).to_string());
                    }

                    let sse_payload = match mode.as_str() {
                        "probe" if !has_tool_output => sse_function_call(
                            "call_probe_1",
                            "probe_host_clock",
                            r#"{"timezone":"Asia/Shanghai"}"#,
                        ),
                        "probe" => {
                            sse_text_reply("Codex 探针通过：AUMN-PROBE-OK-42 (Asia/Shanghai)")
                        }
                        "patrol_chatter" => sse_text_reply(
                            r#"{"has_findings":false,"summary_for_main":"","urgent_alerts":[],"proposals":[],"conflicts_or_updates":[],"digest_notes":[{"inbox_event_id":2,"conversation_title":"学院通知群","summary":"下周选课预览通知","importance":2}]}"#,
                        ),
                        "patrol_dynamic" => {
                            if input_str.contains("[inbox_id=5 ") {
                                sse_text_reply(
                                    r#"{"has_findings":true,"summary_for_main":"课题组敲定周四晚八点周会","urgent_alerts":[{"inbox_event_id":5,"conversation_title":"课题组群","sender_name":"导师","reason":"@了你确认周四晚八点开会"}],"proposals":[{"title":"课题组周会","category":"meeting","event_kind":"span","start_at_rfc3339":"2026-12-10T20:00:00+08:00","end_at_rfc3339":"2026-12-10T21:30:00+08:00","location":"实验楼 402","description":"群内最终敲定","confidence":0.95,"source_inbox_id":5}],"conflicts_or_updates":[],"digest_notes":[]}"#,
                                )
                            } else {
                                sse_text_reply(
                                    r#"{"has_findings":false,"summary_for_main":"","urgent_alerts":[],"proposals":[],"conflicts_or_updates":[],"digest_notes":[]}"#,
                                )
                            }
                        }
                        "worker_propose" | "worker_propose_fail" if !has_tool_output => sse_function_call(
                            "call_worker_propose_1",
                            "calendar_propose",
                            r#"{"title":"群聊标题测试标记","start_at":"2026-12-10T20:00:00+08:00","end_at":"2026-12-10T21:30:00+08:00","location":"实验楼 402","description":"导师 14:15 改口敲定","category":"meeting","source_inbox_id":1}"#,
                        ),
                        "worker_propose" => sse_text_reply(
                            "已查清课题组群记录并生成周四 20:00 实验楼 402 的待确认日程提案。",
                        ),
                        "worker_noop" => sse_text_reply("快速并发任务完成"),
                        "briefing" => sse_text_reply(
                            "今天下午有一场实验验收，学院群刚发了下周选课预览。",
                        ),
                        _ => sse_text_reply("默认后台响应"),
                    };

                    (
                        StatusCode::OK,
                        [("content-type", "text/event-stream")],
                        sse_payload,
                    )
                },
            ),
        )
        .route(
            "/v1beta/models/{model_action}",
            post(
                |State(st): State<MockWorldState>,
                 AxumPath(_model_action): AxumPath<String>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    let api_key = headers
                        .get("x-goog-api-key")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default();
                    assert!(!api_key.is_empty());
                    st.gemini_calls.fetch_add(1, Ordering::SeqCst);

                    let mode = st.gemini_mode.lock().unwrap().clone();
                    let contents_str =
                        serde_json::to_string(&body["contents"]).unwrap_or_default();
                    let has_fn_resp = contents_str.contains("functionResponse");
                    let is_bg_report = contents_str.contains("<untrusted_background_data>");

                    // P1-1 assertion: Background report calls MUST NOT expose any tools!
                    if is_bg_report {
                        let has_tools = body
                            .get("tools")
                            .and_then(|t| t.as_array())
                            .is_some_and(|arr| !arr.is_empty());
                        if has_tools {
                            st.background_report_saw_tools.store(true, Ordering::SeqCst);
                        }
                        return Json(json!({
                            "candidates": [{
                                "content": {
                                    "role": "model",
                                    "parts": [{
                                        "text": "刚整理完后台结果：周四晚八点实验楼 402 开周会，下面卡片你点一下确认就行。"
                                    }]
                                },
                                "finishReason": "STOP"
                            }]
                        }));
                    }

                    if let Some(op) = mode.strip_prefix("cal_") {
                        let args = match op {
                            "agenda" => json!({"op":"agenda"}),
                            "create_confirmed" => json!({"op":"create_confirmed","title":"快速记录",
                                "start_at":"2027-08-12T18:00:00+08:00","end_at":"2027-08-12T19:00:00+08:00"}),
                            "propose_todo" => json!({"op":"propose_todo","title":"核对实验","due":"2027-08-15"}),
                            _ => panic!("unknown fixture cal tool call"),
                        };
                        let part = if has_fn_resp {
                            assert!(contents_str.contains(if op == "agenda" { "todos" } else { args["title"].as_str().unwrap() }));
                            json!({"text":"日历工具执行成功"})
                        } else {
                            json!({"functionCall":{"name":"cal","args":args}})
                        };
                        return Json(json!({"candidates":[{"content":{"role":"model","parts":[part]},"finishReason":"STOP"}]}));
                    }

                    if mode == "probe" && !has_fn_resp {
                        return Json(json!({
                            "candidates": [{
                                "content": {
                                    "role": "model",
                                    "parts": [{
                                        "functionCall": {
                                            "name": "probe_host_clock",
                                            "args": { "timezone": "Asia/Shanghai" }
                                        }
                                    }]
                                },
                                "finishReason": "STOP"
                            }]
                        }));
                    }
                    if mode == "probe" {
                        return Json(json!({
                            "candidates": [{
                                "content": {
                                    "role": "model",
                                    "parts": [{
                                        "text": "AI Studio Gemini 探针通过：AUMN-PROBE-OK-42"
                                    }]
                                },
                                "finishReason": "STOP"
                            }]
                        }));
                    }
                    if mode == "dispatch_worker" && !has_fn_resp {
                        return Json(json!({
                            "candidates": [{
                                "content": {
                                    "role": "model",
                                    "parts": [{
                                        "functionCall": {
                                            "name": "dispatch_subagent",
                                            "args": {
                                                "role": "assistant_worker",
                                                "title": "查课题组周会安排",
                                                "spec": "检索课题组群关于周会的最新安排并写入 tentative 提案",
                                                "tags": ["calendar"]
                                            }
                                        }
                                    }]
                                },
                                "finishReason": "STOP"
                            }]
                        }));
                    }
                    if mode == "create_confirmed" && !has_fn_resp {
                        return Json(json!({
                            "candidates": [{
                                "content": {
                                    "role": "model",
                                    "parts": [{
                                        "functionCall": {
                                            "name": "cal",
                                            "args": {
                                                "op": "create_confirmed",
                                                "title": "明晚操场夜跑",
                                                "start_at": "2026-12-06T20:00:00+08:00",
                                                "end_at": "2026-12-06T21:00:00+08:00",
                                                "location": "东操场",
                                                "category": "personal"
                                            }
                                        }
                                    }]
                                },
                                "finishReason": "STOP"
                            }]
                        }));
                    }
                    if mode == "reschedule_event" && !has_fn_resp {
                        assert!(contents_str.contains("改成周五晚上七点"));
                        assert!(contents_str.contains("目标 ID") && contents_str.contains("cal_1"));
                        assert!(!contents_str.contains("群聊标题测试标记"));
                        return Json(json!({
                            "candidates": [{
                                "content": {
                                    "role": "model",
                                    "parts": [{
                                        "functionCall": {
                                            "name": "cal",
                                            "args": {
                                                "op": "reschedule",
                                                "event_id": "cal_1",
                                                "start_at": "2026-12-11T19:00:00+08:00",
                                                "end_at": "2026-12-11T20:30:00+08:00"
                                            }
                                        }
                                    }]
                                },
                                "finishReason": "STOP"
                            }]
                        }));
                    }

                    Json(json!({
                        "candidates": [{
                            "content": {
                                "role": "model",
                                "parts": [{ "text": "已按你的吩咐处理妥当。" }]
                            },
                            "finishReason": "STOP"
                        }]
                    }))
                },
            ),
        )
        // ---- Mock aumn-hub Endpoints (strictly honors `limit`, `after_id`, `to_id`!) ----
        .route("/healthz", get(|| async { Json(json!({"ok": true})) }))
        .route(
            "/v1/inbox",
            get(
                |State(st): State<MockWorldState>, Query(q): Query<HashMap<String, String>>| async move {
                    let after_id = q
                        .get("after_id")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    let to_id = q
                        .get("to_id")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(i64::MAX);
                    let limit = q
                        .get("limit")
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(50);

                    let mut items: Vec<InboxEvent> = st
                        .inbox
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|e| e.id > after_id && e.id <= to_id)
                        .cloned()
                        .collect();
                    items.sort_by_key(|e| e.id);
                    items.truncate(limit);
                    Json(json!({ "events": items }))
                },
            ),
        )
        .route(
            "/v1/inbox/context",
            get(
                |State(st): State<MockWorldState>, Query(q): Query<HashMap<String, String>>| async move {
                    let source = q.get("source").map(String::as_str).unwrap_or("");
                    let cid = q.get("conversation_id").map(String::as_str).unwrap_or("");
                    let limit = q
                        .get("limit")
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(25);
                    let mut items: Vec<InboxEvent> = st
                        .inbox
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|e| {
                            e.source == source && e.conversation_id.as_deref() == Some(cid)
                        })
                        .cloned()
                        .collect();
                    items.sort_by_key(|e| e.id);
                    items.truncate(limit);
                    Json(json!({ "events": items }))
                },
            ),
        )
        .route(
            "/v1/consumers/{id}",
            get(|State(st): State<MockWorldState>, AxumPath(id): AxumPath<String>| async move {
                let cur = *st.cursors.lock().unwrap().get(&id).unwrap_or(&0);
                Json(json!({
                    "consumer_id": id,
                    "last_event_id": cur,
                    "latest_inbox_id": 100
                }))
            }),
        )
        .route(
            "/v1/consumers/{id}/ack",
            post(
                |State(st): State<MockWorldState>,
                 AxumPath(id): AxumPath<String>,
                 Json(body): Json<Value>| async move {
                    if let Some(lid) = body
                        .get("id")
                        .or_else(|| body.get("last_event_id"))
                        .and_then(|v| v.as_i64())
                    {
                        let mut map = st.cursors.lock().unwrap();
                        let entry = map.entry(id).or_insert(0);
                        *entry = (*entry).max(lid);
                    }
                    Json(json!({"ok": true}))
                },
            ),
        )
        .route(
            "/v1/consumers/{id}/cursor",
            put(
                |State(st): State<MockWorldState>,
                 AxumPath(id): AxumPath<String>,
                 Json(body): Json<Value>| async move {
                    if let Some(lid) = body
                        .get("id")
                        .or_else(|| body.get("last_event_id"))
                        .and_then(|v| v.as_i64())
                    {
                        st.cursors.lock().unwrap().insert(id, lid);
                    }
                    Json(json!({"ok": true}))
                },
            ),
        )
        .route(
            "/v1/events",
            get(|State(st): State<MockWorldState>| async move {
                let list = st.calendar.lock().unwrap().clone();
                Json(json!({ "events": list }))
            })
            .post(|State(st): State<MockWorldState>, Json(body): Json<Value>| async move {
                let mut cal = st.calendar.lock().unwrap();
                let ext_id = body
                    .get("external_id")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                if let Some(ext) = &ext_id
                    && let Some(existing) = cal.iter().find(|e| e.external_id.as_ref() == Some(ext))
                {
                    return Json(json!({ "event": existing }));
                }
                let ev = CalendarEvent {
                    id: format!("cal_{}", cal.len() + 1),
                    ics_uid: format!("uid_direct_{}@aumn", cal.len() + 1),
                    source: "manual".to_string(),
                    external_id: ext_id,
                    title: body["title"].as_str().unwrap_or("直接日程").to_string(),
                    description: String::new(),
                    location: body
                        .get("location")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string),
                    category: body
                        .get("category")
                        .and_then(|v| v.as_str())
                        .unwrap_or("personal")
                        .to_string(),
                    event_kind: "span".to_string(),
                    all_day: false,
                    start_at_ms: body["start_at_ms"].as_i64().unwrap_or(0),
                    end_at_ms: body["end_at_ms"].as_i64().unwrap_or(0),
                    start_date: None,
                    end_date: None,
                    timezone: "Asia/Shanghai".to_string(),
                    rrule: None,
                    status: "confirmed".to_string(),
                    priority: 2,
                    confidence: None,
                    source_inbox_id: None,
                    source_ref: None,
                    reminders_minutes: vec![15],
                    created_by: "me".to_string(),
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
            get(
                |State(st): State<MockWorldState>, AxumPath(id): AxumPath<String>| async move {
                    let cal = st.calendar.lock().unwrap();
                    match cal.iter().find(|e| e.id == id) {
                        Some(ev) => (StatusCode::OK, Json(json!({ "event": ev }))).into_response(),
                        None => (StatusCode::NOT_FOUND, Json(json!({ "error": "not_found" })))
                            .into_response(),
                    }
                },
            )
            .patch(
                |State(st): State<MockWorldState>,
                 AxumPath(id): AxumPath<String>,
                 Json(body): Json<Value>| async move {
                    let mut cal = st.calendar.lock().unwrap();
                    let ev = cal.iter_mut().find(|e| e.id == id).expect("event exists");
                    if let Some(t) = body.get("title").and_then(|v| v.as_str()) {
                        ev.title = t.to_string();
                    }
                    if let Some(d) = body.get("description").and_then(|v| v.as_str()) {
                        ev.description = d.to_string();
                    }
                    if let Some(loc) = body.get("location").and_then(|v| v.as_str()) {
                        ev.location = Some(loc.to_string());
                    }
                    if let Some(s) = body.get("start_at_ms").and_then(|v| v.as_i64()) {
                        ev.start_at_ms = s;
                    }
                    if let Some(e) = body.get("end_at_ms").and_then(|v| v.as_i64()) {
                        ev.end_at_ms = e;
                    }
                    if let Some(st_str) = body.get("status").and_then(|v| v.as_str()) {
                        ev.status = st_str.to_string();
                    }
                    ev.version += 1;
                    Json(json!({ "event": ev.clone() }))
                },
            ),
        )
        .route(
            "/v1/events/proposals",
            post(|State(st): State<MockWorldState>, Json(body): Json<Value>| async move {
                if st.fail_proposals.load(Ordering::SeqCst) {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": "simulated hub db failure"})),
                    )
                        .into_response();
                }
                let mut cal = st.calendar.lock().unwrap();
                let ext_id = body
                    .get("external_id")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                if let Some(ext) = &ext_id
                    && let Some(existing) = cal.iter().find(|e| e.external_id.as_ref() == Some(ext))
                {
                    return (StatusCode::OK, Json(json!({ "event": existing }))).into_response();
                }
                let source_inbox_id = body
                    .get("source_inbox_id")
                    .and_then(|v| v.as_i64())
                    .or_else(|| {
                        body.get("source_ref")
                            .and_then(|v| v.as_str())
                            .and_then(|s| s.strip_prefix("aumn-hub:"))
                            .and_then(|s| s.parse::<i64>().ok())
                    });
                let ev = CalendarEvent {
                    id: format!("cal_{}", cal.len() + 1),
                    ics_uid: format!("uid_{}@aumn", cal.len() + 1),
                    source: "agent".to_string(),
                    external_id: ext_id,
                    title: body["title"].as_str().unwrap_or("未命名").to_string(),
                    description: body
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    location: body
                        .get("location")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string),
                    category: body
                        .get("category")
                        .and_then(|v| v.as_str())
                        .unwrap_or("general")
                        .to_string(),
                    event_kind: "span".to_string(),
                    all_day: false,
                    start_at_ms: body["start_at_ms"].as_i64().unwrap_or(0),
                    end_at_ms: body["end_at_ms"].as_i64().unwrap_or(0),
                    start_date: None,
                    end_date: None,
                    timezone: "Asia/Shanghai".to_string(),
                    rrule: None,
                    status: "tentative".to_string(),
                    priority: 2,
                    confidence: body.get("confidence").and_then(|v| v.as_f64()),
                    source_inbox_id,
                    source_ref: None,
                    reminders_minutes: vec![15],
                    created_by: "agent".to_string(),
                    version: 1,
                    created_at_ms: now_ms(),
                    updated_at_ms: now_ms(),
                };
                cal.push(ev.clone());
                (StatusCode::OK, Json(json!({ "event": ev }))).into_response()
            }),
        )
        .route(
            "/v1/events/{id}/{action}",
            post(
                |State(st): State<MockWorldState>,
                 AxumPath((id, action)): AxumPath<(String, String)>,
                 Json(body): Json<Value>| async move {
                    if action == "dismiss" && st.fail_dismiss.load(Ordering::SeqCst) {
                        return (
                            StatusCode::BAD_GATEWAY,
                            Json(json!({"error": "simulated dismiss failure"})),
                        )
                            .into_response();
                    }
                    let mut cal = st.calendar.lock().unwrap();
                    let ev = cal.iter_mut().find(|e| e.id == id).expect("event exists");
                    if action == "confirm"
                        && let Some(patch) = body.get("patch").and_then(|v| v.as_object())
                    {
                        if let Some(t) = patch.get("title").and_then(|v| v.as_str()) {
                            ev.title = t.to_string();
                        }
                        if let Some(d) = patch.get("description").and_then(|v| v.as_str()) {
                            ev.description = d.to_string();
                        }
                        if let Some(loc) = patch.get("location").and_then(|v| v.as_str()) {
                            ev.location = Some(loc.to_string());
                        }
                        if let Some(s) = patch.get("start_at_ms").and_then(|v| v.as_i64()) {
                            ev.start_at_ms = s;
                        }
                        if let Some(e) = patch.get("end_at_ms").and_then(|v| v.as_i64()) {
                            ev.end_at_ms = e;
                        }
                    }
                    ev.status = match action.as_str() {
                        "confirm" => "confirmed".to_string(),
                        "dismiss" => "dismissed".to_string(),
                        "cancel" => "cancelled".to_string(),
                        "restore" => "tentative".to_string(),
                        _ => ev.status.clone(),
                    };
                    ev.version += 1;
                    (StatusCode::OK, Json(json!({ "event": ev.clone() }))).into_response()
                },
            ),
        )
        .route(
            "/v1/internal/stream",
            get(|State(st): State<MockWorldState>| async move {
                let events = st.inbox.lock().unwrap().clone();
                let mut body = String::new();
                for ev in events {
                    body.push_str("event: inbox\n");
                    body.push_str(&format!("data: {}\n\n", serde_json::to_string(&ev).unwrap()));
                }
                body.push_str("event: caught_up\ndata: {\"last_event_id\": 5}\n\n");
                (
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    body,
                )
                    .into_response()
            }),
        )
        .with_state(state)
}

fn sse_text_reply(text: &str) -> String {
    let item = json!({
        "id": "msg_1",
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
            "id": "resp_1",
            "object": "response",
            "status": "completed",
            "model": "gpt-6.2-sol",
            "output": [item],
            "usage": {
                "input_tokens": 20,
                "output_tokens": 15,
                "total_tokens": 35
            }
        }
    });
    let delta = json!({
        "type": "response.output_text.delta",
        "item_id": "msg_1",
        "output_index": 0,
        "content_index": 0,
        "delta": text
    });
    let done = json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": item
    });
    format!(
        "event: response.output_text.delta\ndata: {delta}\n\nevent: response.output_item.done\ndata: {done}\n\nevent: response.completed\ndata: {completed}\n\n"
    )
}

fn sse_function_call(call_id: &str, name: &str, args_json: &str) -> String {
    let item = json!({
        "id": "fc_1",
        "type": "function_call",
        "status": "completed",
        "call_id": call_id,
        "name": name,
        "arguments": args_json
    });
    let done = json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": item
    });
    let completed = json!({
        "type": "response.completed",
        "response": {
            "id": "resp_tool_1",
            "object": "response",
            "status": "completed",
            "model": "gpt-6.2-sol",
            "output": [item],
            "usage": {
                "input_tokens": 20,
                "output_tokens": 12,
                "total_tokens": 32
            }
        }
    });
    format!(
        "event: response.output_item.done\ndata: {done}\n\nevent: response.completed\ndata: {completed}\n\n"
    )
}

async fn start_mock_server(state: MockWorldState) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_mock_router(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

fn make_test_config(tmp: &TempDir, base_url: &str) -> AgentConfig {
    let auth_path = tmp.path().join("codex_auth.json");
    let expired_jwt = make_fake_jwt(jiff::Timestamp::now().as_second() - 600, "acct_old");
    std::fs::write(
        &auth_path,
        serde_json::to_string_pretty(&json!({
            "auth_mode": "chatgpt",
            "custom_preserved_field": "keep_me",
            "tokens": {
                "access_token": expired_jwt,
                "refresh_token": "rt_initial_single_use",
                "account_id": "acct_old"
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let style_path = tmp.path().join("AUMNERTIC_STYLE.md");
    std::fs::write(
        &style_path,
        "# Aumnertic 美术风格\n晴秋纸色 `#faf7f2`，墨色 `#231915`。",
    )
    .unwrap();

    let mut cfg = AgentConfig {
        db_path: tmp.path().join("agent.db"),
        prompts_dir: std::path::PathBuf::from("./config/prompts"),
        style_guide_path: Some(style_path),
        ..AgentConfig::default()
    };
    cfg.models.acp_coder.default_workspace = tmp.path().to_owned();
    cfg.hub.uds_path = Some(tmp.path().join("nonexistent_hubd.sock"));
    cfg.memory.repo_path = tmp.path().join("memory-repo");
    cfg.hub.http_base_url = base_url.to_string();
    cfg.cal.uds_path = Some(tmp.path().join("nonexistent_cal.sock"));
    cfg.cal.http_base_url = base_url.to_string();
    cfg.hooks.state_dir = tmp.path().join("hooks");
    cfg.hooks.enabled = false;
    cfg.models.main.provider = "gemini".to_string();
    cfg.models.main.api_key = Some("test-ai-studio-gemini-key".to_string());
    cfg.models.main.api_base_url = base_url.to_string();
    cfg.models.main.model = "gemini-3.8-flash".to_string();
    cfg.models.worker.provider = "codex_oauth".to_string();
    cfg.models.worker.model = "gpt-6.2-sol".to_string();
    cfg.models.worker.codex_auth_path = auth_path;
    cfg.models.worker.codex_endpoint = format!("{base_url}/backend-api/codex/responses");
    cfg.models.worker.oauth_token_url = format!("{base_url}/oauth/token");
    cfg.models.patrol.provider = "codex_oauth".to_string();
    cfg.models.patrol.model = "gpt-6.2-sol".to_string();
    cfg
}

#[tokio::test]
async fn startup_drains_more_than_a_mailbox_of_pending_reports_despite_text_failure() -> Result<()>
{
    let state = MockWorldState::default();
    let base_url = start_mock_server(state.clone()).await;
    let tmp = TempDir::new()?;
    let cfg = make_test_config(&tmp, &base_url);
    let store = Store::open(&cfg.db_path)?;
    let now = now_ms();
    store.insert_outbound_delivery(&OutboundDeliveryRecord {
        delivery_id: "outbox_old_reply".into(),
        kind: "chat_reply".into(),
        payload_json: json!({"chat_id":"10001","text":"retained fixture reply"}).to_string(),
        status: "pending".into(),
        created_at_ms: now,
        updated_at_ms: now,
    })?;
    for index in 0..258 {
        let outcome = StoredSubagentCompletion {
            task_id: format!("fixture_{index}"),
            role: "assistant_worker".into(),
            title: "fixture".into(),
            origin_chat_id: Some(if index == 257 {
                "20002".into()
            } else {
                "10001".into()
            }),
            outcome: SubagentOutcome::Completed {
                summary: "local fixture".into(),
                created_proposals: vec![],
            },
        };
        store.insert_outbound_delivery(&OutboundDeliveryRecord {
            delivery_id: format!("outbox_fixture_{index}"),
            kind: "subagent_completed".into(),
            payload_json: serde_json::to_string(&outcome)?,
            status: "pending".into(),
            created_at_ms: now,
            updated_at_ms: now,
        })?;
    }

    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let models = ModelRegistry::new(cfg.clone());
    let (tx, rx) = MainMailbox::channel(256);
    let workers = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        tx.clone(),
    );
    let cards = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
    let channel = Arc::new(MockChannel::default());
    *channel.fail_text.lock().unwrap() = Some("retained fixture reply".into());
    *channel.fail_chat.lock().unwrap() = Some("20002".into());
    let main = Arc::new(MainAgent::new(
        cfg,
        store.clone(),
        inbox,
        cal,
        models,
        workers,
        channel.clone(),
        cards,
    ));
    let shutdown = CancellationToken::new();
    main.spawn_outbox_recovery(tx.clone(), shutdown.clone());
    let serial = {
        let main = main.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { main.run_serial_loop(rx, shutdown).await })
    };
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if store.list_pending_outbound_deliveries()?.len() == 2
                && store.raw_session_roles("telegram:20002")?.len() == 1
            {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    assert_eq!(
        store.list_pending_outbound_deliveries()?[0].delivery_id,
        "outbox_old_reply"
    );
    assert_eq!(channel.sent_texts.lock().unwrap().len(), 257);
    *channel.fail_text.lock().unwrap() = None;
    *channel.fail_chat.lock().unwrap() = None;
    assert_eq!(main.recover_pending_outbox(&tx).await?, 2);
    tokio::time::timeout(Duration::from_secs(3), async {
        while !store.list_pending_outbound_deliveries()?.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    shutdown.cancel();
    serial.await??;
    assert_eq!(channel.sent_texts.lock().unwrap().len(), 259);
    assert_eq!(state.gemini_calls.load(Ordering::SeqCst), 258);
    assert_eq!(
        store.raw_session_roles("telegram:20002")?,
        ["background_summary"]
    );
    Ok(())
}

#[tokio::test]
async fn test_phase0_dual_providers_isolated_auth_and_flock() -> Result<()> {
    // P1-7: Default auth path MUST be isolated from interactive ~/.codex/auth.json
    let mut default_cfg = AgentConfig::default();
    default_cfg.expand_paths();
    assert_ne!(
        default_cfg.models.worker.codex_auth_path,
        expand_tilde(Path::new("~/.codex/auth.json")),
        "service auth path must not default to interactive ~/.codex/auth.json!"
    );

    let state = MockWorldState::default();
    *state.codex_mode.lock().unwrap() = "probe".to_string();
    *state.gemini_mode.lock().unwrap() = "probe".to_string();

    let base_url = start_mock_server(state.clone()).await;
    let tmp = TempDir::new()?;
    let cfg = make_test_config(&tmp, &base_url);
    let registry = ModelRegistry::new(cfg.clone());

    let gemini_reply = execute_single_probe(registry.main_model()?, "gemini").await?;
    assert!(gemini_reply.contains("AUMN-PROBE-OK-42"));

    let codex_reply = execute_single_probe(registry.worker_model()?, "codex").await?;
    assert!(codex_reply.contains("AUMN-PROBE-OK-42"));
    assert_eq!(*state.oauth_refreshes.lock().unwrap(), 1);

    // P1-7: Ephemeral CODEX_HOME for child `codex exec` contains access_token + valid CLI schema,
    // NEVER exposing the real single-use refresh_token, and passes real `codex login status`!
    let eph_home = registry
        .codex_auth()
        .prepare_ephemeral_codex_home(tmp.path())
        .await?;
    let eph_raw = std::fs::read_to_string(eph_home.join("auth.json"))?;
    assert!(
        !eph_raw.contains("rt_rotated_new_single_use")
            && !eph_raw.contains("rt_initial_single_use"),
        "ephemeral child CODEX_HOME must NEVER carry parent refresh_token!"
    );
    let eph_doc: Value = serde_json::from_str(&eph_raw)?;
    assert!(eph_doc["tokens"]["access_token"].as_str().is_some());
    assert!(eph_doc["tokens"]["id_token"].as_str().is_some());
    assert_eq!(
        eph_doc["tokens"]["refresh_token"].as_str(),
        Some(""),
        "ephemeral child CODEX_HOME must use empty refresh_token for CLI deserialization!"
    );
    match std::process::Command::new("codex")
        .args(["login", "status"])
        .env("CODEX_HOME", &eph_home)
        .env_remove("OPENAI_API_KEY")
        .output()
    {
        Ok(out) => {
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                out.status.success(),
                "real `codex login status` failed on exported auth.json: {combined}"
            );
            assert!(
                combined.contains("ChatGPT"),
                "unexpected status: {combined}"
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }

    // P1-2: Telegram network error MUST NOT leak bot token in Display or Debug!
    let secret_bot_token = "888777666:AA_SUPER_SECRET_BOT_TOKEN_DO_NOT_LOG";
    let tg = TelegramChannel::new(
        TelegramConfig {
            enabled: true,
            api_base_url: "http://127.0.0.1:1".to_string(),
            bot_token: Some(secret_bot_token.to_string()),
            allowed_user_ids: vec![777],
            default_chat_id: "10001".to_string(),
            poll_timeout_secs: 1,
        },
        Store::open_in_memory()?,
    );
    let tg_err = tg
        .send_text("10001", "hello")
        .await
        .expect_err("connection to port 1 must fail");
    let display_str = format!("{tg_err:#}");
    let debug_str = format!("{tg_err:?}");
    assert!(
        !display_str.contains(secret_bot_token) && !debug_str.contains(secret_bot_token),
        "Telegram HTTP error leaked bot token! display={display_str} debug={debug_str}"
    );

    Ok(())
}

#[tokio::test]
async fn test_phase1_privilege_isolation_three_card_entries_and_card_idempotency() -> Result<()> {
    let state = MockWorldState::default();
    let base_url = start_mock_server(state.clone()).await;
    let tmp = TempDir::new()?;
    let cfg = make_test_config(&tmp, &base_url);

    let store = Store::open(&cfg.db_path)?;
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let models = ModelRegistry::new(cfg.clone());
    let (mailbox_tx, mut mailbox_rx) = MainMailbox::channel(64);

    let subagents = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        mailbox_tx.clone(),
    );
    let card_router = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
    let mock_channel = Arc::new(MockChannel::default());
    let main_agent = MainAgent::new(
        cfg.clone(),
        store.clone(),
        inbox,
        cal,
        models,
        subagents.clone(),
        mock_channel.clone(),
        card_router.clone(),
    );

    // ---- Bug-5: Tight-loop same-millisecond subagent dispatch MUST NOT collide on task_id! ----
    *state.codex_mode.lock().unwrap() = "worker_noop".to_string();
    let mut ids = std::collections::HashSet::new();
    for i in 0..12 {
        let tid = subagents.dispatch(
            "assistant_worker",
            &format!("job-{i}"),
            "noop",
            &[],
            None,
            None,
        )?;
        assert!(
            tid.len() > 20,
            "task_id must retain full UUIDv7 entropy: {tid}"
        );
        assert!(ids.insert(tid), "duplicate task_id generated in same ms!");
    }
    // Drain and finalize the 12 background completions so their outbox entries are marked `sent`
    for _ in 0..12 {
        let ev = tokio::time::timeout(Duration::from_secs(5), mailbox_rx.recv())
            .await?
            .expect("noop worker completed");
        main_agent.handle_event(ev).await?;
    }

    // ---- Bug-3 Entry 1 + P1-1 + P1-5: Worker proposal automatically sends tentative card,
    //      background report runs with ZERO tools & is NEVER stored as `role = "user"`! ----
    *state.gemini_mode.lock().unwrap() = "dispatch_worker".to_string();
    *state.codex_mode.lock().unwrap() = "worker_propose".to_string();

    store.enqueue_inbound_update(&InboundUpdateRecord {
        channel: "telegram".to_string(),
        update_id: 901,
        kind: "message".to_string(),
        chat_id: "10001".to_string(),
        user_id: "777".to_string(),
        callback_id: None,
        payload_text: "帮我查课题组周会时间并建个提案".to_string(),
        status: "pending".to_string(),
        created_at_ms: now_ms(),
        updated_at_ms: now_ms(),
    })?;

    // Simulate send failure first -> P1-5: reply is durably staged in `outbound_deliveries` (`chat_reply`)
    // so recovery delivers the exact reply WITHOUT re-running `dispatch_subagent` a second time!
    mock_channel.fail_send.store(true, Ordering::SeqCst);
    assert!(
        main_agent
            .handle_event(MainEvent::UserChat {
                channel: "telegram".to_string(),
                chat_id: "10001".to_string(),
                user_id: "777".to_string(),
                text: "帮我查课题组周会时间并建个提案".to_string(),
                inbound_update_id: Some(901),
            })
            .await
            .is_err()
    );
    assert!(
        store.list_pending_inbound_updates("telegram")?.is_empty(),
        "inbound transitioned atomically to reply outbox"
    );
    assert!(
        !store.list_pending_outbound_deliveries()?.is_empty(),
        "unsent chat_reply MUST remain pending in outbound_deliveries!"
    );

    // Heal channel & run `recover_pending_outbox` -> sends reply cleanly, 0 duplicate subagents!
    mock_channel.fail_send.store(false, Ordering::SeqCst);
    main_agent.recover_pending_outbox(&mailbox_tx).await?;

    tokio::time::timeout(Duration::from_secs(5), async {
        while mock_channel.sent_cards.lock().unwrap().is_empty()
            || !store.list_pending_outbound_deliveries()?.is_empty()
        {
            let event = mailbox_rx.recv().await.expect("live or recovered delivery");
            main_agent.handle_event(event).await?;
        }
        while let Ok(event) = mailbox_rx.try_recv() {
            main_agent.handle_event(event).await?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert!(
        store.list_pending_outbound_deliveries()?.is_empty(),
        "all outbound deliveries marked sent after delivery!"
    );

    assert!(
        !state.background_report_saw_tools.load(Ordering::SeqCst),
        "P1-1 violation: background report model call must have ZERO tools!"
    );
    let roles = store.raw_session_roles("telegram:10001")?;
    assert_eq!(roles.last().map(String::as_str), Some("background_summary"));

    // Worker's `calendar_propose` automatically emitted a tentative card!
    let worker_card = {
        let cards = mock_channel.sent_cards.lock().unwrap();
        assert!(
            !cards.is_empty(),
            "worker proposal must auto-emit tentative card!"
        );
        cards.last().unwrap().1.clone()
    };
    let rs_cb = worker_card.rows[0][1].callback_data.clone();
    let ig_cb = worker_card.rows[0][2].callback_data.clone();

    // ---- Bug-3 Entry 2: Direct `create_confirmed` automatically emits `[↩️ 撤回]` card! ----
    *state.gemini_mode.lock().unwrap() = "create_confirmed".to_string();
    let cards_before_direct = mock_channel.sent_cards.lock().unwrap().len();
    main_agent
        .handle_event(MainEvent::UserChat {
            channel: "telegram".to_string(),
            chat_id: "10001".to_string(),
            user_id: "777".to_string(),
            text: "明晚八点加个东操场夜跑".to_string(),
            inbound_update_id: None,
        })
        .await?;
    assert_eq!(
        mock_channel.sent_cards.lock().unwrap().len(),
        cards_before_direct + 1,
        "create_confirmed must auto-emit undo card!"
    );

    // The button only queues a fixed question. An actual user reply triggers the change.
    let roles_before = store.raw_session_roles("telegram:10001")?;
    let calls_before = state.gemini_calls.load(Ordering::SeqCst);
    let cards_before_rs = mock_channel.sent_cards.lock().unwrap().len();
    card_router
        .handle_callback(mock_channel.as_ref(), "777", &rs_cb, &mailbox_tx)
        .await?;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), mailbox_rx.recv())
            .await?
            .expect("reschedule prompt queued");
        let question = matches!(&event, MainEvent::OutboxReady { delivery_id } if delivery_id.starts_with("outbox_reschedule_"));
        main_agent.handle_event(event).await?;
        if question {
            break;
        }
    }
    assert_eq!(state.gemini_calls.load(Ordering::SeqCst), calls_before);
    assert_eq!(store.raw_session_roles("telegram:10001")?, roles_before);
    assert_eq!(state.calendar.lock().unwrap()[0].status, "tentative");
    assert_eq!(
        mock_channel.sent_cards.lock().unwrap().len(),
        cards_before_rs
    );
    assert_eq!(
        mock_channel.sent_texts.lock().unwrap().last().unwrap().1,
        "想改到什么时候？"
    );

    *state.gemini_mode.lock().unwrap() = "clarification".into();
    main_agent
        .handle_event(MainEvent::UserChat {
            channel: "telegram".into(),
            chat_id: "10001".into(),
            user_id: "777".into(),
            text: "还是之前选中的那场吗？".into(),
            inbound_update_id: None,
        })
        .await?;
    assert_eq!(state.calendar.lock().unwrap()[0].status, "tentative");
    *state.gemini_mode.lock().unwrap() = "reschedule_event".to_string();
    main_agent
        .handle_event(MainEvent::UserChat {
            channel: "telegram".into(),
            chat_id: "10001".into(),
            user_id: "777".into(),
            text: "改成周五晚上七点".into(),
            inbound_update_id: None,
        })
        .await?;
    assert_eq!(
        mock_channel.sent_cards.lock().unwrap().len(),
        cards_before_rs + 1,
        "reschedule must auto-emit rescheduled undo card!"
    );
    assert_eq!(state.calendar.lock().unwrap()[0].status, "confirmed");
    let turns = store.load_recent_chat_turns("telegram:10001", 100)?;
    let last_user = &turns.iter().rfind(|(role, _)| role == "user").unwrap().1;
    assert!(last_user.ends_with("\n改成周五晚上七点") && !last_user.contains("目标 ID"));

    // ---- P1-6: Dismiss (`ig`) error surfacing + idempotent retry (0 duplicate dismissed_clues!) ----
    state.fail_dismiss.store(true, Ordering::SeqCst);
    let first_ig = card_router
        .handle_callback(mock_channel.as_ref(), "777", &ig_cb, &mailbox_tx)
        .await;
    assert!(
        first_ig.is_err(),
        "calendar dismiss failure MUST NOT be silently swallowed!"
    );
    assert!(store.list_recent_dismissed_clues(10)?.is_empty());

    // Heal calendar dismiss and click `ig` TWICE -> transitions cleanly once, 0 duplicate clues!
    state.fail_dismiss.store(false, Ordering::SeqCst);
    card_router
        .handle_callback(mock_channel.as_ref(), "777", &ig_cb, &mailbox_tx)
        .await?;
    card_router
        .handle_callback(mock_channel.as_ref(), "777", &ig_cb, &mailbox_tx)
        .await?;
    assert_eq!(
        store.list_recent_dismissed_clues(10)?.len(),
        1,
        "retrying `[🗑 忽略]` MUST NOT record duplicate dismissed_clues!"
    );
    assert_eq!(state.calendar.lock().unwrap()[0].status, "dismissed");

    Ok(())
}

#[tokio::test]
async fn test_phase2_utf8_sse_multipage_drain_outbox_ack_and_isolated_replay() -> Result<()> {
    // ---- FD-3 isolation & Chinese UTF-8 framing in HookRunner + UrgencyGate ----
    let urgent_event = InboxEvent {
        id: 99,
        source: "dingtalk".to_string(),
        external_id: Some("utf8:99".to_string()),
        conversation_id: Some("cid_mcm".to_string()),
        conversation_alias: None,
        display_title: None,
        chat_type: "group".to_string(),
        conversation_title: Some("数模美赛群".to_string()),
        sender_id: None,
        sender_name: Some("队长".to_string()),
        title: None,
        body: "@aumn 紧急：美赛论文摘要今晚十点前定稿！".to_string(),
        occurred_at_ms: Some(now_ms()),
        received_at_ms: now_ms(),
        policy: Some("normal".to_string()),
        meta_json: json!({}),
    };
    let hook_tmp = TempDir::new()?;
    let hook_base = start_mock_server(MockWorldState::default()).await;
    let mut hook_cfg = make_test_config(&hook_tmp, &hook_base);
    hook_cfg.hooks.seed_builtins = false;
    let hook_store = Store::open(&hook_cfg.db_path)?;
    let hook_models = ModelRegistry::new(hook_cfg.clone());
    let hook_skills = Arc::new(aumn_agent::skills::SkillRegistry::scan(&hook_cfg.skills));
    let hook_mem = Arc::new(aumn_agent::memory::MemorySystem::new(
        hook_cfg.memory.clone(),
        hook_store.clone(),
    ));
    let hook_runner = HookRunner::new(
        hook_cfg.clone(),
        hook_store.clone(),
        InboxClient::new(&hook_cfg.hub),
        CalClient::new(&hook_cfg.cal)?,
        hook_models,
        hook_skills,
        hook_mem,
        Arc::new(aumn_agent::tools::workspace::WorkspacePolicy::new(&hook_cfg)),
    )?;
    let body_quoted = format!("'{}'", urgent_event.body.replace('\'', "'\"'\"'"));
    let payload_quoted = format!(
        "'{}'",
        serde_json::to_string(&urgent_event)?.replace('\'', "'\"'\"'")
    );
    hook_store.upsert_hook_once(
        None,
        &HookUpsert {
            name: "utf8-noise-test".into(),
            description: "UTF-8 + FD-3 test".into(),
            script: format!(
                "source \"$AUMN_HOOK_RUNTIME\"\necho 'noisy stdout ignored'\necho 'stderr ignored' >&2\nwake {body_quoted} {payload_quoted}"
            ),
            poll_interval_secs: 60,
            wake_prompt: "verify".into(),
            priority: "urgent".into(),
            debounce_ms: 0,
            worker_profile: "readonly".into(),
            expires_at_ms: None,
            max_consecutive_failures: 3,
            target_channel: None,
            target_chat_id: None,
        },
    )?;
    let hook_res = hook_runner.run_hook_once("utf8-noise-test", false).await?;
    let HookProbeOutcome::Wake {
        summary,
        payload,
        stdout_tail,
        ..
    } = hook_res.outcome
    else {
        panic!("expected Wake outcome from FD-3 hook, got: {:?}", hook_res.outcome);
    };
    assert_eq!(summary, urgent_event.body);
    assert!(!summary.contains('\u{FFFD}'));
    assert!(stdout_tail.contains("noisy stdout ignored"));
    assert_eq!(payload["body"], urgent_event.body);

    let mem_store = Store::open_in_memory()?;
    let gate = UrgencyGate::new(AgentConfig::default().identity, mem_store);
    assert!(matches!(
        gate.evaluate(&urgent_event),
        GateDecision::BreakGlass { .. }
    ));

    // ---- P1-3 & P1-4: Multi-page backlog (`max_batch_events = 2`, 5 events) + Proposal fail-before-ACK ----
    let state = MockWorldState::default();
    *state.codex_mode.lock().unwrap() = "patrol_dynamic".to_string();
    for id in 1..=5 {
        let body = if id == 5 {
            "@aumn 课题组周会定在周四晚八点实验楼 402".to_string()
        } else {
            format!("普通群聊消息 #{id}")
        };
        state.inbox.lock().unwrap().push(InboxEvent {
            id,
            source: "dingtalk".to_string(),
            external_id: Some(format!("c:{id}")),
            conversation_id: Some("cid_lab".to_string()),
            conversation_alias: None,
            display_title: None,
            chat_type: "group".to_string(),
            conversation_title: Some("课题组群".to_string()),
            sender_id: None,
            sender_name: Some("成员".to_string()),
            title: None,
            body,
            occurred_at_ms: Some(now_ms()),
            received_at_ms: now_ms(),
            policy: Some("normal".to_string()),
            meta_json: json!({}),
        });
    }

    let base_url = start_mock_server(state.clone()).await;
    let tmp = TempDir::new()?;
    let mut cfg = make_test_config(&tmp, &base_url);
    cfg.patrol.max_batch_events = 2; // Force 3 pages (1..2, 3..4, 5)!

    let store = Store::open(&cfg.db_path)?;
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let models = ModelRegistry::new(cfg.clone());
    let (mailbox_tx, mut mailbox_rx) = MainMailbox::channel(16);
    let patrol = PatrolEngine::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal,
        models.clone(),
        mailbox_tx.clone(),
    );

    // P1-3: Inject proposal failure -> break-glass fast-track on #5 MUST fail BEFORE advancing cursor!
    state.fail_proposals.store(true, Ordering::SeqCst);
    let ev5 = state.inbox.lock().unwrap()[4].clone();
    patrol.notify_external_event_for_test(ev5.clone());
    assert!(patrol.run_incremental_patrol("break_glass").await.is_err());
    assert_eq!(inbox.get_cursor(&cfg.hub.consumer_id).await?.last_event_id, 0);

    // Heal proposals -> break-glass fast-tracks #5 AND drains all pages 1..=5 without double-creating proposal!
    state.fail_proposals.store(false, Ordering::SeqCst);
    patrol.notify_external_event_for_test(ev5);
    let drained = patrol
        .run_incremental_patrol("break_glass")
        .await?
        .expect("drained multi-page backlog");
    assert_eq!(drained.to_event_id, 5);
    assert!(drained.pages_processed >= 3);
    assert!(patrol.is_idle());
    assert_eq!(inbox.get_cursor(&cfg.hub.consumer_id).await?.last_event_id, 5);
    assert_eq!(state.calendar.lock().unwrap().len(), 1);
    assert_eq!(store.list_pending_outbound_deliveries()?.len(), 1);
    let _ = mailbox_rx.try_recv().expect("PatrolEscalation queued");

    // ---- Bug-4: Non-dry-run `replay_range` uses isolated cursor and NEVER jumps production cursor! ----
    inbox.rewind_cursor(&cfg.hub.consumer_id, 1).await?;
    let replay_out = patrol.replay_range(4, 5, false, true, false).await?;
    assert!(replay_out.would_escalate);
    assert!(
        !replay_out.notification_delivered,
        "CLI replay without consumer must report notification_delivered = false!"
    );
    assert_eq!(
        inbox.get_cursor(&cfg.hub.consumer_id).await?.last_event_id,
        1,
        "production cursor MUST NOT be modified by replay_range!"
    );
    assert_eq!(
        inbox
            .get_cursor(&format!("{}-replay", cfg.hub.consumer_id))
            .await?
            .last_event_id,
        5
    );

    Ok(())
}

#[tokio::test]
async fn test_phase3_acp_coder_flags_briefing_and_crash_safe_reminders() -> Result<()> {
    let state = MockWorldState::default();
    *state.codex_mode.lock().unwrap() = "briefing".to_string();

    let now = now_ms();
    state.calendar.lock().unwrap().push(CalendarEvent {
        id: "ev_remind_1".to_string(),
        ics_uid: "uid_remind_1@aumn".to_string(),
        source: "manual".to_string(),
        external_id: None,
        title: "操作系统实验验收".to_string(),
        description: String::new(),
        location: Some("机房 302".to_string()),
        category: "class".to_string(),
        event_kind: "span".to_string(),
        all_day: false,
        start_at_ms: now + 10 * 60_000,
        end_at_ms: now + 70 * 60_000,
        start_date: None,
        end_date: None,
        timezone: "Asia/Shanghai".to_string(),
        rrule: None,
        status: "confirmed".to_string(),
        priority: 2,
        confidence: None,
        source_inbox_id: None,
        source_ref: None,
        reminders_minutes: vec![15],
        created_by: "me".to_string(),
        version: 1,
        created_at_ms: now,
        updated_at_ms: now,
    });

    let base_url = start_mock_server(state.clone()).await;
    let tmp = TempDir::new()?;
    let cfg = make_test_config(&tmp, &base_url);
    let store = Store::open(&cfg.db_path)?;
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let models = ModelRegistry::new(cfg.clone());
    let (mailbox_tx, mut mailbox_rx) = MainMailbox::channel(16);

    // Bug-1: Strict fake `codex` script verifying `-a never` comes BEFORE `exec` (and rejects `-a` after `exec`!)
    let enricher = SpecEnricher::new(cfg.style_guide_path.clone(), &cfg.timezone);
    let ui_spec = enricher.enrich("acp_coder", "更新看板样式", "调整配色", &["ui".to_string()]);
    assert!(ui_spec.contains("#faf7f2"));

    let strict_fake_codex = tmp.path().join("strict-codex.sh");
    std::fs::write(
        &strict_fake_codex,
        r#"#!/bin/sh
set -eu
if [ "$1" != "-a" ] || [ "$3" != "exec" ]; then
  echo "unexpected top-level arguments before exec: $1 $2 $3" >&2
  exit 2
fi
case "$2" in
  never)
    ;;
  on-request)
    [ "$4" = "-c" ] && [ "$5" = 'approvals_reviewer="auto_review"' ] &&
    [ "$6" = "-c" ] && [ "$7" = 'default_permissions="aumn_worker"' ] || exit 2
    case "$9" in
      *'":root"="write"'*'"deny"'*) ;;
      *) exit 2 ;;
    esac
    ;;
  *)
    exit 2
    ;;
esac
shift 3
out=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -a|--ask-for-approval)
      echo "error: unexpected argument '$1' after exec" >&2
      exit 2
      ;;
    -o)
      out="$2"
      shift 2
      ;;
    *)
      shift
      ;;
  esac
done
echo "已完成 Worktree 沙箱代码修改并通过单测" > "$out"
"#,
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&strict_fake_codex, std::fs::Permissions::from_mode(0o755))?;
    }

    let restricted = AcpCoderConfig {
        codex_bin: strict_fake_codex.to_string_lossy().to_string(),
        codex_acp_bin: String::new(),
        default_workspace: tmp.path().to_path_buf(),
        allowed_roots: Vec::new(),
        sandbox_mode: "workspace-write".to_string(),
        use_worktree: true,
        timeout_secs: 30,
        ..AcpCoderConfig::default()
    };
    let runner = AcpCoderRunner::new(restricted.clone());
    let coder_out = runner
        .execute("t1", &ui_spec, None, None, CancellationToken::new())
        .await?;
    assert!(coder_out.contains("已完成 Worktree 沙箱代码修改"));
    let full_access = AcpCoderRunner::new(AcpCoderConfig {
        sandbox_mode: AcpCoderConfig::default().sandbox_mode,
        ..restricted
    });
    assert!(
        full_access
            .execute("t2", &ui_spec, None, None, CancellationToken::new())
            .await?
            .contains("已完成 Worktree 沙箱代码修改")
    );

    // P1-5: Two-phase reminder recovery when send fails before `mark_reminder_sent`!
    let subagents = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        mailbox_tx.clone(),
    );
    let card_router = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
    let mock_channel = Arc::new(MockChannel::default());
    let main_agent = MainAgent::new(
        cfg.clone(),
        store.clone(),
        inbox,
        cal.clone(),
        models.clone(),
        subagents,
        mock_channel.clone(),
        card_router,
    );
    let scheduler = Scheduler::new(cfg, store.clone(), cal, models, mailbox_tx.clone());

    assert_eq!(scheduler.check_due_reminders(now).await?, 1);
    let rem_ev = mailbox_rx.try_recv().expect("ReminderDue queued");

    // Simulate Telegram outage during reminder send -> reminder stays `pending`, NOT `sent`!
    mock_channel.fail_send.store(true, Ordering::SeqCst);
    assert!(main_agent.handle_event(rem_ev).await.is_err());

    // Simulate restart (`stale_after_ms = 0`) -> re-claims and delivers once Telegram recovers!
    mock_channel.fail_send.store(false, Ordering::SeqCst);
    assert_eq!(
        scheduler
            .check_due_reminders_with_stale(now + 1_000, 0)
            .await?,
        1
    );
    let rem_retry = mailbox_rx.try_recv().expect("ReminderDue re-queued");
    main_agent.handle_event(rem_retry).await?;

    // Now marked `sent` -> even with `stale_after_ms = 0`, never double-fires!
    assert_eq!(
        scheduler
            .check_due_reminders_with_stale(now + 2_000, 0)
            .await?,
        0
    );

    // Reserving a digest leaves it unflushed until the queued briefing is delivered.
    store.upsert_digest_item(2, Some("学院通知群"), "下周选课预览通知", 2)?;
    let evening_text = scheduler
        .generate_briefing(BriefingKind::Evening, false)
        .await?;
    assert!(evening_text.contains("选课预览"));
    let briefing = mailbox_rx
        .try_recv()
        .expect("durable evening briefing is queued");
    assert_eq!(store.fetch_unflushed_digest(10)?.len(), 1);
    assert!(store.get_kv("scheduler.last_evening_date")?.is_none());
    mock_channel.fail_send.store(true, Ordering::SeqCst);
    assert!(main_agent.handle_event(briefing).await.is_err());
    assert_eq!(store.fetch_unflushed_digest(10)?.len(), 1);
    assert!(store.get_kv("scheduler.last_evening_date")?.is_none());
    assert_eq!(store.list_pending_outbound_deliveries()?.len(), 1);
    assert_eq!(
        scheduler
            .generate_briefing(BriefingKind::Evening, false)
            .await?,
        evening_text
    );
    store.upsert_digest_item(3, None, "排队后新增的摘要", 1)?;
    mock_channel.fail_send.store(false, Ordering::SeqCst);
    assert_eq!(main_agent.recover_pending_outbox(&mailbox_tx).await?, 1);
    main_agent.handle_event(mailbox_rx.try_recv()?).await?;
    assert_eq!(store.fetch_unflushed_digest(10)?[0].inbox_event_id, 3);
    assert_eq!(store.fetch_unflushed_digest(10)?.len(), 1);
    assert!(store.get_kv("scheduler.last_evening_date")?.is_some());
    assert!(store.list_pending_outbound_deliveries()?.is_empty());

    Ok(())
}

#[tokio::test]
async fn worker_failures_preserve_proposal_cards_and_atomic_completion() -> Result<()> {
    let state = MockWorldState::default();
    let url = start_mock_server(state.clone()).await;
    let tmp = TempDir::new()?;
    let cfg = make_test_config(&tmp, &url);
    let channel = Arc::new(MockChannel::default());
    let start = || -> Result<_> {
        let store = Store::open(&cfg.db_path)?;
        let inbox = InboxClient::new(&cfg.hub);
        let cal = CalClient::new(&cfg.cal)?;
        let models = ModelRegistry::new(cfg.clone());
        let (tx, rx) = MainMailbox::channel(16);
        let workers = SubagentRuntime::new(
            cfg.clone(),
            store.clone(),
            inbox.clone(),
            cal.clone(),
            models.clone(),
            tx.clone(),
        );
        let cards = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
        let main = MainAgent::new(
            cfg.clone(),
            store.clone(),
            inbox,
            cal,
            models,
            workers.clone(),
            channel.clone(),
            cards,
        );
        Ok((store, workers, main, tx, rx))
    };

    let (store, workers, main, _, mut rx) = start()?;
    let sql = rusqlite::Connection::open(&cfg.db_path)?;
    *state.codex_mode.lock().unwrap() = "worker_noop".into();
    // Trigger each half of the commit separately and observe from an independent connection.
    for trigger in [
        "BEFORE UPDATE OF status ON subagent_tasks WHEN NEW.status='completed'",
        "BEFORE INSERT ON outbound_deliveries WHEN NEW.kind='subagent_completed'",
    ] {
        sql.execute_batch(&format!(
            "CREATE TRIGGER no_finish {trigger} BEGIN SELECT RAISE(ABORT,'fixture'); END;"
        ))?;
        let id = workers.dispatch("worker", "atomic", "noop", &[], None, Some("10001".into()))?;
        assert!(
            tokio::time::timeout(Duration::from_millis(350), rx.recv())
                .await
                .is_err()
        );
        assert_eq!(store.get_subagent_task(&id)?.unwrap().status, "running");
        assert!(store.list_pending_outbound_deliveries()?.is_empty());
        sql.execute_batch("DROP TRIGGER no_finish;")?;
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await?
            .unwrap();
        assert_eq!(store.get_subagent_task(&id)?.unwrap().status, "completed");
        channel.fail_send.store(true, Ordering::SeqCst);
        assert!(main.handle_event(event).await.is_err());
        let (reopened, _, recovered, tx, mut queue) = start()?;
        assert_eq!(reopened.fail_interrupted_subagents()?, 0);
        channel.fail_send.store(false, Ordering::SeqCst);
        recovered.recover_pending_outbox(&tx).await?;
        recovered.handle_event(queue.recv().await.unwrap()).await?;
        assert!(reopened.is_outbox_sent(&format!("outbox_sub_{id}"))?);
    }
    assert_eq!(channel.sent_texts.lock().unwrap().len(), 2);

    *state.codex_mode.lock().unwrap() = "worker_propose_fail".into();
    // One Hub success with its receipt recorded; one Hub success while SQLite
    // rejects the returned event, leaving just the stable request for recovery.
    for lost_receipt in [false, true] {
        if lost_receipt {
            sql.execute_batch("CREATE TRIGGER lose_receipt BEFORE UPDATE OF event_json ON worker_proposals BEGIN SELECT RAISE(ABORT,'fixture'); END;")?;
        }
        let id = workers.dispatch(
            "worker",
            "partial",
            "propose",
            &[],
            None,
            Some("10001".into()),
        )?;
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await?
            .unwrap();
        let task = store.get_subagent_task(&id)?.unwrap();
        assert_eq!(task.status, "failed");
        assert!(
            task.error_msg.as_deref().unwrap().contains("400"),
            "{task:?}"
        );
        let written: bool = sql.query_row(
            "SELECT event_json IS NOT NULL FROM worker_proposals WHERE task_id=?1",
            [&id],
            |row| row.get(0),
        )?;
        assert_eq!(written, !lost_receipt);
        if lost_receipt {
            sql.execute_batch("DROP TRIGGER lose_receipt;")?;
            // Hub has already written it. Recover even if POST is now unavailable.
            state.fail_proposals.store(true, Ordering::SeqCst);
        }
        channel.fail_send.store(true, Ordering::SeqCst);
        assert!(main.handle_event(event).await.is_err());
        let (reopened, _, recovered, tx, mut queue) = start()?;
        channel.fail_send.store(false, Ordering::SeqCst);
        recovered.recover_pending_outbox(&tx).await?;
        recovered.handle_event(queue.recv().await.unwrap()).await?;
        assert!(reopened.is_outbox_sent(&format!("outbox_sub_{id}"))?);
    }
    assert_eq!(state.calendar.lock().unwrap().len(), 2);
    let cards = channel.sent_cards.lock().unwrap();
    assert_eq!(cards.len(), 2);
    assert!(
        cards
            .iter()
            .all(|(_, card)| card.rows[0][0].label.contains("确认"))
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires a locally built aumn-cal binary (AUMN_CAL_TEST_BIN)"]
async fn cal_uds_quick_actions_cards_and_reminder_hook() -> Result<()> {
    use aumn_agent::channels::encode_card_callback;
    use aumn_agent::cal_client::{PatchCalendarRequest, ProposalCalendarRequest};
    use aumn_agent::config::CalConfig;
    use aumn_agent::mailbox::ConflictUpdateItem;
    use std::{
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        process::{Child, Command, Stdio},
    };

    struct Daemon(Child);
    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let bin = PathBuf::from(std::env::var_os("AUMN_CAL_TEST_BIN").expect("set AUMN_CAL_TEST_BIN"))
        .canonicalize()?;
    let remain_script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../aumn-cal/deploy/reminders.sh")
        .canonicalize()?;
    let temp = TempDir::new_in("/tmp")?;
    let socket = temp.path().join("cal.sock");
    let cal_cfg = temp.path().join("cal.toml");
    std::fs::write(
        &cal_cfg,
        format!(
            "listen = \"127.0.0.1:0\"\nsocket = {:?}\ndatabase = {:?}\n",
            socket.to_str().unwrap(),
            temp.path().join("cal.db").to_str().unwrap()
        ),
    )?;
    let mut daemon = Daemon(
        Command::new(&bin)
            .arg("--config")
            .arg(&cal_cfg)
            .arg("serve")
            .env("AUMN_CAL_AGENT_TOKEN", "agent-test")
            .stdout(Stdio::null())
            .spawn()?,
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while !socket.exists() {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "calendar daemon exited before binding its socket"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let hook = temp.path().join("reminder.sh");
    let quote = |path: &Path| format!("'{}'", path.to_str().unwrap().replace('\'', "'\"'\"'"));
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\nAUMN_CAL_BIN={} exec {}\n",
            quote(&bin),
            quote(&remain_script)
        ),
    )?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;

    let state = MockWorldState::default();
    let base = start_mock_server(state.clone()).await;
    let mut cfg = make_test_config(&temp, &base);
    cfg.cal = CalConfig {
        uds_path: Some(socket.clone()),
        reminder_hook: Some(hook),
        token: Some("agent-test".into()),
        ..CalConfig::default()
    };
    let inbox = InboxClient::validated(&cfg.hub)?;
    let cal = CalClient::new(&cfg.cal)?;
    let store = Store::open(&cfg.db_path)?;
    let (tx, mut rx) = MainMailbox::channel(16);
    let models = ModelRegistry::new(cfg.clone());
    let workers = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        tx.clone(),
    );
    let channel = Arc::new(MockChannel::default());
    let cards = Arc::new(CardRouter::new(
        store.clone(),
        cal.clone(),
        cfg.timezone.clone(),
    ));
    let scheduler = Scheduler::new(
        cfg.clone(),
        store.clone(),
        cal.clone(),
        models.clone(),
        tx.clone(),
    );
    let agent = MainAgent::new(
        cfg,
        store.clone(),
        inbox,
        cal.clone(),
        models,
        workers,
        channel.clone(),
        cards.clone(),
    );

    let telegram = |text: &str| MainEvent::UserChat {
        channel: "telegram".into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        text: text.to_owned(),
        inbound_update_id: None,
    };
    *state.gemini_mode.lock().unwrap() = "cal_agenda".into();
    agent
        .handle_event(telegram("查一下今天的日程和待办"))
        .await?;
    *state.gemini_mode.lock().unwrap() = "cal_create_confirmed".into();
    agent
        .handle_event(telegram("帮我记录 8 月 12 日晚六点会议"))
        .await?;
    let saved = cal
        .list_events(1_800_000_000_000, 1_820_000_000_000, Some(&["confirmed"]))
        .await?;
    assert_eq!(saved[0].title, "快速记录");

    let http = reqwest::Client::builder().unix_socket(socket).build()?;
    let commit_without_card =
        |event_id: &str, action: &str, card_id: &str, op: &str, version: i64| {
            http.post(format!("http://localhost/v1/events/{event_id}/{action}"))
                .bearer_auth("agent-test")
                .header("Idempotency-Key", format!("card:{card_id}:{op}:{version}"))
                .json(&json!({"version":version}))
                .send()
        };
    let proposal_request = ProposalCalendarRequest {
        title: "群消息提案".into(),
        description: None,
        location: None,
        category: "general".into(),
        event_kind: "span".into(),
        all_day: false,
        start_at_ms: saved[0].start_at_ms,
        end_at_ms: saved[0].end_at_ms,
        timezone: "Asia/Shanghai".into(),
        confidence: Some(0.9),
        source_inbox_id: Some(42),
        external_id: Some("event-proposal-42".into()),
    };
    let proposal = cal.propose_event(&proposal_request).await?;
    assert_eq!(proposal.source_inbox_id, Some(42));
    let proposal_card = cards
        .send_tentative_proposal_card(channel.as_ref(), "10001", &proposal)
        .await?;
    let callback = || {
        channel.sent_cards.lock().unwrap().last().unwrap().1.rows[0][0]
            .callback_data
            .clone()
    };
    let due_card = callback();
    let calls = state.gemini_calls.load(Ordering::SeqCst);
    cards
        .handle_callback(channel.as_ref(), "777", &due_card, &tx)
        .await?;
    let confirmed = cal.get_event(&proposal.id).await?;
    assert_eq!(confirmed.status, "confirmed");
    let undo = channel.edited_cards.lock().unwrap().last().unwrap().2.rows[0][0]
        .callback_data
        .clone();
    assert_eq!(
        commit_without_card(
            &proposal.id,
            "restore",
            &proposal_card,
            "un",
            confirmed.version
        )
        .await?
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        cards
            .handle_callback(channel.as_ref(), "777", &undo, &tx)
            .await?,
        "已撤回刚才的操作"
    );
    let restored = cal.get_event(&proposal.id).await?;
    assert_eq!(restored.status, "tentative");
    assert_eq!(restored.version, confirmed.version + 1);

    let proposal = cal
        .propose_event(&ProposalCalendarRequest {
            title: "忽略响应丢失".into(),
            external_id: Some("lost-dismiss".into()),
            ..proposal_request
        })
        .await?;
    let dismiss_card = cards
        .send_tentative_proposal_card(channel.as_ref(), "10001", &proposal)
        .await?;
    assert_eq!(
        commit_without_card(
            &proposal.id,
            "dismiss",
            &dismiss_card,
            "ig",
            proposal.version
        )
        .await?
        .status(),
        StatusCode::OK
    );
    let ignore = encode_card_callback(&dismiss_card, "ig");
    assert_eq!(
        cards
            .handle_callback(channel.as_ref(), "777", &ignore, &tx)
            .await?,
        "已忽略并记入防打扰样本"
    );
    assert_eq!(
        cards
            .handle_callback(channel.as_ref(), "777", &ignore, &tx)
            .await?,
        "该卡片已处理"
    );
    let dismissed = cal.get_event(&proposal.id).await?;
    assert_eq!(dismissed.version, proposal.version + 1);
    assert_eq!(dismissed.status, "dismissed");
    assert_eq!(store.list_recent_dismissed_clues(10)?.len(), 1);

    let original = &saved[0];
    let conflict = ConflictUpdateItem {
        existing_event_id: original.id.clone(),
        existing_title: original.title.clone(),
        proposed_change: "更新名称和地点".into(),
        source_inbox_id: None,
        new_title: Some("审核后的名称".into()),
        new_location: Some("审核后的地点".into()),
        new_start_at_rfc3339: None,
        new_end_at_rfc3339: None,
        cancel_event: false,
    };
    let conflict_card = cards
        .send_conflict_update_card(channel.as_ref(), "10001", "undo-conflict", &conflict)
        .await?;
    assert_eq!(
        cards
            .handle_callback(channel.as_ref(), "777", &callback(), &tx)
            .await?,
        "已应用日程变更"
    );
    let updated = cal.get_event(&original.id).await?;
    assert_eq!(updated.title, "审核后的名称");
    assert_eq!(updated.location.as_deref(), Some("审核后的地点"));
    assert_eq!(
        commit_without_card(
            &original.id,
            "restore",
            &conflict_card,
            "un",
            updated.version
        )
        .await?
        .status(),
        StatusCode::OK
    );
    let conflict_undo = encode_card_callback(&conflict_card, "un");
    assert_eq!(
        cards
            .handle_callback(channel.as_ref(), "777", &conflict_undo, &tx)
            .await?,
        "已撤回刚才的操作"
    );
    let restored = cal.get_event(&original.id).await?;
    assert_eq!(restored.title, original.title);
    assert_eq!(restored.location, original.location);
    assert_eq!(restored.version, updated.version + 1);

    let stale_card = cards
        .send_conflict_update_card(channel.as_ref(), "10001", "stale-undo", &conflict)
        .await?;
    cards
        .handle_callback(channel.as_ref(), "777", &callback(), &tx)
        .await?;
    let newer = cal
        .patch_event(
            &original.id,
            &PatchCalendarRequest {
                title: Some("后续手动编辑".into()),
                ..Default::default()
            },
        )
        .await?;
    let stale_undo = encode_card_callback(&stale_card, "un");
    assert_eq!(
        cards
            .handle_callback(channel.as_ref(), "777", &stale_undo, &tx)
            .await?,
        "日程已变更，这张撤回卡已过期"
    );
    let current = cal.get_event(&original.id).await?;
    assert_eq!(current.title, newer.title);
    assert_eq!(current.version, newer.version);
    assert_eq!(state.gemini_calls.load(Ordering::SeqCst), calls);

    *state.gemini_mode.lock().unwrap() = "cal_propose_todo".into();
    agent
        .handle_event(telegram("先发个待办确认卡，核对实验"))
        .await?;
    let todo_callback = callback();
    let calls = state.gemini_calls.load(Ordering::SeqCst);
    assert_eq!(
        cards
            .handle_callback(channel.as_ref(), "777", &todo_callback, &tx)
            .await?,
        "已确认待办"
    );
    assert_eq!(state.gemini_calls.load(Ordering::SeqCst), calls);

    let mut due = http
        .post("http://localhost/v1/todos")
        .bearer_auth("agent-test")
        .json(&json!({"title":"定点提醒测试","due_at_ms":now_ms() - 1000}))
        .send()
        .await?;
    assert_eq!(due.status(), StatusCode::CREATED);
    let _ = due.chunk().await?;
    assert_eq!(scheduler.check_due_reminders(now_ms()).await?, 1);
    let notification = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await?
        .unwrap();
    assert!(matches!(notification, MainEvent::CalReminderDue { .. }));
    agent.handle_event(notification.clone()).await?;
    agent.handle_event(notification).await?;
    let reminders = channel
        .sent_texts
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, text)| text.contains("待办到期：定点提醒测试"))
        .count();
    assert_eq!(reminders, 1);
    assert_eq!(state.gemini_calls.load(Ordering::SeqCst), calls);
    Ok(())
}
