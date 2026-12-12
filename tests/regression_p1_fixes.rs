use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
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
use aumn_agent::config::{AgentConfig, TelegramConfig};
use aumn_agent::inbox_client::{InboxClient, InboxEvent};
use aumn_agent::mailbox::{MailboxSender, MainEvent, MainMailbox};
use aumn_agent::main_agent::MainAgent;
use aumn_agent::memory::MemorySystem;
use aumn_agent::memory::archivist::MemoryArchivist;
use aumn_agent::patrol::PatrolEngine;
use aumn_agent::scheduler::Scheduler;
use aumn_agent::store::{InboundUpdateRecord, OutboundDeliveryRecord, Store, now_ms};
use aumn_agent::subagents::SubagentRuntime;
use aumn_agent::subagents::providers::ModelRegistry;

#[path = "regressions/agy_acp.rs"]
mod agy_acp;
#[path = "regressions/calendar_delivery.rs"]
mod calendar_delivery;

#[path = "regressions/foreground_review.rs"]
mod foreground_review;
#[path = "regressions/main_delivery.rs"]
mod main_delivery;
#[path = "regressions/main_models.rs"]
mod main_models;
#[path = "regressions/patrol.rs"]
mod patrol_recovery;
#[path = "regressions/telegram_controls.rs"]
mod telegram_controls;
#[path = "regressions/telegram_media.rs"]
mod telegram_media;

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
struct RecordingChannel {
    sent_texts: Arc<Mutex<Vec<(String, String)>>>,
    text_delay: Duration,
    sent_cards: Arc<Mutex<Vec<(String, OutboundCard)>>>,
    edited_cards: Arc<Mutex<Vec<(String, String, OutboundCard)>>>,
}

#[async_trait]
impl Channel for RecordingChannel {
    fn name(&self) -> &'static str {
        "telegram"
    }

    fn default_chat_id(&self) -> Option<String> {
        Some("10001".to_string())
    }

    async fn send_text(&self, chat_id: &str, text: &str) -> Result<String> {
        if !self.text_delay.is_zero() {
            tokio::time::sleep(self.text_delay).await;
        }
        let mut guard = self.sent_texts.lock().unwrap();
        guard.push((chat_id.to_string(), text.to_string()));
        Ok(format!("{}", 100 + guard.len()))
    }

    async fn send_card(&self, chat_id: &str, card: &OutboundCard) -> Result<String> {
        let mut guard = self.sent_cards.lock().unwrap();
        guard.push((chat_id.to_string(), card.clone()));
        Ok(format!("{}", 500 + guard.len()))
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
struct RegressionMockState {
    main_faults: Arc<main_delivery::Faults>,
    model_faults: Arc<main_models::Faults>,
    patrol_fixture: Arc<patrol_recovery::Faults>,
    inbox: Arc<Mutex<Vec<InboxEvent>>>,
    calendar: Arc<Mutex<Vec<CalendarEvent>>>,
    calendar_revisions: Arc<Mutex<HashMap<(String, i64), CalendarEvent>>>,
    restore_bodies: Arc<Mutex<Vec<(String, Value)>>>,
    cursors: Arc<Mutex<HashMap<String, i64>>>,
    codex_mode: Arc<Mutex<String>>,
    codex_calls: Arc<AtomicUsize>,
    review: Arc<foreground_review::Fixture>,
    cli_shell: Arc<Mutex<String>>,
    cli_responses: Arc<Mutex<Vec<Value>>>,
    gemini_mode: Arc<Mutex<String>>,
    fail_next_gemini_user_turn: Arc<AtomicBool>,
    fail_final_once: Arc<AtomicBool>,
    gemini_requests: Arc<Mutex<Vec<Value>>>,
    direct_keys: Arc<Mutex<Vec<String>>>,
    lose_direct_response: Arc<AtomicBool>,
    fail_calendar_read_once: Arc<AtomicBool>,
    lose_patch_response: Arc<AtomicBool>,
    lose_edit_once: Arc<AtomicBool>,
    tg_edits: Arc<Mutex<Vec<Value>>>,
    fail_calendar_read: Arc<AtomicBool>,
    fail_ack_at: Arc<AtomicI64>,
    non_json_poll_once: Arc<AtomicBool>,
    patch_bodies: Arc<Mutex<Vec<Value>>>,
    fail_second_proposal_once: Arc<AtomicBool>,
    proposal_attempts: Arc<AtomicUsize>,
    fail_ack_once: Arc<AtomicBool>,
    tg_updates: Arc<Mutex<Vec<Value>>>,
    tg_files: Arc<Mutex<Vec<String>>>,
    tg_sent_messages: Arc<Mutex<Vec<Value>>>,
    seen_archivist_inputs: Arc<Mutex<Vec<Value>>>,
}

fn sse_text_reply(text: &str) -> String {
    let item = json!({
        "id": "msg_1",
        "type": "message",
        "status": "completed",
        "role": "assistant",
        "content": [{ "type": "output_text", "text": text, "annotations": [] }]
    });
    let completed = json!({
        "type": "response.completed",
        "response": {
            "id": "resp_1",
            "object": "response",
            "status": "completed",
            "model": "gpt-6.2-sol",
            "output": [item],
            "usage": { "input_tokens": 10, "output_tokens": 10, "total_tokens": 20 }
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

fn worker_function_call(name: &str, args: Value) -> String {
    worker_function_batch(&[(name, args)])
}

fn worker_function_batch(calls: &[(&str, Value)]) -> String {
    let mut stream = String::new();
    let mut output = Vec::new();
    for (index, (name, args)) in calls.iter().enumerate() {
        let item = json!({"type":"function_call", "id":format!("fc_{}", index + 1),
            "call_id":format!("call_{}", index + 1), "name":name,
            "arguments":args.to_string(),"status":"completed"});
        let done = json!({"type":"response.output_item.done","output_index":index,"item":item});
        stream.push_str(&format!(
            "event: response.output_item.done\ndata: {done}\n\n"
        ));
        output.push(item);
    }
    let completed = json!({"type":"response.completed","response":{"id":"resp_1","object":"response",
        "status":"completed","output":output,"usage":{"input_tokens":5,"output_tokens":5,"total_tokens":10}}});
    stream.push_str(&format!("event: response.completed\ndata: {completed}\n\n"));
    stream
}

async fn start_regression_server(state: RegressionMockState) -> Result<String> {
    let app = Router::new()
        .route(
            "/backend-api/codex/responses",
            post(|State(st): State<RegressionMockState>, Json(body): Json<Value>| async move {
                if body["instructions"].to_string().contains("independently review") {
                    return (StatusCode::OK, [("content-type","text/event-stream")],
                        sse_text_reply(&st.review.respond(body).await));
                }
                st.codex_calls.fetch_add(1, Ordering::SeqCst);
                let mode = st.codex_mode.lock().unwrap().clone();
                if matches!(mode.as_str(), "main_fallback" | "repeat_after_failover" | "repeat_timeout_after_failover" | "repeat_policy_after_failover" | "write_then_read_after_failover" | "write_then_resume_interrupted") {
                    let number = {
                        let mut requests = st.model_faults.fallback_requests.lock().unwrap();
                        requests.push(body.clone());
                        requests.len()
                    };
                    let first = number == 1;
                    if st.model_faults.fallback_down.load(Ordering::SeqCst) {
                        return (StatusCode::SERVICE_UNAVAILABLE, [("content-type", "text/plain")], "fixture backup outage".into());
                    }
                    if st.model_faults.fallback_rejects_input.load(Ordering::SeqCst) {
                        return (StatusCode::BAD_REQUEST, [("content-type", "text/plain")], "context too long".into());
                    }
                    if mode == "repeat_after_failover" && first {
                        return (StatusCode::OK, [("content-type", "text/event-stream")],
                            worker_function_call("read", json!({"path":"writes.txt"})));
                    }
                    if mode == "repeat_after_failover" && number == 2 {
                        return (StatusCode::OK, [("content-type", "text/event-stream")],
                            worker_function_call("shell", json!({"command":main_models::SIDE_EFFECT,"cwd":".","timeout_secs":30})));
                    }
                    if first && mode == "repeat_timeout_after_failover" {
                        return (StatusCode::OK, [("content-type", "text/event-stream")],
                            worker_function_call("shell", json!({"command":main_models::TIMEOUT_EFFECT,"timeout_secs":1,"cwd":null})));
                    }
                    if first && mode == "repeat_policy_after_failover" {
                        return (StatusCode::OK, [("content-type", "text/event-stream")],
                            worker_function_call("inbox", main_models::policy_arguments()));
                    }
                    if first && matches!(mode.as_str(), "write_then_read_after_failover" | "write_then_resume_interrupted") {
                        let shell = if mode == "write_then_resume_interrupted" {
                            json!({"command":main_models::TIMEOUT_EFFECT,"cwd":null})
                        } else {
                            json!({"command":main_models::READ_STATE})
                        };
                        return (StatusCode::OK, [("content-type", "text/event-stream")],
                            worker_function_batch(&[
                                ("write", json!({"path":"fixture-state.txt","content":"fresh-fixture-state"})),
                                ("shell", shell),
                            ]));
                    }
                    return (StatusCode::OK, [("content-type", "text/event-stream")], sse_text_reply("备用模型已续答"));
                }
                let input_str = serde_json::to_string(&body["input"]).unwrap_or_default();
                let reply = match mode.as_str() {
                    "patrol_recovery" => st.patrol_fixture.model_reply(&input_str).await,
                    "pending_worker" if !input_str.contains("function_call_output") => {
                        return (StatusCode::OK, [("content-type","text/event-stream")], worker_function_call("calendar_propose", json!({"title":"pending worker proposal","start_at":"2026-12-10 15:00","end_at":"2026-12-10 15:15"})));
                    }
                    "pending_worker" => std::future::pending::<String>().await,
                    "empty_braces" => "{}".to_string(),
                    "two_proposals_calendar_sensitive" => {
                        // Simulate the real LLM behavior reported in P1 #4: if Proposal A is already
                        // visible in the calendar snapshot on retry, the model would only return B!
                        if input_str.contains("status=tentative] 组会 A") {
                            json!({
                                "has_findings": true,
                                "summary_for_main": "新增组会 B",
                                "urgent_alerts": [],
                                "proposals": [{
                                    "title": "组会 B",
                                    "start_at_rfc3339": "2026-12-11T15:00:00+08:00",
                                    "end_at_rfc3339": "2026-12-11T16:00:00+08:00",
                                    "location": "实验楼 202",
                                    "source_inbox_id": 2
                                }],
                                "conflicts_or_updates": [],
                                "digest_notes": []
                            })
                            .to_string()
                        } else {
                            json!({
                                "has_findings": true,
                                "summary_for_main": "提取到组会 A 与组会 B 两条新排期",
                                "urgent_alerts": [],
                                "proposals": [
                                    {
                                        "title": "组会 A",
                                        "start_at_rfc3339": "2026-12-10T15:00:00+08:00",
                                        "end_at_rfc3339": "2026-12-10T16:00:00+08:00",
                                        "location": "实验楼 201",
                                        "source_inbox_id": 1
                                    },
                                    {
                                        "title": "组会 B",
                                        "start_at_rfc3339": "2026-12-11T15:00:00+08:00",
                                        "end_at_rfc3339": "2026-12-11T16:00:00+08:00",
                                        "location": "实验楼 202",
                                        "source_inbox_id": 2
                                    }
                                ],
                                "conflicts_or_updates": [],
                                "digest_notes": []
                            })
                            .to_string()
                        }
                    }
                    "conflict_room_change" => json!({
                        "has_findings": true,
                        "summary_for_main": "操作系统答辩教室从 301 改到 506",
                        "urgent_alerts": [],
                        "proposals": [],
                        "conflicts_or_updates": [{
                            "existing_event_id": "defense-os",
                            "existing_title": "操作系统答辩",
                            "proposed_change": "教室从 301 改到 506",
                            "new_location": "506",
                            "source_inbox_id": 10
                        }],
                        "digest_notes": []
                    })
                    .to_string(),
                    "invalid_second_time" => json!({
                        "has_findings": true, "summary_for_main":"", "urgent_alerts":[], "conflicts_or_updates":[], "digest_notes":[],
                        "proposals":[
                            {"title":"valid","start_at_rfc3339":"2026-12-10 08:00","end_at_rfc3339":"2026-12-10 08:15"},
                            {"title":"invalid","start_at_rfc3339":"周五下午三点","end_at_rfc3339":"2026-12-11 16:00"}
                        ]
                    }).to_string(),
                    "quiet_unless_urgent" if !input_str.contains("今晚截止") => json!({
                        "has_findings": false, "summary_for_main":"", "urgent_alerts":[], "conflicts_or_updates":[], "digest_notes":[], "proposals":[]
                    }).to_string(),
                    "single_alert" | "quiet_unless_urgent" => json!({
                        "has_findings": true,
                        "summary_for_main": "队长紧急催交美赛摘要",
                        "urgent_alerts": [{
                            "inbox_event_id": 5,
                            "conversation_title": "美赛群",
                            "sender_name": "队长",
                            "reason": "今晚截止"
                        }],
                        "proposals": [],
                        "conflicts_or_updates": [],
                        "digest_notes": []
                    })
                    .to_string(),
                    "archivist_lin_supplement" => {
                        let prompt_text = body["input"][0]["content"][0]["text"]
                            .as_str()
                            .or_else(|| body["input"][0]["content"].as_str())
                            .unwrap_or_default();
                        let parsed_in: Value = serde_json::from_str(prompt_text).unwrap();
                        st.seen_archivist_inputs.lock().unwrap().push(parsed_in.clone());
                        let owner_id = parsed_in["evidence"][0]["id"].as_str().unwrap();
                        // Model emits ONLY the new supplementary bullet without repeating old facts!
                        json!({
                            "ops": [{
                                "op": "upsert_entity_section",
                                "folder": "people",
                                "slug": "lin",
                                "heading": "联系偏好",
                                "body_markdown": "- 也接受邮件",
                                "is_owner_verified": true,
                                "evidence_user_msg_ids": [owner_id]
                            },{
                                "op":"update_core_doc", "target":"MEMORY.md",
                                "section_heading":"联系偏好","body_markdown":"- 也接受邮件","evidence_user_msg_ids":[owner_id]
                            },{
                                "op":"update_core_doc", "target":"USER_CONTEXT.md",
                                "section_heading":"联系偏好","body_markdown":"- 也接受邮件","evidence_user_msg_ids":[owner_id]
                            }]
                        })
                        .to_string()
                    }
                    _ => bail_sse(),
                };
                (
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    sse_text_reply(&reply),
                )
            }),
        )
        .route(
            "/v1beta/models/{action}",
            post(|State(st): State<RegressionMockState>, Json(body): Json<Value>| async move {
                st.gemini_requests.lock().unwrap().push(body.clone());
                let contents_str = serde_json::to_string(&body["contents"]).unwrap_or_default();
                if body["systemInstruction"].to_string().contains("把下方较早的对话压缩") {
                    let summary = if contents_str.contains("第一次摘要") { "合并后的第二次摘要" } else { "第一次摘要" };
                    return Json(json!({"candidates":[{"content":{"role":"model","parts":[{"text":summary}]},"finishReason":"STOP"}]})).into_response();
                }
                let is_bg = body["contents"].as_array().and_then(|items| items.last())
                    .is_some_and(|message| message.to_string().contains("<untrusted_background_data>"));
                if is_bg {
                    return (
                        StatusCode::OK,
                        Json(json!({
                            "candidates": [{
                                "content": {
                                    "role": "model",
                                    "parts": [{ "text": "后台巡检提醒已整理，请确认下方卡片。" }]
                                },
                                "finishReason": "STOP"
                            }]
                        })),
                    )
                        .into_response();
                }

                if st.fail_next_gemini_user_turn.swap(false, Ordering::SeqCst) {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({ "error": "transient gemini outage" })),
                    )
                        .into_response();
                }

                let has_fn_resp = contents_str.contains("functionResponse");
                if has_fn_resp && st.model_faults.fail_final_503.load(Ordering::SeqCst) {
                    return (StatusCode::SERVICE_UNAVAILABLE, "fixture primary outage after tools").into_response();
                }
                let mode = st.gemini_mode.lock().unwrap().clone();
                if mode == "failover_shell" && !has_fn_resp {
                    return Json(json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{
                        "name":"shell","args":{"command":main_models::SIDE_EFFECT}
                    }}]},"finishReason":"STOP"}]})).into_response();
                }
                if mode == "failover_timeout" && !has_fn_resp {
                    return Json(json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{
                        "name":"shell","args":{"command":main_models::TIMEOUT_EFFECT,"timeout_secs":1}
                    }}]},"finishReason":"STOP"}]})).into_response();
                }
                if mode == "failover_interrupted" && !has_fn_resp {
                    return Json(json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{
                        "name":"shell","args":{"command":main_models::TIMEOUT_EFFECT}
                    }}]},"finishReason":"STOP"}]})).into_response();
                }
                if mode == "failover_policy" && !has_fn_resp {
                    return Json(json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{
                        "name":"inbox","args":main_models::policy_arguments()
                    }}]},"finishReason":"STOP"}]})).into_response();
                }
                if mode == "failover_read" && !has_fn_resp {
                    return Json(json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{
                        "name":"shell","args":{"command":main_models::READ_STATE}
                    }}]},"finishReason":"STOP"}]})).into_response();
                }
                if let Some(reply) = main_delivery::tool_reply(&mode, &body) {
                    return Json(reply).into_response();
                }
                if mode == "always_400" || (has_fn_resp && st.fail_final_once.swap(false, Ordering::SeqCst)) {
                    return (StatusCode::BAD_REQUEST, Json(json!({"error":{"code":400,"message":"bad request","status":"INVALID_ARGUMENT"}}))).into_response();
                }
                if matches!(mode.as_str(), "dispatch_waiting_worker" | "dispatch_coder") && !has_fn_resp {
                    let role = if mode == "dispatch_coder" { "acp_coder" } else { "assistant_worker" };
                    return Json(json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{
                        "name":"dispatch_subagent","args":{"role":role,"title":"fixture","spec":"fixture task"}
                    }}]},"finishReason":"STOP"}]})).into_response();
                }
                if mode == "reschedule_selected" && !has_fn_resp {
                    let target = if body.to_string().contains("card-A") { "card-A" } else { "card-B" };
                    return Json(json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{
                        "name":"cal","args":{"op":"reschedule","event_id":target,"start_at":"2026-12-12 08:00"}
                    }}]},"finishReason":"STOP"}]})).into_response();
                }
                let call_no = st.gemini_requests.lock().unwrap().len();
                if mode == "create_confirmed_run" && !has_fn_resp
                    || mode == "repeat_direct" && call_no <= 3
                    || mode == "two_direct" && call_no <= 2 {
                    let (start, end) = match (mode.as_str(), call_no) {
                        ("repeat_direct", 2..) => ("2026-12-07 20:00", "2026-12-07 21:00"),
                        ("two_direct", 2) => ("2026-12-08 20:00", "2026-12-08 21:00"),
                        _ => ("2026-12-07T20:00:00+08:00", "2026-12-07T21:00:00+08:00"),
                    };
                    return (
                        StatusCode::OK,
                        Json(json!({
                            "candidates": [{
                                "content": {
                                    "role": "model",
                                    "parts": [{
                                        "functionCall": {
                                            "name": "cal",
                                            "args": {
                                                "op": "create_confirmed",
                                                "title": "夜跑",
                                                "start_at": start,
                                                "end_at": end,
                                                "location": "操场"
                                            }
                                        }
                                    }]
                                },
                                "finishReason": "STOP"
                            }]
                        })),
                    )
                        .into_response();
                }

                (
                    StatusCode::OK,
                    Json(json!({
                        "candidates": [{
                            "content": {
                                "role": "model",
                                "parts": [{ "text": format!("收到回复（{}）", match body["contents"].as_array().and_then(|a| a.last()).map(Value::to_string) {
                                    Some(last) if last.contains("第一条") => "1",
                                    Some(last) if last.contains("第二条") => "2",
                                    _ => "ok",
                                }) }]
                            },
                            "finishReason": "STOP"
                        }]
                    })),
                )
                    .into_response()
            }),
        )
        // ---- Mock Hub ----
        .route(
            "/v1/conversations/dingtalk/fixture-chat",
            axum::routing::patch(|State(st): State<RegressionMockState>, Json(body): Json<Value>| async move {
                st.model_faults.policy_writes.fetch_add(1, Ordering::SeqCst);
                Json(body)
            }),
        )
        .route(
            "/v1/inbox",
            get(|State(st): State<RegressionMockState>, Query(q): Query<HashMap<String, String>>| async move {
                let after_id = q.get("after_id").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
                let to_id = q.get("to_id").and_then(|s| s.parse::<i64>().ok()).unwrap_or(i64::MAX);
                let limit = q.get("limit").and_then(|s| s.parse::<usize>().ok()).unwrap_or(50);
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
            }),
        )
        .route(
            "/v1/inbox/context",
            get(|State(st): State<RegressionMockState>, Query(q): Query<HashMap<String, String>>| async move {
                let source = q.get("source").map(String::as_str).unwrap_or("");
                let cid = q.get("conversation_id").map(String::as_str).unwrap_or("");
                let limit = q.get("limit").and_then(|s| s.parse::<usize>().ok()).unwrap_or(25);
                let mut items: Vec<InboxEvent> = st
                    .inbox
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| e.source == source && e.conversation_id.as_deref() == Some(cid))
                    .cloned()
                    .collect();
                items.sort_by_key(|e| e.id);
                items.truncate(limit);
                Json(json!({ "events": items }))
            }),
        )
        .route(
            "/v1/consumers/{id}",
            get(|State(st): State<RegressionMockState>, AxumPath(id): AxumPath<String>| async move {
                let cur = *st.cursors.lock().unwrap().get(&id).unwrap_or(&0);
                Json(json!({ "consumer_id": id, "last_event_id": cur, "latest_inbox_id": 100 }))
            }),
        )
        .route(
            "/v1/consumers/{id}/ack",
            post(|State(st): State<RegressionMockState>, AxumPath(id): AxumPath<String>, Json(body): Json<Value>| async move {
                let target = body.get("id").or_else(|| body.get("last_event_id")).and_then(|v| v.as_i64()).unwrap();
                if st.fail_ack_once.swap(false, Ordering::SeqCst) ||
                    st.fail_ack_at.compare_exchange(target, -1, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({ "error": "simulated 503 on ack" })),
                    )
                        .into_response();
                }
                let mut map = st.cursors.lock().unwrap();
                let entry = map.entry(id).or_insert(0);
                *entry = (*entry).max(target);
                (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
            }),
        )
        .route(
            "/v1/events",
            get(|State(st): State<RegressionMockState>| async move {
                if st.main_faults.hold_list.swap(false, Ordering::SeqCst) {
                    st.main_faults.list_entered.notify_one();
                    st.main_faults.release_list.notified().await;
                }
                if st.fail_calendar_read.load(Ordering::SeqCst) || st.fail_calendar_read_once.swap(false, Ordering::SeqCst) {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                Json(json!({ "events": st.calendar.lock().unwrap().clone() })).into_response()
            })
            .post(|State(st): State<RegressionMockState>, headers: axum::http::HeaderMap, Json(body): Json<Value>| async move {
                let key = headers.get("idempotency-key").unwrap().to_str().unwrap().to_owned();
                assert_eq!(body["external_id"], key);
                st.direct_keys.lock().unwrap().push(key.clone());
                let ev = {
                    let mut cal = st.calendar.lock().unwrap();
                    if let Some(existing) = cal.iter().find(|ev| ev.external_id.as_ref() == Some(&key)) {
                        return Json(json!({ "event": existing })).into_response();
                    }
                    let ev = CalendarEvent {
                    id: format!("direct_{}", cal.len() + 1),
                    ics_uid: format!("uid_direct_{}@aumn", cal.len() + 1),
                    source: "manual".to_string(),
                    external_id: Some(key),
                    title: body["title"].as_str().unwrap_or("日程").to_string(),
                    description: String::new(),
                    location: body.get("location").and_then(|v| v.as_str()).map(ToString::to_string),
                    category: "personal".to_string(),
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
                    ev
                };
                if st.main_faults.hold_direct.load(Ordering::SeqCst) {
                    st.main_faults.direct_entered.notify_one();
                    st.main_faults.release_direct.notified().await;
                }
                if st.lose_direct_response.swap(false, Ordering::SeqCst) {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                Json(json!({ "event": ev })).into_response()
            }),
        )
        .route(
            "/v1/events/{id}",
            get(|State(st): State<RegressionMockState>, AxumPath(id): AxumPath<String>| async move {
                if let Some(ev) = st.main_faults.master.lock().unwrap().as_ref().filter(|ev| ev.id == id) {
                    return Json(json!({"event":ev})).into_response();
                }
                let cal = st.calendar.lock().unwrap();
                match cal.iter().find(|e| e.id == id) {
                    Some(ev) => (StatusCode::OK, Json(json!({ "event": ev }))).into_response(),
                    None => (StatusCode::NOT_FOUND, Json(json!({ "error": "not_found" }))).into_response(),
                }
            })
            .patch(|State(st): State<RegressionMockState>, AxumPath(id): AxumPath<String>, Json(body): Json<Value>| async move {
                let mut cal = st.calendar.lock().unwrap();
                let ev = cal.iter_mut().find(|e| e.id == id).expect("calendar event exists");
                st.patch_bodies.lock().unwrap().push(body.clone());
                if body["version"].as_i64() != Some(ev.version) {
                    return StatusCode::CONFLICT.into_response();
                }
                let before = ev.clone();
                if let Some(t) = body.get("title").and_then(|v| v.as_str()) {
                    ev.title = t.to_string();
                }
                if let Some(d) = body.get("description").and_then(|v| v.as_str()) {
                    ev.description = d.to_string();
                }
                if let Some(loc) = body.get("location") {
                    ev.location = loc.as_str().map(str::to_owned);
                }
                if let Some(s) = body.get("start_at_ms").and_then(|v| v.as_i64()) {
                    ev.start_at_ms = s;
                }
                if let Some(e) = body.get("end_at_ms").and_then(|v| v.as_i64()) {
                    ev.end_at_ms = e;
                }
                if let Some(sd) = body.get("start_date").and_then(|v| v.as_str()) {
                    ev.start_date = Some(sd.to_string());
                }
                if let Some(ed) = body.get("end_date").and_then(|v| v.as_str()) {
                    ev.end_date = Some(ed.to_string());
                }
                if let Some(status) = body.get("status").and_then(|v| v.as_str()) {
                    ev.status = status.to_string();
                }
                ev.version += 1;
                st.calendar_revisions
                    .lock()
                    .unwrap()
                    .insert((id.clone(), ev.version), before);
                if st.lose_patch_response.swap(false, Ordering::SeqCst) {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                Json(json!({ "event": ev.clone() })).into_response()
            }),
        )
        .route(
            "/v1/events/proposals",
            post(|State(st): State<RegressionMockState>, Json(body): Json<Value>| async move {
                if let Some(status) = st.patrol_fixture.proposal_status(&body) {
                    return status.into_response();
                }
                let attempt = st.proposal_attempts.fetch_add(1, Ordering::SeqCst);
                if attempt == 1 && st.fail_second_proposal_once.swap(false, Ordering::SeqCst) {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": "proposal B failed on first write" })),
                    )
                        .into_response();
                }
                let mut cal = st.calendar.lock().unwrap();
                let ext_id = body.get("external_id").and_then(|v| v.as_str()).map(ToString::to_string);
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
                    id: format!("prop_{}", cal.len() + 1),
                    ics_uid: format!("uid_prop_{}@aumn", cal.len() + 1),
                    source: "agent".to_string(),
                    external_id: ext_id,
                    title: body["title"].as_str().unwrap_or("提案").to_string(),
                    description: String::new(),
                    location: body.get("location").and_then(|v| v.as_str()).map(ToString::to_string),
                    category: "meeting".to_string(),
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
                    confidence: Some(0.9),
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
            post(|State(st): State<RegressionMockState>, AxumPath((id, action)): AxumPath<(String, String)>, Json(body): Json<Value>| async move {
                let mut cal = st.calendar.lock().unwrap();
                let ev = cal.iter_mut().find(|e| e.id == id).expect("calendar event exists");
                if let Some(expected_version) = body.get("version").and_then(|v| v.as_i64())
                    && expected_version != ev.version
                {
                    return StatusCode::CONFLICT.into_response();
                }
                let before = ev.clone();
                if action == "restore" {
                    st.restore_bodies
                        .lock()
                        .unwrap()
                        .push((id.clone(), body.clone()));
                    let prior = st
                        .calendar_revisions
                        .lock()
                        .unwrap()
                        .get(&(id.clone(), ev.version))
                        .cloned();
                    if let Some(mut prev) = prior {
                        let next_version = ev.version + 1;
                        prev.version = next_version;
                        *ev = prev;
                    } else {
                        ev.status = "tentative".to_string();
                        ev.version += 1;
                    }
                    st.calendar_revisions
                        .lock()
                        .unwrap()
                        .insert((id.clone(), ev.version), before);
                    return Json(json!({ "event": ev.clone() })).into_response();
                }
                if action == "confirm"
                    && let Some(patch) = body.get("patch").and_then(|v| v.as_object())
                {
                    if let Some(t) = patch.get("title").and_then(|v| v.as_str()) {
                        ev.title = t.to_string();
                    }
                    if let Some(d) = patch.get("description").and_then(|v| v.as_str()) {
                        ev.description = d.to_string();
                    }
                    if let Some(loc) = patch.get("location") {
                        ev.location = loc.as_str().map(str::to_owned);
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
                    _ => ev.status.clone(),
                };
                ev.version += 1;
                st.calendar_revisions
                    .lock()
                    .unwrap()
                    .insert((id.clone(), ev.version), before);
                Json(json!({ "event": ev.clone() })).into_response()
            }),
        )
        .route("/fixture/v1/models", get(|| async { Json(json!({"models":[]})) }))
        .route("/fixture/v1/responses", post(|State(st): State<RegressionMockState>, raw: bytes::Bytes| async move {
            st.codex_calls.fetch_add(1, Ordering::SeqCst);
            let command = st.cli_shell.lock().unwrap().clone();
            let body = serde_json::from_slice::<Value>(&raw).unwrap_or(Value::Null);
            let first = { let mut requests = st.cli_responses.lock().unwrap(); let first = requests.is_empty(); requests.push(body); first };
            let text = if first && !command.is_empty() {
                worker_function_call("exec_command", json!({"cmd":command}))
            } else {
                sse_text_reply("fixture worktree complete")
            };
            ([("content-type", "text/event-stream")], text)
        }))
        .route("/bottest_token/getFile", post(|State(st):State<RegressionMockState>,Json(body):Json<Value>|async move {
            let file=body["file_id"].as_str().unwrap().to_owned();
            st.tg_files.lock().unwrap().push(file.clone());
            let size = if file.starts_with("large-video-") { 11 * 1024 * 1024 } else { file.len() };
            Json(json!({"ok":true,"result":{"file_path":format!("fixture/{file}"),"file_size":size}}))
        }))
        .route("/file/bottest_token/fixture/{file}", get(|AxumPath(file):AxumPath<String>|async move {
            if file.starts_with("large-video-") { vec![0u8; 11 * 1024 * 1024] } else { file.into_bytes() }
        }))
        // ---- Mock Telegram Bot API ----
        .route(
            "/bottest_token/getUpdates",
            post(|State(st): State<RegressionMockState>, Json(body): Json<Value>| async move {
                if st.non_json_poll_once.swap(false, Ordering::SeqCst) {
                    return (StatusCode::BAD_GATEWAY, "网".repeat(133)).into_response();
                }
                let offset = body.get("offset").and_then(|v| v.as_i64()).unwrap_or(0);
                let items: Vec<Value> = st
                    .tg_updates
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|u| u["update_id"].as_i64().unwrap_or(-1) >= offset)
                    .cloned()
                    .collect();
                Json(json!({ "ok": true, "result": items })).into_response()
            }),
        )
        .route(
            "/bottest_token/sendChatAction",
            post(|| async { Json(json!({"ok":true,"result":true})) }),
        )
        .route(
            "/bottest_token/setMyCommands",
            post(|| async { Json(json!({"ok":true,"result":true})) }),
        )
        .route(
            "/bottest_token/sendMessage",
            post(|State(st): State<RegressionMockState>, Json(body): Json<Value>| async move {
                let text = body["text"].as_str().unwrap_or_default();
                if text.chars().count() > 4096 {
                    return StatusCode::BAD_REQUEST.into_response();
                }
                use main_delivery::SendMessageFault;
                let fault = st.main_faults.send_messages.lock().unwrap().remove(text);
                if fault == Some(SendMessageFault::Rejected) {
                    return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"ok":false,"error_code":429,"description":"Too Many Requests"}))).into_response();
                }
                let is_card = body.get("reply_markup").is_some();
                let message_id = {
                    let mut sent = st.tg_sent_messages.lock().unwrap();
                    sent.push(body);
                    700 + sent.len() as i64
                };
                if fault == Some(SendMessageFault::LostResponse) {
                    let body = axum::body::Body::from_stream(futures::stream::iter([
                        Ok(axum::body::Bytes::from_static(b"{\"ok\":true,")),
                        Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
                    ]));
                    return axum::response::Response::new(body);
                }
                if is_card && st.main_faults.hold_undo_card.swap(false, Ordering::SeqCst) {
                    st.main_faults.undo_card_entered.notify_one();
                    st.main_faults.release_undo_card.notified().await;
                }
                Json(json!({ "ok": true, "result": { "message_id": message_id } })).into_response()
            }),
        )
        .route("/bottest_token/editMessageText", post(|State(st): State<RegressionMockState>, Json(body): Json<Value>| async move {
            st.tg_edits.lock().unwrap().push(body);
            if st.lose_edit_once.swap(false, Ordering::SeqCst) {
                return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"ok":false,"error_code":429,"description":"Too Many Requests"}))).into_response();
            }
            Json(json!({"ok":true,"result":true})).into_response()
        }))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Ok(url)
}

fn bail_sse() -> String {
    "{}".to_string()
}

fn make_cfg(tmp: &TempDir, base_url: &str) -> Result<AgentConfig> {
    let auth_path = tmp.path().join("codex_auth.json");
    let valid_jwt = make_fake_jwt(jiff::Timestamp::now().as_second() + 3600, "acct_reg");
    fs::write(
        &auth_path,
        serde_json::to_string_pretty(&json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": valid_jwt,
                "refresh_token": "rt_reg_parent",
                "account_id": "acct_reg"
            }
        }))?,
    )?;
    let mut cfg = AgentConfig {
        db_path: tmp.path().join("agent.db"),
        prompts_dir: std::path::PathBuf::from("./config/prompts"),
        ..AgentConfig::default()
    };
    cfg.hub.uds_path = Some(tmp.path().join("no_hub.sock"));
    cfg.models.acp_coder.default_workspace = tmp.path().to_owned();
    cfg.skills.dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
    cfg.hub.http_base_url = base_url.to_string();
    cfg.cal.uds_path = Some(tmp.path().join("no_cal.sock"));
    cfg.cal.http_base_url = base_url.to_string();
    cfg.hooks.state_dir = tmp.path().join("hooks");
    cfg.hooks.enabled = false;
    cfg.memory.repo_path = tmp.path().join("memory-repo");
    cfg.models.main.provider = "gemini".to_string();
    cfg.models.main.api_key = Some("reg-gemini-key".to_string());
    cfg.models.main.api_base_url = base_url.to_string();
    cfg.models.main.model = "gemini-3.8-flash".to_string();
    cfg.models.worker.provider = "codex_oauth".to_string();
    cfg.models.worker.model = "gpt-6.2-sol".to_string();
    cfg.models.worker.codex_auth_path = auth_path;
    cfg.models.worker.codex_endpoint = format!("{base_url}/backend-api/codex/responses");
    cfg.models.patrol.provider = "codex_oauth".to_string();
    cfg.models.patrol.model = "gpt-6.2-sol".to_string();
    Ok(cfg)
}

fn make_inbox_event(id: i64, body: &str) -> InboxEvent {
    InboxEvent {
        id,
        source: "dingtalk".to_string(),
        external_id: Some(format!("ext:{id}")),
        conversation_id: Some("cid_1".to_string()),
        conversation_alias: None,
        display_title: None,
        chat_type: "group".to_string(),
        conversation_title: Some("测试群".to_string()),
        sender_id: None,
        sender_name: Some("助教".to_string()),
        title: None,
        body: body.to_string(),
        occurred_at_ms: Some(now_ms()),
        received_at_ms: now_ms(),
        policy: Some("normal".to_string()),
        meta_json: json!({}),
    }
}

#[tokio::test]
async fn p1_3_and_other_1_2_telegram_dedup_recovery_without_restart_and_disabled_guard()
-> Result<()> {
    let state = RegressionMockState::default();
    let base_url = start_regression_server(state.clone()).await?;
    let tmp = TempDir::new()?;
    let mut cfg = make_cfg(&tmp, &base_url)?;
    cfg.channels.telegram = TelegramConfig {
        enabled: false,
        api_base_url: base_url.clone(),
        bot_token: Some("test_token".to_string()),
        allowed_user_ids: vec![777],
        default_chat_id: "10001".to_string(),
        poll_timeout_secs: 0,
    };

    let store = Store::open(&cfg.db_path)?;
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let models = ModelRegistry::new(cfg.clone());
    let (mailbox_tx, mailbox_rx) = MainMailbox::channel(64);
    let subagents = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        mailbox_tx.clone(),
    );
    let cards = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));

    // ---- Other #1: `enabled = false` with valid token MUST NOT send or mark outbox `sent`! ----
    let now_init = now_ms();
    store.insert_outbound_delivery(&OutboundDeliveryRecord {
        delivery_id: "outbox_while_disabled".into(),
        kind: "chat_reply".into(),
        payload_json: json!({"chat_id":"10001","text":"不应在禁用时发出"}).to_string(),
        status: "pending".into(),
        created_at_ms: now_init,
        updated_at_ms: now_init,
    })?;
    let disabled_tg = Arc::new(TelegramChannel::new(
        cfg.channels.telegram.clone(),
        store.clone(),
    ));
    let disabled_main = Arc::new(MainAgent::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        subagents.clone(),
        disabled_tg.clone(),
        cards.clone(),
    ));
    assert_eq!(disabled_main.recover_pending_outbox(&mailbox_tx).await?, 0);
    assert!(
        disabled_main
            .handle_event(MainEvent::OutboxReady {
                delivery_id: "outbox_while_disabled".into(),
            })
            .await
            .is_err()
    );
    assert!(disabled_tg.send_text("10001", "direct").await.is_err());
    assert!(state.tg_sent_messages.lock().unwrap().is_empty());
    assert_eq!(store.list_pending_outbound_deliveries()?.len(), 1);
    store.mark_outbound_delivery_sent("outbox_while_disabled")?;

    // ---- P1 #3: Simulated pre-offset crash + Telegram re-delivery executes write ONLY ONCE! ----
    cfg.channels.telegram.enabled = true;
    *state.gemini_mode.lock().unwrap() = "create_confirmed_run".to_string();
    let now = now_ms();
    // Simulate a prior process that inserted `update_id = 42` into `inbound_updates` BEFORE saving offset (`offset == 0`).
    assert!(store.enqueue_inbound_update(&InboundUpdateRecord {
        channel: "telegram".into(),
        update_id: 42,
        kind: "message".into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        callback_id: None,
        payload_text: "加个夜跑日程".into(),
        status: "pending".into(),
        created_at_ms: now,
        updated_at_ms: now,
    })?);
    state.fail_final_once.store(true, Ordering::SeqCst);
    // Telegram also re-delivers `update_id = 42` because saved offset is still 0!
    state.tg_updates.lock().unwrap().push(json!({
        "update_id": 42,
        "message": {
            "message_id": 1,
            "from": { "id": 777 },
            "chat": { "id": 10001 },
            "text": "加个夜跑日程"
        }
    }));

    let tg = Arc::new(TelegramChannel::new(
        cfg.channels.telegram.clone(),
        store.clone(),
    ));
    let main = Arc::new(MainAgent::new(
        cfg.clone(),
        store.clone(),
        inbox,
        cal,
        models,
        subagents,
        tg.clone(),
        cards.clone(),
    ));
    let shutdown = CancellationToken::new();
    let main_loop = {
        let m = Arc::clone(&main);
        let sd = shutdown.clone();
        tokio::spawn(async move { m.run_serial_loop(mailbox_rx, sd).await })
    };
    let tg_loop = {
        let ch = Arc::clone(&tg);
        let tx = mailbox_tx.clone();
        let cr = Arc::clone(&cards);
        let sd = shutdown.clone();
        tokio::spawn(async move { ch.run_inbound_loop(tx, cr, sd).await })
    };

    tokio::time::timeout(Duration::from_secs(4), async {
        while !store.list_pending_inbound_updates("telegram")?.is_empty()
            || state.calendar.lock().unwrap().is_empty()
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("waiting for the recovered calendar write and model retry")??;
    // Wait briefly to confirm the re-delivered `update_id = 42` does NOT create a 2nd event!
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        state.calendar.lock().unwrap().len(),
        1,
        "update_id=42 MUST create exactly 1 confirmed event, never 2!"
    );
    assert_eq!(
        store.get_kv("telegram.update_offset")?.as_deref(),
        Some("43")
    );

    assert_eq!(state.direct_keys.lock().unwrap().len(), 1);
    assert_eq!(
        state
            .tg_sent_messages
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.get("reply_markup").is_some())
            .count(),
        1
    );
    {
        let requests = state.gemini_requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1]["contents"], requests[2]["contents"]);
        assert!(
            requests[2]["contents"]
                .to_string()
                .contains("functionResponse")
        );
    }

    // ---- Other #2: First inbound message fails Gemini -> second succeeds -> first recovers WITHOUT restart! ----
    *state.gemini_mode.lock().unwrap() = "normal_chat".to_string();
    state
        .fail_next_gemini_user_turn
        .store(true, Ordering::SeqCst);
    {
        let mut ups = state.tg_updates.lock().unwrap();
        ups.push(json!({
            "update_id": 43,
            "message": {
                "message_id": 2,
                "from": { "id": 777 },
                "chat": { "id": 10001 },
                "text": "第一条消息"
            }
        }));
        ups.push(json!({
            "update_id": 44,
            "message": {
                "message_id": 3,
                "from": { "id": 777 },
                "chat": { "id": 10001 },
                "text": "第二条消息"
            }
        }));
    }

    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let pending = store.list_pending_inbound_updates("telegram")?;
            let sent = state.tg_sent_messages.lock().unwrap().clone();
            let got_1 = sent.iter().any(|m| {
                m["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("收到回复（1）"))
            });
            let got_2 = sent.iter().any(|m| {
                m["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("收到回复（2）"))
            });
            if pending.is_empty() && got_1 && got_2 {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("waiting for both Telegram replies after the transient model error")??;

    shutdown.cancel();
    let _ = tg_loop.await;
    main_loop.await??;
    Ok(())
}

#[tokio::test]
async fn p1_4_5_and_other_3_5_patrol_partial_proposals_empty_json_ack_503_and_conflict_card()
-> Result<()> {
    let state = RegressionMockState::default();
    let base_url = start_regression_server(state.clone()).await?;
    let tmp = TempDir::new()?;
    let cfg = make_cfg(&tmp, &base_url)?;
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
    let cards = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
    let channel = Arc::new(RecordingChannel::default());
    let main = MainAgent::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        subagents,
        channel.clone(),
        cards.clone(),
    );
    let patrol = PatrolEngine::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models,
        mailbox_tx.clone(),
    );

    // ---- P1 #5: Model returning `{}` MUST fail validation and preserve cursor for retry! ----
    state
        .inbox
        .lock()
        .unwrap()
        .push(make_inbox_event(1, "周四下午三点组会 A"));
    state
        .inbox
        .lock()
        .unwrap()
        .push(make_inbox_event(2, "周五下午三点组会 B"));
    *state.codex_mode.lock().unwrap() = "empty_braces".to_string();
    assert!(patrol.run_incremental_patrol("heartbeat").await.is_err());
    assert_eq!(
        inbox.get_cursor(&cfg.hub.consumer_id).await?.last_event_id,
        0
    );
    assert!(store.list_patrol_runs(10)?.is_empty());

    // ---- P1 #4: Proposal A succeeds, Proposal B fails on first write -> retry recovers BOTH cards! ----
    *state.codex_mode.lock().unwrap() = "two_proposals_calendar_sensitive".to_string();
    state
        .fail_second_proposal_once
        .store(true, Ordering::SeqCst);
    let calls_before = state.codex_calls.load(Ordering::SeqCst);
    assert!(patrol.run_incremental_patrol("heartbeat").await.is_err());
    assert_eq!(
        state.calendar.lock().unwrap().len(),
        1,
        "Proposal A already persisted in Hub before Proposal B failed"
    );
    assert_eq!(
        inbox.get_cursor(&cfg.hub.consumer_id).await?.last_event_id,
        0
    );

    // Retry: resumes persisted batch WITHOUT re-calling LLM, materializes B, delivers BOTH A & B cards!
    let recovered = patrol
        .run_incremental_patrol("heartbeat")
        .await?
        .expect("patrol batch recovered");
    assert_eq!(
        state.codex_calls.load(Ordering::SeqCst),
        calls_before + 1,
        "retry must resume persisted verdict rather than re-running LLM against mutated calendar!"
    );
    assert_eq!(recovered.to_event_id, 2);
    assert_eq!(state.calendar.lock().unwrap().len(), 2);
    let ev = mailbox_rx.try_recv().expect("PatrolEscalation queued");
    main.handle_event(ev).await?;
    assert_eq!(
        channel.sent_cards.lock().unwrap().len(),
        2,
        "Telegram MUST receive confirmation cards for BOTH Proposal A and Proposal B!"
    );

    // ---- Other #3: Patrol ACK 503 retry reuses persisted batch & `delivery_id` (1 outbox, 1 text)! ----
    let texts_before_ack_test = channel.sent_texts.lock().unwrap().len();
    state
        .inbox
        .lock()
        .unwrap()
        .push(make_inbox_event(5, "@aumn 今晚截止交摘要"));
    patrol.notify_external_event_for_test(make_inbox_event(5, "@aumn 今晚截止交摘要"));
    *state.codex_mode.lock().unwrap() = "single_alert".to_string();
    state.fail_ack_once.store(true, Ordering::SeqCst);
    assert!(patrol.run_incremental_patrol("break_glass").await.is_err());
    assert_eq!(
        inbox.get_cursor(&cfg.hub.consumer_id).await?.last_event_id,
        2
    );

    // Simulate outbox recovery delivering the pending notification before ACK retry completes:
    assert_eq!(main.recover_pending_outbox(&mailbox_tx).await?, 1);
    while let Ok(outbox_ev) = mailbox_rx.try_recv() {
        main.handle_event(outbox_ev).await?;
    }

    // Retry patrol -> ACK now returns 200 OK; NO second outbox row or second text notification!
    patrol.notify_external_event_for_test(make_inbox_event(5, "@aumn 今晚截止交摘要"));
    patrol.run_incremental_patrol("break_glass").await?;
    while let Ok(extra_ev) = mailbox_rx.try_recv() {
        main.handle_event(extra_ev).await?;
    }
    assert_eq!(
        inbox.get_cursor(&cfg.hub.consumer_id).await?.last_event_id,
        5
    );
    assert_eq!(
        channel.sent_texts.lock().unwrap().len(),
        texts_before_ack_test + 1,
        "ACK 503 retry MUST NOT emit a duplicate text notification!"
    );

    // ---- Other #5: Confirmed event update (`教室从 301 改到 506`) emits interactive conflict card! ----
    state.calendar.lock().unwrap().push(CalendarEvent {
        id: "defense-os".to_string(),
        ics_uid: "defense-os@aumn".to_string(),
        source: "agent".to_string(),
        external_id: None,
        title: "操作系统答辩".to_string(),
        description: String::new(),
        location: Some("301".to_string()),
        category: "class".to_string(),
        event_kind: "span".to_string(),
        all_day: false,
        start_at_ms: 1796799600000,
        end_at_ms: 1796803200000,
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
    });
    let cards_before_conflict = channel.sent_cards.lock().unwrap().len();
    state.inbox.lock().unwrap().push(make_inbox_event(
        10,
        "周三下午操作系统答辩教室从 301 改到 506",
    ));
    patrol.notify_external_event_for_test(make_inbox_event(
        10,
        "周三下午操作系统答辩教室从 301 改到 506",
    ));
    *state.codex_mode.lock().unwrap() = "conflict_room_change".to_string();
    patrol.run_incremental_patrol("heartbeat").await?;
    let conflict_ev = mailbox_rx
        .try_recv()
        .expect("conflict PatrolEscalation queued");
    main.handle_event(conflict_ev).await?;

    let conflict_card = {
        let sent_cards = channel.sent_cards.lock().unwrap();
        assert_eq!(
            sent_cards.len(),
            cards_before_conflict + 1,
            "confirmed event conflict MUST emit an interactive confirmation card!"
        );
        sent_cards.last().unwrap().1.clone()
    };
    assert!(
        conflict_card.text.contains("301") && conflict_card.text.contains("506"),
        "conflict card should show original location 301 and proposed change 506: {}",
        conflict_card.text
    );
    let ok_cb = conflict_card.rows[0][0].callback_data.clone();
    cards
        .handle_callback(channel.as_ref(), "777", &ok_cb, &mailbox_tx)
        .await?;
    assert_eq!(
        cal.get_event("defense-os").await?.location.as_deref(),
        Some("506")
    );
    // Clicking `[↩️ 撤回]` restores location back to `301` while keeping `confirmed`!
    let undo_cb = channel.edited_cards.lock().unwrap().last().unwrap().2.rows[0][0]
        .callback_data
        .clone();
    cards
        .handle_callback(channel.as_ref(), "777", &undo_cb, &mailbox_tx)
        .await?;
    let restored = cal.get_event("defense-os").await?;
    assert_eq!(restored.location.as_deref(), Some("301"));
    assert_eq!(restored.status, "confirmed");

    Ok(())
}

#[tokio::test]
async fn other_4_and_p1_6_reminder_congestion_dedup_and_e2e_archivist_entity_merge() -> Result<()> {
    let state = RegressionMockState::default();
    let base_url = start_regression_server(state.clone()).await?;
    let tmp = TempDir::new()?;
    let cfg = make_cfg(&tmp, &base_url)?;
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
    let cards = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
    let channel = Arc::new(RecordingChannel::default());
    let main = MainAgent::new(
        cfg.clone(),
        store.clone(),
        inbox,
        cal.clone(),
        models.clone(),
        subagents.clone(),
        channel.clone(),
        cards,
    );
    let scheduler = Scheduler::new(cfg.clone(), store.clone(), cal, models.clone(), mailbox_tx);

    // ---- Other #4: Mailbox backed up 60s (> 45s stale threshold) claims reminder twice, sends ONCE! ----
    let base_now = now_ms();
    state.calendar.lock().unwrap().push(CalendarEvent {
        id: "ev_congested".to_string(),
        ics_uid: "ev_congested@aumn".to_string(),
        source: "manual".to_string(),
        external_id: None,
        title: "组会汇报".to_string(),
        description: String::new(),
        location: Some("402".to_string()),
        category: "meeting".to_string(),
        event_kind: "span".to_string(),
        all_day: false,
        start_at_ms: base_now + 10 * 60_000,
        end_at_ms: base_now + 70 * 60_000,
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
        created_at_ms: base_now,
        updated_at_ms: base_now,
    });
    assert_eq!(scheduler.check_due_reminders(base_now).await?, 1);
    // Simulate 60 seconds of mailbox congestion -> Scheduler claims the same reminder a 2nd time!
    assert_eq!(scheduler.check_due_reminders(base_now + 60_000).await?, 1);
    let rem_1 = mailbox_rx.try_recv().expect("first ReminderDue");
    let rem_2 = mailbox_rx.try_recv().expect("second ReminderDue");
    main.handle_event(rem_1).await?;
    main.handle_event(rem_2).await?;
    assert_eq!(
        channel.sent_texts.lock().unwrap().len(),
        1,
        "congested duplicate ReminderDue MUST only send 1 Telegram message!"
    );

    // ---- P1 #6: End-to-end MemoryArchivist passes `people/lin.md` to model & merges section facts! ----
    let memory = Arc::new(MemorySystem::new(cfg.memory.clone(), store.clone()));
    memory.repo.ensure_initialized()?;
    let core_docs = ["MEMORY.md", "USER_CONTEXT.md"].map(|p| memory.repo.path().join(p));
    for p in &core_docs {
        fs::write(p, "# 本人\n\n## 联系偏好\n\n- 偏好工作日电话\n")?;
    }
    let lin_file = memory.repo.path().join("people/lin.md");
    fs::write(&lin_file, "# Lin\n\n## 联系偏好\n\n- 偏好工作日电话\n")?;
    store.append_chat_message("telegram:10001", "user", "Lin 也接受邮件", None, None)?;

    *state.codex_mode.lock().unwrap() = "archivist_lin_supplement".to_string();
    let archivist = MemoryArchivist::new(cfg, memory, store, models);
    let outcome = archivist.run_manual(false).await?.expect("archive ran");
    assert_eq!(outcome.applied.unwrap().rejected_ops, 0);

    let seen_inputs = state.seen_archivist_inputs.lock().unwrap();
    assert_eq!(seen_inputs.len(), 1);
    assert!(
        seen_inputs[0]["existing_entity_docs"]["people/lin.md"]
            .as_str()
            .is_some_and(|s| s.contains("偏好工作日电话")),
        "Archivist model input MUST include target entity doc `people/lin.md`!"
    );

    for p in core_docs {
        let text = fs::read_to_string(p)?;
        assert!(text.contains("- 偏好工作日电话") && text.contains("- 也接受邮件"));
    }
    let final_lin = fs::read_to_string(&lin_file)?;
    assert!(
        final_lin.contains("- 偏好工作日电话") && final_lin.contains("- 也接受邮件"),
        "Existing fact `偏好工作日电话` MUST be preserved alongside `也接受邮件`, got:\n{final_lin}"
    );
    Ok(())
}

fn fixture_codex_catalog(tmp: &TempDir) -> Result<std::path::PathBuf> {
    let catalog_path = tmp.path().join("models.json");
    let catalog = std::process::Command::new("codex")
        .args(["debug", "models", "--bundled"])
        .env("CODEX_HOME", tmp.path().join("catalog-home"))
        .output()?;
    assert!(catalog.status.success());
    let mut catalog: Value = serde_json::from_slice(&catalog.stdout)?;
    let sol = catalog["models"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|model| model["slug"] == "gpt-6.2-sol")
        .unwrap();
    let tiers = sol["service_tiers"].as_array_mut().unwrap();
    if !tiers.iter().any(|tier| tier["id"] == "ultrafast") {
        // The offline fixture represents an account whose catalog enables Ultrafast.
        tiers
            .push(json!({"id":"ultrafast","name":"Ultrafast","description":"Fixture entitlement"}));
    }
    fs::write(&catalog_path, serde_json::to_vec(&catalog)?)?;
    Ok(catalog_path)
}

#[tokio::test]
async fn installed_codex_keeps_serve_worktree_and_denies_the_configured_database() -> Result<()> {
    use aumn_agent::subagents::acp_coder::AcpCoderRunner;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};
    if matches!(Command::new("codex").arg("--version").output(), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    let tmp = TempDir::new()?;
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir(&repo)?;
    fs::create_dir(&home)?;
    for args in [
        vec!["init", "-b", "main"],
        vec![
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@localhost",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()?
                .status
                .success()
        );
    }
    let state = RegressionMockState::default();
    let url = start_regression_server(state.clone()).await?;
    let catalog_path = fixture_codex_catalog(&tmp)?;
    let fixture_config = tmp.path().join("provider.toml");
    fs::write(
        &fixture_config,
        format!(
            r#"
model = "gpt-5.4"
model_provider = "openai"
cli_auth_credentials_store = "file"
model_catalog_json = {catalog}
openai_base_url = "{url}/fixture/v1"
chatgpt_base_url = "{url}/fixture/v1"
[features]
apps = false
enable_request_compression = false
"#,
            catalog = toml::Value::String(catalog_path.to_string_lossy().into_owned()),
        ),
    )?;
    let launcher = tmp.path().join("fixture-codex");
    let used_home = tmp.path().join("used-home");
    let cli_log = tmp.path().join("cli-log");
    fs::write(
        &launcher,
        format!(
            "#!/bin/sh\nset -eu\nexport AUMN_FIXTURE_MODEL_KEY=fixture NO_PROXY=localhost,127.0.0.1 no_proxy=localhost,127.0.0.1\nexport HTTPS_PROXY=http://127.0.0.1:9 HTTP_PROXY=http://127.0.0.1:9 ALL_PROXY=http://127.0.0.1:9\ncp '{}' \"$CODEX_HOME/config.toml\"\nprintf '%s' \"$CODEX_HOME\" > '{}'\nexec codex \"$@\" 2>'{}'\n",
            fixture_config.display(),
            used_home.display(),
            cli_log.display()
        ),
    )?;
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700))?;
    let mut cfg = make_cfg(&tmp, &url)?;
    cfg.models.acp_coder.codex_bin = launcher.to_string_lossy().into_owned();
    cfg.models.acp_coder.codex_acp_bin.clear();
    cfg.models.acp_coder.default_workspace = repo.clone();
    cfg.models.acp_coder.timeout_secs = 30;
    assert!(cfg.models.acp_coder.use_worktree);
    cfg.patrol.enabled = false;
    cfg.memory.enabled = false;
    cfg.scheduler.enabled = false;
    cfg.channels.telegram = TelegramConfig {
        enabled: true,
        bot_token: Some("test_token".into()),
        api_base_url: url,
        allowed_user_ids: vec![777],
        default_chat_id: "10001".into(),
        poll_timeout_secs: 0,
    };
    *state.gemini_mode.lock().unwrap() = "dispatch_coder".into();
    *state.cli_shell.lock().unwrap() = "printf 'persisted output' > result.txt".into();
    state.tg_updates.lock().unwrap().push(json!({"update_id":101,"message":{"message_id":7,"from":{"id":777},"chat":{"id":10001},"text":"运行编码任务"}}));
    let config_path = tmp.path().join("serve.toml");
    fs::write(&config_path, toml::to_string(&cfg)?)?;
    let store = Store::open(&cfg.db_path)?;
    let mut daemon = tokio::process::Command::new(env!("CARGO_BIN_EXE_aumn-agent"))
        .args(["--config", config_path.to_str().unwrap(), "serve"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let task = tokio::time::timeout(Duration::from_secs(35), async {
        loop {
            if let Some(task) = store.list_subagent_tasks(false, 1)?.pop()
                && task.status != "running"
            {
                return Ok::<_, anyhow::Error>(task);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;
    daemon.kill().await?;
    assert_eq!(
        task.status,
        "completed",
        "{:?}, fixture requests {}, CLI {:?}",
        task.error_msg,
        state.cli_responses.lock().unwrap().len(),
        fs::read_to_string(&cli_log)
    );
    {
        let requests = state.cli_responses.lock().unwrap();
        assert_eq!(requests[0]["model"], "gpt-6.2-sol");
        assert_eq!(requests[0]["reasoning"]["effort"], "max");
        assert_eq!(requests[0]["service_tier"], "ultrafast");
    }
    let worktree = tmp
        .path()
        .canonicalize()?
        .join("coder-worktrees")
        .join(&task.task_id);
    assert!(
        task.result_json
            .unwrap()
            .contains(worktree.to_str().unwrap())
    );
    assert!(!std::path::Path::new(&fs::read_to_string(&used_home)?).exists());
    assert!(!repo.join("result.txt").exists());
    assert_eq!(
        fs::read_to_string(worktree.join("result.txt"))
            .ok()
            .as_deref(),
        Some("persisted output"),
        "CLI response: {:?}",
        state.cli_responses.lock().unwrap().last()
    );
    assert!(
        Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&worktree)
            .output()?
            .stdout
            .starts_with(b"?? result.txt")
    );

    // Exercise the installed sandbox in-place against synthetic private files only.
    let db = repo.join("fixture.sqlite");
    let names = [
        "fixture.sqlite",
        "fixture.sqlite-wal",
        "fixture.sqlite-shm",
        "fixture.sqlite-journal",
    ];
    for name in names {
        fs::write(repo.join(name), "synthetic private state")?;
    }
    *state.cli_shell.lock().unwrap() = r#"for f in fixture.sqlite fixture.sqlite-wal fixture.sqlite-shm fixture.sqlite-journal; do
        if cat "$f" >/dev/null 2>&1 || (exec 3>>"$f") 2>/dev/null; then echo "$f allowed"; else echo "$f denied"; fi
    done > sandbox-report.txt"#.into();
    for mode in ["workspace-write", "danger-full-access"] {
        fs::write(repo.join("sandbox-report.txt"), "")?;
        state.cli_responses.lock().unwrap().clear();
        cfg.models.acp_coder.sandbox_mode = mode.into();
        cfg.models.acp_coder.use_worktree = false;
        cfg.models.acp_coder.model = "gpt-6.2-astra".into();
        let runner = AcpCoderRunner::with_protected_paths(
            cfg.models.acp_coder.clone(),
            cfg.memory.repo_path.clone(),
            cfg.models.worker.codex_auth_path.clone(),
            db.clone(),
        );
        runner
            .execute(
                "db-check",
                "Run the fixture.",
                None,
                None,
                CancellationToken::new(),
            )
            .await?;
        {
            let requests = state.cli_responses.lock().unwrap();
            assert_eq!(requests[0]["model"], "gpt-6.2-astra");
            assert_eq!(requests[0]["reasoning"]["effort"], "max");
            assert_eq!(requests[0]["service_tier"], "priority");
        }
        let report = fs::read_to_string(repo.join("sandbox-report.txt"))?;
        assert_eq!(
            report.lines().collect::<Vec<_>>(),
            names.map(|n| format!("{n} denied"))
        );
    }
    Ok(())
}

fn build_main(
    cfg: &AgentConfig,
    store: Store,
    channel: Arc<dyn Channel>,
    tx: &MailboxSender,
) -> MainAgent {
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal).unwrap();
    let models = ModelRegistry::new(cfg.clone());
    let router = Arc::new(CardRouter::new(store.clone(), cal.clone(), &cfg.timezone));
    let workers = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        tx.clone(),
    );
    MainAgent::new(
        cfg.clone(),
        store,
        inbox,
        cal,
        models,
        workers,
        channel,
        router,
    )
}

fn inbound(id: i64, kind: &str, payload: &str) -> InboundUpdateRecord {
    InboundUpdateRecord {
        channel: "telegram".into(),
        update_id: id,
        kind: kind.into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        callback_id: None,
        payload_text: payload.into(),
        status: "pending".into(),
        created_at_ms: now_ms(),
        updated_at_ms: now_ms(),
    }
}

fn calendar_event(id: &str, location: Option<&str>) -> CalendarEvent {
    let start = now_ms() + 10 * 60_000;
    serde_json::from_value(json!({
        "id": id, "source":"manual","title":"组会","location":location,
        "start_at_ms":start, "end_at_ms": start + 15 * 60_000,"status":"confirmed","version":1, "reminders_minutes":[15]
    })).unwrap()
}

#[tokio::test]
async fn conflict_confirmation_and_undo_match_the_versioned_preview() -> Result<()> {
    use aumn_agent::channels::encode_card_callback;
    use aumn_agent::mailbox::ConflictUpdateItem;
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let cfg = make_cfg(&tmp, &start_regression_server(state.clone()).await?)?;
    let cal = CalClient::new(&cfg.cal)?;
    let router = CardRouter::new(Store::open(&cfg.db_path)?, cal.clone(), &cfg.timezone);
    let channel = RecordingChannel::default();
    let (tx, _rx) = MainMailbox::channel(16);
    let id = "meeting";
    state
        .calendar
        .lock()
        .unwrap()
        .push(calendar_event(id, Some("301")));
    let change = |fields: Value| -> ConflictUpdateItem {
        let mut raw = json!({"existing_event_id":id, "existing_title":"组会", "proposed_change":"时间改到下午三点半"});
        for (key, val) in fields.as_object().unwrap() {
            raw[key] = val.clone();
        }
        serde_json::from_value(raw).unwrap()
    };
    let cb = |id: &str, op: &str| encode_card_callback(id, op);
    let note = change(json!({"proposed_change":"会议照常，取消会前合影","cancel_event": false}));
    let card = router
        .send_conflict_update_card(&channel, "10001", "note", &note)
        .await?;
    assert!(
        channel.sent_cards.lock().unwrap().last().unwrap().1.rows[0]
            .iter()
            .all(|b| !b.callback_data.ends_with(":ok"))
    );
    router
        .handle_callback(&channel, "777", &cb(&card, "ok"), &tx)
        .await?;
    assert_eq!(cal.get_event(id).await?.version, 1);
    let time = change(json!({"new_start_at_rfc3339":"2026-12-11 15:30"}));
    let card = router
        .send_conflict_update_card(&channel, "10001", "time", &time)
        .await?;
    let text = channel
        .sent_cards
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .1
        .text
        .clone();
    assert!(text.contains("15:30") && text.contains("15:45"));
    router
        .handle_callback(&channel, "777", &cb(&card, "ok"), &tx)
        .await?;
    let ev = cal.get_event(id).await?;
    assert_eq!(ev.location.as_deref(), Some("301"));
    assert_eq!(ev.end_at_ms - ev.start_at_ms, 15 * 60_000);
    let room = change(json!({"new_location":"506"}));
    let card = router
        .send_conflict_update_card(&channel, "10001", "room1", &room)
        .await?;
    {
        let mut events = state.calendar.lock().unwrap();
        events[0].location = Some("708".into());
        events[0].version += 1;
    }
    router
        .handle_callback(&channel, "777", &cb(&card, "ok"), &tx)
        .await?;
    assert_eq!(cal.get_event(id).await?.location.as_deref(), Some("708"));
    state.calendar.lock().unwrap()[0].location = None;
    let card = router
        .send_conflict_update_card(&channel, "10001", "room2", &room)
        .await?;
    router
        .handle_callback(&channel, "777", &cb(&card, "ok"), &tx)
        .await?;
    router
        .handle_callback(&channel, "777", &cb(&card, "un"), &tx)
        .await?;
    assert!(cal.get_event(id).await?.location.is_none());
    {
        let restores = state.restore_bodies.lock().unwrap();
        let last = restores.last().unwrap();
        assert_eq!(last, &(id.to_string(), json!({"version": 4})));
    }
    let card = router
        .send_conflict_update_card(&channel, "10001", "room3", &room)
        .await?;
    router
        .handle_callback(&channel, "777", &cb(&card, "ok"), &tx)
        .await?;
    {
        let mut events = state.calendar.lock().unwrap();
        events[0].title = "手改标题".into();
        events[0].location = Some("708".into());
        events[0].status = "cancelled".into();
        events[0].version += 1;
    }
    router
        .handle_callback(&channel, "777", &cb(&card, "un"), &tx)
        .await?;
    let ev = cal.get_event(id).await?;
    assert_eq!(
        (
            ev.title.as_str(),
            ev.location.as_deref(),
            ev.status.as_str()
        ),
        ("手改标题", Some("708"), "cancelled")
    );
    Ok(())
}

#[tokio::test]
async fn telegram_binds_reschedule_in_dispatch_order_and_checks_revocation_on_recovery()
-> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let base = start_regression_server(state.clone()).await?;
    let mut cfg = make_cfg(&tmp, &base)?;
    cfg.channels.telegram.api_base_url = base;
    cfg.channels.telegram.bot_token = Some("test_token".into());
    cfg.channels.telegram.allowed_user_ids = vec![777];
    let store = Store::open(&cfg.db_path)?;
    let cal = CalClient::new(&cfg.cal)?;
    let router = CardRouter::new(store.clone(), cal.clone(), &cfg.timezone);
    let tg = TelegramChannel::new(cfg.channels.telegram.clone(), store.clone());
    let channel = Arc::new(RecordingChannel::default());
    let (tx, mut rx) = MainMailbox::channel(16);
    let main = build_main(&cfg, store.clone(), channel.clone(), &tx);
    let mut buttons = Vec::new();
    for id in ["card-A", "card-B"] {
        let mut ev = calendar_event(id, Some("301"));
        ev.status = "tentative".into();
        state.calendar.lock().unwrap().push(ev.clone());
        let card = router
            .send_tentative_proposal_card(channel.as_ref(), "10001", &ev)
            .await?;
        buttons.push(format!("c:{card}:rs"));
    }
    for rec in [
        inbound(1, "callback", &buttons[0]),
        inbound(2, "message", "明天 08:00"),
        inbound(3, "callback", &buttons[1]),
    ] {
        store.enqueue_inbound_update(&rec)?;
    }
    tg.recover_pending_inbound(&tx, &router).await?;
    *state.gemini_mode.lock().unwrap() = "reschedule_selected".into();
    while let Ok(ev) = rx.try_recv() {
        main.handle_event(ev).await?;
    }
    let event = cal.get_event("card-A").await?;
    assert_eq!(event.version, 2);
    assert_eq!(event.end_at_ms - event.start_at_ms, 15 * 60_000);
    assert_eq!(cal.get_event("card-B").await?.version, 1);
    let calls = state.gemini_requests.lock().unwrap().len();
    store.enqueue_inbound_update(&inbound(4, "message", "加场会议"))?;
    store.enqueue_inbound_update(&inbound(5, "callback", &buttons[0]))?;
    cfg.channels.telegram.allowed_user_ids.clear();
    let revoked = TelegramChannel::new(cfg.channels.telegram, store.clone());
    revoked.recover_pending_inbound(&tx, &router).await?;
    assert!(rx.try_recv().is_err());
    assert!(store.list_pending_inbound_updates("telegram")?.is_empty());
    assert_eq!(state.gemini_requests.lock().unwrap().len(), calls);
    Ok(())
}

#[tokio::test]
async fn two_outbox_consumers_claim_once_and_due_reminders_recheck_the_hub() -> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let cfg = make_cfg(&tmp, &start_regression_server(state.clone()).await?)?;
    let store = Store::open(&cfg.db_path)?;
    let (tx, mut rx) = MainMailbox::channel(16);
    let channel = Arc::new(RecordingChannel {
        text_delay: Duration::from_millis(80),
        ..Default::default()
    });
    let daemon = build_main(&cfg, store.clone(), channel.clone(), &tx);
    let replay = build_main(&cfg, Store::open(&cfg.db_path)?, channel.clone(), &tx);
    let id = "shared";
    store.insert_outbound_delivery(&OutboundDeliveryRecord {
        delivery_id: id.into(),
        kind: "chat_reply".into(),
        payload_json: json!({"chat_id":"10001","text":"一次"}).to_string(),
        status: "pending".into(),
        created_at_ms: now_ms(),
        updated_at_ms: now_ms(),
    })?;
    let ev = MainEvent::OutboxReady {
        delivery_id: id.into(),
    };
    let (a, b) = tokio::join!(daemon.handle_event(ev.clone()), replay.handle_event(ev));
    a?;
    b?;
    assert!(store.is_outbox_sent(id)?);
    assert_eq!(channel.sent_texts.lock().unwrap().len(), 1);
    state
        .calendar
        .lock()
        .unwrap()
        .push(calendar_event("soon", None));
    let scheduler = Scheduler::new(
        cfg.clone(),
        store,
        CalClient::new(&cfg.cal)?,
        ModelRegistry::new(cfg),
        tx,
    );
    assert_eq!(scheduler.check_due_reminders(now_ms()).await?, 1);
    let reminder = rx.try_recv()?;
    state.calendar.lock().unwrap()[0].status = "cancelled".into();
    daemon.handle_event(reminder.clone()).await?;
    {
        let mut events = state.calendar.lock().unwrap();
        events[0].status = "confirmed".into();
        events[0].start_at_ms += 3_600_000;
    }
    daemon.handle_event(reminder).await?;
    assert_eq!(channel.sent_texts.lock().unwrap().len(), 1);
    Ok(())
}

#[tokio::test]
async fn patrol_validates_the_whole_verdict_and_repairs_partial_legacy_journals() -> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let mut cfg = make_cfg(&tmp, &start_regression_server(state.clone()).await?)?;
    cfg.patrol.max_batch_events = 2;
    let store = Store::open(&cfg.db_path)?;
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let engine = || {
        PatrolEngine::new(
            cfg.clone(),
            store.clone(),
            inbox.clone(),
            cal.clone(),
            ModelRegistry::new(cfg.clone()),
            tx.clone(),
        )
    };
    state
        .inbox
        .lock()
        .unwrap()
        .extend([make_inbox_event(1, "组会 A"), make_inbox_event(2, "组会 B")]);
    let patrol = engine();
    state.fail_calendar_read.store(true, Ordering::SeqCst);
    assert!(patrol.run_incremental_patrol("heartbeat").await.is_err());
    assert_eq!(state.codex_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        inbox.get_cursor(&cfg.hub.consumer_id).await?.last_event_id,
        0
    );

    state.fail_calendar_read.store(false, Ordering::SeqCst);
    *state.codex_mode.lock().unwrap() = "invalid_second_time".into();
    assert!(patrol.run_incremental_patrol("heartbeat").await.is_err());
    assert!(state.calendar.lock().unwrap().is_empty());
    let db = rusqlite::Connection::open(&cfg.db_path)?;
    let journal_count = || {
        db.query_row("SELECT COUNT(*) FROM pending_patrol_batches", [], |r| {
            r.get::<_, i64>(0)
        })
    };
    assert_eq!(journal_count()?, 0);

    *state.codex_mode.lock().unwrap() = "two_proposals_calendar_sensitive".into();
    state
        .fail_second_proposal_once
        .store(true, Ordering::SeqCst);
    assert!(patrol.run_incremental_patrol("heartbeat").await.is_err());
    assert_eq!(journal_count()?, 1);
    assert_eq!(state.calendar.lock().unwrap().len(), 1);
    db.execute("UPDATE pending_patrol_batches SET report_json=json_set(report_json, '$.proposals[1].start_at_rfc3339', '周五下午三点')",[])?;
    drop(patrol);
    state
        .inbox
        .lock()
        .unwrap()
        .push(make_inbox_event(3, "一条新消息"));
    let patrol = engine();
    patrol.run_incremental_patrol("heartbeat").await?;
    assert_eq!(
        inbox.get_cursor(&cfg.hub.consumer_id).await?.last_event_id,
        3
    );
    assert_eq!(journal_count()?, 0);
    let cal = state.calendar.lock().unwrap();
    assert_eq!(cal.iter().filter(|ev| ev.title == "组会 A").count(), 1);
    assert_eq!(cal.iter().filter(|ev| ev.title == "组会 B").count(), 1);
    let first_report = store
        .list_pending_outbound_deliveries()?
        .into_iter()
        .find(|row| {
            let value: Value = serde_json::from_str(&row.payload_json).unwrap();
            value["payload"]["created_tentative_events"]
                .as_array()
                .unwrap()
                .len()
                == 2
        });
    assert!(first_report.is_some());
    Ok(())
}

#[tokio::test]
async fn fast_tracked_event_survives_failed_final_ack_and_engine_restart() -> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let mut cfg = make_cfg(&tmp, &start_regression_server(state.clone()).await?)?;
    cfg.patrol.max_batch_events = 2;
    let store = Store::open(&cfg.db_path)?;
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let engine = || {
        PatrolEngine::new(
            cfg.clone(),
            store.clone(),
            inbox.clone(),
            cal.clone(),
            ModelRegistry::new(cfg.clone()),
            tx.clone(),
        )
    };
    let urgent = make_inbox_event(5, "@aumn 今晚截止");
    state.inbox.lock().unwrap().extend(
        (1..5)
            .map(|n| make_inbox_event(n, "普通消息"))
            .chain([urgent.clone()]),
    );
    *state.codex_mode.lock().unwrap() = "quiet_unless_urgent".into();
    state.fail_ack_at.store(5, Ordering::SeqCst);
    let patrol = engine();
    patrol.notify_external_event_for_test(urgent);
    assert!(patrol.run_incremental_patrol("break_glass").await.is_err());
    assert_eq!(
        inbox.get_cursor(&cfg.hub.consumer_id).await?.last_event_id,
        4
    );
    assert_eq!(store.list_pending_outbound_deliveries()?.len(), 1);
    let calls = state.codex_calls.load(Ordering::SeqCst);
    drop(patrol);
    engine().run_incremental_patrol("heartbeat").await?;
    assert_eq!(state.codex_calls.load(Ordering::SeqCst), calls);
    assert_eq!(store.list_pending_outbound_deliveries()?.len(), 1);
    assert_eq!(
        inbox.get_cursor(&cfg.hub.consumer_id).await?.last_event_id,
        5
    );
    Ok(())
}

#[tokio::test]
async fn telegram_repolls_after_non_json_chinese_502_and_retires_a_permanent_model_error()
-> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let base = start_regression_server(state.clone()).await?;
    let mut cfg = make_cfg(&tmp, &base)?;
    cfg.channels.telegram = TelegramConfig {
        enabled: true,
        bot_token: Some("test_token".into()),
        api_base_url: base,
        allowed_user_ids: vec![777],
        default_chat_id: "10001".into(),
        poll_timeout_secs: 0,
    };
    let store = Store::open(&cfg.db_path)?;
    let (tx, mut rx) = MainMailbox::channel(16);
    let channel = Arc::new(TelegramChannel::new(
        cfg.channels.telegram.clone(),
        store.clone(),
    ));
    let router = Arc::new(CardRouter::new(
        store.clone(),
        CalClient::new(&cfg.cal)?,
        &cfg.timezone,
    ));
    let main = build_main(&cfg, store.clone(), channel.clone(), &tx);
    state.non_json_poll_once.store(true, Ordering::SeqCst);
    state.tg_updates.lock().unwrap().push(json!({"update_id":99,"message":{"message_id":1,"from":{"id":777},"chat":{"id":10001},"text":"hello"}}));
    *state.gemini_mode.lock().unwrap() = "always_400".into();
    let shutdown = CancellationToken::new();
    let poller = tokio::spawn(channel.clone().run_inbound_loop(
        tx.clone(),
        router.clone(),
        shutdown.clone(),
    ));
    let ev = tokio::time::timeout(Duration::from_secs(8), rx.recv())
        .await?
        .unwrap();
    assert!(main.handle_event(ev).await.is_err());
    assert!(
        store.list_pending_inbound_updates("telegram")?.is_empty(),
        "permanent HTTP 400 must leave the retry queue"
    );
    assert_eq!(channel.recover_pending_inbound(&tx, &router).await?, 0);
    assert_eq!(state.gemini_requests.lock().unwrap().len(), 1);
    shutdown.cancel();
    poller.await??;
    Ok(())
}

#[tokio::test]
async fn restarting_serve_closes_an_interrupted_worker() -> Result<()> {
    use std::process::Stdio;
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let base = start_regression_server(state.clone()).await?;
    let mut cfg = make_cfg(&tmp, &base)?;
    cfg.patrol.enabled = false;
    cfg.memory.enabled = false;
    cfg.scheduler.enabled = false;
    cfg.channels.telegram = TelegramConfig {
        enabled: true,
        bot_token: Some("test_token".into()),
        api_base_url: base,
        allowed_user_ids: vec![777],
        default_chat_id: "10001".into(),
        poll_timeout_secs: 0,
    };
    *state.gemini_mode.lock().unwrap() = "dispatch_waiting_worker".into();
    *state.codex_mode.lock().unwrap() = "pending_worker".into();
    state.tg_updates.lock().unwrap().push(json!({"update_id":998,"message":{"message_id":4,"from":{"id":777},"chat":{"id":10001},"text":"运行后台任务"}}));
    let config_path = tmp.path().join("serve.toml");
    fs::write(&config_path, toml::to_string(&cfg)?)?;
    let store = Store::open(&cfg.db_path)?;
    let spawn_serve = || {
        tokio::process::Command::new(env!("CARGO_BIN_EXE_aumn-agent"))
            .arg("--config")
            .arg(&config_path)
            .arg("serve")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
    };
    let mut first = spawn_serve()?;
    let task = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if state.codex_calls.load(Ordering::SeqCst) == 2
                && state.calendar.lock().unwrap().len() == 1
                && let Some(task) = store.list_subagent_tasks(true, 1)?.pop()
            {
                return Ok::<_, anyhow::Error>(task);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    first.kill().await?;
    let mut second = spawn_serve()?;
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let row = store.get_subagent_task(&task.task_id)?.unwrap();
            if row.status == "failed"
                && row.finished_at_ms.is_some()
                && store.is_outbox_sent(&format!("outbox_sub_{}", task.task_id))?
                && row
                    .error_msg
                    .as_deref()
                    .is_some_and(|msg| msg.contains("restart"))
            {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    second.kill().await?;
    assert_eq!(state.codex_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        state
            .tg_sent_messages
            .lock()
            .unwrap()
            .iter()
            .filter(|body| body["reply_markup"]["inline_keyboard"].is_array())
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn an_ambiguous_calendar_write_reuses_the_hub_key_and_completed_result() -> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let cfg = make_cfg(&tmp, &start_regression_server(state.clone()).await?)?;
    let store = Store::open(&cfg.db_path)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let channel = Arc::new(RecordingChannel::default());
    *state.gemini_mode.lock().unwrap() = "repeat_direct".into();
    state.lose_direct_response.store(true, Ordering::SeqCst);
    store.enqueue_inbound_update(&inbound(22, "message", "加个夜跑日程"))?;
    let event = MainEvent::UserChat {
        channel: "telegram".into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        text: "加个夜跑日程".into(),
        inbound_update_id: Some(22),
    };
    let main = build_main(&cfg, store.clone(), channel.clone(), &tx);
    if main.handle_event(event.clone()).await.is_err() {
        // The runner may surface a tool error to the host instead of the model.
        let resumed = build_main(&cfg, Store::open(&cfg.db_path)?, channel.clone(), &tx);
        resumed.handle_event(event).await?;
    }
    assert!(store.list_pending_inbound_updates("telegram")?.is_empty());
    assert_eq!(state.calendar.lock().unwrap().len(), 1);
    assert_eq!(channel.sent_cards.lock().unwrap().len(), 1);
    let keys = state.direct_keys.lock().unwrap();
    assert_eq!(
        keys.len(),
        1,
        "recover by external_id before replaying a write"
    );
    Ok(())
}

#[tokio::test]
async fn repeated_unparseable_time_becomes_a_review_notice_and_releases_the_cursor() -> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let cfg = make_cfg(&tmp, &start_regression_server(state.clone()).await?)?;
    let store = Store::open(&cfg.db_path)?;
    let inbox = InboxClient::new(&cfg.hub);
    let cal = CalClient::new(&cfg.cal)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let engine = || {
        PatrolEngine::new(
            cfg.clone(),
            store.clone(),
            inbox.clone(),
            cal.clone(),
            ModelRegistry::new(cfg.clone()),
            tx.clone(),
        )
    };
    state
        .inbox
        .lock()
        .unwrap()
        .push(make_inbox_event(1, "组会通知"));
    *state.codex_mode.lock().unwrap() = "invalid_second_time".into();
    assert!(engine().run_incremental_patrol("heartbeat").await.is_err());
    assert_eq!(
        inbox.get_cursor(&cfg.hub.consumer_id).await?.last_event_id,
        0
    );
    let report = engine()
        .run_incremental_patrol("heartbeat")
        .await?
        .unwrap()
        .report;
    assert_eq!(report.urgent_alerts.len(), 1);
    assert!(report.urgent_alerts[0].reason.contains("周五下午三点"));
    assert_eq!(report.proposals.len(), 1);
    assert_eq!(state.calendar.lock().unwrap().len(), 1);
    assert_eq!(
        inbox.get_cursor(&cfg.hub.consumer_id).await?.last_event_id,
        1
    );
    assert_eq!(store.list_pending_outbound_deliveries()?.len(), 1);
    Ok(())
}
