use super::*;
use aumn_agent::channels::encode_card_callback;
use aumn_agent::mailbox::{ConflictUpdateItem, PatrolEscalationPayload};

#[tokio::test]
async fn host_reconciles_an_unacknowledged_write_without_a_model_retry() -> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let cfg = make_cfg(&tmp, &start_regression_server(state.clone()).await?)?;
    let store = Store::open(&cfg.db_path)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let channel = Arc::new(RecordingChannel::default());
    let main = build_main(&cfg, store.clone(), channel.clone(), &tx);
    *state.gemini_mode.lock().unwrap() = "create_confirmed_run".into();
    state.lose_direct_response.store(true, Ordering::SeqCst);
    state.fail_calendar_read_once.store(true, Ordering::SeqCst);
    store.enqueue_inbound_update(&inbound(1, "message", "加个夜跑日程"))?;
    main.handle_event(MainEvent::UserChat {
        channel: "telegram".into(),
        chat_id: "10001".into(),
        user_id: "777".into(),
        text: "加个夜跑日程".into(),
        inbound_update_id: Some(1),
    })
    .await?;
    assert!(store.list_pending_inbound_updates("telegram")?.is_empty());
    let model_requests = state.gemini_requests.lock().unwrap();
    assert_eq!(model_requests.len(), 2);
    assert!(
        model_requests[1]["contents"]
            .to_string()
            .contains("direct_1")
    );
    assert_eq!(state.direct_keys.lock().unwrap().len(), 1);
    assert_eq!(state.calendar.lock().unwrap().len(), 1);
    assert_eq!(channel.sent_cards.lock().unwrap().len(), 1);
    let texts = channel.sent_texts.lock().unwrap();
    assert!(texts.last().unwrap().1.contains("direct_1"));
    assert!(texts.last().unwrap().1.contains("已确认"));
    Ok(())
}

#[tokio::test]
async fn two_distinct_creates_in_a_turn_have_separate_receipts() -> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let cfg = make_cfg(&tmp, &start_regression_server(state.clone()).await?)?;
    let store = Store::open(&cfg.db_path)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let channel = Arc::new(RecordingChannel::default());
    *state.gemini_mode.lock().unwrap() = "two_direct".into();
    store.enqueue_inbound_update(&inbound(3, "message", "连着两天夜跑"))?;
    build_main(&cfg, store.clone(), channel.clone(), &tx)
        .handle_event(MainEvent::UserChat {
            channel: "telegram".into(),
            chat_id: "10001".into(),
            user_id: "777".into(),
            text: "连着两天夜跑".into(),
            inbound_update_id: Some(3),
        })
        .await?;
    let keys = state.direct_keys.lock().unwrap();
    assert_eq!(keys.len(), 2);
    assert_ne!(keys[0], keys[1]);
    assert_eq!(channel.sent_cards.lock().unwrap().len(), 2);
    Ok(())
}

fn change(id: &str, fields: Value) -> ConflictUpdateItem {
    let mut item =
        json!({"existing_event_id": id, "existing_title":"组会", "proposed_change":"会议调整"});
    for (key, value) in fields.as_object().unwrap() {
        item[key] = value.clone();
    }
    serde_json::from_value(item).unwrap()
}

#[tokio::test]
async fn an_upgraded_pending_request_keeps_its_original_external_id() -> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let cfg = make_cfg(&tmp, &start_regression_server(state.clone()).await?)?;
    let store = Store::open(&cfg.db_path)?;
    let (tx, _rx) = MainMailbox::channel(16);
    let channel = Arc::new(RecordingChannel::default());
    let id = 4;
    let key = "inbound:telegram:4:calendar:old_raw_args_digest";
    let start = aumn_agent::tools::parse_flexible_time_ms("2026-12-07 20:00", &cfg.timezone)?;
    let mut event = calendar_event("pre-upgrade", Some("操场"));
    event.external_id = Some(key.into());
    event.title = "夜跑".into();
    event.start_at_ms = start;
    event.end_at_ms = start + 3_600_000;
    state.calendar.lock().unwrap().push(event);
    let write = json!({"Create": {
        "external_id":key, "title":"夜跑", "location":"操场", "category":"personal", "event_kind":"span",
        "start_at_ms":start, "end_at_ms":start + 3_600_000, "timezone":cfg.timezone, "reminders_minutes":[15]
    }});
    rusqlite::Connection::open(&cfg.db_path)?.execute(
        "INSERT INTO inbound_tool_results(operation_key,result_json) VALUES(?1,?2)",
        rusqlite::params![format!("{key}:request"), write.to_string()],
    )?;
    store.enqueue_inbound_update(&inbound(id, "message", "加个夜跑日程"))?;
    *state.gemini_mode.lock().unwrap() = "repeat_direct".into();
    build_main(&cfg, store, channel.clone(), &tx)
        .handle_event(MainEvent::UserChat {
            channel: "telegram".into(),
            chat_id: "10001".into(),
            user_id: "777".into(),
            text: "加个夜跑日程".into(),
            inbound_update_id: Some(id),
        })
        .await?;
    assert!(state.direct_keys.lock().unwrap().is_empty());
    assert_eq!(state.calendar.lock().unwrap().len(), 1);
    assert_eq!(channel.sent_cards.lock().unwrap().len(), 1);
    Ok(())
}

#[tokio::test]
async fn interrupted_confirmation_recovers_original_revision_and_retries_telegram_429() -> Result<()>
{
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let url = start_regression_server(state.clone()).await?;
    let cfg = make_cfg(&tmp, &url)?;
    let store = Store::open(&cfg.db_path)?;
    let hub = HubClient::new(&cfg.hub);
    let channel = TelegramChannel::new(
        TelegramConfig {
            enabled: true,
            bot_token: Some("test_token".into()),
            api_base_url: url,
            allowed_user_ids: vec![777],
            default_chat_id: "10001".into(),
            poll_timeout_secs: 0,
        },
        store.clone(),
    );
    let (tx, _rx) = MainMailbox::channel(16);
    let router = || {
        CardRouter::new(
            Store::open(&cfg.db_path).unwrap(),
            hub.clone(),
            &cfg.timezone,
        )
    };
    let id = "m1";
    state
        .calendar
        .lock()
        .unwrap()
        .push(calendar_event(id, Some("301")));
    let room = change(id, json!({"new_location":"506"}));
    let card = router()
        .send_conflict_update_card(&channel, "10001", "room", &room)
        .await?;
    let confirm = encode_card_callback(&card, "ok");
    state.lose_patch_response.store(true, Ordering::SeqCst);
    assert!(
        router()
            .handle_callback(&channel, "777", &confirm, &tx)
            .await
            .is_err()
    );
    assert_eq!(hub.get_calendar_event(id).await?.version, 2);
    assert_eq!(store.get_channel_card(&card)?.unwrap().status, "open");
    state.lose_edit_once.store(true, Ordering::SeqCst);
    assert!(
        router()
            .handle_callback(&channel, "777", &confirm, &tx)
            .await
            .is_err()
    );
    assert_eq!(store.get_channel_card(&card)?.unwrap().target_version, 2);
    router()
        .handle_callback(&channel, "777", &confirm, &tx)
        .await?;
    assert_eq!(state.patch_bodies.lock().unwrap().len(), 1);
    let undo = {
        let edits = state.tg_edits.lock().unwrap();
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0], edits[1], "replay the same desired edit");
        edits[1]["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    // A v5 row can already be confirmed locally without any recorded Telegram edit.
    let old = store.get_channel_card(&card)?.unwrap();
    let mut legacy: Value = serde_json::from_str(&old.payload_json)?;
    legacy.as_object_mut().unwrap().remove("displayed_status");
    store.update_channel_card_state(
        &card,
        "confirmed",
        Some(old.target_version),
        &legacy.to_string(),
    )?;
    router()
        .handle_callback(&channel, "777", &confirm, &tx)
        .await?;
    assert_eq!(state.tg_edits.lock().unwrap().len(), 3);
    assert_eq!(state.patch_bodies.lock().unwrap().len(), 1);
    router()
        .handle_callback(&channel, "777", &undo, &tx)
        .await?;
    let current = hub.get_calendar_event(id).await?;
    assert_eq!(current.location.as_deref(), Some("301"));
    assert_eq!(current.version, 3);

    let card = router()
        .send_conflict_update_card(&channel, "10001", "room-later-change", &room)
        .await?;
    let confirm = encode_card_callback(&card, "ok");
    state.lose_patch_response.store(true, Ordering::SeqCst);
    assert!(
        router()
            .handle_callback(&channel, "777", &confirm, &tx)
            .await
            .is_err()
    );
    {
        let mut events = state.calendar.lock().unwrap();
        events[0].location = Some("708".into());
        events[0].version += 1;
    }
    let msg = router()
        .handle_callback(&channel, "777", &confirm, &tx)
        .await?;
    assert!(msg.contains("过期"));
    assert_eq!(
        hub.get_calendar_event(id).await?.location.as_deref(),
        Some("708")
    );
    Ok(())
}

#[tokio::test]
async fn an_invalid_legacy_conflict_and_missing_target_do_not_block_its_siblings() -> Result<()> {
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let cfg = make_cfg(&tmp, &start_regression_server(state.clone()).await?)?;
    let store = Store::open(&cfg.db_path)?;
    let channel = Arc::new(RecordingChannel::default());
    let (tx, _rx) = MainMailbox::channel(16);
    let id = "room";
    state
        .calendar
        .lock()
        .unwrap()
        .push(calendar_event(id, Some("301")));
    build_main(&cfg, store, channel.clone(), &tx)
        .handle_event(MainEvent::PatrolEscalation {
            run_id: "old-outbox".into(),
            delivery_id: None,
            trigger_kind: "heartbeat".into(),
            payload: PatrolEscalationPayload {
                summary_for_main: "会议调整".into(),
                urgent_alerts: vec![],
                created_tentative_events: vec![],
                conflicts_or_updates: vec![
                    change(id, json!({"new_end_at_rfc3339":"2020-01-01 10:00"})),
                    change("deleted", json!({"new_location":"410"})),
                    change(id, json!({"new_location":"506"})),
                ],
            },
        })
        .await?;
    let sent = channel.sent_cards.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(
        sent[0].1.rows[0]
            .iter()
            .all(|b| !b.callback_data.ends_with(":ok"))
    );
    assert!(sent[1].1.text.contains("506") && sent[1].1.rows[0][0].callback_data.ends_with(":ok"));
    Ok(())
}
