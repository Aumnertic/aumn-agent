use super::*;
use tokio::sync::Notify;

#[derive(PartialEq, Eq)]
pub(super) enum SendMessageFault {
    Rejected,
    LostResponse,
}

#[derive(Default)]
pub(super) struct Faults {
    pub hold_list: AtomicBool,
    pub list_entered: Notify,
    pub release_list: Notify,
    pub hold_direct: AtomicBool,
    pub direct_entered: Notify,
    pub release_direct: Notify,
    pub hold_undo_card: AtomicBool,
    pub undo_card_entered: Notify,
    pub release_undo_card: Notify,
    pub send_messages: Mutex<HashMap<&'static str, SendMessageFault>>,
    pub master: Mutex<Option<CalendarEvent>>,
}

const SPLIT_BUBBLES: [&str; 5] = [
    "结论\n\n```yaml\n---\ntitle: keep\n---\n```",
    "第二项",
    "第三项",
    "第四项",
    "第五项\n\n超出封顶自动合并",
];

pub(super) fn tool_reply(mode: &str, body: &Value) -> Option<Value> {
    let last = body["contents"].as_array()?.last()?.to_string();
    if last.contains("functionResponse") {
        return None;
    }
    let parts = match mode {
        "slow_chat" if last.contains("查询") => {
            json!([{"functionCall":{"name":"cal","args":{"op":"list"}}}])
        }
        "partial_batch" => json!([
            {"functionCall":{"name":"dispatch_subagent","args":{"role":"assistant_worker","title":"batch worker","spec":"report"}}},
            {"functionCall":{"name":"manage_hooks","args":{"op":"upsert","name":"batch-watch","description":"watch this batch","script":"source \"$AUMN_HOOK_RUNTIME\"\nsilent \"ok\"","poll_interval_secs":60,"wake_prompt":"check"}}},
            {"functionCall":{"name":"cal","args":{"op":"list"}}},
        ]),
        "multi_bubble_split" => json!([{
            "text": format!(
                "---\n{}\n---\n\n---\n{}\n---\n{}\n---\n{}\n---\n第五项\n---\n超出封顶自动合并\n---",
                SPLIT_BUBBLES[0], SPLIT_BUBBLES[1], SPLIT_BUBBLES[2], SPLIT_BUBBLES[3]
            )
        }]),
        "two_bubbles" => json!([{
            "text": "第一条短消息\n---\n第二条短消息"
        }]),
        "correct_time" if last.contains("10:00") || last.contains("14:00") => {
            let start = if last.contains("14:00") {
                "2026-12-12 14:00"
            } else {
                "2026-12-12 10:00"
            };
            json!([{"functionCall":{"name":"cal","args":{"op":"reschedule","event_id":"meeting","start_at":start}}}])
        }
        _ => return None,
    };
    Some(json!({"candidates":[{"content":{"role":"model","parts":parts},"finishReason":"STOP"}]}))
}

fn configure_telegram(cfg: &mut AgentConfig, base: &str) {
    cfg.channels.telegram = TelegramConfig {
        enabled: true,
        bot_token: Some("test_token".into()),
        api_base_url: base.into(),
        allowed_user_ids: vec![777],
        default_chat_id: "10001".into(),
        poll_timeout_secs: 1,
    };
}

fn queue_reply(store: &Store, id: &str, text: &str) -> Result<MainEvent> {
    store.insert_outbound_delivery(&OutboundDeliveryRecord {
        delivery_id: id.to_owned(),
        kind: "chat_reply".into(),
        payload_json: json!({"chat_id":"10001", "text":text}).to_string(),
        status: "pending".into(),
        created_at_ms: now_ms(),
        updated_at_ms: now_ms(),
    })?;
    Ok(MainEvent::OutboxReady {
        delivery_id: id.into(),
    })
}

#[tokio::test]
async fn a_chat_keeps_its_correction_order_while_another_chat_advances() -> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let base = start_regression_server(state.clone()).await?;
    let mut cfg = make_cfg(&tmp, &base)?;
    configure_telegram(&mut cfg, &base);
    let store = Store::open(&cfg.db_path)?;
    let cal = CalClient::new(&cfg.cal)?;
    let router = CardRouter::new(store.clone(), cal.clone(), &cfg.timezone);
    let channel = Arc::new(RecordingChannel::default());
    let telegram = TelegramChannel::new(cfg.channels.telegram.clone(), store.clone());
    let (tx, mut rx) = MainMailbox::channel(16);
    let main = build_main(&cfg, store.clone(), channel.clone(), &tx);
    *state.gemini_mode.lock().unwrap() = "correct_time".into();
    state
        .calendar
        .lock()
        .unwrap()
        .push(calendar_event("meeting", None));
    for update in [
        inbound(10, "message", "改到 10:00"),
        inbound(11, "message", "改成 14:00"),
        InboundUpdateRecord {
            chat_id: "20002".into(),
            ..inbound(12, "message", "hello")
        },
    ] {
        store.enqueue_inbound_update(&update)?;
    }
    assert_eq!(telegram.recover_pending_inbound(&tx, &router).await?, 2);
    state
        .fail_next_gemini_user_turn
        .store(true, Ordering::SeqCst);
    assert!(main.handle_event(rx.try_recv()?).await.is_err());
    main.handle_event(rx.try_recv()?).await?;
    assert!(rx.try_recv().is_err());
    assert_eq!(channel.sent_texts.lock().unwrap()[0].0, "20002");
    assert_eq!(telegram.recover_pending_inbound(&tx, &router).await?, 0);
    assert!(!store.try_claim_inbound_update("telegram", 11)?);
    rusqlite::Connection::open(&cfg.db_path)?.execute(
        "UPDATE inbound_updates SET retry_after_ms=0 WHERE update_id=10",
        [],
    )?;
    for expected in [10, 11] {
        assert_eq!(telegram.recover_pending_inbound(&tx, &router).await?, 1);
        let ev = rx.try_recv()?;
        assert!(
            matches!(ev, MainEvent::UserChat {inbound_update_id:Some(id), ..} if id == expected)
        );
        main.handle_event(ev).await?;
    }
    let event = cal.get_event("meeting").await?;
    assert_eq!(event.version, 3);
    assert_eq!(
        aumn_agent::tools::format_ms_in_tz(event.start_at_ms, &cfg.timezone),
        "2026-12-12 14:00"
    );
    assert!(store.list_pending_inbound_updates("telegram")?.is_empty());
    Ok(())
}

#[tokio::test]
async fn a_slow_tool_cannot_block_a_different_chat() -> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let base = start_regression_server(state.clone()).await?;
    let mut cfg = make_cfg(&tmp, &base)?;
    configure_telegram(&mut cfg, &base);
    let store = Store::open(&cfg.db_path)?;
    let telegram = TelegramChannel::new(cfg.channels.telegram.clone(), store.clone());
    let router = CardRouter::new(store.clone(), CalClient::new(&cfg.cal)?, &cfg.timezone);
    let (tx, rx) = MainMailbox::channel(16);
    let channel = Arc::new(RecordingChannel::default());
    let main = build_main(&cfg, store.clone(), channel, &tx);
    *state.gemini_mode.lock().unwrap() = "slow_chat".into();
    state.main_faults.hold_list.store(true, Ordering::SeqCst);
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let task = tokio::spawn(async move { main.run_serial_loop(rx, stop).await });
    store.enqueue_inbound_update(&inbound(1, "message", "查询日历"))?;
    telegram.recover_pending_inbound(&tx, &router).await?;
    tokio::time::timeout(
        Duration::from_secs(5),
        state.main_faults.list_entered.notified(),
    )
    .await?;
    store.enqueue_inbound_update(&InboundUpdateRecord {
        chat_id: "20002".into(),
        ..inbound(2, "message", "hello")
    })?;
    telegram.recover_pending_inbound(&tx, &router).await?;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !store.is_outbox_sent("outbox_reply_telegram_2")? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert!(store.is_inbound_update_pending("telegram", 1)?);
    state.main_faults.release_list.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !store.is_outbox_sent("outbox_reply_telegram_1")? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    shutdown.cancel();
    task.await??;
    Ok(())
}

#[tokio::test]
async fn restarting_serve_resumes_the_unfinished_call_in_a_tool_batch() -> Result<()> {
    use std::process::Stdio;
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let base = start_regression_server(state.clone()).await?;
    let mut cfg = make_cfg(&tmp, &base)?;
    configure_telegram(&mut cfg, &base);
    cfg.patrol.enabled = false;
    cfg.scheduler.enabled = false;
    cfg.memory.enabled = false;
    *state.gemini_mode.lock().unwrap() = "partial_batch".into();
    state.main_faults.hold_list.store(true, Ordering::SeqCst);
    state.tg_updates.lock().unwrap().push(json!({"update_id":51,"message":{"message_id":1,"from":{"id":777},"chat":{"id":10001},"text":"batch"}}));
    let config = tmp.path().join("serve.toml");
    fs::write(&config, toml::to_string(&cfg)?)?;
    let store = Store::open(&cfg.db_path)?;
    let serve = || {
        tokio::process::Command::new(env!("CARGO_BIN_EXE_aumn-agent"))
            .arg("--config")
            .arg(&config)
            .arg("serve")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
    };
    let mut first = serve()?;
    tokio::time::timeout(
        Duration::from_secs(15),
        state.main_faults.list_entered.notified(),
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !store
            .list_subagent_tasks(false, 2)?
            .iter()
            .any(|task| task.status == "completed")
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert!(store.get_hook("batch-watch")?.is_some());
    first.kill().await?;
    state.main_faults.release_list.notify_one();
    let mut second = serve()?;
    tokio::time::timeout(Duration::from_secs(15), async {
        while store.is_inbound_update_pending("telegram", 51)?
            || !store.is_outbox_sent("outbox_reply_telegram_51")?
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    second.kill().await?;
    assert!(store.is_outbox_sent("outbox_reply_telegram_51")?);
    assert_eq!(store.list_subagent_tasks(false, 10)?.len(), 1);
    assert!(store.get_hook("batch-watch")?.is_some());
    let requests = state.gemini_requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| {
                let contents = r["contents"].to_string();
                contents.contains("batch")
                    && !contents.contains("functionResponse")
                    && !contents.contains("untrusted_background_data")
            })
            .count(),
        1
    );
    assert!(
        requests
            .iter()
            .any(|r| r["contents"].to_string().contains("batch-watch")
                && r["contents"].to_string().contains("task_id")
                && r["contents"].to_string().contains("events"))
    );
    Ok(())
}

#[tokio::test]
async fn telegram_resumes_long_text_after_its_last_acknowledged_chunk() -> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let base = start_regression_server(state.clone()).await?;
    let mut cfg = make_cfg(&tmp, &base)?;
    configure_telegram(&mut cfg, &base);
    let channel = || -> Result<_> {
        let store = Store::open(&cfg.db_path)?;
        Ok((
            store.clone(),
            Arc::new(TelegramChannel::new(cfg.channels.telegram.clone(), store)),
        ))
    };
    let (store, tg) = channel()?;
    let (tx, _rx) = MainMailbox::channel(16);
    let first = build_main(&cfg, store.clone(), tg, &tx);
    let text = format!("{}🦀尾", "测".repeat(4095));
    let ev = queue_reply(&store, "long", &text)?;
    state
        .main_faults
        .send_messages
        .lock()
        .unwrap()
        .insert("尾", SendMessageFault::Rejected);
    assert!(first.handle_event(ev.clone()).await.is_err());
    assert!(!store.is_outbox_sent("long")?);
    let (reopened, tg) = channel()?;
    build_main(&cfg, reopened, tg, &tx).handle_event(ev).await?;
    let sent = state.tg_sent_messages.lock().unwrap();
    assert_eq!(
        sent.iter()
            .map(|row| row["text"].as_str().unwrap())
            .collect::<String>(),
        text
    );
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1]["text"], "尾");
    assert!(store.is_outbox_sent("long")?);
    Ok(())
}

#[tokio::test]
async fn multi_bubble_delimiter_replies_keep_their_chat_and_resume_after_partial_delivery() -> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let base = start_regression_server(state.clone()).await?;
    let mut cfg = make_cfg(&tmp, &base)?;
    configure_telegram(&mut cfg, &base);
    *state.gemini_mode.lock().unwrap() = "multi_bubble_split".into();
    state.main_faults.send_messages.lock().unwrap().extend([
        (SPLIT_BUBBLES[1], SendMessageFault::Rejected),
        (SPLIT_BUBBLES[2], SendMessageFault::LostResponse),
    ]);
    let (tx, mut rx) = MainMailbox::channel(16);
    let open = || -> Result<_> {
        let store = Store::open(&cfg.db_path)?;
        let tg = Arc::new(TelegramChannel::new(
            cfg.channels.telegram.clone(),
            store.clone(),
        ));
        let main = build_main(&cfg, store.clone(), tg.clone(), &tx);
        Ok((store, tg, main))
    };
    let tg_bubbles: Vec<String> = SPLIT_BUBBLES
        .iter()
        .map(|b| aumn_agent::channels::telegram::html::markdown_to_telegram_html(b))
        .collect();
    let sent_texts = || {
        state
            .tg_sent_messages
            .lock()
            .unwrap()
            .iter()
            .map(|message| {
                assert_eq!(message["chat_id"], "20002");
                assert_eq!(message["parse_mode"], "HTML");
                message["text"].as_str().unwrap().to_owned()
            })
            .collect::<Vec<_>>()
    };

    let (store, tg, main) = open()?;
    let router = CardRouter::new(store.clone(), CalClient::new(&cfg.cal)?, &cfg.timezone);
    store.enqueue_inbound_update(&InboundUpdateRecord {
        chat_id: "20002".into(),
        ..inbound(101, "message", "分几条发给我")
    })?;
    assert_eq!(tg.recover_pending_inbound(&tx, &router).await?, 1);
    let rejected = main.handle_event(rx.try_recv()?).await.unwrap_err();
    assert!(rejected.to_string().contains("Too Many Requests"));
    let outbox_id = "outbox_reply_telegram_101";
    assert!(!store.is_inbound_update_pending("telegram", 101)?);
    assert!(store.is_outbox_pending(outbox_id)?);
    assert_eq!(sent_texts(), tg_bubbles[..1]);
    drop((main, tg, router, store));

    let (store, _, main) = open()?;
    assert_eq!(main.recover_pending_outbox(&tx).await?, 1);
    let delivery = rx.try_recv()?;
    let mut onebot = cfg.channels.onebot.clone();
    onebot.enabled = true;
    let other_channel = Arc::new(aumn_agent::channels::onebot::OneBotChannel::new(onebot));
    let without_telegram = build_main(&cfg, store.clone(), other_channel, &tx);
    let error = without_telegram
        .handle_event(delivery.clone())
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Telegram is unavailable");
    assert_eq!(sent_texts(), tg_bubbles[..1]);

    let lost_response = main.handle_event(delivery.clone()).await.unwrap_err();
    assert!(lost_response.is::<aumn_agent::channels::telegram::TelegramTransportError>());
    assert!(store.is_outbox_pending(outbox_id)?);
    assert_eq!(sent_texts(), tg_bubbles[..3]);
    main.handle_event(delivery.clone()).await?;
    main.handle_event(delivery).await?;
    assert!(store.is_outbox_sent(outbox_id)?);
    assert_eq!(
        sent_texts(),
        [
            tg_bubbles[0].as_str(),
            tg_bubbles[1].as_str(),
            tg_bubbles[2].as_str(),
            tg_bubbles[2].as_str(),
            tg_bubbles[3].as_str(),
            tg_bubbles[4].as_str(),
        ]
    );
    assert_eq!(
        store.load_recent_chat_turns("telegram:20002", 4)?[1],
        ("assistant".into(), SPLIT_BUBBLES.join("\n\n"))
    );
    // Single-turn inference (no extra tool call roundtrip) and static channel-agnostic toolset!
    let requests = state.gemini_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(
        !requests[0]["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|decl| decl["name"] == "send_telegram_messages")
    );
    Ok(())
}

#[tokio::test]
async fn cross_channel_multi_bubble_resumes_from_second_bubble_on_generic_channel() -> Result<()> {
    struct FlakySecondBubbleChannel {
        sent: Mutex<Vec<(String, String)>>,
        fail_second_once: AtomicBool,
    }
    #[async_trait::async_trait]
    impl Channel for FlakySecondBubbleChannel {
        fn name(&self) -> &'static str {
            "onebot"
        }
        fn default_chat_id(&self) -> Option<String> {
            Some("qq_100".into())
        }
        async fn send_text(&self, chat_id: &str, text: &str) -> Result<String> {
            if text == "第二条短消息" && self.fail_second_once.swap(false, Ordering::SeqCst) {
                anyhow::bail!("simulated OneBot disconnect on second bubble");
            }
            let mut guard = self.sent.lock().unwrap();
            guard.push((chat_id.to_owned(), text.to_owned()));
            Ok(format!("msg_{}", guard.len()))
        }
        async fn send_card(&self, chat_id: &str, card: &OutboundCard) -> Result<String> {
            self.send_text(chat_id, &card.text).await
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
            _tx: MailboxSender,
            _router: Arc<CardRouter>,
            _shutdown: CancellationToken,
        ) -> Result<()> {
            Ok(())
        }
    }

    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let base = start_regression_server(state.clone()).await?;
    let cfg = make_cfg(&tmp, &base)?;
    *state.gemini_mode.lock().unwrap() = "two_bubbles".into();
    let (tx, mut rx) = MainMailbox::channel(16);
    let ch = Arc::new(FlakySecondBubbleChannel {
        sent: Mutex::new(Vec::new()),
        fail_second_once: AtomicBool::new(true),
    });

    let store = Store::open(&cfg.db_path)?;
    let main = build_main(&cfg, store.clone(), ch.clone(), &tx);
    let update = InboundUpdateRecord {
        channel: "onebot".into(),
        update_id: 202,
        kind: "message".into(),
        chat_id: "qq_100".into(),
        user_id: "u_100".into(),
        callback_id: None,
        payload_text: "分两条发".into(),
        status: "pending".into(),
        created_at_ms: now_ms(),
        updated_at_ms: now_ms(),
    };
    store.enqueue_inbound_update(&update)?;
    assert!(store.try_claim_inbound_update("onebot", 202)?);
    let err = main
        .handle_event(MainEvent::UserChat {
            channel: "onebot".into(),
            chat_id: "qq_100".into(),
            user_id: "u_100".into(),
            text: "分两条发".into(),
            inbound_update_id: Some(202),
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("simulated OneBot disconnect"));
    assert_eq!(
        *ch.sent.lock().unwrap(),
        vec![("qq_100".into(), "第一条短消息".into())]
    );
    assert!(store.is_outbox_pending("outbox_reply_onebot_202")?);
    drop((main, store));

    // Reopen Store & MainAgent after restart: must resume strictly from the second bubble!
    let store2 = Store::open(&cfg.db_path)?;
    let main2 = build_main(&cfg, store2.clone(), ch.clone(), &tx);
    assert_eq!(main2.recover_pending_outbox(&tx).await?, 1);
    main2.handle_event(rx.try_recv()?).await?;
    assert!(store2.is_outbox_sent("outbox_reply_onebot_202")?);
    assert_eq!(
        *ch.sent.lock().unwrap(),
        vec![
            ("qq_100".into(), "第一条短消息".into()),
            ("qq_100".into(), "第二条短消息".into()),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn reminders_match_expanded_occurrences_even_when_detail_returns_the_master() -> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let base = start_regression_server(state.clone()).await?;
    let cfg = make_cfg(&tmp, &base)?;
    let store = Store::open(&cfg.db_path)?;
    let cal = CalClient::new(&cfg.cal)?;
    let (tx, mut rx) = MainMailbox::channel(16);
    let channel = Arc::new(RecordingChannel::default());
    let main = build_main(&cfg, store.clone(), channel.clone(), &tx);
    let mut instance = calendar_event("series", Some("301"));
    instance.rrule = Some("FREQ=WEEKLY".into());
    let mut master = instance.clone();
    master.start_at_ms -= 7 * 86_400_000;
    master.end_at_ms -= 7 * 86_400_000;
    *state.main_faults.master.lock().unwrap() = Some(master);
    state.calendar.lock().unwrap().push(instance.clone());
    assert_ne!(
        cal.get_event(&instance.id).await?.start_at_ms,
        instance.start_at_ms
    );
    let scheduler = Scheduler::new(cfg.clone(), store, cal, ModelRegistry::new(cfg), tx);
    assert_eq!(scheduler.check_due_reminders(now_ms()).await?, 1);
    main.handle_event(rx.try_recv()?).await?;
    assert_eq!(channel.sent_texts.lock().unwrap().len(), 1);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn stalled_uds_response_expires_and_an_independent_reply_is_delivered_immediately()
-> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let tmp = TempDir::new()?;
    let mut cfg = make_cfg(&tmp, "http://127.0.0.1:1")?;
    let socket = tmp.path().join("hub.sock");
    let listener = tokio::net::UnixListener::bind(&socket)?;
    cfg.hub.uds_path = Some(socket.clone());
    cfg.cal.uds_path = Some(socket);
    let entered = Arc::new(Notify::new());
    let accepted = entered.clone();
    let server = tokio::spawn(async move {
        let mut count = 0;
        while let Ok((mut stream, _)) = listener.accept().await {
            count += 1;
            let signal = accepted.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await? == 0 || line == "\r\n" {
                        break;
                    }
                }
                if count > 2 {
                    return stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                        .await;
                }
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 512\r\n\r\n{")
                    .await?;
                signal.notify_one();
                stream.read_to_end(&mut Vec::new()).await?;
                Ok(())
            });
        }
    });
    let (tx, rx) = MainMailbox::channel(16);
    let store = Store::open(&cfg.db_path)?;
    let channel = Arc::new(RecordingChannel::default());
    let main = build_main(&cfg, store.clone(), channel, &tx);
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let foreground = tokio::spawn(async move { main.run_serial_loop(rx, stop).await });
    let event = calendar_event("soon", None);
    tx.send(MainEvent::ReminderDue {
        trigger_at_ms: now_ms() - 1000,
        event: Box::new(event),
        lead_minutes: 10,
    })
    .await?;
    tokio::time::timeout(Duration::from_secs(3), entered.notified()).await?;
    tx.send(queue_reply(&store, "independent", "独立回复")?)
        .await?;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !store.is_outbox_sent("independent")? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let inbox = InboxClient::new(&cfg.hub);
    let failure = tokio::time::timeout(Duration::from_secs(18), inbox.healthz())
        .await?
        .unwrap_err();
    assert!(failure.to_string().contains("timed out"), "{failure:#}");
    assert!(tokio::time::timeout(Duration::from_secs(2), inbox.healthz()).await??);
    shutdown.cancel();
    foreground.await??;
    server.abort();
    Ok(())
}
