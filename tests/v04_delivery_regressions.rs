use std::collections::HashSet;

use anyhow::Result;
use aumn_agent::store::{ScheduleJobPatch, ScheduledJobRecord, Store, occurrence_id_for};

const START: i64 = 1_800_000_000_000;
const DUE: i64 = START + 60_000;

fn one_shot(store: &Store) -> Result<String> {
    let job = ScheduledJobRecord {
        job_id: "call".into(),
        version: 1,
        title: "call".into(),
        body: "call today".into(),
        owner: "user".into(),
        schedule_kind: "once".into(),
        schedule_expr: DUE.to_string(),
        timezone_ref: "@user.current".into(),
        timing_mode: "exact".into(),
        window_mins: 0,
        prep_lead_mins: 0,
        missed_policy: "grace".into(),
        grace_mins: 15,
        target_channel: Some("telegram".into()),
        target_chat_id: Some("123".into()),
        tracked_item_id: None,
        enabled: true,
        status: "active".into(),
        status_reason: None,
        timeout_secs: 60,
        max_retries: 1,
        next_planned_at_ms: None,
        next_worker_at_ms: None,
        next_deliver_at_ms: None,
        next_resolved_tz: None,
        created_at_ms: START,
        updated_at_ms: START,
    };
    store.create_scheduled_job(&job, "UTC")?;
    assert_eq!(
        store.enqueue_due_scheduled_jobs("UTC", &HashSet::new(), DUE)?,
        1
    );
    Ok(occurrence_id_for(&job.job_id, DUE))
}

fn reschedule(store: &Store) -> Result<()> {
    store.update_scheduled_job(
        "call",
        &ScheduleJobPatch {
            schedule_expr: Some((DUE + 60_000).to_string()),
            ..Default::default()
        },
        "UTC",
        DUE + 1,
    )?;
    Ok(())
}

#[test]
fn rescheduling_while_selector_runs_discards_old_decisions() -> Result<()> {
    for decision in ["notify", "skip", "defer"] {
        let store = Store::open_in_memory()?;
        let id = one_shot(&store)?;
        let (_, _, token) = store
            .claim_job_occurrence_for_worker(&id, 60_000, DUE)?
            .unwrap();
        assert!(store.submit_job_worker_report(&id, &token, "old", DUE)?);
        reschedule(&store)?;
        match decision {
            "notify" => {
                assert!(
                    store
                        .commit_scheduled_report_notify(
                            &id,
                            "late",
                            Some("telegram".into()),
                            Some("123".into()),
                            None,
                            vec!["old".into()],
                            None,
                            DUE + 2
                        )?
                        .is_none()
                );
            }
            "skip" => store.commit_scheduled_report_skip(&id, "late", false, DUE + 2)?,
            _ => store.commit_scheduled_report_defer(&id, "late", DUE + 500, None, DUE + 2)?,
        }
        assert_eq!(
            store.get_job_worker_report(&id)?.unwrap().delivery_status,
            "aborted"
        );
        assert!(store.list_pending_outbound_deliveries()?.is_empty());
        assert_eq!(store.get_scheduled_job("call")?.unwrap().status, "active");
        assert_eq!(
            store.enqueue_due_scheduled_jobs("UTC", &HashSet::new(), DUE + 60_000)?,
            1
        );
    }
    Ok(())
}

#[test]
fn failed_old_worker_cannot_complete_rescheduled_reminder() -> Result<()> {
    let store = Store::open_in_memory()?;
    let id = one_shot(&store)?;
    let (_, _, token) = store
        .claim_job_occurrence_for_worker(&id, 60_000, DUE)?
        .unwrap();
    reschedule(&store)?;
    store.fail_job_occurrence_attempt(&id, &token, "late timeout", 1, DUE + 2)?;
    assert_eq!(store.get_scheduled_job("call")?.unwrap().status, "active");
    assert_eq!(store.get_job_occurrence(&id)?.unwrap().status, "cancelled");
    Ok(())
}

#[test]
fn timezone_change_preserves_due_absolute_reminder() -> Result<()> {
    let store = Store::open_in_memory()?;
    let id = one_shot(&store)?;
    store.update_user_current_timezone("Asia/Tokyo", DUE + 1)?;
    store.recover_scheduled_occurrences_and_reports(DUE + 2)?;
    assert!(
        store
            .claim_job_occurrence_for_worker(&id, 60_000, DUE + 3)?
            .is_some()
    );
    Ok(())
}

#[test]
fn recurring_workers_and_research_heartbeats_do_not_overlap() -> Result<()> {
    use aumn_agent::store::NewWakeupEvent;
    let store = Store::open_in_memory()?;
    one_shot(&store)?;
    let job = store.update_scheduled_job(
        "call",
        &ScheduleJobPatch {
            schedule_kind: Some("cron".into()),
            schedule_expr: Some("* * * * *".into()),
            ..Default::default()
        },
        "UTC",
        DUE + 1,
    )?;
    let next = job.next_planned_at_ms.unwrap();
    store.enqueue_due_scheduled_jobs("UTC", &HashSet::new(), next)?;
    let worker = store
        .claim_next_wakeup_event(next, false, 180_000)?
        .unwrap();
    let id = occurrence_id_for("call", next);
    let (_, _, token) = store
        .claim_job_occurrence_for_worker(&id, 180_000, next)?
        .unwrap();
    store.enqueue_due_scheduled_jobs("UTC", &HashSet::new(), next + 60_000)?;
    assert!(
        store
            .claim_next_wakeup_event(next + 60_000, false, 180_000)?
            .is_none()
    );

    let heartbeat = |n| NewWakeupEvent {
        event_id: format!("proactive_research:{n}"),
        source_kind: "timer_task".into(),
        priority: 30,
        channel: None,
        chat_id: None,
        coalesce_key: Some("proactive_research:heartbeat".into()),
        respect_quiet: false,
        payload_json: "{}".into(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(next),
    };
    store.enqueue_wakeup_event(&heartbeat(1))?;
    let first = store
        .claim_next_wakeup_event(next + 60_000, false, 180_000)?
        .unwrap();
    assert_eq!(first.event_id, heartbeat(1).event_id);
    store.enqueue_wakeup_event(&heartbeat(2))?;
    assert!(
        store
            .claim_next_wakeup_event(next + 60_000, false, 180_000)?
            .is_none()
    );
    store.submit_job_worker_report(&id, &token, "ready", next + 61_000)?;
    store.complete_wakeup_event(&worker.event_id, worker.claim_token.as_deref().unwrap())?;
    let claim = || store.claim_next_wakeup_event(next + 61_000, false, 180_000);
    assert!(claim()?.unwrap().event_id.starts_with("job_delivery:"));
    assert!(claim()?.unwrap().event_id.starts_with("job_worker:"));
    store.complete_wakeup_event(&first.event_id, first.claim_token.as_deref().unwrap())?;
    assert_eq!(claim()?.unwrap().event_id, heartbeat(2).event_id);
    Ok(())
}

#[test]
fn restart_preserves_defer_deadline_without_creating_a_second_hook_selector() -> Result<()> {
    use aumn_agent::store::{NewProactivityReport, NewWakeupEvent};
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("agent.db");
    let store = Store::open(&db)?;
    let id = one_shot(&store)?;
    let worker = store.claim_next_wakeup_event(DUE, false, 60_000)?.unwrap();
    let (_, _, token) = store
        .claim_job_occurrence_for_worker(&id, 60_000, DUE)?
        .unwrap();
    store.submit_job_worker_report(&id, &token, "ready", DUE)?;
    store.complete_wakeup_event(&worker.event_id, worker.claim_token.as_deref().unwrap())?;
    let deadline = DUE + 60_000;
    store.claim_next_wakeup_event(DUE, false, 60_000)?.unwrap();
    store.commit_scheduled_report_defer(&id, "later", deadline, None, DUE)?;
    store.enqueue_wakeup_event(&NewWakeupEvent {
        event_id: "handoff:run".into(),
        source_kind: "worker_handoff".into(),
        priority: 80,
        channel: None,
        chat_id: None,
        coalesce_key: None,
        respect_quiet: false,
        payload_json: "{}".into(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(DUE),
    })?;
    store.claim_next_wakeup_event(DUE, false, 60_000)?.unwrap();
    let report_id = "hook_handoff_run";
    store.submit_proactivity_report(
        &NewProactivityReport {
            report_id: report_id.into(),
            source_kind: "hook_handoff".into(),
            trigger_kind: "hook:test".into(),
            tracked_item_id: None,
            goal_id: None,
            title: "title".into(),
            report_markdown: "report".into(),
            artifacts_json: "[]".into(),
            proposals_json: "[]".into(),
            appended_updates: 0,
            urgent: false,
            target_channel: None,
            target_chat_id: None,
        },
        false,
        DUE,
    )?;
    store.commit_proactivity_report_defer(report_id, "later", deadline, None, DUE)?;
    // Crash between persisting both decisions and releasing the wakeup leases.
    drop(store);
    let store = Store::open(&db)?;
    store.mark_stale_processing_on_startup(DUE + 1)?;
    store.recover_scheduled_occurrences_and_reports(DUE + 1)?;
    assert!(
        store
            .claim_next_wakeup_event(deadline - 1, false, 60_000)?
            .is_none()
    );
    assert_eq!(store.list_wakeup_events(Some("pending"), 10)?.len(), 2);
    assert!(
        store
            .claim_next_wakeup_event(deadline, false, 60_000)?
            .is_some()
    );
    Ok(())
}

#[test]
fn schema_16_upgrade_preserves_pending_reminder_and_its_report() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("agent.db");
    let store = Store::open(&path)?;
    let id = one_shot(&store)?;
    let (_, _, token) = store
        .claim_job_occurrence_for_worker(&id, 60_000, DUE)?
        .unwrap();
    store.submit_job_worker_report(&id, &token, "call today", DUE)?;
    drop(store);
    let db = rusqlite::Connection::open(&path)?;
    db.execute_batch(
        "DROP TABLE tracking_research_updates;
         ALTER TABLE subagent_tasks DROP COLUMN backend;
         DROP TABLE proactive_research_state;
         DROP TABLE proactivity_reports;
         PRAGMA user_version = 16;",
    )?;
    drop(db);
    for _ in 0..2 {
        let store = Store::open(&path)?;
        store.recover_scheduled_occurrences_and_reports(DUE + 1)?;
        let report = store.get_job_worker_report(&id)?.unwrap();
        assert_eq!(report.report_markdown, "call today");
        assert_eq!(report.delivery_status, "pending_selection");
        assert!(store.list_proactive_research_states()?.is_empty());
        let db = rusqlite::Connection::open(&path)?;
        assert!(db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? >= 18);
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM tracking_research_updates", [], |r| {
                r.get::<_, i64>(0)
            })?,
            0
        );
    }
    Ok(())
}

#[test]
fn retry_recovers_coalesced_clues_for_its_own_run_only() -> Result<()> {
    use aumn_agent::store::NewWakeupEvent;
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("agent.db");
    let store = Store::open(&path)?;
    store.enqueue_wakeup_event(&NewWakeupEvent {
        event_id: "track_research:item:1".into(),
        source_kind: "timer_task".into(),
        priority: 60,
        channel: None,
        chat_id: None,
        coalesce_key: Some("track_research:item".into()),
        respect_quiet: true,
        payload_json: r#"{"candidate_context":"deadline moved"}"#.into(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(DUE),
    })?;
    let run = "cron:call:1";
    assert_eq!(
        store.drain_due_pending_tracking_research("item", DUE, run)?,
        ["deadline moved"]
    );
    drop(store);
    let store = Store::open(&path)?;
    assert!(
        store
            .drain_due_pending_tracking_research("item", DUE, "cron:call:2")?
            .is_empty()
    );
    assert_eq!(
        store.drain_due_pending_tracking_research("item", DUE, run)?,
        ["deadline moved"]
    );
    Ok(())
}
