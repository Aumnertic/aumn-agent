use super::*;

fn message(id: i64, owner: i64, kind: &str, caption: &str, group: Option<&str>) -> Value {
    let file = format!("{kind}-{id}");
    let mut message = json!({"message_id":id,"from":{"id":owner},"chat":{"id":10001,"type":"private"},
        "caption":caption,"media_group_id":group});
    message[kind] = match kind {
        "photo" => {
            json!([{"file_id":"thumbnail","width":5,"height":5},{"file_id":file,"width":100,"height":100}])
        }
        "document" => {
            json!({"file_id":file,"file_name":if id % 2==0 { "../original.jpg" } else { "../会议.pdf" },
            "mime_type":if id % 2==0 {"image/jpeg"} else {"application/pdf"}})
        }
        "audio" => json!({"file_id":file,"file_name":"music.mp3","mime_type":"audio/mpeg"}),
        _ => json!({"file_id":file}),
    };
    json!({"update_id":id,"message":message})
}

#[tokio::test]
async fn forwarded_album_keeps_caption_provenance_and_excess_media_on_disk() -> Result<()> {
    use aumn_agent::tools::WorkspacePolicy;
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let url = start_regression_server(state.clone()).await?;
    let cfg = make_cfg(&tmp, &url)?;
    let store = Store::open(&cfg.db_path)?;
    let channel = Arc::new(TelegramChannel::new(
        TelegramConfig {
            enabled: true,
            api_base_url: url,
            bot_token: Some("test_token".into()),
            allowed_user_ids: vec![777],
            poll_timeout_secs: 0,
            default_chat_id: "10001".into(),
        },
        store.clone(),
    ));
    let origin =
        json!({"type":"hidden_user", "date":1700000000, "sender_user_name":"Original sender"});
    let mut first = message(31, 777, "video", "收到的视频", Some("large-album"));
    first["message"]["video"]["file_id"] = json!("large-video-first");
    let mut forwarded = message(32, 777, "video", "原始发送者的说明", Some("large-album"));
    forwarded["message"]["video"]["file_id"] = json!("large-video-forwarded");
    forwarded["message"]["forward_origin"] = origin.clone();
    state.tg_updates.lock().unwrap().extend([first, forwarded]);
    let cards = Arc::new(CardRouter::new(
        store.clone(),
        CalClient::new(&cfg.cal)?,
        &cfg.timezone,
    ));
    let (tx, mut rx) = MainMailbox::channel(8);
    let shutdown = CancellationToken::new();
    let poller = tokio::spawn(
        channel
            .clone()
            .run_inbound_loop(tx, cards, shutdown.clone()),
    );
    let event = tokio::time::timeout(Duration::from_secs(6), rx.recv()).await;
    shutdown.cancel();
    poller.await??;
    assert!(
        matches!(event?, Some(MainEvent::UserChat { text, inbound_update_id: Some(31), .. }) if text == "收到的视频")
    );
    let policy = WorkspacePolicy::foreground(&cfg, cfg.workspace.main_mode);
    for _ in 0..2 {
        let files = channel.attachments(31, &policy).await?;
        assert_eq!(files.len(), 2);
        assert!(files[0].content.is_some());
        assert!(files[1].content.is_none());
        assert_eq!(files[1].caption, "原始发送者的说明");
        assert_eq!(files[1].forward_origin.as_ref(), Some(&origin));
        assert!(
            files[1]
                .inline_notice
                .as_deref()
                .unwrap()
                .contains("已保存在工作区")
        );
        assert_eq!(
            fs::metadata(files[1].path.as_ref().unwrap())?.len(),
            11 * 1024 * 1024
        );
    }
    assert_eq!(
        state.tg_files.lock().unwrap().len(),
        2,
        "second load must use the saved files"
    );
    Ok(())
}

#[tokio::test]
async fn durable_album_downloads_native_media_and_keeps_documents_as_paths_during_takeover()
-> Result<()> {
    let tmp = TempDir::new()?;
    let primary = RegressionMockState::default();
    let fallback = RegressionMockState::default();
    let url = start_regression_server(primary.clone()).await?;
    let backup = start_regression_server(fallback.clone()).await?;
    let mut cfg = make_cfg(&tmp, &url)?;
    cfg.channels.telegram = TelegramConfig {
        enabled: true,
        api_base_url: url,
        bot_token: Some("test_token".into()),
        allowed_user_ids: vec![777],
        poll_timeout_secs: 0,
        default_chat_id: "10001".into(),
    };
    cfg.models.main_fallback = Some(aumn_agent::config::ModelRouteConfig {
        provider: "codex_oauth".into(),
        model: "gpt-6.2-sol".into(),
        ..Default::default()
    });
    cfg.models.worker.codex_endpoint = format!("{backup}/backend-api/codex/responses");
    *fallback.codex_mode.lock().unwrap() = "main_fallback".into();
    let store = Store::open(&cfg.db_path)?;
    let (tx, mut rx) = MainMailbox::channel(16);
    let poll = |store: Store, shutdown: CancellationToken| -> Result<_> {
        let router = Arc::new(CardRouter::new(
            store.clone(),
            CalClient::new(&cfg.cal)?,
            &cfg.timezone,
        ));
        let channel = Arc::new(TelegramChannel::new(cfg.channels.telegram.clone(), store));
        Ok(tokio::spawn(channel.run_inbound_loop(
            tx.clone(),
            router,
            shutdown,
        )))
    };
    let first = CancellationToken::new();
    primary.tg_updates.lock().unwrap().extend([
        message(10, 999, "photo", "unauthorized", Some("album")),
        message(11, 777, "photo", "请看这些附件", Some("album")),
    ]);
    let poller = poll(store.clone(), first.clone())?;
    tokio::time::timeout(Duration::from_secs(3), async {
        while store.get_kv("telegram.update_offset").unwrap().as_deref() != Some("12") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    first.cancel();
    poller.await??;
    drop(store);
    let store = Store::open(&cfg.db_path)?;
    primary.tg_updates.lock().unwrap().extend([
        message(12, 777, "voice", "", Some("album")),
        message(13, 777, "audio", "音乐", Some("album")),
        message(14, 777, "video", "", Some("album")),
        message(15, 777, "video_note", "", Some("album")),
        message(16, 777, "document", "原图", Some("album")),
        message(17, 777, "document", "PDF", Some("album")),
    ]);
    let shutdown = CancellationToken::new();
    let poller = poll(store.clone(), shutdown.clone())?;
    let event = tokio::time::timeout(Duration::from_secs(6), rx.recv())
        .await?
        .unwrap();
    assert!(
        matches!(&event,MainEvent::UserChat{inbound_update_id:Some(11),text,..} if text=="请看这些附件\n音乐\n原图\nPDF")
    );
    shutdown.cancel();
    poller.await??;
    assert_eq!(store.list_pending_inbound_updates("telegram")?.len(), 1);
    let channel = Arc::new(TelegramChannel::new(
        cfg.channels.telegram.clone(),
        store.clone(),
    ));
    let main = build_main(&cfg, store.clone(), channel, &tx);
    // Force takeover after the primary already received the album and called a tool.
    *primary.gemini_mode.lock().unwrap() = "failover_read".into();
    primary
        .model_faults
        .fail_final_503
        .store(true, Ordering::SeqCst);
    main.handle_event(event).await?;
    assert_eq!(
        primary.tg_files.lock().unwrap().as_slice(),
        [
            "photo-11",
            "voice-12",
            "audio-13",
            "video-14",
            "video_note-15",
            "document-16",
            "document-17"
        ]
    );
    for req in primary.gemini_requests.lock().unwrap().iter() {
        let parts = req["contents"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["parts"].as_array().unwrap())
            .collect::<Vec<_>>();
        let blocks: Vec<_> = parts
            .iter()
            .filter_map(|p| p.get("inlineData").or_else(|| p.get("inline_data")))
            .collect();
        assert_eq!(blocks.len(), 5, "{req}");
        let bytes = |block: &Value| {
            base64::prelude::BASE64_STANDARD
                .decode(block["data"].as_str().unwrap())
                .unwrap()
        };
        assert_eq!(
            blocks.iter().map(|b| bytes(b)).collect::<Vec<_>>(),
            [
                "photo-11",
                "voice-12",
                "audio-13",
                "video-14",
                "video_note-15"
            ]
            .map(str::as_bytes)
        );
        assert!(
            req.to_string().contains("请看这些附件") && req.to_string().contains("application/pdf")
        );
    }
    for (id, name) in [(16, "original.jpg"), (17, "会议.pdf")] {
        let path = tmp
            .path()
            .join(format!("attachments/telegram/10001/{id}/{name}"));
        assert_eq!(fs::read_to_string(path)?, format!("document-{id}"));
    }
    let requests = fallback.model_faults.fallback_requests.lock().unwrap();
    let encoded = requests[0]["input"].to_string();
    assert!(encoded.contains("input_image") && encoded.contains("请看这些附件"));
    assert!(!encoded.contains("input_audio") && !encoded.contains("input_video"));
    let messages = primary.tg_sent_messages.lock().unwrap();
    let delivered = messages
        .iter()
        .find_map(|m| {
            m["text"]
                .as_str()
                .filter(|s| s.contains("当前模型未能读取附件"))
        })
        .unwrap();
    for name in [
        "voice-12.ogg",
        "music.mp3",
        "video-14.mp4",
        "video_note-15.mp4",
    ] {
        assert!(delivered.contains(name), "{delivered}");
    }
    assert!(!delivered.contains("会议.pdf"));
    assert!(!store.is_inbound_update_pending("telegram", 11)?);
    Ok(())
}
