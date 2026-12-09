use std::collections::HashMap;
use std::convert::Infallible;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use rig_core::tool::{Tool, ToolContext};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use aumn_agent::cal_client::{CalClient, CalendarEvent};
use aumn_agent::channels::telegram::TelegramChannel;
use aumn_agent::channels::{
    CardRouter, Channel, ChannelCapabilities, ChannelRegistry, OutboundCard,
};
use aumn_agent::config::{AgentConfig, CronTaskConfig};
use aumn_agent::hooks::{HookProbeOutcome, HookRunner, HookWakePayload};
use aumn_agent::inbox_client::{InboxClient, InboxEvent};
use aumn_agent::mailbox::{MailboxSender, MainEvent, MainMailbox};
use aumn_agent::main_agent::MainAgent;
use aumn_agent::scheduler::Scheduler;
use aumn_agent::skills::SkillRegistry;
use aumn_agent::store::{
    HookUpsert, InboundUpdateRecord, NewWakeupEvent, PRIORITY_OUTBOX, PRIORITY_ROUTINE_HOOK,
    PRIORITY_URGENT_HOOK, PRIORITY_USER_CHAT, PRIORITY_WORKER_HANDOFF, Store, now_ms,
};
use aumn_agent::subagents::SubagentRuntime;
use aumn_agent::subagents::providers::ModelRegistry;
use aumn_agent::tools::workspace::{EditArgs, ReadArgs, ShellArgs, WriteArgs};
use aumn_agent::tools::{EditTool, ReadTool, ShellTool, WorkspacePolicy, WriteTool};
use aumn_agent::wakeup::{WakeupDispatcher, WakeupUserChatPayload};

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
        "id": "msg_v03",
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
            "id": "resp_v03",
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
        "id": "fc_v03",
        "type": "function_call",
        "status": "completed",
        "call_id": call_id,
        "name": name,
        "arguments": serde_json::to_string(&args).unwrap()
    });
    let completed = json!({
        "type": "response.completed",
        "response": {
            "id": "resp_fc_v03",
            "object": "response",
            "status": "completed",
            "model": "gpt-6.2-sol",
            "output": [item]
        }
    });
    format!("event: response.completed\ndata: {completed}\n\n")
}

#[derive(Default, Clone)]
struct V03MockState {
    gemini_requests: Arc<Mutex<Vec<Value>>>,
    codex_mode: Arc<Mutex<String>>,
    codex_calls: Arc<AtomicUsize>,
    calendar: Arc<Mutex<Vec<CalendarEvent>>>,
    inbox: Arc<Mutex<Vec<InboxEvent>>>,
}

async fn start_v03_mock_server(state: V03MockState) -> Result<String> {
    let app = Router::new()
        .route(
            "/v1beta/models/{action}",
            post(|State(st): State<V03MockState>, Json(body): Json<Value>| async move {
                st.gemini_requests.lock().unwrap().push(body.clone());
                let contents = serde_json::to_string(&body["contents"]).unwrap_or_default();
                if contents.contains("定时核查当日日程") {
                    let part = if contents.contains("functionResponse") {
                        json!({"text": "定时核查完成，今天没有日程。"})
                    } else {
                        json!({"functionCall": {
                            "name": "calendar_query",
                            "args": {"from_time": "2026-12-09", "to_time": "2026-12-10"}
                        }})
                    };
                    return Json(json!({"candidates": [{
                        "content": {"role": "model", "parts": [part]},
                        "finishReason": "STOP"
                    }]}));
                }
                let is_bg = contents.contains("<untrusted_background_data>");
                if is_bg {
                    return Json(json!({
                        "candidates": [{
                            "content": { "role": "model", "parts": [{ "text": "后台探测已核实完成。" }] },
                            "finishReason": "STOP"
                        }]
                    }));
                }

                // Dynamic tool progression flow for test 4
                let last_text = body["contents"]
                    .as_array()
                    .and_then(|arr| arr.last())
                    .map(|v| serde_json::to_string(v).unwrap_or_default())
                    .unwrap_or_default();
                if contents.contains("解锁并执行") {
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
                                    "parts": [{ "functionCall": { "name": "demo_ping", "args": { "msg": "hello-v03" } } }]
                                },
                                "finishReason": "STOP"
                            }]
                        }));
                    }
                    if last_text.contains("\"name\":\"demo_ping\"") {
                        return Json(json!({
                            "candidates": [{
                                "content": {
                                    "role": "model",
                                    "parts": [{ "text": format!("同回合动态调用完成：{last_text}") }]
                                },
                                "finishReason": "STOP"
                            }]
                        }));
                    }
                }

                Json(json!({
                    "candidates": [{
                        "content": { "role": "model", "parts": [{ "text": "v0.3 fixture OK" }] },
                        "finishReason": "STOP"
                    }]
                }))
            }),
        )
        .route(
            "/backend-api/codex/responses",
            post(|State(st): State<V03MockState>, Json(body): Json<Value>| async move {
                st.codex_calls.fetch_add(1, Ordering::SeqCst);
                let mode = st.codex_mode.lock().unwrap().clone();
                let input_str = serde_json::to_string(&body["input"]).unwrap_or_default();
                let sse = match mode.as_str() {
                    _ if body["instructions"].to_string().contains("independently review") => sse_text_reply(r#"{"allow":true,"reason":"fixture skill authorized"}"#),
                    "drop_silent" => {
                        if !input_str.contains("function_call_output") {
                            sse_function_call(
                                "call_verdict",
                                "submit_hook_verdict",
                                json!({ "decision": "silent", "summary": "noise" }),
                            )
                        } else {
                            sse_text_reply("verified silent")
                        }
                    }
                    "handoff_with_proposal" => {
                        if !input_str.contains("function_call_output") {
                            sse_function_call(
                                "call_prop",
                                "calendar_propose",
                                json!({
                                    "title": "教务处答辩复核",
                                    "start_at": "2026-12-18 14:00",
                                    "end_at": "2026-12-18 15:00",
                                    "location": "行政楼 201",
                                    "source_inbox_id": 88
                                }),
                            )
                        } else if !input_str.contains("\"name\":\"submit_hook_verdict\"")
                            && input_str.matches("function_call_output").count() == 1
                        {
                            sse_function_call(
                                "call_verdict",
                                "submit_hook_verdict",
                                json!({
                                    "decision": "handoff",
                                    "summary": "教务处群确认 18 日 14:00 在行政楼 201 复核，已生成待确认提案。"
                                }),
                            )
                        } else {
                            sse_text_reply("verified handoff")
                        }
                    }
                    _ => sse_text_reply("ok"),
                };
                (
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    sse,
                )
            }),
        )
        .route(
            "/v1/inbox",
            get(
                |State(st): State<V03MockState>, Query(q): Query<HashMap<String, String>>| async move {
                    let limit = q
                        .get("limit")
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(50);
                    let mut items = st.inbox.lock().unwrap().clone();
                    items.truncate(limit);
                    Json(json!({ "events": items }))
                },
            ),
        )
        .route(
            "/v1/events",
            get(|State(st): State<V03MockState>| async move {
                Json(json!({ "events": st.calendar.lock().unwrap().clone() }))
            }),
        )
        .route(
            "/v1/events/proposals",
            post(|State(st): State<V03MockState>, Json(body): Json<Value>| async move {
                let mut cal = st.calendar.lock().unwrap();
                let ev = CalendarEvent {
                    id: format!("ev_{}", cal.len() + 1),
                    ics_uid: format!("uid_{}@aumn", cal.len() + 1),
                    source: "agent".into(),
                    external_id: body
                        .get("external_id")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string),
                    title: body["title"].as_str().unwrap_or("提案").to_string(),
                    description: String::new(),
                    location: body
                        .get("location")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string),
                    category: "general".into(),
                    event_kind: "span".into(),
                    all_day: false,
                    start_at_ms: body["start_at_ms"].as_i64().unwrap_or(0),
                    end_at_ms: body["end_at_ms"].as_i64().unwrap_or(0),
                    start_date: None,
                    end_date: None,
                    timezone: "Asia/Shanghai".into(),
                    rrule: None,
                    status: "tentative".into(),
                    priority: 2,
                    confidence: Some(0.95),
                    source_inbox_id: None,
                    source_ref: body
                        .get("source_ref")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string),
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
            get(
                |State(st): State<V03MockState>, AxumPath(id): AxumPath<String>| async move {
                    let cal = st.calendar.lock().unwrap();
                    match cal.iter().find(|e| e.id == id) {
                        Some(ev) => (StatusCode::OK, Json(json!({ "event": ev }))).into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                },
            ),
        )
        .route(
            "/v1/events/{id}/{action}",
            post(
                |State(st): State<V03MockState>,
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
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Ok(url)
}

fn make_v03_cfg(tmp: &TempDir, base_url: &str) -> Result<AgentConfig> {
    let auth_path = tmp.path().join("codex_auth.json");
    let jwt = make_fake_jwt(jiff::Timestamp::now().as_second() + 3600, "acct_v03");
    fs::write(
        &auth_path,
        serde_json::to_string_pretty(&json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": jwt,
                "refresh_token": "rt_v03_parent",
                "account_id": "acct_v03"
            }
        }))?,
    )?;
    let mut cfg = AgentConfig {
        db_path: tmp.path().join("agent.db"),
        prompts_dir: std::path::PathBuf::from("./config/prompts"),
        ..AgentConfig::default()
    };
    cfg.models.acp_coder.default_workspace = tmp.path().to_owned();
    cfg.skills.dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
    cfg.hub.uds_path = Some(tmp.path().join("no_hub.sock"));
    cfg.hub.http_base_url = base_url.to_string();
    cfg.cal.uds_path = Some(tmp.path().join("no_cal.sock"));
    cfg.cal.http_base_url = base_url.to_string();
    cfg.memory.repo_path = tmp.path().join("memory-repo");
    fs::create_dir_all(&cfg.memory.repo_path)?;
    cfg.hooks.state_dir = tmp.path().join("hooks");
    cfg.hooks.enabled = false;
    cfg.hooks.seed_builtins = false;
    cfg.models.main.provider = "gemini".into();
    cfg.models.main.api_key = Some("v03-gemini-key".into());
    cfg.models.main.api_base_url = base_url.to_string();
    cfg.models.main.model = "gemini-3.8-flash".into();
    cfg.models.worker.provider = "codex_oauth".into();
    cfg.models.worker.model = "gpt-6.2-sol".into();
    cfg.models.worker.codex_auth_path = auth_path;
    cfg.models.worker.codex_endpoint = format!("{base_url}/backend-api/codex/responses");
    Ok(cfg)
}

struct RecordingChannel {
    channel_name: &'static str,
    caps: ChannelCapabilities,
    default_chat: Option<String>,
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
        let mut sent = self.sent_texts.lock().unwrap();
        sent.push((chat_id.to_string(), text.to_string()));
        Ok(format!("{}-msg-{}", self.channel_name, sent.len()))
    }

    async fn send_card(&self, chat_id: &str, card: &OutboundCard) -> Result<String> {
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
        _mailbox_tx: MailboxSender,
        _card_router: Arc<CardRouter>,
        shutdown: CancellationToken,
    ) -> Result<()> {
        shutdown.cancelled().await;
        Ok(())
    }
}

#[tokio::test]
async fn base_tools_enforce_workspace_roots_secret_stripping_and_memory_readonly_gate() -> Result<()>
{
    let tmp = TempDir::new()?;
    let workspace = tmp.path().join("workspace");
    // Nest memory_root INSIDE workspace to verify the read-only gate holds even inside a write root!
    let memory_dir = workspace.join("nested-memory");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&memory_dir)?;
    fs::create_dir_all(&outside)?;
    fs::write(
        memory_dir.join("MEMORY.md"),
        "# User Facts\n- prefers tea\n",
    )?;
    fs::write(outside.join("secret.txt"), "top secret")?;
    fs::write(workspace.join(".env"), "GEMINI_API_KEY=leak")?;

    let mut cfg = make_v03_cfg(&tmp, "http://127.0.0.1:1")?;
    cfg.models.acp_coder.default_workspace = workspace.clone();
    cfg.memory.repo_path = memory_dir.clone();
    cfg.workspace.allowed_roots = vec![workspace.clone()];

    let policy = Arc::new(WorkspacePolicy::new(&cfg));
    let shell = ShellTool {
        policy: Arc::clone(&policy),
        store: None,
    };
    let read = ReadTool {
        policy: Arc::clone(&policy),
    };
    let write = WriteTool {
        policy: Arc::clone(&policy),
        store: None,
    };
    let edit = EditTool {
        policy: Arc::clone(&policy),
        store: None,
    };
    let mut ctx = ToolContext::new();

    // 1. Write & edit work cleanly inside allowed workspace
    let written = write
        .call(
            &mut ctx,
            WriteArgs {
                path: workspace.join("notes/todo.txt").to_string_lossy().into(),
                content: "alpha\nbeta\ngamma\n".into(),
            },
        )
        .await?;
    assert_eq!(written["bytes_written"], 17);

    let edited = edit
        .call(
            &mut ctx,
            EditArgs {
                path: workspace.join("notes/todo.txt").to_string_lossy().into(),
                target: Some("beta".into()),
                replacement: Some("BETA-UPDATED".into()),
                edits: Vec::new(),
            },
        )
        .await?;
    assert_eq!(edited["replacements"], 1);

    let slice = read
        .call(
            &mut ctx,
            ReadArgs {
                path: workspace.join("notes/todo.txt").to_string_lossy().into(),
                start_line: Some(1),
                end_line: Some(5),
            },
        )
        .await?;
    assert!(slice["content"].as_str().unwrap().contains("BETA-UPDATED"));

    // 2. Reject outside roots, symlinks pointing outside roots, and sensitive files
    assert!(
        read.call(
            &mut ctx,
            ReadArgs {
                path: outside.join("secret.txt").to_string_lossy().into(),
                start_line: None,
                end_line: None,
            },
        )
        .await
        .is_err()
    );
    assert!(
        read.call(
            &mut ctx,
            ReadArgs {
                path: workspace.join(".env").to_string_lossy().into(),
                start_line: None,
                end_line: None,
            },
        )
        .await
        .is_err()
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("secret.txt"), workspace.join("escape_link"))?;
        assert!(
            read.call(
                &mut ctx,
                ReadArgs {
                    path: workspace.join("escape_link").to_string_lossy().into(),
                    start_line: None,
                    end_line: None,
                },
            )
            .await
            .is_err()
        );
    }

    // 3. Memory repo is readable by ReadTool, strictly read-only for WriteTool & EditTool
    let mem_slice = read
        .call(
            &mut ctx,
            ReadArgs {
                path: memory_dir.join("MEMORY.md").to_string_lossy().into(),
                start_line: Some(1),
                end_line: Some(10),
            },
        )
        .await?;
    assert!(
        mem_slice["content"]
            .as_str()
            .unwrap()
            .contains("prefers tea")
    );
    assert!(
        write
            .call(
                &mut ctx,
                WriteArgs {
                    path: memory_dir.join("MEMORY.md").to_string_lossy().into(),
                    content: "overwrite".into(),
                },
            )
            .await
            .is_err()
    );
    assert!(
        edit.call(
            &mut ctx,
            EditArgs {
                path: memory_dir.join("MEMORY.md").to_string_lossy().into(),
                target: Some("prefers tea".into()),
                replacement: Some("tampered".into()),
                edits: Vec::new(),
            },
        )
        .await
        .is_err()
    );

    // 4. Shell strips sensitive tokens from environment
    // Set process-local test values ONLY for Child env stripping check.
    let shell_res = shell
        .call(
            &mut ctx,
            ShellArgs {
                command: "printf 'G=%s|T=%s' \"${GEMINI_API_KEY:-stripped}\" \"${TELEGRAM_BOT_TOKEN:-stripped}\"".into(),
                cwd: None,
                timeout_secs: Some(5),
            },
        )
        .await?;
    assert_eq!(shell_res["stdout"], "G=stripped|T=stripped");

    // 5. Sandboxed shell blocks outside reads, db reads, and memory repo writes
    let _created_db = Store::open(&cfg.db_path)?;
    let outside_res = shell
        .call(
            &mut ctx,
            ShellArgs {
                command: format!(
                    "cat '{}' 2>&1 || true",
                    outside.join("secret.txt").display()
                ),
                cwd: None,
                timeout_secs: Some(5),
            },
        )
        .await?;
    assert!(
        !outside_res["stdout"]
            .as_str()
            .unwrap_or_default()
            .contains("top secret")
    );
    let db_res = shell
        .call(
            &mut ctx,
            ShellArgs {
                command: format!("head -c 16 '{}'", cfg.db_path.display()),
                cwd: None,
                timeout_secs: Some(5),
            },
        )
        .await?;
    assert_ne!(db_res["exit_code"], 0);
    let mem_res = shell
        .call(
            &mut ctx,
            ShellArgs {
                command: format!("echo hacked > '{}'", memory_dir.join("MEMORY.md").display()),
                cwd: None,
                timeout_secs: Some(5),
            },
        )
        .await?;
    assert_ne!(mem_res["exit_code"], 0);
    assert!(!fs::read_to_string(memory_dir.join("MEMORY.md"))?.contains("hacked"));

    Ok(())
}

#[tokio::test]
async fn wakeup_events_persist_across_restart_coalesce_bursts_and_respect_priority_and_quiet_hours()
-> Result<()> {
    let tmp = TempDir::new()?;
    let db_path = tmp.path().join("wakeup.db");
    let now = 1_800_000_000_000i64;

    {
        let store = Store::open(&db_path)?;
        // 1. Burst coalesce under same coalesce_key within bounded window
        assert!(store.enqueue_wakeup_event(&NewWakeupEvent {
            event_id: "wake:hook:1".into(),
            source_kind: "hook_wake".into(),
            priority: PRIORITY_URGENT_HOOK,
            channel: None,
            chat_id: None,
            coalesce_key: Some("hook:hub-urgent".into()),
            respect_quiet: false,
            payload_json: json!({"hook_name":"hub-urgent","seq":1}).to_string(),
            debounce_ms: 0,
            max_coalesce_ms: 10_000,
            available_at_ms: Some(now),
        })?);
        assert!(store.enqueue_wakeup_event(&NewWakeupEvent {
            event_id: "wake:hook:2".into(),
            source_kind: "hook_wake".into(),
            priority: PRIORITY_URGENT_HOOK,
            channel: None,
            chat_id: None,
            coalesce_key: Some("hook:hub-urgent".into()),
            respect_quiet: false,
            payload_json: json!({"hook_name":"hub-urgent","seq":2}).to_string(),
            debounce_ms: 0,
            max_coalesce_ms: 10_000,
            available_at_ms: Some(now),
        })?);

        // 2. Claim then simulate crash (drop Store before completing)
        let claimed = store
            .claim_next_wakeup_event(now + 100, false, 60_000)?
            .expect("coalesced urgent wakeup claimed");
        assert!(claimed.payload_json.contains("coalesced"));
        assert!(claimed.payload_json.contains("\"seq\":1"));
        assert!(claimed.payload_json.contains("\"seq\":2"));
    }

    // Reopen Store after simulated crash & recover stale processing row
    let store = Store::open(&db_path)?;
    assert_eq!(store.mark_stale_processing_on_startup(now + 200)?, 1);

    // Add routine (quiet-respecting), worker handoff, and user chat events
    store.enqueue_wakeup_event(&NewWakeupEvent {
        event_id: "routine:1".into(),
        source_kind: "hook_wake".into(),
        priority: PRIORITY_ROUTINE_HOOK,
        channel: None,
        chat_id: None,
        coalesce_key: None,
        respect_quiet: true,
        payload_json: "{}".into(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(now),
    })?;
    store.enqueue_wakeup_event(&NewWakeupEvent {
        event_id: "handoff:1".into(),
        source_kind: "worker_handoff".into(),
        priority: PRIORITY_WORKER_HANDOFF,
        channel: None,
        chat_id: None,
        coalesce_key: None,
        respect_quiet: false,
        payload_json: "{}".into(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(now),
    })?;
    store.enqueue_wakeup_event(&NewWakeupEvent {
        event_id: "chat:1".into(),
        source_kind: "user_chat".into(),
        priority: PRIORITY_USER_CHAT,
        channel: Some("telegram".into()),
        chat_id: Some("10001".into()),
        coalesce_key: None,
        respect_quiet: false,
        payload_json: "{}".into(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(now),
    })?;

    // During quiet hours (`in_quiet_hours = true`):
    // Expect priority order: user_chat (100) -> recovered urgent hook (90) -> worker handoff (80), while routine (30, respect_quiet=true) stays held!
    let c1 = store
        .claim_next_wakeup_event(now + 300, true, 60_000)?
        .unwrap();
    assert_eq!(c1.event_id, "chat:1");
    store.complete_wakeup_event(&c1.event_id, c1.claim_token.as_deref().unwrap())?;

    let c2 = store
        .claim_next_wakeup_event(now + 300, true, 60_000)?
        .unwrap();
    assert_eq!(c2.event_id, "wake:hook:1");
    store.complete_wakeup_event(&c2.event_id, c2.claim_token.as_deref().unwrap())?;

    let c3 = store
        .claim_next_wakeup_event(now + 300, true, 60_000)?
        .unwrap();
    assert_eq!(c3.event_id, "handoff:1");
    store.complete_wakeup_event(&c3.event_id, c3.claim_token.as_deref().unwrap())?;

    assert!(
        store
            .claim_next_wakeup_event(now + 300, true, 60_000)?
            .is_none(),
        "routine quiet-respecting hook must wait outside quiet hours"
    );

    // Outside quiet hours (`in_quiet_hours = false`): routine wakes up!
    let c4 = store
        .claim_next_wakeup_event(now + 400, false, 60_000)?
        .unwrap();
    assert_eq!(c4.event_id, "routine:1");
    store.complete_wakeup_event(&c4.event_id, c4.claim_token.as_deref().unwrap())?;
    assert!(!store.enqueue_wakeup_event(&NewWakeupEvent {
        event_id: "routine:1".into(),
        source_kind: "hook_wake".into(),
        priority: PRIORITY_ROUTINE_HOOK,
        channel: None,
        chat_id: None,
        coalesce_key: None,
        respect_quiet: true,
        payload_json: "{}".into(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(now),
    })?);

    // Failed outbox delivery wakeup can be re-armed by recovery instead of stranding
    assert!(store.enqueue_wakeup_event(&NewWakeupEvent {
        event_id: "outbox:rearm-1".into(),
        source_kind: "outbox_delivery".into(),
        priority: PRIORITY_OUTBOX,
        channel: None,
        chat_id: None,
        coalesce_key: None,
        respect_quiet: false,
        payload_json: json!({"delivery_id":"rearm-1"}).to_string(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(now),
    })?);
    let outbox_claim = store
        .claim_next_wakeup_event(now + 500, false, 60_000)?
        .unwrap();
    assert_eq!(outbox_claim.event_id, "outbox:rearm-1");
    store.fail_wakeup_event(
        &outbox_claim.event_id,
        outbox_claim.claim_token.as_deref().unwrap(),
        "429",
        1,
    )?;
    assert_eq!(
        store.get_wakeup_event("outbox:rearm-1")?.unwrap().status,
        "failed"
    );
    assert!(store.enqueue_wakeup_event(&NewWakeupEvent {
        event_id: "outbox:rearm-1".into(),
        source_kind: "outbox_delivery".into(),
        priority: PRIORITY_OUTBOX,
        channel: None,
        chat_id: None,
        coalesce_key: None,
        respect_quiet: false,
        payload_json: json!({"delivery_id":"rearm-1"}).to_string(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(now),
    })?);
    assert_eq!(
        store.get_wakeup_event("outbox:rearm-1")?.unwrap().status,
        "pending"
    );

    // Revoking a Telegram user drops their persisted pending wakeup turn without invoking Gemini
    let revoked_tmp = TempDir::new()?;
    let rev_state = V03MockState::default();
    let rev_base = start_v03_mock_server(rev_state.clone()).await?;
    let mut rev_cfg = make_v03_cfg(&revoked_tmp, &rev_base)?;
    rev_cfg.channels.telegram.allowed_user_ids.clear();
    let rev_store = Store::open(&rev_cfg.db_path)?;
    rev_store.enqueue_inbound_update(&InboundUpdateRecord {
        channel: "telegram".into(),
        update_id: 9001,
        kind: "message".into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        callback_id: None,
        payload_text: "请执行 shell".into(),
        status: "pending".into(),
        created_at_ms: now,
        updated_at_ms: now,
    })?;
    let rev_inbox = InboxClient::new(&rev_cfg.hub);
    let rev_cal = CalClient::new(&rev_cfg.cal)?;
    let rev_models = ModelRegistry::new(rev_cfg.clone());
    let (rev_tx, _rev_rx) = MainMailbox::channel(8);
    let rev_workers = SubagentRuntime::new(
        rev_cfg.clone(),
        rev_store.clone(),
        rev_inbox.clone(),
        rev_cal.clone(),
        rev_models.clone(),
        rev_tx,
    );
    let rev_tg = Arc::new(TelegramChannel::new(
        rev_cfg.channels.telegram.clone(),
        rev_store.clone(),
    ));
    let rev_cards = Arc::new(CardRouter::new(
        rev_store.clone(),
        rev_cal.clone(),
        &rev_cfg.timezone,
    ));
    let rev_runner = HookRunner::new(
        rev_cfg.clone(),
        rev_store.clone(),
        rev_inbox.clone(),
        rev_cal.clone(),
        rev_models.clone(),
        Arc::clone(rev_workers.skills()),
        Arc::clone(rev_workers.memory()),
        Arc::new(aumn_agent::tools::workspace::WorkspacePolicy::new(&rev_cfg)),
    )?;
    let rev_main = Arc::new(
        MainAgent::with_channels(
            rev_cfg.clone(),
            rev_store.clone(),
            rev_inbox,
            rev_cal,
            rev_models,
            rev_workers,
            ChannelRegistry::new(rev_tg),
            rev_cards,
        )
        .with_hook_runner(Arc::clone(&rev_runner)),
    );
    let rev_disp = WakeupDispatcher::new(rev_cfg, rev_store.clone(), rev_main, rev_runner);
    rev_disp.enqueue_user_chat(&WakeupUserChatPayload {
        channel: "telegram".into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        text: "请执行 shell".into(),
        inbound_update_id: Some(9001),
    })?;
    assert!(rev_disp.process_one_due_for_test(now + 1000, false).await?);
    assert!(!rev_store.is_inbound_update_pending("telegram", 9001)?);
    assert_eq!(rev_state.gemini_requests.lock().unwrap().len(), 0);
    Ok(())
}

#[tokio::test]
async fn cron_scheduler_runs_a_readonly_main_workflow_and_queues_one_report() -> Result<()> {
    use std::time::Duration;

    let state = V03MockState::default();
    let base_url = start_v03_mock_server(state.clone()).await?;
    let tmp = TempDir::new()?;
    let mut cfg = make_v03_cfg(&tmp, &base_url)?;
    cfg.memory.enabled = false;
    cfg.hooks.enabled = true;
    cfg.scheduler.tick_secs = 600;
    cfg.scheduler.morning_briefing_time.clear();
    cfg.scheduler.evening_briefing_time.clear();
    let prompt = "定时核查当日日程";
    cfg.scheduler.cron_tasks.push(CronTaskConfig {
        id: "calendar-check".into(),
        cron: "* * * * *".into(),
        timezone: "Asia/Shanghai".into(),
        prompt: prompt.into(),
    });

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
        tx.clone(),
    );
    let scheduler = Scheduler::with_memory(
        cfg.clone(),
        store.clone(),
        cal.clone(),
        models.clone(),
        tx,
        Arc::clone(workers.memory()),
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
        Arc::new(WorkspacePolicy::background(&cfg)),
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
    let dispatcher = WakeupDispatcher::new(cfg, store.clone(), main, runner);

    let shutdown = CancellationToken::new();
    scheduler.spawn_background_loop(shutdown.clone());
    let event = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(record) = store.list_wakeup_events(Some("pending"), 1)?.pop() {
                return Ok::<_, anyhow::Error>(record);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    shutdown.cancel();
    let event = event??;
    let scheduled_at_ms = event.available_at_ms;
    assert_eq!(
        event.event_id,
        format!("cron:calendar-check:{scheduled_at_ms}")
    );
    assert_eq!(event.source_kind, "timer_task");
    assert_eq!(
        serde_json::from_str::<Value>(&event.payload_json)?,
        json!({
            "task_id": "calendar-check", "scheduled_at_ms": scheduled_at_ms
        })
    );

    assert!(dispatcher.process_one_due_for_test(now_ms(), true).await?);
    assert_eq!(
        store.get_wakeup_event(&event.event_id)?.unwrap().status,
        "done"
    );
    let delivery_id = format!("outbox_{}", event.event_id);
    assert!(store.is_outbox_pending(&delivery_id)?);
    assert!(channel.sent_texts.lock().unwrap().is_empty());
    assert!(dispatcher.process_one_due_for_test(now_ms(), true).await?);
    assert!(store.is_outbox_sent(&delivery_id)?);
    assert_eq!(
        *channel.sent_texts.lock().unwrap(),
        [(
            "10001".to_owned(),
            "定时核查完成，今天没有日程。".to_owned()
        )]
    );

    // Even a persisted timer for an ID outside local config cannot start a run.
    store.enqueue_wakeup_event(&NewWakeupEvent {
        event_id: format!("cron:unknown:{scheduled_at_ms}"),
        source_kind: "timer_task".into(),
        priority: event.priority,
        channel: None,
        chat_id: None,
        coalesce_key: None,
        respect_quiet: false,
        payload_json: json!({"task_id": "unknown", "scheduled_at_ms": scheduled_at_ms}).to_string(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(scheduled_at_ms),
    })?;
    assert!(dispatcher.process_one_due_for_test(now_ms(), false).await?);
    assert!(!dispatcher.process_one_due_for_test(now_ms(), false).await?);

    let requests = state.gemini_requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let mut tools: Vec<_> = requests[0]["tools"][0]["functionDeclarations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|decl| decl["name"].as_str().unwrap())
        .collect();
    tools.sort_unstable();
    assert_eq!(tools, ["calendar_query", "inbox_context", "inbox_search"]);
    assert!(requests[0]["contents"].to_string().contains(prompt));
    let tool_response = requests[1]["contents"].to_string();
    assert!(tool_response.contains("functionResponse"));
    assert!(tool_response.contains("calendar_query"));
    assert!(tool_response.contains("\"events\":[]"));
    Ok(())
}

#[tokio::test]
async fn bash_hook_runner_isolates_fd3_from_stdout_noise_trips_circuit_breaker_and_runs_three_tier_funnel()
-> Result<()> {
    let state = V03MockState::default();
    let base_url = start_v03_mock_server(state.clone()).await?;
    let tmp = TempDir::new()?;
    let mut cfg = make_v03_cfg(&tmp, &base_url)?;
    cfg.hooks.max_consecutive_failures = 3;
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
        tx.clone(),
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
        Arc::new(aumn_agent::tools::workspace::WorkspacePolicy::new(&cfg)),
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
    let dispatcher = WakeupDispatcher::new(cfg, store.clone(), main, Arc::clone(&runner));
    // The runner is exercised independently of the foreground review request.
    store.upsert_hook_once(
        None,
        &HookUpsert {
            name: "fd3-isolation".into(),
            description: "Tests stdout/stderr and state file".into(),
            script: r#"source "$AUMN_HOOK_RUNTIME"
echo "STDOUT NOISE: silent \"fake\""
echo "STDERR NOISE" >&2
COUNT=$(cat "$AUMN_HOOK_STATE_FILE" 2>/dev/null || echo 0)
COUNT=$((COUNT + 1))
printf '%s' "$COUNT" > "$AUMN_HOOK_STATE_FILE"
if [ "$COUNT" -lt 2 ]; then
  silent "first probe ok"
else
  wake "计数达到 $COUNT" '{"count":2}'
fi"#
            .into(),
            poll_interval_secs: 30,
            worker_profile: "propose".into(),
            wake_prompt: "verify".into(),
            priority: "routine".into(),
            max_consecutive_failures: 3,
            ..Default::default()
        },
    )?;

    let first = runner.run_hook_once("fd3-isolation", true).await?;
    assert!(matches!(first.outcome, HookProbeOutcome::Silent { .. }));
    assert!(first.enqueued_wakeup_id.is_none());

    let second = runner.run_hook_once("fd3-isolation", true).await?;
    assert!(matches!(
        second.outcome,
        HookProbeOutcome::Wake { ref summary, .. } if summary.contains("2")
    ));
    assert!(second.enqueued_wakeup_id.is_some());

    // test_run (`enqueue_on_wake = false`) must NOT commit hook state checkpoint advances
    let test_run_res = runner.run_hook_once("fd3-isolation", false).await?;
    assert!(test_run_res.enqueued_wakeup_id.is_none());
    assert_eq!(
        fs::read_to_string(runner.state_file_for("fd3-isolation"))?.trim(),
        "2"
    );

    // 2. Three-tier funnel:
    //    (a) Worker returns `silent` -> 0 Gemini calls, 0 TG messages!
    *state.codex_mode.lock().unwrap() = "drop_silent".into();
    assert!(
        dispatcher
            .process_one_due_for_test(now_ms() + 10_000, false)
            .await?
    );
    assert_eq!(state.gemini_requests.lock().unwrap().len(), 0);
    assert!(channel.sent_texts.lock().unwrap().is_empty());

    //    (b) Worker returns `handoff` + `calendar_propose` -> MainAgent summarizes & sends confirmation card!
    *state.codex_mode.lock().unwrap() = "handoff_with_proposal".into();
    let wake_payload = serde_json::to_string(&HookWakePayload {
        hook_name: "fd3-isolation".into(),
        run_id: "run_handoff_1".into(),
        summary: "教务处通知明天答辩复核".into(),
        payload: json!({"inbox_id": 88}),
    })?;
    store.enqueue_wakeup_event(&NewWakeupEvent {
        event_id: "wake:tier2:handoff".into(),
        source_kind: "hook_wake".into(),
        priority: PRIORITY_URGENT_HOOK,
        channel: Some("telegram".into()),
        chat_id: Some("10001".into()),
        coalesce_key: None,
        respect_quiet: false,
        payload_json: wake_payload,
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(now_ms()),
    })?;
    assert!(
        dispatcher
            .process_one_due_for_test(now_ms() + 20_000, false)
            .await?
    );
    // worker_handoff should now be queued and ready
    assert!(
        dispatcher
            .process_one_due_for_test(now_ms() + 20_000, false)
            .await?
    );
    assert_eq!(state.gemini_requests.lock().unwrap().len(), 1);
    assert_eq!(channel.sent_texts.lock().unwrap().len(), 1);
    assert_eq!(channel.sent_cards.lock().unwrap().len(), 1);
    assert!(
        channel.sent_cards.lock().unwrap()[0]
            .1
            .text
            .contains("教务处答辩复核")
    );

    // 3. Circuit breaker: 3 consecutive failures trip `circuit_state = 'open'`, `enabled = false`, and deliver alert!
    store.upsert_hook_once(
        None,
        &HookUpsert {
            name: "always-fault".into(),
            description: "trips breaker".into(),
            script: "echo broken >&2\nexit 1".into(),
            poll_interval_secs: 30,
            wake_prompt: "check".into(),
            priority: "routine".into(),
            debounce_ms: 0,
            worker_profile: "readonly".into(),
            expires_at_ms: None,
            max_consecutive_failures: 3,
            target_channel: None,
            target_chat_id: None,
        },
    )?;
    for idx in 1..=3 {
        let res = runner.run_hook_once("always-fault", true).await?;
        assert!(matches!(res.outcome, HookProbeOutcome::Fault { .. }));
        assert_eq!(res.circuit_tripped, idx == 3);
    }
    let broken = store.get_hook("always-fault")?.unwrap();
    assert_eq!(broken.circuit_state, "open");
    assert!(!broken.enabled);
    assert!(
        dispatcher
            .process_one_due_for_test(now_ms() + 30_000, false)
            .await?
    );
    assert!(
        channel
            .sent_texts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .1
            .contains("always-fault")
    );

    Ok(())
}

#[tokio::test]
async fn progressive_tool_disclosure_appends_in_place_same_turn_and_4h_rotation_resets_tools_with_carryover()
-> Result<()> {
    let state = V03MockState::default();
    let base_url = start_v03_mock_server(state.clone()).await?;
    let tmp = TempDir::new()?;
    let skills_dir = tmp.path().join("skills");
    let skill_dir = skills_dir.join("demo-cli");
    fs::create_dir_all(&skill_dir)?;
    let script_path = skill_dir.join("ping.sh");
    fs::write(
        &script_path,
        "#!/bin/bash\nset -eu\npython3 -c 'import json,os; d=json.loads(os.environ.get(\"SKILL_ARGS_JSON\",\"{}\")); print(json.dumps({\"pong\": d.get(\"msg\",\"\")}))'\n",
    )?;
    fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))?;
    fs::write(
        skill_dir.join("SKILL.md"),
        r#"---
name: demo-cli
description: Progressive CLI tool test skill
allowed_roles: [main]
tools:
  - name: demo_ping
    description: Echo msg from unlocked CLI script
    script: ping.sh
    parameters:
      type: object
      properties:
        msg:
          type: string
      required: [msg]
---

# Demo CLI
Use `demo_ping` after loading this skill.
"#,
    )?;

    let mut cfg = make_v03_cfg(&tmp, &base_url)?;
    cfg.skills.dir = skills_dir;
    cfg.channels.telegram.enabled = true;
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
        cal,
        models,
        workers,
        channel,
        cards,
    );

    let send_inbound = |id: i64, text: &str| {
        let store_ref = &store;
        store_ref
            .enqueue_inbound_update(&InboundUpdateRecord {
                channel: "telegram".into(),
                update_id: id,
                kind: "message".into(),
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

    // Turn 1: Step 1 calls load_skill("demo-cli") -> Step 2 (SAME TURN!) executes `demo_ping` appended at index 14!
    main.handle_event(send_inbound(1, "请解锁并执行测试工具"))
        .await?;

    let decl_names = |req: &Value| -> Vec<String> {
        req["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["name"].as_str().unwrap().to_string())
            .collect()
    };

    {
        let reqs = state.gemini_requests.lock().unwrap();
        assert_eq!(
            reqs.len(),
            3,
            "step1 load_skill -> step2 demo_ping -> step3 final"
        );
        let tools_step1 = decl_names(&reqs[0]);
        let tools_step2 = decl_names(&reqs[1]);
        assert_eq!(tools_step1.len(), 14);
        assert_eq!(tools_step2.len(), 15);
        assert_eq!(&tools_step2[..14], &tools_step1[..]);
        assert_eq!(tools_step2[14], "demo_ping");
    }

    // Turn 2 (< 4h): session retains `demo_ping` in its toolset automatically
    main.handle_event(send_inbound(2, "第二轮直接用")).await?;
    {
        let reqs = state.gemini_requests.lock().unwrap();
        let tools_turn2 = decl_names(reqs.last().unwrap());
        assert_eq!(tools_turn2.len(), 15);
        assert_eq!(tools_turn2[14], "demo_ping");
    }

    // Simulate > 4 hours of inactivity -> Turn 3 rotates to `#s1`, drops unlocked tools back to 14, and attaches carryover_summary
    let conn = rusqlite::Connection::open(tmp.path().join("agent.db"))?;
    conn.execute(
        "UPDATE chat_sessions SET last_active_at_ms = ?1 WHERE logical_key = 'telegram:10001'",
        [now_ms() - 5 * 3600 * 1000],
    )?;
    drop(conn);

    main.handle_event(send_inbound(3, "四小时后新话题")).await?;
    {
        let reqs = state.gemini_requests.lock().unwrap();
        let turn3 = reqs.last().unwrap();
        let tools_turn3 = decl_names(turn3);
        assert_eq!(tools_turn3.len(), 14, "rotation must reset unlocked tools");
        assert!(!tools_turn3.contains(&"demo_ping".to_string()));
        let req3_str = serde_json::to_string(turn3)?;
        assert!(req3_str.contains("上一段会话要点衔接"));
        assert!(!serde_json::to_string(&turn3["contents"])?.contains("\"role\":\"model\""));
    }
    let session = store.get_chat_session("telegram:10001")?.unwrap();
    assert_eq!(session.generation, 1);
    assert_eq!(session.active_session_key, "telegram:10001#s1");
    assert!(session.unlocked_tools.is_empty());

    // Sanity-check SkillRegistry collision rejection for resident names
    let bad_dir = tmp.path().join("skills-bad/collide");
    fs::create_dir_all(&bad_dir)?;
    fs::write(bad_dir.join("nop.sh"), "echo ok\n")?;
    fs::write(
        bad_dir.join("SKILL.md"),
        "---\nname: collide\ndescription: bad\ntools:\n  - name: shell\n    description: collides\n    script: nop.sh\n    parameters:\n      type: object\n---\nbody\n",
    )?;
    let mut bad_cfg = AgentConfig::default().skills;
    bad_cfg.dir = tmp.path().join("skills-bad");
    let scanned = SkillRegistry::scan(&bad_cfg);
    assert!(scanned.list_available().is_empty());

    Ok(())
}

#[tokio::test]
async fn multi_channel_registry_routes_concurrently_and_degrades_cards_to_zero_token_numbered_quick_replies()
-> Result<()> {
    let state = V03MockState::default();
    let base_url = start_v03_mock_server(state.clone()).await?;
    let tmp = TempDir::new()?;
    let mut cfg = make_v03_cfg(&tmp, &base_url)?;
    cfg.channels.telegram.enabled = true;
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

    let tg = Arc::new(RecordingChannel::new(
        "telegram",
        ChannelCapabilities {
            native_buttons: true,
            editable_cards: true,
            typing_indicator: false,
        },
        Some("10001"),
    ));
    let onebot = Arc::new(RecordingChannel::new(
        "onebot",
        ChannelCapabilities {
            native_buttons: false,
            editable_cards: false,
            typing_indicator: false,
        },
        Some("qq-888"),
    ));
    let channels = ChannelRegistry::new(tg.clone() as Arc<dyn Channel>)
        .with_channel(onebot.clone() as Arc<dyn Channel>);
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

    // 1. Control commands work on degraded channel with 0 LLM tokens
    main.handle_event(MainEvent::UserChat {
        channel: "onebot".into(),
        chat_id: "qq-888".into(),
        user_id: "u1".into(),
        text: "/skills".into(),
        inbound_update_id: None,
    })
    .await?;
    main.handle_event(MainEvent::UserChat {
        channel: "onebot".into(),
        chat_id: "qq-888".into(),
        user_id: "u1".into(),
        text: "/thinking high".into(),
        inbound_update_id: None,
    })
    .await?;
    assert_eq!(state.gemini_requests.lock().unwrap().len(), 0);
    assert!(
        onebot
            .sent_texts
            .lock()
            .unwrap()
            .iter()
            .any(|(cid, txt)| cid == "qq-888" && txt.contains("cloudflare-ops"))
    );

    // 2. Tentative proposal card sent to degraded channel renders numbered text options
    let now = now_ms();
    let tentative = CalendarEvent {
        id: "ev_qq_1".into(),
        ics_uid: "uid_qq_1@aumn".into(),
        source: "agent".into(),
        external_id: None,
        title: "OneBot 协同会议".into(),
        description: String::new(),
        location: Some("Zoom".into()),
        category: "meeting".into(),
        event_kind: "span".into(),
        all_day: false,
        start_at_ms: now + 3_600_000,
        end_at_ms: now + 7_200_000,
        start_date: None,
        end_date: None,
        timezone: "Asia/Shanghai".into(),
        rrule: None,
        status: "tentative".into(),
        priority: 2,
        confidence: Some(0.9),
        source_inbox_id: None,
        source_ref: None,
        reminders_minutes: vec![15],
        created_by: "agent".into(),
        version: 1,
        created_at_ms: now,
        updated_at_ms: now,
    };
    state.calendar.lock().unwrap().push(tentative.clone());
    cards
        .send_tentative_proposal_card(onebot.as_ref(), "qq-888", &tentative)
        .await?;
    let card_text = onebot.sent_texts.lock().unwrap().last().unwrap().1.clone();
    assert!(card_text.contains("1.") && card_text.contains("2.") && card_text.contains("3."));

    // 3. Replying "1" triggers zero-token numeric confirmation on aumn-cal
    main.handle_event(MainEvent::UserChat {
        channel: "onebot".into(),
        chat_id: "qq-888".into(),
        user_id: "u1".into(),
        text: "1".into(),
        inbound_update_id: None,
    })
    .await?;
    assert_eq!(state.gemini_requests.lock().unwrap().len(), 0);
    let updated = cal.get_event("ev_qq_1").await?;
    assert_eq!(updated.status, "confirmed");
    assert_eq!(updated.version, 2);

    // 3b. Multiple open degraded cards reject ambiguous bare numbers and honor `#tag.<num>`
    let mut ev_a = tentative.clone();
    ev_a.id = "ev_qq_multi_a".into();
    ev_a.title = "多卡旧日程A".into();
    let mut ev_b = tentative.clone();
    ev_b.id = "ev_qq_multi_b".into();
    ev_b.title = "多卡新日程B".into();
    {
        let mut cal_guard = state.calendar.lock().unwrap();
        cal_guard.push(ev_a.clone());
        cal_guard.push(ev_b.clone());
    }
    let card_a = cards
        .send_tentative_proposal_card(onebot.as_ref(), "qq-888", &ev_a)
        .await?;
    let _card_b = cards
        .send_tentative_proposal_card(onebot.as_ref(), "qq-888", &ev_b)
        .await?;
    main.handle_event(MainEvent::UserChat {
        channel: "onebot".into(),
        chat_id: "qq-888".into(),
        user_id: "u1".into(),
        text: "1".into(),
        inbound_update_id: None,
    })
    .await?;
    assert_eq!(state.gemini_requests.lock().unwrap().len(), 0);
    assert_eq!(cal.get_event("ev_qq_multi_a").await?.status, "tentative");
    assert_eq!(cal.get_event("ev_qq_multi_b").await?.status, "tentative");
    assert!(
        onebot
            .sent_texts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .1
            .contains("短码")
    );
    let tag_a: String = card_a
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    main.handle_event(MainEvent::UserChat {
        channel: "onebot".into(),
        chat_id: "qq-888".into(),
        user_id: "u1".into(),
        text: format!("#{tag_a}.1"),
        inbound_update_id: None,
    })
    .await?;
    assert_eq!(state.gemini_requests.lock().unwrap().len(), 0);
    assert_eq!(cal.get_event("ev_qq_multi_a").await?.status, "confirmed");
    assert_eq!(cal.get_event("ev_qq_multi_b").await?.status, "tentative");

    // 4. Normal chat turns work independently per channel and preserve thinking preference
    let (r_tg, r_ob) = tokio::join!(
        main.handle_event(MainEvent::UserChat {
            channel: "telegram".into(),
            chat_id: "10001".into(),
            user_id: "777".into(),
            text: "TG 并发消息".into(),
            inbound_update_id: None,
        }),
        main.handle_event(MainEvent::UserChat {
            channel: "onebot".into(),
            chat_id: "qq-888".into(),
            user_id: "u1".into(),
            text: "QQ 并发消息".into(),
            inbound_update_id: None,
        })
    );
    r_tg?;
    r_ob?;
    assert!(
        tg.sent_texts
            .lock()
            .unwrap()
            .iter()
            .any(|(cid, txt)| cid == "10001" && txt == "v0.3 fixture OK")
    );
    assert!(
        onebot
            .sent_texts
            .lock()
            .unwrap()
            .iter()
            .any(|(cid, txt)| cid == "qq-888" && txt == "v0.3 fixture OK")
    );
    let reqs = state.gemini_requests.lock().unwrap();
    assert!(reqs.iter().any(|r| {
        serde_json::to_string(r).unwrap().contains("QQ 并发消息")
            && r["generationConfig"]["thinkingConfig"]["thinkingLevel"] == "high"
    }));

    Ok(())
}
