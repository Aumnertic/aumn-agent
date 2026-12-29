use super::*;

#[derive(Default)]
pub(super) struct Fixture {
    requests: Mutex<Vec<Value>>,
    response: Mutex<Option<String>>,
    hold: AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl Fixture {
    pub(super) async fn respond(&self, body: Value) -> String {
        self.requests.lock().unwrap().push(body);
        self.entered.notify_one();
        if self.hold.load(Ordering::SeqCst) {
            self.release.notified().await;
        }
        self.response
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| r#"{"allow":true,"reason":"fixture authorized"}"#.into())
    }
}

fn event(rec: &InboundUpdateRecord) -> MainEvent {
    MainEvent::UserChat {
        channel: rec.channel.clone(),
        chat_id: rec.chat_id.clone(),
        user_id: rec.user_id.clone(),
        text: rec.payload_text.clone(),
        inbound_update_id: Some(rec.update_id),
    }
}

#[tokio::test]
async fn temporary_review_failure_resumes_the_same_tool_and_denial_survives_takeover() -> Result<()>
{
    let tmp = TempDir::new()?;
    let st = RegressionMockState::default();
    let base = start_regression_server(st.clone()).await?;
    let mut cfg = make_cfg(&tmp, &base)?;
    cfg.models.main_fallback = Some(aumn_agent::config::ModelRouteConfig {
        provider: "codex_oauth".into(),
        model: "gpt-6.2-sol".into(),
        ..Default::default()
    });
    *st.gemini_mode.lock().unwrap() = "failover_shell".into();
    *st.codex_mode.lock().unwrap() = "repeat_after_failover".into();
    *st.review.response.lock().unwrap() = Some("malformed".into());
    st.model_faults.fail_final_503.store(true, Ordering::SeqCst);
    let store = Store::open(&cfg.db_path)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let channel = Arc::new(RecordingChannel::default());
    let rec = inbound(47, "message", "只看 diff，不做改动");
    store.enqueue_inbound_update(&rec)?;
    let main = build_main(&cfg, store.clone(), channel.clone(), &tx);
    assert!(main.handle_event(event(&rec)).await.is_err());
    assert!(store.is_inbound_update_pending("telegram", 47)?);
    assert!(
        channel
            .sent_texts
            .lock()
            .unwrap()
            .iter()
            .any(|(_, s)| s.contains("审批暂不可用"))
    );
    assert!(!tmp.path().join("writes.txt").exists());
    // A malformed verdict is unavailable, so both the worker and fallback are tried.
    let unavailable_review_requests = st.review.requests.lock().unwrap().len();
    assert_eq!(unavailable_review_requests, 2);
    drop(main);
    drop(store);
    let store = Store::open(&cfg.db_path)?;
    *st.review.response.lock().unwrap() =
        Some(r#"{"allow":false,"reason":"只授权查看 diff"}"#.into());
    let main = build_main(&cfg, store.clone(), channel, &tx);
    main.handle_event(event(&rec)).await?;
    assert!(!tmp.path().join("writes.txt").exists());
    // The resumed call is denied by the first reviewer; no fallback review may run.
    assert_eq!(
        st.review.requests.lock().unwrap().len(),
        unavailable_review_requests + 1
    );
    assert!(
        st.model_faults
            .fallback_requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .to_string()
            .contains("只授权查看 diff")
    );
    assert!(!store.is_inbound_update_pending("telegram", 47)?);
    Ok(())
}

#[tokio::test]
async fn stop_cancels_a_pending_reviewer_before_any_process_starts() -> Result<()> {
    let tmp = TempDir::new()?;
    let st = RegressionMockState::default();
    let base = start_regression_server(st.clone()).await?;
    let mut cfg = make_cfg(&tmp, &base)?;
    cfg.channels.telegram = TelegramConfig {
        enabled: true,
        api_base_url: base,
        bot_token: Some("test_token".into()),
        allowed_user_ids: vec![777],
        poll_timeout_secs: 0,
        default_chat_id: "10001".into(),
    };
    *st.gemini_mode.lock().unwrap() = "failover_shell".into();
    st.review.hold.store(true, Ordering::SeqCst);
    let store = Store::open(&cfg.db_path)?;
    let (tx, mut rx) = MainMailbox::channel(16);
    let tg = Arc::new(TelegramChannel::new(
        cfg.channels.telegram.clone(),
        store.clone(),
    ));
    let main = build_main(&cfg, store.clone(), tg.clone(), &tx);
    let router = Arc::new(CardRouter::new(
        store.clone(),
        CalClient::new(&cfg.cal)?,
        &cfg.timezone,
    ));
    let message = |id, text: &str| json!({"update_id":id,"message":{"message_id":id,"chat":{"id":10001},"from":{"id":777},"text":text}});
    st.tg_updates
        .lock()
        .unwrap()
        .push(message(1, "执行写入测试"));
    let stop = CancellationToken::new();
    let poller = tokio::spawn(tg.run_inbound_loop(tx, router, stop.clone()));
    let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await?
        .unwrap();
    let turn = tokio::spawn(async move { main.handle_event(event).await });
    tokio::time::timeout(Duration::from_secs(3), st.review.entered.notified()).await?;
    st.tg_updates.lock().unwrap().push(message(2, "/stop"));
    tokio::time::timeout(Duration::from_secs(3), turn).await???;
    assert!(!store.is_inbound_update_pending("telegram", 1)?);
    st.review.release.notify_one();
    stop.cancel();
    poller.await??;
    assert!(!tmp.path().join("writes.txt").exists());
    Ok(())
}

#[tokio::test]
async fn reviewer_timeout_keeps_the_call_pending_without_a_started_receipt() -> Result<()> {
    let tmp = TempDir::new()?;
    let st = RegressionMockState::default();
    let base = start_regression_server(st.clone()).await?;
    let cfg = make_cfg(&tmp, &base)?;
    *st.gemini_mode.lock().unwrap() = "failover_shell".into();
    st.review.hold.store(true, Ordering::SeqCst);
    let store = Store::open(&cfg.db_path)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let channel = Arc::new(RecordingChannel::default());
    let main = build_main(&cfg, store.clone(), channel.clone(), &tx);
    let rec = inbound(48, "message", "运行本地测试");
    store.enqueue_inbound_update(&rec)?;
    let turn = tokio::spawn(async move { main.handle_event(event(&rec)).await });
    tokio::time::timeout(Duration::from_secs(3), st.review.entered.notified()).await?;
    let error = tokio::time::timeout(Duration::from_secs(20), turn)
        .await??
        .unwrap_err();
    assert!(format!("{error:#}").contains("审批暂不可用"));
    st.review.release.notify_one();
    assert!(store.is_inbound_update_pending("telegram", 48)?);
    let receipts:i64 = rusqlite::Connection::open(&cfg.db_path)?.query_row(
        "SELECT count(*) FROM inbound_tool_results WHERE operation_key GLOB 'inbound:telegram:48:*:review'", [], |r| r.get(0))?;
    assert_eq!(receipts, 0);
    assert!(!tmp.path().join("writes.txt").exists());
    Ok(())
}

#[tokio::test]
async fn recovered_tools_are_assembled_with_the_narrower_workspace_mode() -> Result<()> {
    use aumn_agent::config::MainMode::{FullAccess, WorkspaceWrite};
    for (first, current) in [(WorkspaceWrite, FullAccess), (FullAccess, WorkspaceWrite)] {
        let tmp = TempDir::new()?;
        let st = RegressionMockState::default();
        let base = start_regression_server(st.clone()).await?;
        let mut cfg = make_cfg(&tmp, &base)?;
        cfg.workspace.main_mode = first;
        let store = Store::open(&cfg.db_path)?;
        let (tx, _rx) = MainMailbox::channel(16);
        let channel = Arc::new(RecordingChannel::default());
        let rec = inbound(80, "message", "检查本地状态");
        store.enqueue_inbound_update(&rec)?;
        st.fail_next_gemini_user_turn.store(true, Ordering::SeqCst);
        let main = build_main(&cfg, store.clone(), channel.clone(), &tx);
        assert!(main.handle_event(event(&rec)).await.is_err());
        drop(main);
        cfg.workspace.main_mode = current;
        let main = build_main(&cfg, store.clone(), channel, &tx);
        main.handle_event(event(&rec)).await?;
        let requests = st.gemini_requests.lock().unwrap();
        let tools = requests.last().unwrap()["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap();
        for name in ["shell", "read", "write", "edit"] {
            let tool = tools.iter().find(|t| t["name"] == name).unwrap();
            assert!(
                tool["description"]
                    .as_str()
                    .unwrap()
                    .contains("configured workspace roots")
            );
        }
        assert!(!store.is_inbound_update_pending("telegram", 80)?);
    }
    Ok(())
}
