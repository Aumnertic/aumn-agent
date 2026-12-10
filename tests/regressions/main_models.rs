use super::*;
use aumn_agent::config::ModelRouteConfig;

pub(super) const SIDE_EFFECT: &str = "rm -f writes.tmp && printf stamp >> writes.txt";
pub(super) const TIMEOUT_EFFECT: &str = "printf stamp >> writes.txt && sleep 10";
pub(super) const READ_STATE: &str = "cat fixture-state.txt 2>/dev/null || printf initial-state";

pub(super) fn policy_arguments() -> Value {
    json!({"op":"set_policy", "source":"dingtalk", "conversation_id":"fixture-chat", "policy":"mute"})
}

#[derive(Default)]
pub(super) struct Faults {
    pub fail_final_503: AtomicBool,
    pub fallback_down: AtomicBool,
    pub fallback_rejects_input: AtomicBool,
    pub fallback_requests: Mutex<Vec<Value>>,
    pub policy_writes: AtomicUsize,
}

#[tokio::test]
async fn fallback_request_rejection_releases_the_chat_queue() -> Result<()> {
    let tmp = TempDir::new()?;
    let primary = RegressionMockState::default();
    let standby = RegressionMockState::default();
    let cfg = configure(&tmp, &primary, &standby).await?;
    let store = Store::open(&cfg.db_path)?;
    let channel = Arc::new(RecordingChannel::default());
    let (tx, _rx) = MainMailbox::channel(16);
    let main = build_main(&cfg, store.clone(), channel.clone(), &tx);
    primary
        .fail_next_gemini_user_turn
        .store(true, Ordering::SeqCst);
    standby
        .model_faults
        .fallback_rejects_input
        .store(true, Ordering::SeqCst);
    let rejected = inbound(920, "message", "request exceeds provider context");
    let next = inbound(921, "message", "next message");
    store.enqueue_inbound_update(&rejected)?;
    store.enqueue_inbound_update(&next)?;
    assert!(main.handle_event(user_event(&rejected)).await.is_err());
    assert!(!store.is_inbound_update_pending("telegram", rejected.update_id)?);
    assert!(channel.sent_texts.lock().unwrap().is_empty());
    standby
        .model_faults
        .fallback_rejects_input
        .store(false, Ordering::SeqCst);
    main.handle_event(user_event(&next)).await?;
    assert!(store.is_outbox_sent("outbox_reply_telegram_921")?);
    assert_eq!(primary.gemini_requests.lock().unwrap().len(), 1);
    assert_eq!(
        standby.model_faults.fallback_requests.lock().unwrap().len(),
        2
    );
    Ok(())
}

async fn configure(
    tmp: &TempDir,
    primary: &RegressionMockState,
    standby: &RegressionMockState,
) -> Result<AgentConfig> {
    let base = start_regression_server(primary.clone()).await?;
    let backup = start_regression_server(standby.clone()).await?;
    let mut cfg = make_cfg(tmp, &base)?;
    cfg.models.worker.codex_endpoint = format!("{backup}/backend-api/codex/responses");
    cfg.models.main_fallback = Some(ModelRouteConfig {
        provider: "codex_oauth".into(),
        model: "gpt-6.2-sol".into(),
        ..ModelRouteConfig::default()
    });
    *standby.codex_mode.lock().unwrap() = "main_fallback".into();
    Ok(cfg)
}

fn user_event(update: &InboundUpdateRecord) -> MainEvent {
    MainEvent::UserChat {
        channel: update.channel.clone(),
        chat_id: update.chat_id.clone(),
        user_id: update.user_id.clone(),
        text: update.payload_text.clone(),
        inbound_update_id: Some(update.update_id),
    }
}

#[tokio::test]
async fn telegram_model_switch_notices_are_queued_once_per_transition_across_restart() -> Result<()>
{
    let tmp = TempDir::new()?;
    let primary = RegressionMockState::default();
    let standby = RegressionMockState::default();
    let mut cfg = configure(&tmp, &primary, &standby).await?;
    cfg.channels.telegram = TelegramConfig {
        enabled: true,
        bot_token: Some("test_token".into()),
        api_base_url: cfg.hub.http_base_url.clone(),
        allowed_user_ids: vec![777],
        default_chat_id: "10001".into(),
        poll_timeout_secs: 1,
    };
    let (tx, _rx) = MainMailbox::channel(16);
    let telegram_main = |store: Store| {
        let channel = Arc::new(TelegramChannel::new(
            cfg.channels.telegram.clone(),
            store.clone(),
        ));
        build_main(&cfg, store, channel, &tx)
    };
    let store = Store::open(&cfg.db_path)?;
    let main = telegram_main(store.clone());
    let normal = inbound(920, "message", "主模型正常");
    store.enqueue_inbound_update(&normal)?;
    main.handle_event(user_event(&normal)).await?;
    assert!(store.list_pending_outbound_deliveries()?.is_empty());

    primary
        .fail_next_gemini_user_turn
        .store(true, Ordering::SeqCst);
    for (id, input) in [(921, "切换备用"), (922, "仍在冷却期间")] {
        let update = inbound(id, "message", input);
        store.enqueue_inbound_update(&update)?;
        main.handle_event(user_event(&update)).await?;
    }
    let queued = store.list_pending_outbound_deliveries()?;
    assert_eq!(queued.len(), 1);
    let switched = &queued[0].delivery_id;
    assert!(
        store
            .get_wakeup_event(&format!("outbox:{switched}"))?
            .is_some()
    );
    drop(main);
    drop(store);

    let store = Store::open(&cfg.db_path)?;
    let main = telegram_main(store.clone());
    main.handle_event(MainEvent::OutboxReady {
        delivery_id: switched.clone(),
    })
    .await?;
    assert!(store.is_outbox_sent(switched)?);
    for (id, input) in [(923, "主模型恢复"), (924, "继续用主模型")] {
        let update = inbound(id, "message", input);
        store.enqueue_inbound_update(&update)?;
        main.handle_event(user_event(&update)).await?;
    }
    let queued = store.list_pending_outbound_deliveries()?;
    assert_eq!(queued.len(), 1);
    let recovered = &queued[0].delivery_id;
    assert!(
        store
            .get_wakeup_event(&format!("outbox:{recovered}"))?
            .is_some()
    );
    main.handle_event(MainEvent::OutboxReady {
        delivery_id: recovered.clone(),
    })
    .await?;
    assert!(store.is_outbox_sent(recovered)?);

    let sent = primary.tg_sent_messages.lock().unwrap();
    let notices: Vec<_> = sent
        .iter()
        .filter(|message| {
            message["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("已切"))
        })
        .collect();
    assert_eq!(notices.len(), 2);
    assert!(notices.iter().all(|message| message["chat_id"] == "10001"));
    assert_eq!(
        notices[0]["text"],
        "已切换到备用模型 gpt-6.2-sol，继续处理这条消息。"
    );
    assert_eq!(notices[1]["text"], "已切回主模型 gemini-3.8-flash。");
    Ok(())
}

#[tokio::test]
async fn main_model_503_before_first_reply_switches_without_changing_session_or_tools() -> Result<()>
{
    let tmp = TempDir::new()?;
    let primary = RegressionMockState::default();
    let standby = RegressionMockState::default();
    let cfg = configure(&tmp, &primary, &standby).await?;
    let store = Store::open(&cfg.db_path)?;
    let channel = Arc::new(RecordingChannel::default());
    let (tx, _rx) = MainMailbox::channel(16);
    let main = build_main(&cfg, store.clone(), channel.clone(), &tx);
    primary
        .fail_next_gemini_user_turn
        .store(true, Ordering::SeqCst);
    let update = inbound(901, "message", "第一次主备切换");
    store.enqueue_inbound_update(&update)?;
    main.handle_event(user_event(&update)).await?;

    assert_eq!(
        store.raw_session_roles("telegram:10001")?,
        ["user", "assistant"]
    );
    assert!(store.is_outbox_sent("outbox_reply_telegram_901")?);
    assert_eq!(channel.sent_texts.lock().unwrap()[0].1, "备用模型已续答");
    assert_eq!(
        main.converse_user_turn("telegram:10001", Some("10001".into()), "冷却期间继续")
            .await?,
        "备用模型已续答"
    );
    let primary_requests = primary.gemini_requests.lock().unwrap();
    let standby_requests = standby.model_faults.fallback_requests.lock().unwrap();
    assert_eq!(primary_requests.len(), 1);
    assert_eq!(standby_requests.len(), 2);
    let primary_tools = primary_requests[0]["tools"][0]["functionDeclarations"]
        .as_array()
        .unwrap();
    let backup_tools = standby_requests[0]["tools"].as_array().unwrap();
    let primary_names: Vec<_> = primary_tools
        .iter()
        .map(|definition| &definition["name"])
        .collect();
    let backup_names: Vec<_> = backup_tools
        .iter()
        .map(|definition| &definition["name"])
        .collect();
    assert_eq!(primary_names, backup_names);
    let stamped = primary_requests[0]["contents"][0]["parts"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        standby_requests[0]["input"]
            .to_string()
            .contains(&serde_json::to_string(stamped)?)
    );
    Ok(())
}

#[tokio::test]
async fn main_model_503_after_calendar_write_replays_result_to_standby_and_writes_once()
-> Result<()> {
    let tmp = TempDir::new()?;
    let primary = RegressionMockState::default();
    let standby = RegressionMockState::default();
    let cfg = configure(&tmp, &primary, &standby).await?;
    *primary.gemini_mode.lock().unwrap() = "create_confirmed_run".into();
    primary
        .model_faults
        .fail_final_503
        .store(true, Ordering::SeqCst);
    let store = Store::open(&cfg.db_path)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let channel = Arc::new(RecordingChannel::default());
    let main = build_main(&cfg, store.clone(), channel.clone(), &tx);
    let update = inbound(902, "message", "12 月 7 日 20 点给我加一小时夜跑");
    store.enqueue_inbound_update(&update)?;
    main.handle_event(user_event(&update)).await?;

    assert_eq!(primary.direct_keys.lock().unwrap().len(), 1);
    assert_eq!(primary.calendar.lock().unwrap().len(), 1);
    assert!(store.list_pending_inbound_updates("telegram")?.is_empty());
    assert!(store.is_outbox_sent("outbox_reply_telegram_902")?);
    assert!(!store.is_outbox_sent("outbox_model_unavailable_telegram_902")?);
    let requests = standby.model_faults.fallback_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let input = requests[0]["input"].as_array().unwrap();
    let result = input
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .unwrap();
    let call = input
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    assert_eq!(call["name"], "cal");
    assert_eq!(call["call_id"], result["call_id"]);
    assert!(result.to_string().contains("夜跑"));
    let texts = channel.sent_texts.lock().unwrap();
    assert_eq!(texts.len(), 1);
    assert!(texts[0].1.contains("备用模型已续答"));
    Ok(())
}

#[tokio::test]
async fn both_models_down_preserves_checkpoint_and_sends_one_notice_across_restart() -> Result<()> {
    let tmp = TempDir::new()?;
    let primary = RegressionMockState::default();
    let standby = RegressionMockState::default();
    let cfg = configure(&tmp, &primary, &standby).await?;
    *primary.gemini_mode.lock().unwrap() = "create_confirmed_run".into();
    primary
        .model_faults
        .fail_final_503
        .store(true, Ordering::SeqCst);
    standby
        .model_faults
        .fallback_down
        .store(true, Ordering::SeqCst);
    let store = Store::open(&cfg.db_path)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let channel = Arc::new(RecordingChannel::default());
    let update = inbound(903, "message", "给我加个夜跑日程，今晚八点到九点");
    store.enqueue_inbound_update(&update)?;
    let main = build_main(&cfg, store.clone(), channel.clone(), &tx);
    assert!(main.handle_event(user_event(&update)).await.is_err());
    assert!(store.is_inbound_update_pending("telegram", update.update_id)?);
    assert!(store.is_outbox_sent("outbox_model_unavailable_telegram_903")?);
    assert!(store.raw_session_roles("telegram:10001")?.is_empty());
    assert!(
        store
            .list_pending_outbound_deliveries()?
            .iter()
            .all(|item| !item
                .delivery_id
                .starts_with("outbox_model_switch_telegram_"))
    );
    drop(main);
    drop(store);

    let store = Store::open(&cfg.db_path)?;
    let main = build_main(&cfg, store.clone(), channel.clone(), &tx);
    assert!(main.handle_event(user_event(&update)).await.is_err());
    assert_eq!(channel.sent_texts.lock().unwrap().len(), 1);
    standby
        .model_faults
        .fallback_down
        .store(false, Ordering::SeqCst);
    main.handle_event(user_event(&update)).await?;
    assert_eq!(primary.direct_keys.lock().unwrap().len(), 1);
    assert_eq!(
        store.raw_session_roles("telegram:10001")?,
        ["user", "assistant"]
    );
    assert!(!store.is_inbound_update_pending("telegram", update.update_id)?);
    assert!(store.is_outbox_sent("outbox_reply_telegram_903")?);
    assert_eq!(channel.sent_texts.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn fallback_reads_then_reuses_a_completed_mutation() -> Result<()> {
    let tmp = TempDir::new()?;
    let primary = RegressionMockState::default();
    let standby = RegressionMockState::default();
    let mut cfg = configure(&tmp, &primary, &standby).await?;
    let workspace = tmp.path().join("workspace");
    fs::create_dir(&workspace)?;
    cfg.workspace.allowed_roots = vec![workspace.clone()];
    *primary.gemini_mode.lock().unwrap() = "failover_shell".into();
    primary
        .model_faults
        .fail_final_503
        .store(true, Ordering::SeqCst);
    *standby.codex_mode.lock().unwrap() = "repeat_after_failover".into();
    let store = Store::open(&cfg.db_path)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let main = build_main(
        &cfg,
        store.clone(),
        Arc::new(RecordingChannel::default()),
        &tx,
    );
    let update = inbound(904, "message", "只写一次");
    store.enqueue_inbound_update(&update)?;
    main.handle_event(user_event(&update)).await?;
    assert_eq!(fs::read_to_string(workspace.join("writes.txt"))?, "stamp");
    let requests = standby.model_faults.fallback_requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let final_input = requests[2]["input"].as_array().unwrap();
    assert_eq!(
        final_input
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .count(),
        3
    );
    Ok(())
}

#[tokio::test]
async fn a_shell_timeout_after_a_write_is_preserved_without_repeating_the_write() -> Result<()> {
    let tmp = TempDir::new()?;
    let primary = RegressionMockState::default();
    let standby = RegressionMockState::default();
    let mut cfg = configure(&tmp, &primary, &standby).await?;
    let workspace = tmp.path().join("workspace");
    fs::create_dir(&workspace)?;
    cfg.workspace.allowed_roots = vec![workspace.clone()];
    *primary.gemini_mode.lock().unwrap() = "failover_timeout".into();
    primary
        .model_faults
        .fail_final_503
        .store(true, Ordering::SeqCst);
    *standby.codex_mode.lock().unwrap() = "repeat_timeout_after_failover".into();
    let store = Store::open(&cfg.db_path)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let main = build_main(
        &cfg,
        store.clone(),
        Arc::new(RecordingChannel::default()),
        &tx,
    );
    let update = inbound(907, "message", "执行并确认结果");
    store.enqueue_inbound_update(&update)?;
    main.handle_event(user_event(&update)).await?;
    assert_eq!(fs::read_to_string(workspace.join("writes.txt"))?, "stamp");
    let requests = standby.model_faults.fallback_requests.lock().unwrap();
    let result = requests[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == "call_1")
        .unwrap();
    assert!(
        result
            .to_string()
            .contains("check for partial side effects")
    );
    Ok(())
}

#[tokio::test]
async fn a_restarted_shell_turn_keeps_an_interrupted_write_uncertain_after_new_work() -> Result<()>
{
    let tmp = TempDir::new()?;
    let primary = RegressionMockState::default();
    let standby = RegressionMockState::default();
    let mut cfg = configure(&tmp, &primary, &standby).await?;
    let workspace = tmp.path().join("workspace");
    fs::create_dir(&workspace)?;
    cfg.workspace.allowed_roots = vec![workspace.clone()];
    *primary.gemini_mode.lock().unwrap() = "failover_interrupted".into();
    primary
        .model_faults
        .fail_final_503
        .store(true, Ordering::SeqCst);
    *standby.codex_mode.lock().unwrap() = "write_then_resume_interrupted".into();
    let store = Store::open(&cfg.db_path)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let update = inbound(908, "message", "执行并核对");
    store.enqueue_inbound_update(&update)?;
    let main = build_main(
        &cfg,
        store.clone(),
        Arc::new(RecordingChannel::default()),
        &tx,
    );
    let event = user_event(&update);
    let interrupted = tokio::spawn(async move { main.handle_event(event).await });
    let writes = workspace.join("writes.txt");
    tokio::time::timeout(Duration::from_secs(4), async {
        while fs::read_to_string(&writes).as_deref().ok() != Some("stamp") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    interrupted.abort();
    assert!(interrupted.await.unwrap_err().is_cancelled());
    assert!(store.is_inbound_update_pending("telegram", update.update_id)?);
    drop(store);

    let store = Store::open(&cfg.db_path)?;
    let main = build_main(
        &cfg,
        store.clone(),
        Arc::new(RecordingChannel::default()),
        &tx,
    );
    main.handle_event(user_event(&update)).await?;
    assert_eq!(fs::read_to_string(&writes)?, "stamp");
    assert!(workspace.join("fixture-state.txt").exists());
    let requests = standby.model_faults.fallback_requests.lock().unwrap();
    let result = requests[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == "call_2")
        .unwrap();
    assert!(
        result.to_string().contains("interrupted_before_completion"),
        "{result}"
    );
    assert!(store.is_outbox_sent("outbox_reply_telegram_908")?);
    Ok(())
}

#[tokio::test]
async fn a_fallback_read_after_new_work_observes_current_state() -> Result<()> {
    let tmp = TempDir::new()?;
    let primary = RegressionMockState::default();
    let standby = RegressionMockState::default();
    let mut cfg = configure(&tmp, &primary, &standby).await?;
    let workspace = tmp.path().join("workspace");
    fs::create_dir(&workspace)?;
    cfg.workspace.allowed_roots = vec![workspace.clone()];
    *primary.gemini_mode.lock().unwrap() = "failover_read".into();
    primary
        .model_faults
        .fail_final_503
        .store(true, Ordering::SeqCst);
    *standby.codex_mode.lock().unwrap() = "write_then_read_after_failover".into();
    let store = Store::open(&cfg.db_path)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let main = build_main(
        &cfg,
        store.clone(),
        Arc::new(RecordingChannel::default()),
        &tx,
    );
    let update = inbound(906, "message", "更新并检查状态");
    store.enqueue_inbound_update(&update)?;
    main.handle_event(user_event(&update)).await?;
    let requests = standby.model_faults.fallback_requests.lock().unwrap();
    let result = requests[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == "call_2")
        .unwrap();
    assert!(
        result.to_string().contains("fresh-fixture-state"),
        "{result}"
    );
    Ok(())
}

#[tokio::test]
async fn reissued_inbox_policy_after_failover_sends_one_patch() -> Result<()> {
    let tmp = TempDir::new()?;
    let primary = RegressionMockState::default();
    let standby = RegressionMockState::default();
    let cfg = configure(&tmp, &primary, &standby).await?;
    *primary.gemini_mode.lock().unwrap() = "failover_policy".into();
    primary
        .model_faults
        .fail_final_503
        .store(true, Ordering::SeqCst);
    *standby.codex_mode.lock().unwrap() = "repeat_policy_after_failover".into();
    let store = Store::open(&cfg.db_path)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let main = build_main(
        &cfg,
        store.clone(),
        Arc::new(RecordingChannel::default()),
        &tx,
    );
    let update = inbound(905, "message", "把这个收件箱会话设成静音");
    store.enqueue_inbound_update(&update)?;
    main.handle_event(user_event(&update)).await?;
    assert_eq!(primary.model_faults.policy_writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        standby.model_faults.fallback_requests.lock().unwrap().len(),
        2
    );
    assert!(store.is_outbox_sent("outbox_reply_telegram_905")?);
    Ok(())
}

#[tokio::test]
async fn chat_compaction_merges_prior_summary_keeps_recent_text_and_never_rewrites_messages()
-> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let mut cfg = make_cfg(&tmp, &start_regression_server(state.clone()).await?)?;
    cfg.models.main.max_history_messages = 4;
    let store = Store::open(&cfg.db_path)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let channel = Arc::new(RecordingChannel::default());
    let session = "telegram:10001";
    for (role, text) in [
        ("user", "最早用户消息"),
        ("assistant", "最早助理答复"),
        ("user", "近期消息原文  多个空格"),
        ("assistant", "近期答复原文"),
    ] {
        store.append_chat_message(session, role, text, None, None)?;
    }
    let main = build_main(&cfg, store.clone(), channel.clone(), &tx);
    main.converse_user_turn(session, Some("10001".into()), "续聊一")
        .await?;
    drop(main);
    drop(store);

    let store = Store::open(&cfg.db_path)?;
    let main = build_main(&cfg, store.clone(), channel, &tx);
    main.converse_user_turn(session, Some("10001".into()), "续聊二")
        .await?;
    assert_eq!(store.raw_session_roles(session)?.len(), 8);
    let requests = state.gemini_requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for summary_request in [&requests[0], &requests[2]] {
        assert!(summary_request["tools"].is_null());
    }
    let first_source = requests[0]["contents"].to_string();
    assert!(first_source.contains("最早用户消息"));
    assert!(!first_source.contains("近期消息原文"));
    let first = requests[1]["contents"].as_array().unwrap();
    assert_eq!(first[0]["role"], "model");
    assert!(first[0].to_string().contains("第一次摘要"));
    assert!(first[1].to_string().contains("近期消息原文  多个空格"));
    assert!(first[2].to_string().contains("近期答复原文"));
    let second_source = requests[2]["contents"].to_string();
    assert!(second_source.contains("第一次摘要"));
    assert!(second_source.contains("近期消息原文  多个空格"));
    assert!(!second_source.contains("最早用户消息"));
    let second = requests[3]["contents"].as_array().unwrap();
    assert!(second[0].to_string().contains("合并后的第二次摘要"));
    assert!(second[1].to_string().contains("续聊一"));
    assert!(
        second.len() <= 5,
        "the history cap excludes the new user input"
    );
    let db = rusqlite::Connection::open(&cfg.db_path)?;
    let summary: String = db.query_row(
        "SELECT summary FROM chat_history_compactions WHERE session_key=?1",
        [session],
        |row| row.get(0),
    )?;
    assert_eq!(summary, "合并后的第二次摘要");
    Ok(())
}
