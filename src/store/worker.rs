use super::*;
use crate::cal_client::{CalClient, CalendarEvent, ProposalCalendarRequest};
use crate::inbox_client::http_status;
use crate::mailbox::SubagentOutcome;
use crate::subagents::StoredSubagentCompletion;

pub(crate) struct ChatTask {
    pub id: String,
    pub role: String,
    pub title: String,
    pub status: String,
    pub at_ms: i64,
    pub running: bool,
    pub total_in_group: i64,
}

pub(crate) struct WorkerProposal {
    key: String,
    request: ProposalCalendarRequest,
    event: Option<CalendarEvent>,
}

impl WorkerProposal {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let request: serde_json::Value = row.get(1)?;
        let event: Option<serde_json::Value> = row.get(2)?;
        let decode_error = |err: serde_json::Error| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(err))
        };
        Ok(Self {
            key: row.get(0)?,
            request: serde_json::from_value(request).map_err(decode_error)?,
            event: event
                .map(serde_json::from_value)
                .transpose()
                .map_err(decode_error)?,
        })
    }

    pub(crate) async fn resolve(self, store: &Store, cal: &CalClient) -> Result<CalendarEvent> {
        if let Some(event) = self.event {
            return Ok(event);
        }
        // aumn-cal deduplicates proposals on (source, external_id). Both the external ID and
        // the HTTP key come from the prepared request, including after a process restart.
        let result = cal
            .with_write_key(&self.key)
            .propose_event(&self.request)
            .await;
        if let Err(error) = &result
            && rejected_proposal(error)
        {
            store.lock().execute(
                "DELETE FROM worker_proposals WHERE operation_key=?1 AND event_json IS NULL",
                [&self.key],
            )?;
        }
        self.save_event(store, result?)
    }

    pub(crate) async fn for_delivery(
        self,
        store: &Store,
        cal: &CalClient,
    ) -> Result<Option<CalendarEvent>> {
        if self.event.is_none()
            && let Some(external_id) = self.request.external_id.as_deref()
        {
            let events = cal
                .list_events(
                    self.request.start_at_ms,
                    self.request.end_at_ms.saturating_add(1),
                    None,
                )
                .await?;
            if let Some(event) = events.into_iter().find(|event| {
                event.source == "agent" && event.external_id.as_deref() == Some(external_id)
            }) {
                return self.save_event(store, event).map(Some);
            }
        }
        match self.resolve(store, cal).await {
            Ok(event) => Ok(Some(event)),
            Err(err) if rejected_proposal(&err) => {
                tracing::warn!(%err, "aumn-cal rejected a pending worker proposal");
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    fn save_event(&self, store: &Store, event: CalendarEvent) -> Result<CalendarEvent> {
        let updated = store.lock().execute(
            "UPDATE worker_proposals SET event_json=?2 WHERE operation_key=?1",
            params![self.key, serde_json::to_string(&event)?],
        )?;
        anyhow::ensure!(updated == 1, "worker proposal receipt missing");
        Ok(event)
    }
}

fn rejected_proposal(error: &anyhow::Error) -> bool {
    matches!(
        http_status(error).map(|status| status.as_u16()),
        Some(400 | 413 | 422)
    )
}

impl Store {
    pub(crate) fn list_telegram_chat_tasks(
        &self,
        chat_id: &str,
        include_legacy: bool,
        include_unassigned: bool,
        limit: i64,
    ) -> Result<Vec<ChatTask>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "WITH scoped AS (
                 SELECT task_id, role || COALESCE('/' || backend, '') AS role,
                        title, status, COALESCE(finished_at_ms, started_at_ms) AS at_ms,
                        status='running' AS running
                 FROM subagent_tasks WHERE origin_chat_id=?1 OR (?2 AND origin_chat_id=?3)
                   OR (?4 AND origin_chat_id IS NULL)
             ), ranked AS (
                 SELECT *, ROW_NUMBER() OVER (PARTITION BY running ORDER BY at_ms DESC, task_id) AS position,
                        COUNT(*) OVER (PARTITION BY running) AS total
                 FROM scoped
             ) SELECT task_id, role, title, status, at_ms, running, total
               FROM ranked WHERE position<=?5 ORDER BY running DESC, position",
        )?;
        let rows = stmt.query_map(
            params![
                format!("telegram:{chat_id}"),
                include_legacy,
                chat_id,
                include_unassigned,
                limit
            ],
            |row| {
                Ok(ChatTask {
                    id: row.get(0)?,
                    role: row.get(1)?,
                    title: row.get(2)?,
                    status: row.get(3)?,
                    at_ms: row.get(4)?,
                    running: row.get(5)?,
                    total_in_group: row.get(6)?,
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn prepare_worker_proposal(
        &self,
        task_id: &str,
        key: &str,
        request: &ProposalCalendarRequest,
    ) -> Result<WorkerProposal> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let running: bool = tx.query_row(
            "SELECT status='running' FROM subagent_tasks WHERE task_id=?1",
            [task_id],
            |row| row.get(0),
        )?;
        anyhow::ensure!(running, "worker is no longer running");
        tx.execute("INSERT INTO worker_proposals(operation_key, task_id, request_json) VALUES (?1, ?2, ?3) ON CONFLICT(operation_key) DO NOTHING", params![key, task_id, serde_json::to_string(request)?])?;
        let prepared = tx.query_row("SELECT operation_key, request_json, event_json FROM worker_proposals WHERE operation_key=?1", [key], WorkerProposal::from_row)?;
        tx.commit()?;
        Ok(prepared)
    }

    pub(crate) fn worker_proposals(&self, task_id: &str) -> Result<Vec<WorkerProposal>> {
        let conn = self.lock();
        let mut stmt = conn.prepare("SELECT operation_key, request_json, event_json FROM worker_proposals WHERE task_id=?1 ORDER BY rowid")?;
        Ok(stmt
            .query_map([task_id], WorkerProposal::from_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn finish_subagent_completion(
        &self,
        completion: &StoredSubagentCompletion,
    ) -> Result<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = finish_in_tx(&tx, completion)?;
        tx.commit()?;
        Ok(changed)
    }

    pub(crate) fn complete_interactive_subagent_silently(
        &self,
        task_id: &str,
        summary: &str,
    ) -> Result<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let proposals: i64 = tx.query_row(
            "SELECT COUNT(*) FROM worker_proposals WHERE task_id=?1 AND event_json IS NOT NULL",
            [task_id],
            |row| row.get(0),
        )?;
        let result_json = serde_json::json!({
            "summary": summary,
            "created_proposals_count": proposals,
            "interactive": true,
        })
        .to_string();
        let updated = tx.execute(
            "UPDATE subagent_tasks SET status='completed', result_json=?2, error_msg=NULL, finished_at_ms=?3 WHERE task_id=?1 AND status='running'",
            params![task_id, result_json, now_ms()],
        )?;
        tx.commit()?;
        Ok(updated == 1)
    }

    pub(crate) fn cancel_subagent_once(
        &self,
        task_id: &str,
        active: bool,
        key: Option<&str>,
    ) -> Result<bool> {
        self.local_tool_write(key, |tx| {
            if !active {
                return Ok(false);
            }
            let completion = tx.query_row(
                "SELECT role, title, origin_chat_id FROM subagent_tasks WHERE task_id=?1",
                [task_id],
                |row| {
                    Ok(StoredSubagentCompletion {
                        task_id: task_id.to_owned(),
                        role: row.get(0)?,
                        title: row.get(1)?,
                        origin_chat_id: row.get(2)?,
                        outcome: SubagentOutcome::Cancelled,
                    })
                },
            )?;
            finish_in_tx(tx, &completion)
        })
    }

    pub fn fail_interrupted_subagents(&self) -> Result<usize> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let interrupted = tx.prepare("SELECT task_id,role,title,origin_chat_id FROM subagent_tasks WHERE status='running'")?
            .query_map([], |row| Ok(StoredSubagentCompletion {
                task_id: row.get(0)?, role: row.get(1)?, title: row.get(2)?, origin_chat_id: row.get(3)?,
                outcome: SubagentOutcome::Failed {error: "daemon restarted before the subagent finished".into()},
            }))?.collect::<rusqlite::Result<Vec<_>>>()?;
        for completion in &interrupted {
            finish_in_tx(&tx, completion)?;
        }
        tx.commit()?;
        Ok(interrupted.len())
    }
}

fn finish_in_tx(
    tx: &rusqlite::Transaction<'_>,
    completion: &StoredSubagentCompletion,
) -> Result<bool> {
    let (status, result, error) = match &completion.outcome {
        SubagentOutcome::Completed { summary, .. } => {
            let proposals: i64 = tx.query_row(
                "SELECT COUNT(*) FROM worker_proposals WHERE task_id=?1 AND event_json IS NOT NULL",
                [&completion.task_id],
                |row| row.get(0),
            )?;
            (
                "completed",
                Some(
                    serde_json::json!({"summary":summary,"created_proposals_count":proposals})
                        .to_string(),
                ),
                None,
            )
        }
        SubagentOutcome::Failed { error } => ("failed", None, Some(error.as_str())),
        SubagentOutcome::Cancelled => ("cancelled", None, Some("cancelled by user")),
    };
    let updated = tx.execute("UPDATE subagent_tasks SET status=?2, result_json=?3, error_msg=?4, finished_at_ms=?5 WHERE task_id=?1 AND status='running'", params![completion.task_id,status,result,error,now_ms()])?;
    if updated == 0 {
        return Ok(false);
    }
    insert_delivery(
        tx,
        &OutboundDeliveryRecord::pending(
            completion.delivery_id(),
            "subagent_completed",
            serde_json::to_string(completion)?,
        ),
        false,
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_a_worker_commits_the_outcome_and_tool_receipt_together() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("agent.db");
        let store = Store::open(&path)?;
        let task = "sub_fixture";
        store.insert_subagent_task(&SubagentTaskRecord {
            backend: None,
            task_id: task.into(),
            role: "worker".into(),
            title: "fixture".into(),
            spec_prompt: "fixture".into(),
            status: "running".into(),
            origin_chat_id: Some("42".into()),
            result_json: None,
            error_msg: None,
            started_at_ms: now_ms(),
            finished_at_ms: None,
        })?;
        let key = "inbound:telegram:30:cancel";
        store.lock().execute_batch(
            "CREATE TRIGGER lose_receipt BEFORE INSERT ON inbound_tool_results
             BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
        )?;
        assert!(store.cancel_subagent_once(task, true, Some(key)).is_err());
        assert_eq!(store.get_subagent_task(task)?.unwrap().status, "running");
        assert!(store.list_pending_outbound_deliveries()?.is_empty());
        store.lock().execute_batch("DROP TRIGGER lose_receipt")?;
        assert!(store.cancel_subagent_once(task, true, Some(key))?);
        drop(store);
        let store = Store::open(&path)?;
        assert!(store.cancel_subagent_once(task, false, Some(key))?);
        assert!(!store.cancel_subagent_once(task, false, Some("another cancel"))?);
        assert_eq!(store.get_subagent_task(task)?.unwrap().status, "cancelled");
        assert_eq!(store.list_pending_outbound_deliveries()?.len(), 1);
        Ok(())
    }
}
