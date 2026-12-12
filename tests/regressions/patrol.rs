use std::collections::VecDeque;

use aumn_agent::mailbox::BriefingKind;
use tokio::sync::Notify;

use super::*;

#[derive(Default)]
pub(super) struct Faults {
    reports: Mutex<VecDeque<Value>>,
    inputs: Mutex<Vec<String>>,
    pause_once: AtomicBool,
    entered: Notify,
    resume: Notify,
    proposal_calls: Mutex<Vec<String>>,
    transient_title: Mutex<Option<String>>,
}

impl Faults {
    pub(super) async fn model_reply(&self, input: &str) -> String {
        self.inputs.lock().unwrap().push(input.into());
        if self.pause_once.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.resume.notified().await;
        }
        if input.contains("简报类型") {
            return if input.contains("编辑会议") {
                "今天有编辑会议"
            } else {
                "今天没有日程"
            }
            .into();
        }
        self.reports
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| report(vec![]))
            .to_string()
    }

    pub(super) fn proposal_status(&self, proposal: &Value) -> Option<StatusCode> {
        let title = proposal["title"].as_str()?;
        self.proposal_calls.lock().unwrap().push(title.into());
        let mut transient = self.transient_title.lock().unwrap();
        if transient.as_deref() == Some(title) {
            transient.take();
            return Some(StatusCode::SERVICE_UNAVAILABLE);
        }
        (proposal["category"] == "exam" || title == "Hub 拒绝的记录")
            .then_some(StatusCode::UNPROCESSABLE_ENTITY)
    }
}

fn draft(title: &str, category: &str) -> Value {
    json!({
        "title":title, "category":category, "source_inbox_id":1,
        "start_at_rfc3339":"2026-12-10 08:00", "end_at_rfc3339":"2026-12-10 08:15"
    })
}

fn report(proposals: Vec<Value>) -> Value {
    json!({"has_findings":!proposals.is_empty(), "summary_for_main":"",
           "urgent_alerts":[], "proposals":proposals, "conflicts_or_updates":[], "digest_notes":[]})
}

struct Scenario {
    state: RegressionMockState,
    cfg: AgentConfig,
    tx: MailboxSender,
    mailbox: MainMailbox,
    _tmp: TempDir,
}

impl Scenario {
    async fn new(count: i64) -> Result<Self> {
        let tmp = TempDir::new()?;
        let state = RegressionMockState::default();
        *state.codex_mode.lock().unwrap() = "patrol_recovery".into();
        let mut cfg = make_cfg(&tmp, &start_regression_server(state.clone()).await?)?;
        cfg.patrol.max_batch_events = 2;
        state
            .inbox
            .lock()
            .unwrap()
            .extend((1..=count).map(|id| make_inbox_event(id, "例行消息")));
        let (tx, mailbox) = MainMailbox::channel(32);
        Ok(Self {
            state,
            cfg,
            tx,
            mailbox,
            _tmp: tmp,
        })
    }

    fn patrol(&self) -> Result<Arc<PatrolEngine>> {
        Ok(PatrolEngine::new(
            self.cfg.clone(),
            Store::open(&self.cfg.db_path)?,
            InboxClient::new(&self.cfg.hub),
            CalClient::new(&self.cfg.cal)?,
            ModelRegistry::new(self.cfg.clone()),
            self.tx.clone(),
        ))
    }

    fn journals(&self) -> Result<i64> {
        Ok(rusqlite::Connection::open(&self.cfg.db_path)?.query_row(
            "SELECT COUNT(*) FROM pending_patrol_batches",
            [],
            |row| row.get(0),
        )?)
    }

    fn report_next(&self, report: Value) {
        self.state
            .patrol_fixture
            .reports
            .lock()
            .unwrap()
            .push_back(report);
    }
}

#[tokio::test]
async fn unsupported_category_is_validated_before_writes_and_legacy_batches_can_recover()
-> Result<()> {
    let s = Scenario::new(1).await?;
    let invalid = report(vec![
        draft("已保留的会议", "meeting"),
        draft("分类待核对", "exam"),
    ]);
    s.report_next(invalid.clone());
    let error = s
        .patrol()?
        .run_incremental_patrol("heartbeat")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("category=exam"));
    assert_eq!(s.journals()?, 0);
    assert!(
        s.state
            .patrol_fixture
            .proposal_calls
            .lock()
            .unwrap()
            .is_empty()
    );
    s.report_next(invalid.clone());
    let rerun = s
        .patrol()?
        .run_incremental_patrol("heartbeat")
        .await?
        .unwrap();
    assert_eq!(rerun.report.proposals.len(), 1);
    assert!(
        rerun.report.urgent_alerts[0]
            .reason
            .contains("category=exam")
    );
    assert_eq!(
        *s.state.patrol_fixture.proposal_calls.lock().unwrap(),
        ["已保留的会议"]
    );

    // Simulate a pre-upgrade journal which stopped after its first Hub write.
    let s = Scenario::new(1).await?;
    s.report_next(report(vec![
        draft("已保留的会议", "meeting"),
        draft("分类待核对", "class"),
    ]));
    *s.state.patrol_fixture.transient_title.lock().unwrap() = Some("分类待核对".into());
    assert!(
        s.patrol()?
            .run_incremental_patrol("heartbeat")
            .await
            .is_err()
    );
    let db = rusqlite::Connection::open(&s.cfg.db_path)?;
    assert_eq!(
        db.execute(
            "UPDATE pending_patrol_batches SET report_json=?1",
            [invalid.to_string()]
        )?,
        1
    );
    let urgent = make_inbox_event(2, "@aumn 紧急");
    s.state.inbox.lock().unwrap().push(urgent.clone());
    s.report_next(invalid);
    let engine = s.patrol()?;
    engine.notify_external_event_for_test(urgent);
    let restored = engine.run_incremental_patrol("heartbeat").await?.unwrap();
    assert_eq!(restored.to_event_id, 2);
    assert_eq!(s.journals()?, 0);
    assert_eq!(s.state.codex_calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        *s.state.patrol_fixture.proposal_calls.lock().unwrap(),
        ["已保留的会议", "分类待核对"]
    );
    let deliveries = Store::open(&s.cfg.db_path)?.list_pending_outbound_deliveries()?;
    assert_eq!(deliveries.len(), 1);
    let payload: Value = serde_json::from_str(&deliveries[0].payload_json)?;
    assert_eq!(
        payload["payload"]["created_tentative_events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        payload["payload"]["urgent_alerts"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("category=exam")
    );
    Ok(())
}

#[tokio::test]
async fn per_item_hub_validation_failure_survives_restart_and_allows_other_proposals() -> Result<()>
{
    let s = Scenario::new(1).await?;
    s.report_next(report(vec![
        draft("已保留的会议", "meeting"),
        draft("Hub 拒绝的记录", "meeting"),
        draft("稍后恢复", "meeting"),
    ]));
    *s.state.patrol_fixture.transient_title.lock().unwrap() = Some("稍后恢复".into());
    assert!(
        s.patrol()?
            .run_incremental_patrol("heartbeat")
            .await
            .is_err()
    );
    assert_eq!(s.journals()?, 1);
    let outcome = s
        .patrol()?
        .run_incremental_patrol("heartbeat")
        .await?
        .unwrap();
    assert_eq!(
        *s.state.patrol_fixture.proposal_calls.lock().unwrap(),
        ["已保留的会议", "Hub 拒绝的记录", "稍后恢复", "稍后恢复"]
    );
    assert_eq!(s.journals()?, 0);
    assert_eq!(outcome.report.proposals.len(), 2);
    assert_eq!(outcome.report.urgent_alerts.len(), 1);
    assert!(outcome.report.urgent_alerts[0].reason.contains("HTTP 422"));
    assert_eq!(s.state.codex_calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn urgent_arrival_during_the_first_model_call_preempts_an_eight_message_backlog() -> Result<()>
{
    let s = Scenario::new(8).await?;
    let engine = s.patrol()?;
    let faults = s.state.patrol_fixture.clone();
    faults.pause_once.store(true, Ordering::SeqCst);
    let heartbeat = tokio::spawn({
        let engine = engine.clone();
        async move { engine.run_incremental_patrol("heartbeat").await }
    });
    tokio::time::timeout(Duration::from_secs(5), faults.entered.notified()).await?;
    let urgent = make_inbox_event(9, "@aumn 紧急");
    s.state.inbox.lock().unwrap().push(urgent.clone());
    engine.notify_external_event_for_test(urgent);
    let breaker = tokio::spawn({
        let engine = engine.clone();
        async move { engine.run_incremental_patrol("break_glass").await }
    });
    faults.resume.notify_one();
    heartbeat.await??;
    breaker.await??;
    let first_ids: Vec<i64> = faults
        .inputs
        .lock()
        .unwrap()
        .iter()
        .map(|input| {
            input
                .split_once("[inbox_id=")
                .unwrap()
                .1
                .split_once(' ')
                .unwrap()
                .0
                .parse()
                .unwrap()
        })
        .collect();
    assert_eq!(first_ids, [1, 9, 3, 5, 7]);
    assert_eq!(
        InboxClient::new(&s.cfg.hub)
            .get_cursor(&s.cfg.hub.consumer_id)
            .await?
            .last_event_id,
        9
    );
    Ok(())
}

#[tokio::test]
async fn briefing_calendar_503_does_not_generate_or_cache_an_empty_day() -> Result<()> {
    let mut s = Scenario::new(0).await?;
    let mut meeting = calendar_event("today", None);
    meeting.title = "编辑会议".into();
    s.state.calendar.lock().unwrap().push(meeting);
    let store = Store::open(&s.cfg.db_path)?;
    let scheduler = Scheduler::new(
        s.cfg.clone(),
        store.clone(),
        CalClient::new(&s.cfg.cal)?,
        ModelRegistry::new(s.cfg.clone()),
        s.tx.clone(),
    );
    s.state.fail_calendar_read.store(true, Ordering::SeqCst);
    assert!(
        scheduler
            .generate_briefing(BriefingKind::Morning, false)
            .await
            .is_err()
    );
    assert!(s.mailbox.try_recv().is_err());
    assert!(store.list_pending_outbound_deliveries()?.is_empty());
    assert_eq!(s.state.codex_calls.load(Ordering::SeqCst), 0);
    s.state.fail_calendar_read.store(false, Ordering::SeqCst);
    let message = scheduler
        .generate_briefing(BriefingKind::Morning, false)
        .await?;
    assert!(message.contains("今天有编辑会议"));
    assert_eq!(
        scheduler
            .generate_briefing(BriefingKind::Morning, false)
            .await?,
        message
    );
    assert_eq!(store.list_pending_outbound_deliveries()?.len(), 1);
    assert_eq!(s.state.codex_calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn an_end_before_the_snapshot_start_is_reviewed_without_hiding_a_valid_room_change()
-> Result<()> {
    let s = Scenario::new(2).await?;
    let event = calendar_event("meeting", Some("301"));
    let early = jiff::Timestamp::from_millisecond(event.start_at_ms - 60_000)?.to_string();
    s.state.calendar.lock().unwrap().push(event);
    let mut verdict = report(vec![]);
    verdict["conflicts_or_updates"] = json!([
        {"existing_event_id":"meeting","existing_title":"会议","proposed_change":"提前结束",
         "source_inbox_id":1,"new_end_at_rfc3339":early},
        {"existing_event_id":"meeting","existing_title":"会议","proposed_change":"改教室",
         "source_inbox_id":2,"new_location":"506"}
    ]);
    s.report_next(verdict);
    let out = s
        .patrol()?
        .run_incremental_patrol("heartbeat")
        .await?
        .unwrap();
    assert_eq!(out.to_event_id, 2);
    assert_eq!(out.report.urgent_alerts[0].inbox_event_id, 1);
    assert_eq!(out.report.conflicts_or_updates.len(), 1);
    assert_eq!(
        out.report.conflicts_or_updates[0].new_location.as_deref(),
        Some("506")
    );
    Ok(())
}

#[tokio::test]
async fn briefing_only_folds_its_own_saved_snapshot_on_success() -> Result<()> {
    use aumn_agent::store::NewProactivityReport;
    let mut s = Scenario::new(0).await?;
    s.cfg.channels.telegram.default_chat_id = "123".into();
    let store = Store::open(&s.cfg.db_path)?;
    let defer = |id: &str, chat: &str| -> Result<()> {
        let now = aumn_agent::store::now_ms();
        store.submit_proactivity_report(
            &NewProactivityReport {
                report_id: id.into(),
                source_kind: "tracking_research".into(),
                trigger_kind: "hook".into(),
                tracked_item_id: None,
                goal_id: None,
                title: id.into(),
                report_markdown: id.into(),
                artifacts_json: "[]".into(),
                proposals_json: "[]".into(),
                appended_updates: 0,
                urgent: false,
                target_channel: Some("telegram".into()),
                target_chat_id: Some(chat.into()),
            },
            true,
            now,
        )?;
        store.commit_proactivity_report_defer(
            id,
            "briefing",
            now + 60000,
            Some("next_briefing"),
            now,
        )
    };
    let status = |id: &str| -> Result<String> {
        Ok(store.get_proactivity_report(id)?.unwrap().delivery_status)
    };
    defer("mine", "123")?;
    defer("elsewhere", "456")?;
    let build = |cfg: &AgentConfig| -> Result<_> {
        Ok(Scheduler::new(
            cfg.clone(),
            store.clone(),
            CalClient::new(&cfg.cal)?,
            ModelRegistry::new(cfg.clone()),
            s.tx.clone(),
        ))
    };
    let scheduler = build(&s.cfg)?;
    let kind = BriefingKind::Morning;
    scheduler.generate_briefing(kind, true).await?;
    assert_eq!(
        status("mine")?,
        "deferred",
        "dry-run must not consume reports"
    );
    let mut broken = s.cfg.clone();
    broken.models.worker.provider = "disabled".into();
    assert!(
        build(&broken)?
            .generate_briefing(kind, false)
            .await
            .is_err()
    );
    assert_eq!(status("mine")?, "deferred");
    assert!(store.list_pending_outbound_deliveries()?.is_empty());

    let faults = &s.state.patrol_fixture;
    faults.pause_once.store(true, Ordering::SeqCst);
    let writing = tokio::spawn(async move { scheduler.generate_briefing(kind, false).await });
    tokio::time::timeout(Duration::from_secs(5), faults.entered.notified()).await?;
    defer("arrived_later", "123")?;
    faults.resume.notify_one();
    writing.await??;
    assert_eq!(status("mine")?, "skipped");
    assert_eq!(status("arrived_later")?, "deferred");
    assert_eq!(status("elsewhere")?, "deferred");
    let inputs = faults.inputs.lock().unwrap();
    assert!(
        inputs
            .iter()
            .all(|input| input.contains("mine") && !input.contains("elsewhere"))
    );
    assert_eq!(store.list_pending_outbound_deliveries()?.len(), 1);
    Ok(())
}
