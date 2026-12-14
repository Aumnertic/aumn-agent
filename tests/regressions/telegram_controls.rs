use super::*;
use aumn_agent::channels::telegram::confirm_pairing;
use aumn_agent::mailbox::{PatrolEscalationPayload, SubagentOutcome, UrgentAlertItem};
use aumn_agent::store::SubagentTaskRecord;
use axum::extract::OriginalUri;
use rusqlite::OptionalExtension;
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;

type CalendarRequestLog = Arc<Mutex<Vec<(String, HashMap<String, String>)>>>;

#[derive(Clone, Default)]
struct TelegramMock {
    updates: Arc<Mutex<Vec<Value>>>,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    model_requests: Arc<Mutex<Vec<Value>>>,
    models_called: Arc<Mutex<Vec<String>>>,
    failing_model: Arc<Mutex<Option<String>>>,
    calendar_requests: CalendarRequestLog,
    calendar_responses: Arc<Mutex<HashMap<String, (StatusCode, Value)>>>,
    release_model: Arc<Notify>,
    fail_pair_delivery: Arc<AtomicBool>,
    fail_new_delivery: Arc<AtomicBool>,
}

impl TelegramMock {
    async fn start(&self) -> Result<String> {
        let app = Router::new()
            .route("/botfake_token/{method}", post(bot_api))
            .route("/v1beta/models/{model}", post(model_api))
            .route("/v1/events", get(calendar_api))
            .route("/v1/todos", get(calendar_api))
            .with_state(self.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Ok(base)
    }

    fn message(&self, id: i64, chat: i64, user: i64, kind: &str, text: &str) {
        self.update(id, chat, kind, json!({"from": {"id": user}, "text": text}));
    }

    fn update(&self, id: i64, chat: i64, kind: &str, mut message: Value) {
        message["message_id"] = json!(id);
        message["chat"] = json!({"id": chat, "type": kind});
        self.updates.lock().unwrap().push(json!({
            "update_id": id,
            "message": message,
        }));
    }

    fn calls(&self, method: &str) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, body)| body.clone())
            .collect()
    }

    fn replied(&self, chat_id: &str, text: &str) -> bool {
        self.calls("sendMessage")
            .iter()
            .any(|body| body["chat_id"] == chat_id && body["text"].as_str().unwrap().contains(text))
    }
}

async fn bot_api(
    State(mock): State<TelegramMock>,
    AxumPath(method): AxumPath<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    if method == "getUpdates" {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let offset = body["offset"].as_i64().unwrap();
        let updates = mock
            .updates
            .lock()
            .unwrap()
            .iter()
            .filter(|update| update["update_id"].as_i64().unwrap() >= offset)
            .cloned()
            .collect::<Vec<_>>();
        return Json(json!({"ok": true, "result": updates})).into_response();
    }
    let result = match method.as_str() {
        "sendMessage" => json!({"message_id": 1}),
        "getMe" => json!({"username": "aumn_test_bot"}),
        _ => json!(true),
    };
    let pair_message = method == "sendMessage"
        && body["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("配对码 "));
    let new_message = method == "sendMessage"
        && body["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("已归档当前会话"));
    mock.requests.lock().unwrap().push((method, body));
    if (pair_message && mock.fail_pair_delivery.swap(false, Ordering::SeqCst))
        || (new_message && mock.fail_new_delivery.swap(false, Ordering::SeqCst))
    {
        return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"ok": false}))).into_response();
    }
    Json(json!({"ok": true, "result": result})).into_response()
}

async fn model_api(
    State(mock): State<TelegramMock>,
    AxumPath(model): AxumPath<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let input = body["contents"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .to_string();
    mock.model_requests.lock().unwrap().push(body);
    mock.models_called.lock().unwrap().push(model.clone());
    if model.starts_with("standalone-test") && input.contains("proposed_action") {
        let text = json!({"allow":true,"reason":"test"}).to_string();
        return Json(json!({"candidates":[{"content":{"role":"model","parts":[{"text":text}]},"finishReason":"STOP"}]})).into_response();
    }
    if input.contains("fail-compaction-batch")
        || mock
            .failing_model
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|name| model.starts_with(name))
    {
        return (StatusCode::SERVICE_UNAVAILABLE, "fixture model failure").into_response();
    }
    if input.contains("model-wait") {
        mock.release_model.notified().await;
    }
    Json(
        json!({"candidates":[{"content":{"role":"model","parts":[{"text":"模型回复"}]},"finishReason":"STOP"}]}),
    ).into_response()
}

async fn calendar_api(
    State(mock): State<TelegramMock>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let path = uri.path().to_owned();
    mock.calendar_requests
        .lock()
        .unwrap()
        .push((path.clone(), params));
    let (status, response) = mock
        .calendar_responses
        .lock()
        .unwrap()
        .get(&path)
        .cloned()
        .unwrap_or_else(|| (StatusCode::OK, json!({"events":[], "todos":[]})));
    (status, Json(response))
}

async fn wait_until(mut ready: impl FnMut() -> bool, seconds: u64) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(seconds), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}

struct SlashFixture {
    mock: TelegramMock,
    cfg: AgentConfig,
    store: Store,
    _tmp: TempDir,
}

impl SlashFixture {
    async fn new() -> Result<Self> {
        let mock = TelegramMock::default();
        let base = mock.start().await?;
        let tmp = TempDir::new()?;
        let mut cfg = make_cfg(&tmp, &base)?;
        cfg.cal.uds_path = None;
        cfg.channels.telegram = TelegramConfig {
            bot_token: Some("fake_token".into()),
            api_base_url: base,
            allowed_user_ids: vec![777],
            default_chat_id: "10001".into(),
            ..TelegramConfig::default()
        };
        let store = Store::open(&cfg.db_path)?;
        Ok(Self {
            mock,
            cfg,
            store,
            _tmp: tmp,
        })
    }

    fn run(&self) -> Result<SlashRuntime> {
        let tg = Arc::new(TelegramChannel::new(
            self.cfg.channels.telegram.clone(),
            self.store.clone(),
        ));
        let router = Arc::new(CardRouter::new(
            self.store.clone(),
            CalClient::new(&self.cfg.cal)?,
            &self.cfg.timezone,
        ));
        let (tx, rx) = MainMailbox::channel(16);
        let main = Arc::new(build_main(&self.cfg, self.store.clone(), tg.clone(), &tx));
        let shutdown = CancellationToken::new();
        let poller = tokio::spawn(tg.run_inbound_loop(tx.clone(), router, shutdown.clone()));
        let agent = {
            let main = main.clone();
            let stop = shutdown.clone();
            tokio::spawn(async move { main.run_serial_loop(rx, stop).await })
        };
        Ok(SlashRuntime {
            main,
            tx,
            poller,
            agent,
            _stop: shutdown.drop_guard(),
        })
    }

    fn send(&self, id: i64, chat: i64, text: &str) {
        self.mock.message(id, chat, 777, "private", text);
    }

    async fn reply(&self, id: i64) -> Result<String> {
        let outbox = format!("outbox_reply_telegram_{id}");
        wait_until(|| self.store.is_outbox_sent(&outbox).unwrap(), 5)
            .await
            .with_context(|| format!("waiting for update {id}"))?;
        self.outbox_text(id)?.context("command reply missing")
    }

    fn outbox_text(&self, id: i64) -> Result<Option<String>> {
        let db = rusqlite::Connection::open(&self.cfg.db_path)?;
        Ok(db.query_row(
            "SELECT json_extract(payload_json, '$.text') FROM outbound_deliveries WHERE delivery_id=?1",
            [format!("outbox_reply_telegram_{id}")],
            |row| row.get(0),
        ).optional()?)
    }
}

struct SlashRuntime {
    main: Arc<MainAgent>,
    tx: MailboxSender,
    poller: tokio::task::JoinHandle<Result<()>>,
    agent: tokio::task::JoinHandle<Result<()>>,
    _stop: tokio_util::sync::DropGuard,
}

impl SlashRuntime {
    async fn stop(self) -> Result<()> {
        drop(self._stop);
        self.poller.await??;
        self.agent.await??;
        Ok(())
    }
}

#[tokio::test]
async fn slash_commands_serialize_chat_changes_and_reject_unproved_updates_across_replay()
-> Result<()> {
    let mut fixture = SlashFixture::new().await?;
    fixture
        .store
        .append_chat_message("telegram:10001", "user", "archived-only", None, None)?;
    fixture.store.append_chat_message(
        "telegram:20002",
        "user",
        "different-chat-only",
        None,
        None,
    )?;
    // A database from before the private provenance column could contain this update.
    fixture
        .store
        .enqueue_inbound_update(&inbound(1, "message", "/clear@aumn_test_bot"))?;
    fixture.mock.fail_new_delivery.store(true, Ordering::SeqCst);
    let runtime = fixture.run()?;
    fixture.send(2, 10001, "/new extra");
    fixture.mock.message(3, -100, 777, "supergroup", "/clear");
    fixture.mock.message(4, 10001, 999, "private", "/clear");
    fixture.send(5, 10001, "/clear@other_bot");
    fixture.mock.update(
        6,
        10001,
        "private",
        json!({"from":{"id":777,"is_bot":true},"text":"/clear"}),
    );
    fixture.mock.update(
        7,
        10001,
        "private",
        json!({"from":{"id":777},"text":"/clear","forward_origin":{}}),
    );
    fixture.mock.update(
        8,
        -100,
        "group",
        json!({"from":{"id":777},"caption":"/clear","photo":[{"file_id":"fixture-photo"}]}),
    );
    fixture.send(9, 10001, "/new@Aumn_Test_Bot");
    fixture.send(10, 10001, "input-after-new");
    fixture.send(11, 10001, "/clear");
    fixture.send(12, 10001, "input-after-clear");
    fixture.send(13, 20002, "separate-chat-input");

    assert_eq!(fixture.reply(2).await?, "用法 /new");
    assert!(fixture.reply(11).await?.contains("不可撤销"));
    fixture.reply(12).await?;
    fixture.reply(13).await?;
    assert!(fixture.store.is_outbox_pending("outbox_reply_telegram_9")?);
    for id in [1, 3, 4, 5, 6, 7, 8] {
        assert!(fixture.outbox_text(id)?.is_none());
        assert!(!fixture.store.is_inbound_update_pending("telegram", id)?);
    }
    let prompts = fixture
        .mock
        .model_requests
        .lock()
        .unwrap()
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>();
    assert_eq!(prompts.len(), 3);
    let after_new = prompts
        .iter()
        .find(|text| text.contains("input-after-new"))
        .unwrap();
    assert!(!after_new.contains("archived-only"));
    let after_clear = prompts
        .iter()
        .find(|text| text.contains("input-after-clear"))
        .unwrap();
    assert!(!after_clear.contains("input-after-new") && !after_clear.contains("archived-only"));
    let other = prompts
        .iter()
        .find(|text| text.contains("separate-chat-input"))
        .unwrap();
    assert!(other.contains("different-chat-only"));
    assert_eq!(
        fixture.store.current_active_session_key("telegram:10001")?,
        "telegram:10001#s2"
    );
    assert_eq!(
        fixture.store.current_active_session_key("telegram:20002")?,
        "telegram:20002"
    );

    runtime.stop().await?;
    fixture.store = Store::open(&fixture.cfg.db_path)?;
    fixture.store.set_kv("telegram.update_offset", "0")?;
    let runtime = fixture.run()?;
    assert_eq!(runtime.main.recover_pending_outbox(&runtime.tx).await?, 1);
    fixture.send(14, 10001, "/status");
    assert!(fixture.reply(14).await?.contains("会话 #2"));
    fixture.reply(9).await?;
    let messages = fixture.mock.calls("sendMessage");
    assert_eq!(
        messages
            .iter()
            .filter(|body| body["text"].as_str().unwrap().starts_with("已归档当前会话"))
            .count(),
        2
    );
    assert_eq!(
        messages
            .iter()
            .filter(|body| body["text"]
                .as_str()
                .unwrap()
                .starts_with("已清除当前上下文"))
            .count(),
        1
    );
    assert_eq!(fixture.mock.model_requests.lock().unwrap().len(), 3);
    runtime.stop().await?;
    Ok(())
}

#[tokio::test]
async fn slash_compact_stages_all_summary_batches_before_replacing_history() -> Result<()> {
    let fixture = SlashFixture::new().await?;
    for n in 0..6 {
        let role = if n % 2 == 0 { "user" } else { "assistant" };
        fixture.store.append_chat_message(
            "telegram:10001",
            role,
            &format!("original-{n}"),
            None,
            None,
        )?;
    }
    let runtime = fixture.run()?;
    fixture.send(1, 10001, "/compact extra");
    assert_eq!(fixture.reply(1).await?, "用法 /compact");
    assert!(fixture.mock.model_requests.lock().unwrap().is_empty());
    fixture.send(2, 10001, "/compact");
    assert!(fixture.reply(2).await?.contains("已压缩"));
    let raw_db = rusqlite::Connection::open(&fixture.cfg.db_path)?;
    let summary = || {
        raw_db.query_row("SELECT through_rowid, summary FROM chat_history_compactions WHERE session_key='telegram:10001'", [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
    };
    let previous = summary()?;
    assert!(previous.1.contains("模型回复"));
    assert_eq!(fixture.store.raw_session_roles("telegram:10001")?.len(), 6);
    let requests = fixture.mock.model_requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].to_string().contains("待压缩的旧消息"));
    assert!(requests[0].get("tools").is_none());

    for n in 0..28 {
        let marker = if n == 7 {
            "fail-compaction-batch"
        } else {
            "future"
        };
        fixture.store.append_chat_message(
            "telegram:10001",
            "user",
            &format!("{marker} {}", "甲".repeat(900)),
            None,
            None,
        )?;
    }
    fixture.send(3, 10001, "/compact");
    assert!(fixture.reply(3).await?.contains("已保留原上下文"));
    assert_eq!(summary()?, previous);
    assert_eq!(fixture.store.raw_session_roles("telegram:10001")?.len(), 34);
    let requests = fixture.mock.model_requests.lock().unwrap().clone();
    assert!(requests.len() >= 3);
    assert!(!requests[1].to_string().contains("fail-compaction-batch"));
    assert!(requests[2].to_string().contains("fail-compaction-batch"));
    runtime.stop().await?;
    Ok(())
}

#[tokio::test]
async fn slash_model_uses_alias_provider_and_custom_base_path_then_restores_default() -> Result<()>
{
    let mut fixture = SlashFixture::new().await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/gateway/v1", listener.local_addr()?);
    let app = Router::new().route(
        "/gateway/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            Json(json!({
                "id": "chatcmpl-local", "object": "chat.completion",
                "choices": [{"index": 0, "finish_reason": "stop",
                    "message": {"role": "assistant", "content": body["model"]}}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
            }))
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    fixture.cfg.models.aliases.insert(
        "local".into(),
        aumn_agent::config::ModelRouteConfig {
            provider: "openai".into(),
            api_base_url: url,
            api_key: Some("fixture-local".into()),
            model: "gateway-model".into(),
            ..Default::default()
        },
    );
    let runtime = fixture.run()?;
    fixture.send(1, 10001, "/model local");
    assert!(fixture.reply(1).await?.contains("首选 local"));
    fixture.send(2, 10001, "use local");
    assert_eq!(fixture.reply(2).await?, "gateway-model");
    assert!(fixture.mock.models_called.lock().unwrap().is_empty());
    fixture.send(3, 10001, "/model default");
    fixture.reply(3).await?;
    fixture.send(4, 10001, "use default");
    assert_eq!(fixture.reply(4).await?, "模型回复");
    assert_eq!(fixture.mock.models_called.lock().unwrap().len(), 1);
    runtime.stop().await
}

#[tokio::test]
async fn slash_model_routes_one_chat_without_affecting_default_failover_state() -> Result<()> {
    let mut fixture = SlashFixture::new().await?;
    let mut primary_alias = fixture.cfg.models.main.clone();
    primary_alias.model = "gemini-3.8-pro".into();
    let mut fallback = fixture.cfg.models.main.clone();
    fallback.model = "gemini-3.8-flash-lite".into();
    fixture
        .cfg
        .models
        .aliases
        .insert("careful".into(), primary_alias);
    fixture.cfg.models.main_fallback = Some(fallback);
    let runtime = fixture.run()?;
    fixture.send(1, 10001, "/model");
    let initial = fixture.reply(1).await?;
    assert!(initial.contains("可用别名 careful") && initial.contains("暂无实际路由记录"));
    fixture.send(2, 10001, "/model careful");
    assert!(fixture.reply(2).await?.contains("首选 careful"));
    fixture.send(3, 10001, "/model unknown");
    assert!(fixture.reply(3).await?.contains("没有这个模型别名"));
    assert!(fixture.mock.models_called.lock().unwrap().is_empty());

    fixture.send(4, 10001, "first override");
    fixture.reply(4).await?;
    fixture.send(5, 10001, "/status");
    assert!(
        fixture
            .reply(5)
            .await?
            .contains("最近实际路由 gemini / gemini-3.8-pro（首选）")
    );
    *fixture.mock.failing_model.lock().unwrap() = Some("gemini-3.8-pro".into());
    fixture.send(6, 10001, "override with unavailable primary");
    fixture.reply(6).await?;
    fixture.send(7, 10001, "/status");
    let status = fixture.reply(7).await?;
    assert!(status.contains("配置主模型 gemini / gemini-3.8-flash\n"));
    assert!(status.contains("本聊天首选 careful"));
    assert!(status.contains("最近实际路由 gemini / gemini-3.8-flash-lite（备用）"));
    assert!(status.contains("会话共 4 条"));

    fixture.send(8, 20002, "different chat with its own primary");
    fixture.reply(8).await?;
    fixture.send(9, 10001, "/model default");
    assert!(fixture.reply(9).await?.contains("后续回合将使用默认主模型"));
    fixture.send(10, 10001, "default restored");
    fixture.reply(10).await?;
    let called = fixture
        .mock
        .models_called
        .lock()
        .unwrap()
        .iter()
        .map(|model| model.split(':').next().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        called,
        [
            "gemini-3.8-pro",
            "gemini-3.8-pro",
            "gemini-3.8-flash-lite",
            "gemini-3.8-flash",
            "gemini-3.8-flash"
        ]
    );
    runtime.stop().await?;
    Ok(())
}

#[tokio::test]
async fn slash_dnd_isolates_chats_and_preserves_urgent_and_command_notifications() -> Result<()> {
    let fixture = SlashFixture::new().await?;
    let runtime = fixture.run()?;
    fixture.send(1, 10001, "/mute on 2h");
    assert!(fixture.reply(1).await?.contains("主动通知静音至"));
    let until = fixture.store.get_kv("telegram.dnd_until:10001")?;
    fixture.send(2, 10001, "/dnd 0m");
    assert!(fixture.reply(2).await?.contains("用法 /dnd"));
    assert_eq!(fixture.store.get_kv("telegram.dnd_until:10001")?, until);
    fixture.send(3, 10001, "/dnd status");
    fixture.reply(3).await?;
    assert_eq!(fixture.mock.calls("sendMessage").len(), 3);
    assert!(
        fixture
            .mock
            .calls("sendMessage")
            .iter()
            .all(|msg| msg.get("disable_notification").is_none())
    );
    let completed = |chat: &str| MainEvent::SubagentCompleted {
        delivery_id: None,
        task_id: "fixture-task".into(),
        role: "assistant_worker".into(),
        title: "Routine result".into(),
        origin_chat_id: Some(format!("telegram:{chat}")),
        outcome: SubagentOutcome::Completed {
            summary: "Background result".into(),
            created_proposals: Vec::new(),
        },
    };
    runtime.main.handle_event(completed("10001")).await?;
    assert_eq!(
        fixture.mock.calls("sendMessage").last().unwrap()["disable_notification"],
        true
    );
    runtime.main.handle_event(completed("20002")).await?;
    assert!(
        fixture
            .mock
            .calls("sendMessage")
            .last()
            .unwrap()
            .get("disable_notification")
            .is_none()
    );

    let mut proposal = calendar_event("pending-during-dnd", None);
    proposal.status = "tentative".into();
    runtime
        .main
        .handle_event(MainEvent::PatrolEscalation {
            delivery_id: None,
            run_id: "fixture-run".into(),
            trigger_kind: "break_glass".into(),
            payload: PatrolEscalationPayload {
                summary_for_main: "Urgent finding".into(),
                urgent_alerts: vec![UrgentAlertItem {
                    inbox_event_id: 42,
                    conversation_title: None,
                    sender_name: None,
                    reason: "Urgent fixture".into(),
                }],
                created_tentative_events: vec![proposal],
                conflicts_or_updates: Vec::new(),
            },
        })
        .await?;
    let messages = fixture.mock.calls("sendMessage");
    assert_eq!(messages.len(), 7);
    assert!(messages[5].get("disable_notification").is_none());
    assert_eq!(messages[6]["disable_notification"], true);
    assert!(messages[6].get("reply_markup").is_some());

    fixture.send(4, 10001, "/mute off");
    assert_eq!(fixture.reply(4).await?, "免打扰已关闭。");
    runtime.main.handle_event(completed("10001")).await?;
    assert!(
        fixture
            .mock
            .calls("sendMessage")
            .last()
            .unwrap()
            .get("disable_notification")
            .is_none()
    );
    fixture.send(5, 10001, "/dnd 1s");
    fixture.reply(5).await?;
    let expiry: i64 = fixture
        .store
        .get_kv("telegram.dnd_until:10001")?
        .unwrap()
        .parse()?;
    wait_until(|| now_ms() >= expiry, 3).await?;
    fixture.send(6, 10001, "/dnd");
    assert_eq!(fixture.reply(6).await?, "免打扰已关闭。");
    runtime.main.handle_event(completed("10001")).await?;
    assert!(
        fixture
            .mock
            .calls("sendMessage")
            .last()
            .unwrap()
            .get("disable_notification")
            .is_none()
    );
    runtime.stop().await?;
    Ok(())
}

#[tokio::test]
async fn slash_reads_use_local_day_and_surface_service_failures_without_a_model() -> Result<()> {
    let mut fixture = SlashFixture::new().await?;
    fixture.cfg.timezone = "America/Los_Angeles".into();
    let tz = jiff::tz::TimeZone::get(&fixture.cfg.timezone)?;
    let day = jiff::Timestamp::now().to_zoned(tz.clone()).date();
    let start = day
        .at(0, 0, 0, 0)
        .to_zoned(tz.clone())?
        .timestamp()
        .as_millisecond();
    let tomorrow = day
        .tomorrow()?
        .at(0, 0, 0, 0)
        .to_zoned(tz)?
        .timestamp()
        .as_millisecond();
    let mut meeting = calendar_event("today-meeting", Some("Room 4"));
    meeting.start_at_ms = start + 9 * 3_600_000;
    meeting.end_at_ms = meeting.start_at_ms + 3_600_000;
    fixture.mock.calendar_responses.lock().unwrap().extend([
        ("/v1/events".into(), (StatusCode::OK, json!({"events": [meeting]}))),
        ("/v1/todos".into(), (StatusCode::OK, json!({"todos": [
            {"id":"todo-1","title":"Book a room","status":"todo","due_at_ms":meeting.start_at_ms},
            {"id":"todo-2","title":"Already done","status":"done"},
        ]}))),
    ]);
    for (id, status, chat, backend) in [
        ("running-task", "running", "10001", Some("agy")),
        ("finished-task", "completed", "10001", None),
        ("other-task", "running", "20002", Some("codex")),
    ] {
        fixture.store.insert_subagent_task(&SubagentTaskRecord {
            backend: backend.map(String::from),
            task_id: id.into(),
            role: if backend.is_some() {
                "acp_coder"
            } else {
                "assistant_worker"
            }
            .into(),
            title: format!("Title {id}"),
            spec_prompt: "fixture".into(),
            status: status.into(),
            origin_chat_id: Some(format!("telegram:{chat}")),
            result_json: None,
            error_msg: None,
            started_at_ms: start,
            finished_at_ms: (status != "running").then_some(start + 10),
        })?;
    }
    let runtime = fixture.run()?;
    fixture.send(1, 10001, "/today extra");
    fixture.send(2, 10001, "/today");
    fixture.send(3, 10001, "/todo");
    fixture.send(4, 10001, "/tasks");
    fixture.send(5, 10001, "/help@Aumn_Test_Bot");
    assert_eq!(fixture.reply(1).await?, "用法 /today");
    let agenda = fixture.reply(2).await?;
    assert!(agenda.contains(&format!("{day}（America/Los_Angeles）")) && agenda.contains("Room 4"));
    let todo = fixture.reply(3).await?;
    assert!(todo.contains("Book a room") && !todo.contains("Already done"));
    let tasks = fixture.reply(4).await?;
    assert!(
        tasks.contains("running-task")
            && tasks.contains("acp_coder/agy")
            && !tasks.contains("acp_coder/codex")
            && tasks.contains("finished-task")
            && !tasks.contains("other-task")
    );
    let help = fixture.reply(5).await?;
    wait_until(|| !fixture.mock.calls("setMyCommands").is_empty(), 3).await?;
    let menus = fixture.mock.calls("setMyCommands");
    assert_eq!(menus[0]["scope"]["type"], "all_private_chats");
    let commands = menus[0]["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 17);
    assert!(help.contains("/tomorrow ") && help.contains("/agenda YYYY-MM-DD "));
    assert_eq!(commands.len(), help.lines().count());
    for cmd in commands {
        let name = cmd["command"].as_str().unwrap();
        let description = cmd["description"].as_str().unwrap();
        assert!(
            help.lines()
                .any(|line| line.starts_with(&format!("/{name} ")) && line.ends_with(description))
        );
    }
    let requests = fixture.mock.calendar_requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].0, "/v1/events");
    assert_eq!(requests[0].1["from_ms"], start.to_string());
    assert_eq!(requests[0].1["to_ms"], tomorrow.to_string());
    assert_eq!(requests[1].0, "/v1/todos");
    assert_eq!(requests[1].1["status"], "todo");

    fixture.mock.calendar_responses.lock().unwrap().extend([
        (
            "/v1/events".into(),
            (StatusCode::OK, json!({"unexpected": []})),
        ),
        (
            "/v1/todos".into(),
            (StatusCode::SERVICE_UNAVAILABLE, json!({"error": "fixture"})),
        ),
    ]);
    fixture.send(6, 10001, "/today");
    fixture.send(7, 10001, "/todo");
    assert!(fixture.reply(6).await?.contains("读取今天的日程失败"));
    assert!(fixture.reply(7).await?.contains("读取待办失败"));
    fixture.send(8, 10001, "/tomorrow");
    fixture.send(9, 10001, "/agenda 2027-01-31");
    assert!(fixture.reply(8).await?.contains("读取明天的日程失败"));
    assert!(fixture.reply(9).await?.contains("读取指定日期的日程失败"));
    assert!(fixture.mock.model_requests.lock().unwrap().is_empty());
    runtime.stop().await?;
    Ok(())
}

#[tokio::test]
async fn slash_agenda_uses_private_local_days_without_a_model() -> Result<()> {
    let mut fixture = SlashFixture::new().await?;
    fixture.cfg.timezone = "America/Los_Angeles".into();
    let tz = jiff::tz::TimeZone::get(&fixture.cfg.timezone)?;
    let runtime = fixture.run()?;
    fixture
        .mock
        .message(1, -100, 777, "supergroup", "/tomorrow");
    fixture
        .mock
        .message(2, 10001, 999, "private", "/agenda 2026-03-08");
    let before = jiff::Timestamp::now().to_zoned(tz.clone()).date();
    fixture.send(3, 10001, "/tomorrow@Aumn_Test_Bot");
    let tomorrow = fixture.reply(3).await?;
    let after = jiff::Timestamp::now().to_zoned(tz.clone()).date();
    let day = [before.tomorrow()?, after.tomorrow()?]
        .into_iter()
        .find(|day| tomorrow == format!("明日日程 {day}（America/Los_Angeles）\n明天没有日程。"))
        .context("unexpected tomorrow agenda")?;
    let midnight = |day: jiff::civil::Date| -> Result<String> {
        let start = day.at(0, 0, 0, 0).to_zoned(tz.clone())?;
        Ok(start.timestamp().as_millisecond().to_string())
    };
    assert!(fixture.outbox_text(1)?.is_none() && fixture.outbox_text(2)?.is_none());

    let ms = |s: &str| -> Result<i64> { Ok(s.parse::<jiff::Timestamp>()?.as_millisecond()) };
    let mut meeting = calendar_event("meeting", Some("Room 4"));
    meeting.start_at_ms = ms("2026-03-08T16:00:00Z")?;
    meeting.end_at_ms = ms("2026-03-08T17:00:00Z")?;
    meeting.status = "tentative".into();
    fixture.mock.calendar_responses.lock().unwrap().insert(
        "/v1/events".into(),
        (StatusCode::OK, json!({"events": [meeting]})),
    );
    fixture.send(4, 10001, "/agenda 2026-03-08");
    let spring = fixture.reply(4).await?;
    assert!(spring.contains("2026-03-08 09:00") && spring.contains("组会（待确认）"));
    assert!(spring.contains("Room 4"));
    fixture.mock.calendar_responses.lock().unwrap().clear();
    fixture.send(5, 10001, "/agenda 2026-11-01");
    assert_eq!(
        fixture.reply(5).await?,
        "日程 2026-11-01（America/Los_Angeles）\n当天没有日程。"
    );

    fixture.send(6, 10001, "/agenda 2026-02-30");
    fixture.send(7, 10001, "/agenda 2026-03-08T12:00:00");
    fixture.send(8, 10001, "/tomorrow extra");
    assert_eq!(fixture.reply(6).await?, "用法 /agenda YYYY-MM-DD");
    assert_eq!(fixture.reply(7).await?, "用法 /agenda YYYY-MM-DD");
    assert_eq!(fixture.reply(8).await?, "用法 /tomorrow");
    let requests = fixture.mock.calendar_requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].1["from_ms"], midnight(day)?);
    assert_eq!(requests[0].1["to_ms"], midnight(day.tomorrow()?)?);
    for (index, from, to) in [
        (1, "2026-03-08T08:00:00Z", "2026-03-09T07:00:00Z"),
        (2, "2026-11-01T07:00:00Z", "2026-11-02T08:00:00Z"),
    ] {
        assert_eq!(requests[index].0, "/v1/events");
        assert_eq!(requests[index].1["status"], "confirmed,tentative");
        assert_eq!(requests[index].1["from_ms"], ms(from)?.to_string());
        assert_eq!(requests[index].1["to_ms"], ms(to)?.to_string());
    }
    assert!(fixture.mock.model_requests.lock().unwrap().is_empty());
    runtime.stop().await?;
    Ok(())
}

#[tokio::test]
async fn slash_agenda_skips_nonexistent_local_dates_and_disabled_calendars() -> Result<()> {
    let mut fixture = SlashFixture::new().await?;
    fixture.cfg.timezone = "Pacific/Apia".into();
    let runtime = fixture.run()?;
    fixture.send(1, 10001, "/agenda 2011-12-30");
    assert!(fixture.reply(1).await?.contains("不存在"));
    runtime.stop().await?;
    fixture.cfg.cal.enabled = false;
    let runtime = fixture.run()?;
    fixture.send(2, 10001, "/agenda 2026-11-01");
    fixture.send(3, 10001, "/tomorrow");
    assert!(fixture.reply(2).await?.contains("未启用 aumn-cal"));
    assert!(fixture.reply(3).await?.contains("未启用 aumn-cal"));
    assert!(fixture.mock.calendar_requests.lock().unwrap().is_empty());
    assert!(fixture.mock.model_requests.lock().unwrap().is_empty());
    runtime.stop().await?;
    Ok(())
}

#[tokio::test]
async fn telegram_commands_take_effect_and_stop_a_busy_chat_without_waiting_for_the_model()
-> Result<()> {
    let mock = TelegramMock::default();
    let base = mock.start().await?;
    let tmp = TempDir::new()?;
    let mut cfg = make_cfg(&tmp, &base)?;
    cfg.channels.telegram = TelegramConfig {
        bot_token: Some("fake_token".into()),
        api_base_url: base,
        allowed_user_ids: vec![777],
        ..TelegramConfig::default()
    };
    let store = Store::open(&cfg.db_path)?;
    let tg = Arc::new(TelegramChannel::new(
        cfg.channels.telegram.clone(),
        store.clone(),
    ));
    let router = Arc::new(CardRouter::new(
        store.clone(),
        CalClient::new(&cfg.cal)?,
        &cfg.timezone,
    ));
    let (tx, rx) = MainMailbox::channel(16);
    let main = build_main(&cfg, store.clone(), tg.clone(), &tx);
    let shutdown = CancellationToken::new();
    let _cleanup = shutdown.clone().drop_guard();
    let poller = tokio::spawn(tg.run_inbound_loop(tx, router, shutdown.clone()));
    let worker_stop = shutdown.clone();
    let main = tokio::spawn(async move { main.run_serial_loop(rx, worker_stop).await });

    mock.message(1, 10001, 777, "private", "/thinking minimal");
    mock.message(2, 10001, 777, "private", "/thinking high");
    mock.message(3, 10001, 777, "private", "/thinking");
    mock.message(4, 10001, 777, "private", "/skills");
    wait_until(|| mock.replied("10001", "spec-compiler"), 3)
        .await
        .context("waiting for /skills")?;
    assert!(mock.replied("10001", "当前模型不支持该档位"));
    assert!(mock.replied("10001", "当前思考强度为 high"));
    assert!(mock.replied("10001", "repo-triage"));
    assert!(mock.model_requests.lock().unwrap().is_empty());
    assert!(store.raw_session_roles("telegram:10001")?.is_empty());
    let menu = mock.calls("setMyCommands");
    for command in ["thinking", "stop", "skills"] {
        assert!(
            menu[0]["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["command"] == command)
        );
    }

    mock.message(5, 10001, 777, "private", "model-wait");
    wait_until(|| mock.model_requests.lock().unwrap().len() == 1, 3)
        .await
        .context("waiting for active model request")?;
    let typing_for_busy_chat = || {
        mock.calls("sendChatAction")
            .iter()
            .filter(|body| body["chat_id"] == "10001" && body["action"] == "typing")
            .count()
    };
    wait_until(|| typing_for_busy_chat() >= 2, 6)
        .await
        .context("waiting for Telegram typing refresh")?;
    let first = mock.model_requests.lock().unwrap()[0].clone();
    assert_eq!(
        first["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "high"
    );

    mock.message(6, 10001, 999, "private", "/stop@Aumn_Test_Bot");
    mock.message(7, 10001, 777, "private", "/stop@different_bot");
    mock.message(8, 20002, 777, "group", "另一个会话");
    wait_until(|| mock.replied("20002", "模型回复"), 3)
        .await
        .context("waiting for independent chat")?;
    assert!(store.is_inbound_update_pending("telegram", 5)?);
    assert_eq!(
        mock.model_requests.lock().unwrap()[1]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "low"
    );

    mock.message(9, 10001, 777, "private", "/stop@Aumn_Test_Bot");
    wait_until(|| mock.replied("10001", "已停止当前回合"), 2)
        .await
        .context("waiting for active turn cancellation")?;
    assert!(!store.is_inbound_update_pending("telegram", 5)?);
    assert!(store.raw_session_roles("telegram:10001")?.is_empty());
    let typing_at_stop = typing_for_busy_chat();
    tokio::time::sleep(Duration::from_millis(4150)).await;
    assert_eq!(typing_for_busy_chat(), typing_at_stop);
    assert!(!mock.replied("10001", "模型回复"));

    mock.message(10, 10001, 777, "private", "/thinking default");
    mock.message(11, 10001, 777, "private", "取消后的新回合");
    wait_until(|| mock.replied("10001", "模型回复"), 3)
        .await
        .context("waiting for next turn after cancellation")?;
    assert_eq!(
        mock.model_requests.lock().unwrap()[2]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "low"
    );
    assert_eq!(
        store.raw_session_roles("telegram:10001")?,
        ["user", "assistant"]
    );
    mock.release_model.notify_waiters();
    shutdown.cancel();
    main.await??;
    poller.await??;
    Ok(())
}

#[tokio::test]
async fn pairing_uses_private_sender_id_and_updates_the_live_allowlist_once() -> Result<()> {
    let mock = TelegramMock::default();
    let base = mock.start().await?;
    let tmp = TempDir::new()?;
    let path = tmp.path().join("agent.toml");
    let db_path = tmp.path().join("agent.db");
    let original = format!(
        "db_path = {db_path:?}\n# keep this comment\n[channels.telegram]\n\
         allowed_user_ids = [777] # approved earlier\ndefault_chat_id = \"existing\"\n\
         [unknown_section]\ncolor = \"blue\"\n"
    );
    fs::write(&path, &original)?;
    let store = Store::open(&db_path)?;
    let cfg = TelegramConfig {
        bot_token: Some("fake_token".into()),
        api_base_url: base,
        ..TelegramConfig::default()
    };
    // A pending v7 record did not preserve chat provenance and cannot issue a code.
    store.enqueue_inbound_update(&InboundUpdateRecord {
        chat_id: "-100".into(),
        user_id: "888".into(),
        ..inbound(0, "message", "/pair")
    })?;
    let tg =
        Arc::new(TelegramChannel::new(cfg.clone(), store.clone()).with_config_path(path.clone()));
    let cal = CalClient::new(&AgentConfig::default().cal)?;
    let router = Arc::new(CardRouter::new(store.clone(), cal, "Asia/Shanghai"));
    let (tx, mut rx) = MainMailbox::channel(16);
    let shutdown = CancellationToken::new();
    let _cleanup = shutdown.clone().drop_guard();
    mock.fail_pair_delivery.store(true, Ordering::SeqCst);
    let poller = tokio::spawn(tg.run_inbound_loop(tx, router, shutdown.clone()));
    mock.message(1, -100, 888, "group", "/pair");
    mock.message(2, 123456, 888, "private", "未配对");
    mock.message(3, 123456, 888, "private", "/pair");
    wait_until(|| mock.calls("sendMessage").len() >= 2, 4)
        .await
        .context("waiting for pairing code delivery retry")?;
    assert!(rx.try_recv().is_err());
    let responses = mock.calls("sendMessage");
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0], responses[1]);
    assert_eq!(responses[1]["chat_id"], "123456");
    let response = &responses[1];
    let code = regex::Regex::new(r"[0-9a-f]{16}")?
        .find(response["text"].as_str().unwrap())
        .unwrap()
        .as_str();
    assert!(confirm_pairing(&store, &cfg, &path, "0000000000000000").is_err());
    fs::write(&path, "[invalid TOML")?;
    assert!(confirm_pairing(&store, &cfg, &path, code).is_err());
    fs::write(&path, original)?;
    let mut pair = tokio::process::Command::new(env!("CARGO_BIN_EXE_aumn-agent"))
        .arg("--config")
        .arg(&path)
        .args(["telegram", "pair"])
        .env("TELEGRAM_BOT_TOKEN", "fake_token")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = pair.stdin.take().unwrap();
    stdin.write_all(format!("{code}\n").as_bytes()).await?;
    drop(stdin);
    let output = pair.wait_with_output().await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("用户 888"));
    assert!(confirm_pairing(&store, &cfg, &path, code).is_err());
    let raw = fs::read_to_string(&path)?;
    assert!(raw.contains("[777, 888] # approved earlier"));
    assert!(raw.contains("# keep this comment") && raw.contains("color = \"blue\""));
    assert!(!raw.contains(code));
    mock.message(4, 123456, 888, "private", "配对成功后的第一条消息");
    let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await?
        .unwrap();
    assert!(
        matches!(event, MainEvent::UserChat { user_id, inbound_update_id: Some(4), .. }
        if user_id == "888")
    );
    shutdown.cancel();
    poller.await??;
    Ok(())
}

#[tokio::test]
async fn stop_recovers_an_applied_calendar_write_after_restart_without_replaying_it() -> Result<()>
{
    stop_during_calendar_write(true).await
}

#[tokio::test]
async fn stop_waits_for_the_undo_card_receipt_without_sending_a_duplicate() -> Result<()> {
    stop_during_calendar_write(false).await
}

async fn stop_during_calendar_write(hold_hub: bool) -> Result<()> {
    let state = RegressionMockState::default();
    let base = start_regression_server(state.clone()).await?;
    let tmp = TempDir::new()?;
    let mut cfg = make_cfg(&tmp, &base)?;
    cfg.channels.telegram = TelegramConfig {
        bot_token: Some("test_token".into()),
        api_base_url: base,
        allowed_user_ids: vec![777],
        poll_timeout_secs: 0,
        ..TelegramConfig::default()
    };
    *state.gemini_mode.lock().unwrap() = "create_confirmed_run".into();
    state
        .main_faults
        .hold_direct
        .store(hold_hub, Ordering::SeqCst);
    state
        .main_faults
        .hold_undo_card
        .store(!hold_hub, Ordering::SeqCst);
    let incoming = |id, text| {
        json!({"update_id": id, "message": {
            "message_id": id, "from": {"id": 777}, "chat": {"id": 10001, "type": "private"}, "text": text
        }})
    };
    state
        .tg_updates
        .lock()
        .unwrap()
        .push(incoming(1, "加个夜跑日程"));
    let store = Store::open(&cfg.db_path)?;
    let tg = Arc::new(TelegramChannel::new(
        cfg.channels.telegram.clone(),
        store.clone(),
    ));
    let router = Arc::new(CardRouter::new(
        store.clone(),
        CalClient::new(&cfg.cal)?,
        &cfg.timezone,
    ));
    let (tx, rx) = MainMailbox::channel(16);
    let main = Arc::new(build_main(&cfg, store.clone(), tg.clone(), &tx));
    let shutdown = CancellationToken::new();
    let _cleanup = shutdown.clone().drop_guard();
    let poller = tokio::spawn(tg.run_inbound_loop(tx.clone(), router, shutdown.clone()));
    let main_stop = shutdown.clone();
    let main_loop = {
        let main = main.clone();
        tokio::spawn(async move { main.run_serial_loop(rx, main_stop).await })
    };
    let accepted = if hold_hub {
        &state.main_faults.direct_entered
    } else {
        &state.main_faults.undo_card_entered
    };
    tokio::time::timeout(Duration::from_secs(4), accepted.notified())
        .await
        .context("waiting for a committed write or accepted undo card with its response held")?;

    state.tg_updates.lock().unwrap().push(incoming(2, "/stop"));
    wait_until(
        || store.is_outbox_sent("outbox_reply_telegram_2").unwrap(),
        3,
    )
    .await
    .context("waiting for /stop while an external response is blocked")?;
    assert!(!store.is_inbound_update_pending("telegram", 1)?);
    assert!(store.raw_session_roles("telegram:10001")?.is_empty());
    assert_eq!(state.gemini_requests.lock().unwrap().len(), 1);
    if hold_hub {
        assert_eq!(state.tg_sent_messages.lock().unwrap().len(), 1);
        shutdown.cancel();
        let reopened = Store::open(&cfg.db_path)?;
        let (tx, mut rx) = MainMailbox::channel(16);
        let tg = Arc::new(TelegramChannel::new(
            cfg.channels.telegram.clone(),
            reopened.clone(),
        ));
        let recovered = build_main(&cfg, reopened.clone(), tg, &tx);
        assert_eq!(recovered.recover_pending_outbox(&tx).await?, 1);
        recovered.handle_event(rx.try_recv()?).await?;
        assert!(reopened.list_pending_outbound_deliveries()?.is_empty());
        state.main_faults.release_direct.notify_waiters();
    } else {
        assert_eq!(state.tg_sent_messages.lock().unwrap().len(), 2);
        let job = store
            .list_pending_outbound_deliveries()?
            .pop()
            .unwrap()
            .delivery_id;
        assert_eq!(main.recover_pending_outbox(&tx).await?, 1);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!store.is_outbox_sent(&job)?);
        assert_eq!(state.tg_sent_messages.lock().unwrap().len(), 2);
        state.main_faults.release_undo_card.notify_waiters();
        wait_until(|| store.is_outbox_sent(&job).unwrap(), 3).await?;
        shutdown.cancel();
    }
    poller.await??;
    main_loop.await??;
    assert_eq!(state.direct_keys.lock().unwrap().len(), 1);
    assert_eq!(state.calendar.lock().unwrap().len(), 1);
    assert_eq!(state.gemini_requests.lock().unwrap().len(), 1);
    assert_eq!(
        state
            .tg_sent_messages
            .lock()
            .unwrap()
            .iter()
            .filter(|msg| msg.get("reply_markup").is_some())
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn standalone_daemon_handles_telegram_with_one_model_and_stops_on_sigterm() -> Result<()> {
    use tokio::process::Command;

    let dir = TempDir::new()?;
    let mock = TelegramMock::default();
    let base = mock.start().await?;
    let cli = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aumn-agent"));
        cmd.env_clear()
            .env("HOME", dir.path())
            .env("PATH", "/usr/bin:/bin")
            .env("GEMINI_API_KEY", "fixture")
            .env("TELEGRAM_BOT_TOKEN", "fake_token")
            .env("TELEGRAM_ALLOWED_USER_IDS", "777")
            .current_dir(dir.path())
            .kill_on_drop(true);
        cmd
    };
    assert!(cli().arg("init").output().await?.status.success());
    let root = dir.path().join(".aumn/agent");
    let path = root.join("agent.toml");
    let mut cfg: AgentConfig = toml::from_str(&fs::read_to_string(&path)?)?;
    assert!(!cfg.hub.enabled && !cfg.cal.enabled && !cfg.models.acp_coder.enabled);
    assert_eq!(cfg.models.worker.provider, "main");
    cfg.models.main.api_base_url = base.clone();
    cfg.models.main.model = "standalone-test".into();
    cfg.channels.telegram.api_base_url = base.clone();
    cfg.hub.http_base_url = base.clone();
    cfg.cal.http_base_url = base;
    fs::write(&path, toml::to_string(&cfg)?)?;

    for args in [&["doctor", "--services-only"][..], &["deps", "check"]] {
        let result = cli().args(args).output().await?;
        let log = String::from_utf8(result.stdout)?;
        assert!(result.status.success(), "{log}");
        assert!(
            !log.contains("[FAIL]") && !log.contains("[INSTALL]"),
            "{log}"
        );
    }
    let doctor = cli().arg("doctor").output().await?;
    let report = String::from_utf8(doctor.stdout)?;
    assert!(doctor.status.success(), "{report}");
    assert!(report.contains("[PASS] 命令审查模型可用性"), "{report}");
    assert_eq!(mock.model_requests.lock().unwrap().len(), 1);
    mock.model_requests.lock().unwrap().clear();
    let mut child = cli()
        .arg("serve")
        .stdout(std::process::Stdio::null())
        .spawn()?;
    mock.message(1, 777, 777, "private", "hello");
    wait_until(|| mock.replied("777", "模型回复"), 10).await?;
    mock.message(2, 777, 777, "private", "/today");
    wait_until(|| mock.replied("777", "未启用 aumn-cal"), 5).await?;
    mock.message(3, 777, 777, "private", "/todo");
    wait_until(|| mock.calls("sendMessage").len() >= 3, 5).await?;
    assert!(mock.calendar_requests.lock().unwrap().is_empty());
    assert_eq!(mock.model_requests.lock().unwrap().len(), 1);
    let tools = mock.model_requests.lock().unwrap()[0]["tools"].to_string();
    assert!(tools.contains("\"name\":\"schedule\""), "missing schedule");
    for name in ["inbox", "cal"] {
        assert!(!tools.contains(&format!("\"name\":\"{name}\"")));
    }
    assert!(!tools.contains("acp_coder"));
    // This is our child. Require the normal shutdown path (exit 0), not a
    // termination by signal, and keep a timeout for a stuck poller.
    let pid = child.id().context("daemon exited early")?;
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) }, 0);
    assert!(
        tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await??
            .success()
    );
    let store = Store::open(&root.join("data/agent.db"))?;
    for hook in ["hub-urgent", "hub-digest", "cal-reminders"] {
        assert!(store.get_hook(hook)?.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn wizard_probes_only_on_request_and_does_not_poll_or_save() -> Result<()> {
    use aumn_agent::config::{
        manager::ConfigWorkspace,
        term::{KeyEvent, ScriptedTermBackend},
        wizard::{WizardOutcome, run_wizard},
    };
    let tmp = TempDir::new()?;
    let mock = TelegramMock::default();
    let base = mock.start().await?;
    let path = tmp.path().join("agent.toml");
    let mut cfg = AgentConfig::standalone();
    cfg.models.main.api_base_url = base.clone();
    cfg.channels.telegram.api_base_url = base;
    fs::write(&path, toml::to_string_pretty(&cfg)?)?;
    let original = fs::read(&path)?;
    let root = tmp.path().to_owned();
    let frames = tokio::task::spawn_blocking(move || -> Result<String> {
        let mut ws = ConfigWorkspace::open_profile_root_with_env(&root, Default::default())?;
        let mut term = ScriptedTermBackend::new(80, 24);
        term.push_keys(std::iter::repeat_n(KeyEvent::Enter, 5));
        term.type_str("wizard-model-fixture");
        term.push_key(KeyEvent::Enter);
        term.type_str("fake_token");
        term.push_keys([KeyEvent::Enter, KeyEvent::Char('t'), KeyEvent::Esc]);
        assert_eq!(run_wizard(&mut ws, &mut term)?, WizardOutcome::Cancelled);
        Ok(term.plain_frames().join("\n"))
    })
    .await??;
    assert!(frames.contains("主模型 可用 · Telegram 可用"));
    assert!(!frames.contains("wizard-model-fixture") && !frames.contains("fake_token"));
    assert_eq!(mock.model_requests.lock().unwrap().len(), 1);
    assert_eq!(mock.calls("getMe").len(), 1);
    assert!(mock.calls("setMyCommands").is_empty() && mock.calls("sendMessage").is_empty());
    assert_eq!(fs::read(&path)?, original);
    assert!(!tmp.path().join("secrets.env").exists());
    Ok(())
}
