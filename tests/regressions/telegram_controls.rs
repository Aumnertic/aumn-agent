use super::*;
use aumn_agent::channels::telegram::confirm_pairing;
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;

#[derive(Clone, Default)]
struct TelegramMock {
    updates: Arc<Mutex<Vec<Value>>>,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    model_requests: Arc<Mutex<Vec<Value>>>,
    release_model: Arc<Notify>,
    fail_pair_delivery: Arc<AtomicBool>,
}

impl TelegramMock {
    async fn start(&self) -> Result<String> {
        let app = Router::new()
            .route("/botfake_token/{method}", post(bot_api))
            .route("/v1beta/models/{model}", post(model_api))
            .with_state(self.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Ok(base)
    }

    fn message(&self, id: i64, chat: i64, user: i64, kind: &str, text: &str) {
        self.updates.lock().unwrap().push(json!({
            "update_id": id,
            "message": {
                "message_id": id,
                "chat": {"id": chat, "type": kind},
                "from": {"id": user},
                "text": text
            }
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
    mock.requests.lock().unwrap().push((method, body));
    if pair_message && mock.fail_pair_delivery.swap(false, Ordering::SeqCst) {
        return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"ok": false}))).into_response();
    }
    Json(json!({"ok": true, "result": result})).into_response()
}

async fn model_api(State(mock): State<TelegramMock>, Json(body): Json<Value>) -> Json<Value> {
    let input = body["contents"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .to_string();
    mock.model_requests.lock().unwrap().push(body);
    if input.contains("model-wait") {
        mock.release_model.notified().await;
    }
    Json(
        json!({"candidates":[{"content":{"role":"model","parts":[{"text":"模型回复"}]},"finishReason":"STOP"}]}),
    )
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
