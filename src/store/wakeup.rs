use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Store, now_ms};

pub const PRIORITY_USER_CHAT: i64 = 100;
pub const PRIORITY_OUTBOX: i64 = 95;
pub const PRIORITY_URGENT_HOOK: i64 = 90;
pub const PRIORITY_WORKER_HANDOFF: i64 = 80;
pub const PRIORITY_TIMER_TASK: i64 = 60;
pub const PRIORITY_ROUTINE_HOOK: i64 = 30;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewWakeupEvent {
    pub event_id: String,
    pub source_kind: String,
    pub priority: i64,
    pub channel: Option<String>,
    pub chat_id: Option<String>,
    pub coalesce_key: Option<String>,
    pub respect_quiet: bool,
    pub payload_json: String,
    pub debounce_ms: i64,
    pub max_coalesce_ms: i64,
    pub available_at_ms: Option<i64>,
}

impl NewWakeupEvent {
    pub(crate) fn outbox_delivery(delivery_id: &str, available_at_ms: Option<i64>) -> Self {
        Self {
            event_id: format!("outbox:{delivery_id}"),
            source_kind: "outbox_delivery".into(),
            priority: PRIORITY_OUTBOX,
            channel: None,
            chat_id: None,
            coalesce_key: None,
            respect_quiet: false,
            payload_json: json!({ "delivery_id": delivery_id }).to_string(),
            debounce_ms: 0,
            max_coalesce_ms: 0,
            available_at_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakeupEventRecord {
    pub event_id: String,
    pub source_kind: String,
    pub priority: i64,
    pub channel: Option<String>,
    pub chat_id: Option<String>,
    pub coalesce_key: Option<String>,
    pub respect_quiet: bool,
    pub payload_json: String,
    pub status: String,
    pub claim_token: Option<String>,
    pub claim_until_ms: i64,
    pub attempts: i64,
    pub available_at_ms: i64,
    pub last_error: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

fn read_wakeup(row: &Row<'_>) -> rusqlite::Result<WakeupEventRecord> {
    Ok(WakeupEventRecord {
        event_id: row.get(0)?,
        source_kind: row.get(1)?,
        priority: row.get(2)?,
        channel: row.get(3)?,
        chat_id: row.get(4)?,
        coalesce_key: row.get(5)?,
        respect_quiet: row.get::<_, i64>(6)? != 0,
        payload_json: row.get(7)?,
        status: row.get(8)?,
        claim_token: row.get(9)?,
        claim_until_ms: row.get(10)?,
        attempts: row.get(11)?,
        available_at_ms: row.get(12)?,
        last_error: row.get(13)?,
        created_at_ms: row.get(14)?,
        updated_at_ms: row.get(15)?,
    })
}

const MAX_COALESCED_WAKEUP_ITEMS: usize = 64;

fn merge_payloads(existing_raw: &str, incoming_raw: &str) -> String {
    let existing = serde_json::from_str::<Value>(existing_raw)
        .unwrap_or_else(|_| Value::String(existing_raw.to_string()));
    let incoming = serde_json::from_str::<Value>(incoming_raw)
        .unwrap_or_else(|_| Value::String(incoming_raw.to_string()));
    let (mut items, existing_count) = match existing.get("coalesced").and_then(Value::as_array) {
        Some(arr) => {
            let total = existing
                .get("count")
                .and_then(Value::as_u64)
                .map_or(arr.len(), |n| (n as usize).max(arr.len()));
            (arr.clone(), total)
        }
        None => (vec![existing.clone()], 1),
    };
    let incoming_count = if let Some(incoming_arr) = incoming.get("coalesced").and_then(Value::as_array) {
        let inc_total = incoming
            .get("count")
            .and_then(Value::as_u64)
            .map_or(incoming_arr.len(), |n| (n as usize).max(incoming_arr.len()));
        items.extend(incoming_arr.iter().cloned());
        inc_total
    } else {
        items.push(incoming.clone());
        1
    };
    let total_count = existing_count.saturating_add(incoming_count);
    if items.len() > MAX_COALESCED_WAKEUP_ITEMS {
        let drop_head = items.len() - MAX_COALESCED_WAKEUP_ITEMS;
        items.drain(..drop_head);
    }
    let latest = incoming
        .get("latest")
        .cloned()
        .unwrap_or_else(|| incoming.clone());
    let mut merged = match latest.as_object() {
        Some(map) => map.clone(),
        None => serde_json::Map::new(),
    };
    merged.insert("count".into(), json!(total_count));
    if total_count > items.len() {
        merged.insert("dropped_older_count".into(), json!(total_count - items.len()));
    }
    merged.insert("latest".into(), latest);
    merged.insert("coalesced".into(), Value::Array(items));
    Value::Object(merged).to_string()
}

const SELECT_WAKEUP_COLS: &str = "event_id, source_kind, priority, channel, chat_id, coalesce_key,
    respect_quiet, payload_json, status, claim_token, claim_until_ms, attempts,
    available_at_ms, last_error, created_at_ms, updated_at_ms";

impl Store {
    pub fn enqueue_wakeup_event(&self, event: &NewWakeupEvent) -> Result<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();
        let existing_status: Option<String> = tx
            .query_row(
                "SELECT status FROM wakeup_events WHERE event_id = ?1",
                [&event.event_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(status) = existing_status {
            let should_rearm = match event.source_kind.as_str() {
                "outbox_delivery" => {
                    let delivery_id = serde_json::from_str::<Value>(&event.payload_json)
                        .ok()
                        .and_then(|v| {
                            v.get("delivery_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        })
                        .or_else(|| event.event_id.strip_prefix("outbox:").map(str::to_owned));
                    let outbox_status: Option<String> = match delivery_id {
                        Some(did) => tx
                            .query_row(
                                "SELECT status FROM outbound_deliveries WHERE delivery_id = ?1",
                                [&did],
                                |row| row.get(0),
                            )
                            .optional()?,
                        None => None,
                    };
                    matches!(
                        (status.as_str(), outbox_status.as_deref()),
                        ("failed" | "done", Some("pending")) | ("failed", None)
                    )
                }
                "user_chat" => {
                    if status == "failed" {
                        true
                    } else if status == "done" {
                        serde_json::from_str::<Value>(&event.payload_json)
                            .ok()
                            .and_then(|v| {
                                Some((
                                    v.get("channel")?.as_str()?.to_owned(),
                                    v.get("inbound_update_id")?.as_i64()?,
                                ))
                            })
                            .map(|(ch, uid)| {
                                tx.query_row(
                                    "SELECT EXISTS(
                                        SELECT 1 FROM inbound_updates
                                        WHERE channel = ?1 AND update_id = ?2 AND status = 'pending'
                                    )",
                                    params![ch, uid],
                                    |row| row.get::<_, bool>(0),
                                )
                            })
                            .transpose()?
                            .unwrap_or(false)
                    } else {
                        false
                    }
                }
                "worker_handoff" if event.event_id.starts_with("job_delivery:") => {
                    let occ_id = serde_json::from_str::<Value>(&event.payload_json)
                        .ok()
                        .and_then(|v| {
                            v.get("occurrence_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        })
                        .or_else(|| {
                            event
                                .event_id
                                .strip_prefix("job_delivery:")
                                .map(str::to_owned)
                        });
                    match occ_id {
                        Some(oid) => tx
                            .query_row(
                                "SELECT EXISTS(
                                    SELECT 1 FROM job_worker_reports
                                    WHERE occurrence_id = ?1
                                      AND delivery_status IN ('pending_selection', 'deferred')
                                )",
                                [&oid],
                                |r| r.get::<_, bool>(0),
                            )?
                            && matches!(status.as_str(), "done" | "failed"),
                        None => false,
                    }
                }
                "worker_handoff"
                    if event
                        .event_id
                        .starts_with(super::proactivity::PROACTIVITY_DELIVERY_EVENT_PREFIX) =>
                {
                    let rid = serde_json::from_str::<Value>(&event.payload_json)
                        .ok()
                        .and_then(|v| {
                            v.get("report_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        })
                        .or_else(|| {
                            event
                                .event_id
                                .strip_prefix(super::proactivity::PROACTIVITY_DELIVERY_EVENT_PREFIX)
                                .map(str::to_owned)
                        });
                    match rid {
                        Some(rid) => tx
                            .query_row(
                                "SELECT EXISTS(
                                    SELECT 1 FROM proactivity_reports
                                    WHERE report_id = ?1
                                      AND delivery_status IN ('pending_selection', 'deferred')
                                )",
                                [&rid],
                                |r| r.get::<_, bool>(0),
                            )?
                            && matches!(status.as_str(), "done" | "failed"),
                        None => false,
                    }
                }
                _ => false,
            };
            if should_rearm {
                let avail = event
                    .available_at_ms
                    .unwrap_or_else(|| now.saturating_add(event.debounce_ms.max(0)));
                tx.execute(
                    "UPDATE wakeup_events
                     SET status = 'pending',
                         priority = ?2,
                         payload_json = ?3,
                         claim_token = NULL,
                         claim_until_ms = 0,
                         attempts = 0,
                         available_at_ms = ?4,
                         last_error = NULL,
                         updated_at_ms = ?5
                     WHERE event_id = ?1",
                    params![
                        event.event_id,
                        event.priority,
                        event.payload_json,
                        avail,
                        now
                    ],
                )?;
                tx.commit()?;
                self.wakeup_notify.notify_waiters();
                return Ok(true);
            }
            return Ok(false);
        }

        if let Some(key) = event.coalesce_key.as_deref().filter(|k| !k.is_empty())
            && let Some((existing_id, existing_prio, existing_quiet, existing_payload, existing_avail, existing_created)) =
                tx.query_row(
                    "SELECT event_id, priority, respect_quiet, payload_json, available_at_ms, created_at_ms
                     FROM wakeup_events
                     WHERE coalesce_key = ?1 AND status = 'pending'
                     ORDER BY created_at_ms ASC LIMIT 1",
                    [key],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)? != 0,
                            row.get::<_, String>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, i64>(5)?,
                        ))
                    },
                )
                .optional()?
        {
            let merged_payload = merge_payloads(&existing_payload, &event.payload_json);
            let prio = existing_prio.max(event.priority);
            let quiet = i64::from(existing_quiet && event.respect_quiet);
            let desired_avail = event
                .available_at_ms
                .unwrap_or_else(|| now.saturating_add(event.debounce_ms.max(0)));
            let cap = existing_created.saturating_add(event.max_coalesce_ms.max(event.debounce_ms).max(0));
            let next_avail = if event.debounce_ms > 0 {
                desired_avail.min(cap).max(existing_avail)
            } else {
                existing_avail.min(desired_avail)
            };
            tx.execute(
                "UPDATE wakeup_events
                 SET payload_json = ?2, priority = ?3, respect_quiet = ?4,
                     available_at_ms = ?5, updated_at_ms = ?6,
                     channel = COALESCE(channel, ?7), chat_id = COALESCE(chat_id, ?8)
                 WHERE event_id = ?1",
                params![
                    existing_id,
                    merged_payload,
                    prio,
                    quiet,
                    next_avail,
                    now,
                    event.channel,
                    event.chat_id,
                ],
            )?;
            tx.commit()?;
            self.wakeup_notify.notify_waiters();
            return Ok(true);
        }

        let avail = event
            .available_at_ms
            .unwrap_or_else(|| now.saturating_add(event.debounce_ms.max(0)));
        let inserted = tx.execute(
            "INSERT INTO wakeup_events (
                event_id, source_kind, priority, channel, chat_id, coalesce_key,
                respect_quiet, payload_json, status, claim_token, claim_until_ms,
                attempts, available_at_ms, last_error, created_at_ms, updated_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', NULL, 0, 0, ?9, NULL, ?10, ?10)
            ON CONFLICT(event_id) DO NOTHING",
            params![
                event.event_id,
                event.source_kind,
                event.priority,
                event.channel,
                event.chat_id,
                event.coalesce_key,
                i64::from(event.respect_quiet),
                event.payload_json,
                avail,
                now,
            ],
        )?;
        tx.commit()?;
        if inserted > 0 {
            self.wakeup_notify.notify_waiters();
        }
        Ok(inserted > 0)
    }

    pub fn reclaim_expired_wakeup_events(&self, now: i64) -> Result<usize> {
        let count = self.lock().execute(
            "UPDATE wakeup_events
             SET status = 'pending', claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?1
             WHERE status = 'processing' AND claim_until_ms <= ?1",
            [now],
        )?;
        if count > 0 {
            self.wakeup_notify.notify_waiters();
        }
        Ok(count)
    }

    pub fn claim_next_wakeup_event(
        &self,
        now: i64,
        in_quiet_hours: bool,
        lease_ms: i64,
    ) -> Result<Option<WakeupEventRecord>> {
        self.claim_next_wakeup_event_with_min_priority(now, in_quiet_hours, lease_ms, None)
    }

    pub fn claim_next_wakeup_event_with_min_priority(
        &self,
        now: i64,
        in_quiet_hours: bool,
        lease_ms: i64,
        min_priority: Option<i64>,
    ) -> Result<Option<WakeupEventRecord>> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE wakeup_events
             SET status = 'pending', claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?1
             WHERE status = 'processing' AND claim_until_ms <= ?1",
            [now],
        )?;
        let candidate = tx
            .query_row(
                &format!(
                    "SELECT {SELECT_WAKEUP_COLS}
                     FROM wakeup_events AS w
                     WHERE w.status = 'pending'
                       AND w.available_at_ms <= ?1
                       AND (?2 = 0 OR w.respect_quiet = 0)
                       AND (?3 IS NULL OR w.priority >= ?3)
                       AND NOT (
                         w.coalesce_key IS 'proactive_research:heartbeat'
                         AND EXISTS (
                           SELECT 1 FROM wakeup_events p
                           WHERE p.status = 'processing' AND p.coalesce_key = w.coalesce_key
                         )
                       )
                       AND NOT (
                         w.event_id >= 'job_worker:' AND w.event_id < 'job_worker;'
                         AND EXISTS (
                           SELECT 1 FROM job_occurrences current_occ
                           JOIN job_occurrences other ON other.job_id = current_occ.job_id
                           JOIN wakeup_events p ON p.event_id = 'job_worker:' || other.occurrence_id
                           WHERE current_occ.occurrence_id = substr(w.event_id, length('job_worker:') + 1)
                             AND other.status IN ('queued', 'running')
                             AND p.status = 'processing'
                         )
                       )
                       AND NOT (
                         w.source_kind = 'user_chat'
                         AND w.channel IS NOT NULL
                         AND w.chat_id IS NOT NULL
                         AND EXISTS (
                           SELECT 1 FROM wakeup_events AS p
                           WHERE p.status = 'processing'
                             AND p.source_kind = 'user_chat'
                             AND p.channel = w.channel
                             AND p.chat_id = w.chat_id
                         )
                       )
                       AND NOT (
                         w.priority < ?4
                         AND (
                           (
                             w.chat_id IS NOT NULL
                             AND w.chat_id != ''
                             AND (
                               (w.event_id >= 'track_research:' AND w.event_id < 'track_research;')
                               OR (w.event_id >= 'job_delivery:' AND w.event_id < 'job_delivery;')
                               OR (w.event_id >= 'proactivity_delivery:' AND w.event_id < 'proactivity_delivery;')
                               OR (w.event_id >= 'proactive_research:' AND w.event_id < 'proactive_research;')
                               OR (w.source_kind = 'worker_handoff')
                               OR (
                                 w.event_id >= 'job_worker:'
                                 AND w.event_id < 'job_worker;'
                                 AND EXISTS (
                                   SELECT 1 FROM scheduled_jobs AS sj
                                   WHERE sj.tracked_item_id IS NOT NULL
                                     AND w.event_id >= ('job_worker:occ:' || sj.job_id || ':')
                                     AND w.event_id < ('job_worker:occ:' || sj.job_id || ';')
                                 )
                               )
                               OR (
                                 w.event_id >= 'cron:'
                                 AND w.event_id < 'cron;'
                                 AND EXISTS (
                                   SELECT 1 FROM scheduled_cron_tasks AS ct
                                   WHERE ct.tracked_item_id IS NOT NULL
                                     AND w.event_id >= ('cron:' || ct.task_id || ':')
                                     AND w.event_id < ('cron:' || ct.task_id || ';')
                                 )
                               )
                             )
                             AND (
                               EXISTS (
                                 SELECT 1 FROM wakeup_events AS fg
                                 WHERE fg.source_kind = 'user_chat'
                                   AND fg.status IN ('pending', 'processing')
                                   AND fg.chat_id = w.chat_id
                                   AND (w.channel IS NULL OR fg.channel IS NULL OR fg.channel = w.channel)
                               )
                               OR EXISTS (
                                 SELECT 1 FROM inbound_updates AS iu
                                 WHERE iu.status = 'pending'
                                   AND iu.claimed_at_ms IS NOT NULL
                                   AND iu.inbound_lane IN ('agent', 'barrier')
                                   AND iu.chat_id = w.chat_id
                                   AND (w.channel IS NULL OR iu.channel = w.channel)
                               )
                             )
                           )
                           OR (
                             (w.chat_id IS NULL OR w.chat_id = '')
                             AND (
                               (w.event_id >= 'job_delivery:' AND w.event_id < 'job_delivery;')
                               OR (w.event_id >= 'proactivity_delivery:' AND w.event_id < 'proactivity_delivery;')
                               OR (w.event_id >= 'proactive_research:' AND w.event_id < 'proactive_research;')
                               OR (w.event_id >= 'track_research:' AND w.event_id < 'track_research;')
                               OR (w.source_kind = 'worker_handoff')
                             )
                             AND (
                               EXISTS (
                                 SELECT 1 FROM wakeup_events AS fg
                                 WHERE fg.source_kind = 'user_chat'
                                   AND fg.status IN ('pending', 'processing')
                                   AND (w.channel IS NULL OR fg.channel IS NULL OR fg.channel = w.channel)
                               )
                               OR EXISTS (
                                 SELECT 1 FROM inbound_updates AS iu
                                 WHERE iu.status = 'pending'
                                   AND iu.claimed_at_ms IS NOT NULL
                                   AND iu.inbound_lane IN ('agent', 'barrier')
                                   AND (w.channel IS NULL OR iu.channel = w.channel)
                               )
                             )
                           )
                         )
                       )
                     ORDER BY w.priority DESC, w.available_at_ms ASC, w.created_at_ms ASC
                     LIMIT 1"
                ),
                params![
                    now,
                    i64::from(in_quiet_hours),
                    min_priority,
                    PRIORITY_URGENT_HOOK
                ],
                read_wakeup,
            )
            .optional()?;
        let Some(mut claimed) = candidate else {
            tx.commit()?;
            return Ok(None);
        };

        if let Some(ck) = claimed.coalesce_key.as_deref() {
            let extra = {
                let mut stmt = tx.prepare(
                    "SELECT event_id, payload_json, priority
                     FROM wakeup_events
                     WHERE status = 'pending' AND coalesce_key = ?1
                       AND available_at_ms <= ?2 AND event_id != ?3
                     ORDER BY created_at_ms ASC",
                )?;
                let rows = stmt.query_map(params![ck, now, claimed.event_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for (eid, payload, prio) in extra {
                claimed.payload_json = merge_payloads(&claimed.payload_json, &payload);
                claimed.priority = claimed.priority.max(prio);
                tx.execute(
                    "UPDATE wakeup_events SET status = 'coalesced', updated_at_ms = ?2 WHERE event_id = ?1",
                    params![eid, now],
                )?;
            }
        }

        let token = Uuid::now_v7().to_string();
        let until = now.saturating_add(lease_ms.max(1000));
        tx.execute(
            "UPDATE wakeup_events
             SET status = 'processing', claim_token = ?2, claim_until_ms = ?3,
                 payload_json = ?4, priority = ?5, updated_at_ms = ?6
             WHERE event_id = ?1",
            params![
                claimed.event_id,
                token,
                until,
                claimed.payload_json,
                claimed.priority,
                now
            ],
        )?;
        claimed.status = "processing".into();
        claimed.claim_token = Some(token);
        claimed.claim_until_ms = until;
        claimed.updated_at_ms = now;
        tx.commit()?;
        Ok(Some(claimed))
    }

    pub fn renew_wakeup_claim(&self, event_id: &str, token: &str, lease_ms: i64) -> Result<bool> {
        let now = now_ms();
        Ok(self.lock().execute(
            "UPDATE wakeup_events
             SET claim_until_ms = ?3, updated_at_ms = ?4
             WHERE event_id = ?1 AND claim_token = ?2 AND status = 'processing'",
            params![event_id, token, now.saturating_add(lease_ms), now],
        )? == 1)
    }

    pub fn complete_wakeup_event(&self, event_id: &str, token: &str) -> Result<bool> {
        let changed = self.lock().execute(
            "UPDATE wakeup_events
             SET status = 'done', claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?3
             WHERE event_id = ?1 AND claim_token = ?2 AND status = 'processing'",
            params![event_id, token, now_ms()],
        )?;
        if changed > 0 {
            self.wakeup_notify.notify_waiters();
        }
        Ok(changed == 1)
    }

    pub fn defer_wakeup_event(
        &self,
        event_id: &str,
        token: &str,
        available_at_ms: i64,
    ) -> Result<bool> {
        let now = now_ms();
        let next_avail = available_at_ms.max(now);
        self.defer_wakeup_event_exact(event_id, token, next_avail)
    }

    pub fn defer_wakeup_event_exact(
        &self,
        event_id: &str,
        token: &str,
        available_at_ms: i64,
    ) -> Result<bool> {
        let now = now_ms();
        let changed = self.lock().execute(
            "UPDATE wakeup_events
             SET status = 'pending',
                 claim_token = NULL,
                 claim_until_ms = 0,
                 attempts = 0,
                 available_at_ms = ?3,
                 updated_at_ms = ?4
             WHERE event_id = ?1 AND claim_token = ?2 AND status = 'processing'",
            params![event_id, token, available_at_ms, now],
        )?;
        if changed > 0 {
            self.wakeup_notify.notify_waiters();
        }
        Ok(changed == 1)
    }

    pub fn fail_wakeup_event(
        &self,
        event_id: &str,
        token: &str,
        error: &str,
        max_attempts: i64,
    ) -> Result<bool> {
        let now = now_ms();
        let changed = self.lock().execute(
            "UPDATE wakeup_events
             SET attempts = attempts + 1,
                 claim_token = NULL,
                 claim_until_ms = 0,
                 last_error = ?3,
                 available_at_ms = ?4 + (2000 << MIN(attempts, 4)),
                 status = CASE WHEN attempts + 1 >= ?5 THEN 'failed' ELSE 'pending' END,
                 updated_at_ms = ?4
             WHERE event_id = ?1 AND claim_token = ?2 AND status = 'processing'",
            params![event_id, token, error, now, max_attempts.max(1)],
        )?;
        if changed > 0 {
            self.wakeup_notify.notify_waiters();
        }
        Ok(changed == 1)
    }

    pub fn list_wakeup_events(
        &self,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<WakeupEventRecord>> {
        let conn = self.lock();
        let rows = if let Some(status) = status {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SELECT_WAKEUP_COLS} FROM wakeup_events
                 WHERE status = ?1
                 ORDER BY priority DESC, available_at_ms ASC, created_at_ms ASC
                 LIMIT ?2"
            ))?;
            let iter = stmt.query_map(params![status, limit as i64], read_wakeup)?;
            iter.collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SELECT_WAKEUP_COLS} FROM wakeup_events
                 ORDER BY created_at_ms DESC LIMIT ?1"
            ))?;
            let iter = stmt.query_map(params![limit as i64], read_wakeup)?;
            iter.collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(rows)
    }

    pub fn next_pending_wakeup_delay_ms(&self, now: i64, in_quiet_hours: bool) -> Result<Option<u64>> {
        let avail: Option<i64> = self
            .lock()
            .query_row(
                "SELECT MIN(available_at_ms)
                 FROM wakeup_events
                 WHERE status = 'pending' AND (?1 = 0 OR respect_quiet = 0)",
                [i64::from(in_quiet_hours)],
                |row| row.get(0),
            )?;
        Ok(avail.map(|ts| ts.saturating_sub(now).max(0) as u64))
    }

    pub async fn wakeup_notified(&self) {
        self.wakeup_notify.notified().await;
    }

    pub fn notify_wakeup_waiters(&self) {
        self.wakeup_notify.notify_waiters();
    }

    pub fn get_wakeup_event(&self, event_id: &str) -> Result<Option<WakeupEventRecord>> {
        Ok(self
            .lock()
            .query_row(
                &format!("SELECT {SELECT_WAKEUP_COLS} FROM wakeup_events WHERE event_id = ?1"),
                [event_id],
                read_wakeup,
            )
            .optional()?)
    }

    pub fn mark_stale_processing_on_startup(&self, now: i64) -> Result<usize> {
        let count = self.lock().execute(
            "UPDATE wakeup_events
             SET status = 'pending', claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?1
             WHERE status = 'processing'",
            [now],
        )?;
        Ok(count)
    }
}

#[allow(dead_code)]
fn _unused_conn_check(_: &Connection) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn isolated_connection_shares_wakeup_notify_enforces_0600_and_caps_coalesced_array() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db_path = tmp.path().join("custom_instance.db");
        let primary = Store::open(&db_path)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&db_path)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "custom db_path must enforce 0600 permissions");
        }

        let isolated = primary.isolated_connection()?;
        let waiter = primary.wakeup_notify.notified();
        tokio::pin!(waiter);
        waiter.as_mut().enable();

        for idx in 0..100 {
            isolated.enqueue_wakeup_event(&NewWakeupEvent {
                event_id: format!("hook:evt:{idx}"),
                source_kind: "hook_wake".into(),
                priority: PRIORITY_ROUTINE_HOOK,
                channel: None,
                chat_id: None,
                coalesce_key: Some("quiet_batch".into()),
                respect_quiet: true,
                payload_json: json!({"seq": idx}).to_string(),
                debounce_ms: 0,
                max_coalesce_ms: 60_000,
                available_at_ms: None,
            })?;
        }

        tokio::time::timeout(std::time::Duration::from_millis(200), waiter)
            .await
            .expect("isolated_connection enqueue must notify primary Store wakeup_notify");

        let ev = primary
            .get_wakeup_event("hook:evt:0")?
            .expect("coalesced wakeup row");
        let parsed: Value = serde_json::from_str(&ev.payload_json)?;
        assert_eq!(parsed["count"], json!(100));
        assert_eq!(parsed["dropped_older_count"], json!(36));
        assert_eq!(
            parsed["coalesced"].as_array().map(Vec::len),
            Some(MAX_COALESCED_WAKEUP_ITEMS)
        );
        Ok(())
    }
}
