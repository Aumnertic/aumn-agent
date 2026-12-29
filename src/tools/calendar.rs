use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{AgentToolError, format_ms_in_tz, parse_flexible_time_ms};
use crate::cal_client::{
    CALX3_TODO_FIELDS, CalClient, CalTodo, CalendarEvent, DirectCalendarRequest,
    PatchCalendarRequest,
};
use crate::channels::{CardRouter, Channel};
use crate::inbox_client::{http_status, url_encode};
use crate::store::{PendingReschedule, Store, now_ms};

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CalendarQuickActArgs {
    /// Operation: "list", "create_confirmed", "reschedule" (or "update"), "cancel", or "restore".
    pub op: String,
    /// Start datetime (RFC3339 or `YYYY-MM-DD HH:MM` in Asia/Shanghai) for "list", "create_confirmed", or "reschedule".
    #[serde(default)]
    pub start_at: Option<String>,
    /// End datetime (RFC3339 or `YYYY-MM-DD HH:MM` in Asia/Shanghai).
    #[serde(default)]
    pub end_at: Option<String>,
    /// Event title for "create_confirmed" or optional rename in "reschedule".
    #[serde(default)]
    pub title: Option<String>,
    /// Optional location for "create_confirmed" or "reschedule".
    #[serde(default)]
    pub location: Option<String>,
    /// Optional category: "class"|"deadline"|"meeting"|"contest"|"personal"|"infra"|"general".
    #[serde(default)]
    pub category: Option<String>,
    /// Target event_id for "reschedule", "cancel", or "restore".
    #[serde(default)]
    pub event_id: Option<String>,
}

#[derive(Clone)]
pub struct CalendarQuickActTool {
    pub cal: CalClient,
    pub timezone: String,
    pub card_router: Arc<CardRouter>,
    pub channel: Arc<dyn Channel>,
    pub origin_chat_id: Option<String>,
    pub(crate) inbound: Option<(Store, String, i64)>,
    pub(crate) write_lock: Arc<tokio::sync::Mutex<()>>,
    pub(crate) pending_reschedule: Option<(Store, PendingReschedule)>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
enum CalendarWrite {
    Create(DirectCalendarRequest),
    Update(String, PatchCalendarRequest),
    Transition {
        id: String,
        action: String,
        version: Option<i64>,
    },
    // Legacy v5 requests already on disk.
    Cancel(String),
    Restore(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum TodoWrite {
    Create {
        proposal: bool,
        title: String,
        notes: String,
        list_slug: String,
        parent_id: Option<String>,
        scheduled_event_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tracked_item_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        priority: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        important: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        urgent: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        difficulty: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repeat_rule: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inferred_fields: Option<Vec<String>>,
        due_date: Option<String>,
        due_at_ms: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        legacy_external_id: Option<String>,
    },
    Patch {
        todo_id: String,
        version: i64,
        patch: serde_json::Value,
    },
    Transition {
        todo_id: String,
        action: String,
        expected_status: String,
        version: i64,
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct LegacyTodoPosition(pub String);

impl rig_core::tool::ContextValue for LegacyTodoPosition {
    const KEY: &'static str = "aumn.legacy_todo_position";
}

#[derive(Deserialize)]
struct LegacyTodoCard {
    chat_id: String,
    todo: CalTodo,
}

impl TodoWrite {
    fn is_proposal(&self) -> bool {
        matches!(self, Self::Create { proposal: true, .. })
    }

    async fn execute(&self, cal: &CalClient, key: &str) -> Result<CalTodo> {
        let external_id = self.external_id(key);
        let keyed = cal.with_write_key(external_id);
        match self {
            Self::Create {
                proposal,
                title,
                notes,
                list_slug,
                parent_id,
                scheduled_event_id,
                goal_id,
                tracked_item_id,
                priority,
                important,
                urgent,
                size,
                difficulty,
                repeat_rule,
                inferred_fields,
                due_date,
                due_at_ms,
                ..
            } => {
                let mut body = serde_json::json!({
                    "title": title,
                    "notes": notes,
                    "list_slug": list_slug,
                    "parent_id": parent_id,
                    "scheduled_event_id": scheduled_event_id,
                    "external_id": external_id,
                });
                if let Some(gid) = goal_id {
                    body["goal_id"] = serde_json::json!(gid);
                }
                if let Some(tid) = tracked_item_id {
                    body["tracked_item_id"] = serde_json::json!(tid);
                }
                if let Some(p) = priority {
                    body["priority"] = serde_json::json!(p);
                }
                if let Some(v) = important {
                    body["important"] = serde_json::json!(v);
                }
                if let Some(v) = urgent {
                    body["urgent"] = serde_json::json!(v);
                }
                if let Some(v) = size {
                    body["size"] = serde_json::json!(v);
                }
                if let Some(v) = difficulty {
                    body["difficulty"] = serde_json::json!(v);
                }
                if let Some(v) = repeat_rule {
                    body["repeat_rule"] = serde_json::json!(v);
                }
                if let Some(v) = inferred_fields
                    && !v.is_empty()
                {
                    body["inferred_fields"] = serde_json::json!(v);
                }
                if let Some(d) = due_date {
                    body["due_date"] = serde_json::json!(d);
                }
                if let Some(ms) = due_at_ms {
                    body["due_at_ms"] = serde_json::json!(ms);
                }
                if *proposal {
                    keyed.propose_todo(&body).await
                } else {
                    keyed.add_todo(&body).await
                }
            }
            Self::Patch {
                todo_id,
                version,
                patch,
            } => keyed.patch_todo(todo_id, patch.clone(), Some(*version)).await,
            Self::Transition {
                todo_id,
                action,
                version,
                ..
            } => keyed.transition_todo(todo_id, action, Some(*version)).await,
        }
    }

    async fn find_applied(&self, cal: &CalClient, key: &str) -> Result<Option<CalTodo>> {
        match self {
            Self::Create { title, .. } => {
                let path = format!(
                    "/v1/todos?external_id={}",
                    url_encode(self.external_id(key))
                );
                let val = cal.call_json(reqwest::Method::GET, &path, None).await?;
                let rows: Vec<CalTodo> = if let Some(arr) = val.get("todos") {
                    serde_json::from_value(arr.clone())?
                } else if val.is_array() {
                    serde_json::from_value(val)?
                } else {
                    Vec::new()
                };
                let mut matching = rows.into_iter().filter(|t| t.title == *title);
                let first = matching.next();
                if matching.next().is_some() {
                    return Ok(None);
                }
                Ok(first)
            }
            Self::Patch {
                todo_id,
                version,
                patch,
            } => {
                let current = cal.get_todo(todo_id).await?;
                if version.checked_add(1) != Some(current.version) {
                    return Ok(None);
                }
                if let Some(expected_fields) = patch.as_object() {
                    let current_val = serde_json::to_value(&current)?;
                    let calx1_server = current.important.is_none()
                        && current.urgent.is_none()
                        && current.size.is_none()
                        && current.difficulty.is_none()
                        && current.repeat_rule.is_none()
                        && current.inferred_fields.is_none();
                    let all_match = expected_fields.iter().all(|(k, expected_v)| {
                        if calx1_server && CALX3_TODO_FIELDS.contains(&k.as_str()) {
                            return true;
                        }
                        let actual_v = current_val.get(k).unwrap_or(&serde_json::Value::Null);
                        actual_v == expected_v
                    });
                    if !all_match {
                        return Ok(None);
                    }
                }
                Ok(Some(current))
            }
            Self::Transition {
                todo_id,
                expected_status,
                version,
                ..
            } => {
                let current = cal.get_todo(todo_id).await?;
                Ok((version.checked_add(1) == Some(current.version)
                    && current.status == *expected_status)
                    .then_some(current))
            }
        }
    }

    fn external_id<'a>(&'a self, key: &'a str) -> &'a str {
        match self {
            Self::Create {
                legacy_external_id: Some(id),
                ..
            } => id,
            _ => key,
        }
    }
}

/// v5 rows contain just the wire request. New rows save the event we read and the
/// conditional request together, before any bytes are sent to the Hub.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum CalendarRequestRecord {
    Prepared {
        write: CalendarWrite,
        before: Option<Box<CalendarEvent>>,
    },
    Todo {
        todo: TodoWrite,
    },
    Legacy(CalendarWrite),
}

impl CalendarRequestRecord {
    fn parts(&self) -> Option<(&CalendarWrite, Option<&CalendarEvent>)> {
        match self {
            Self::Prepared { write, before } => Some((write, before.as_deref())),
            Self::Legacy(write) => Some((write, None)),
            Self::Todo { .. } => None,
        }
    }
}

impl CalendarWrite {
    /// Normalize the model input before deriving a key or consulting live Hub state.
    fn from_args(args: CalendarQuickActArgs, timezone: &str) -> Result<Self> {
        let time = |raw: &Option<String>| {
            raw.as_deref()
                .map(|s| parse_flexible_time_ms(s, timezone))
                .transpose()
        };
        match args.op.as_str() {
            "create_confirmed" => {
                let start = time(&args.start_at)?.context("start_at is required")?;
                let end = time(&args.end_at)?.unwrap_or(start + 3_600_000);
                anyhow::ensure!(end >= start, "end precedes start");
                Ok(Self::Create(DirectCalendarRequest {
                    external_id: None,
                    title: args.title.context("title is required")?,
                    description: None,
                    location: args.location,
                    category: args.category.unwrap_or_else(|| "personal".into()),
                    event_kind: "span".into(),
                    all_day: false,
                    start_at_ms: start,
                    end_at_ms: end,
                    timezone: timezone.into(),
                    reminders_minutes: vec![15],
                }))
            }
            "reschedule" | "update" => {
                let start = time(&args.start_at)?;
                let end = time(&args.end_at)?;
                anyhow::ensure!(
                    args.op != "reschedule" || start.is_some() || end.is_some(),
                    "a new time is required to reschedule"
                );
                Ok(Self::Update(
                    args.event_id.context("event_id is required")?,
                    PatchCalendarRequest {
                        title: args.title,
                        location: args.location.map(Some),
                        start_at_ms: start,
                        end_at_ms: end,
                        status: Some("confirmed".into()),
                        ..Default::default()
                    },
                ))
            }
            "cancel" | "restore" => Ok(Self::Transition {
                id: args.event_id.context("event_id is required")?,
                action: args.op,
                version: None,
            }),
            op => bail!("unsupported calendar_quick_act op `{op}`"),
        }
    }

    fn matches_legacy_intent(&self, intent: &Self) -> bool {
        let mut recorded = self.clone();
        match (&mut recorded, intent) {
            (Self::Create(req), Self::Create(_)) => req.external_id = None,
            (Self::Update(_, patch), Self::Update(_, desired)) => {
                patch.version = None;
                if desired.start_at_ms.is_some() && desired.end_at_ms.is_none() {
                    patch.end_at_ms = None; // v5 filled this from the original duration.
                }
            }
            (Self::Cancel(old), Self::Transition { id, action, .. }) => {
                return old == id && action == "cancel";
            }
            (Self::Restore(old), Self::Transition { id, action, .. }) => {
                return old == id && action == "restore";
            }
            _ => {}
        }
        &recorded == intent
    }

    async fn execute(&self, cal: &CalClient) -> Result<CalendarEvent> {
        match self {
            Self::Create(req) => cal.create_direct_event(req).await,
            Self::Update(id, patch) => cal.patch_event(id, patch).await,
            Self::Transition {
                id,
                action,
                version,
            } => cal.transition_event(id, action, *version).await,
            Self::Cancel(id) => cal.cancel_event(id, None).await,
            Self::Restore(id) => cal.restore_event(id).await,
        }
    }

    fn result_field(&self) -> &'static str {
        match self {
            Self::Create(_) => "created_confirmed_event",
            Self::Update(..) => "rescheduled_event",
            Self::Cancel(_) => "cancelled_event",
            Self::Transition { action, .. } if action == "cancel" => "cancelled_event",
            _ => "restored_event",
        }
    }

    async fn find_applied(
        &self,
        cal: &CalClient,
        key: &str,
        before: Option<&CalendarEvent>,
    ) -> Result<Option<CalendarEvent>> {
        match self {
            Self::Create(req) => {
                let events = cal
                    .list_events(req.start_at_ms, req.end_at_ms.saturating_add(1), None)
                    .await?;
                // aumn-cal's external_id uniqueness is scoped to a source. If a
                // feed also reused the key, let the keyed direct endpoint resolve it.
                let mut matching = events
                    .into_iter()
                    .filter(|ev| ev.external_id.as_deref() == Some(key));
                let event = matching.next();
                if matching.next().is_some() {
                    return Ok(None);
                }
                Ok(event.filter(|ev| {
                    matches!(ev.source.as_str(), "manual" | "agent")
                        && (ev.version > 1
                            || (ev.status == "confirmed"
                                && ev.title == req.title
                                && ev.start_at_ms == req.start_at_ms
                                && ev.end_at_ms == req.end_at_ms
                                && ev.location == req.location))
                }))
            }
            Self::Update(id, patch) => {
                let Some(before) = before else {
                    return Ok(None);
                };
                let current = cal.get_event(id).await?;
                Ok(patch.produced(before, &current).then_some(current))
            }
            Self::Transition { id, action, .. } if action == "cancel" => {
                let Some(before) = before else {
                    return Ok(None);
                };
                let current = cal.get_event(id).await?;
                let patch = PatchCalendarRequest {
                    status: Some("cancelled".into()),
                    ..Default::default()
                };
                Ok(patch.produced(before, &current).then_some(current))
            }
            _ => Ok(None),
        }
    }
}

impl CalendarQuickActTool {
    pub fn new(
        cal: CalClient,
        timezone: impl Into<String>,
        card_router: Arc<CardRouter>,
        channel: Arc<dyn Channel>,
        origin_chat_id: Option<String>,
    ) -> Self {
        Self {
            cal,
            timezone: timezone.into(),
            card_router,
            channel,
            origin_chat_id,
            inbound: None,
            write_lock: Arc::new(tokio::sync::Mutex::new(())),
            pending_reschedule: None,
        }
    }

    fn ensure_inbound_pending(&self) -> Result<()> {
        if let Some((store, channel, id)) = &self.inbound {
            anyhow::ensure!(
                store.is_inbound_update_pending(channel, *id)?,
                "inbound update is no longer pending"
            );
        }
        Ok(())
    }

    fn receipt<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        match &self.inbound {
            Some((store, _, _)) => store.tool_result(key),
            None => Ok(None),
        }
    }

    fn save_receipt(&self, key: &str, value: &impl Serialize) -> Result<()> {
        if let Some((store, _, _)) = &self.inbound {
            store.save_tool_result(key, value)?;
        }
        Ok(())
    }

    async fn plan_write(
        &self,
        mut write: CalendarWrite,
        key: &str,
    ) -> Result<CalendarRequestRecord> {
        let before = match &mut write {
            CalendarWrite::Create(req) => {
                req.external_id = Some(key.into());
                None
            }
            CalendarWrite::Update(id, patch) => {
                let current = self.cal.get_event(id).await?;
                if (patch.start_at_ms.is_some() || patch.end_at_ms.is_some())
                    && let Some((_, request)) = &self.pending_reschedule
                {
                    anyhow::ensure!(
                        request.event_id == *id,
                        "reschedule target does not match the selected card"
                    );
                    anyhow::ensure!(
                        request.event_version.is_none_or(|v| v == current.version),
                        "the schedule has changed since the card was issued"
                    );
                }
                anyhow::ensure!(
                    matches!(current.status.as_str(), "confirmed" | "tentative"),
                    "restore the inactive event before editing it"
                );
                if let (Some(start), None) = (patch.start_at_ms, patch.end_at_ms) {
                    let duration = current
                        .end_at_ms
                        .checked_sub(current.start_at_ms)
                        .context("invalid event duration")?;
                    patch.end_at_ms = Some(
                        start
                            .checked_add(duration)
                            .context("end time out of range")?,
                    );
                }
                anyhow::ensure!(
                    patch.end_at_ms.unwrap_or(current.end_at_ms)
                        >= patch.start_at_ms.unwrap_or(current.start_at_ms),
                    "end precedes start"
                );
                patch.version = Some(current.version);
                Some(Box::new(current))
            }
            CalendarWrite::Transition { id, version, .. } => {
                let current = self.cal.get_event(id).await?;
                *version = Some(current.version);
                Some(Box::new(current))
            }
            CalendarWrite::Cancel(_) | CalendarWrite::Restore(_) => {
                bail!("cannot prepare a legacy transition")
            }
        };
        Ok(CalendarRequestRecord::Prepared { write, before })
    }

    pub(crate) async fn reconcile_pending(&self) -> Result<Vec<String>> {
        let Some((store, channel, id)) = &self.inbound else {
            return Ok(Vec::new());
        };
        let _guard = self.write_lock.lock().await;
        let mut corrections = Vec::new();
        let scope = format!("inbound:{channel}:{id}");
        self.reconcile_legacy_todo_cards(store, &scope).await?;
        for (key, record) in store.calendar_requests::<CalendarRequestRecord>(&scope)? {
            let rejected = format!("{key}:rejected");
            if self.receipt::<String>(&rejected)?.is_some() {
                continue;
            }
            let marker = format!("{key}:host_recovered");
            let result = match self.receipt::<serde_json::Value>(&key)? {
                Some(result) => result,
                None => {
                    if self
                        .receipt::<bool>(&format!("{key}:tool_error"))?
                        .is_some()
                    {
                        self.save_receipt(&marker, &true)?;
                    }
                    let outcome = match &record {
                        CalendarRequestRecord::Todo { todo } => {
                            self.finish_todo_write(&key, todo, true).await
                        }
                        _ => self.finish_write(&key, &record, true).await,
                    };
                    match outcome {
                        Ok(result) => result,
                        Err(_) if self.receipt::<String>(&rejected)?.is_some() => continue,
                        Err(err) => return Err(err),
                    }
                }
            };
            if self.receipt::<bool>(&marker)?.is_some() {
                match &record {
                    CalendarRequestRecord::Todo { .. } => {
                        let todo_val = result
                            .get("todo")
                            .cloned()
                            .unwrap_or_else(|| result.clone());
                        if let Ok(todo) = serde_json::from_value::<CalTodo>(todo_val) {
                            let status = match todo.status.as_str() {
                                "todo" => "待办",
                                "tentative" => "待确认",
                                "done" => "已完成",
                                "cancelled" => "已取消",
                                "dismissed" => "已忽略",
                                other => other,
                            };
                            let action = if result["confirmation_card_id"].is_string() {
                                "，确认卡已发送"
                            } else {
                                ""
                            };
                            corrections.push(format!(
                                "待办写入已核实。「{}」，{}（ID {}，v{}）{}。",
                                todo.title, status, todo.id, todo.version, action
                            ));
                        }
                    }
                    _ => {
                        let (write, _) = record.parts().expect("calendar record");
                        let event: CalendarEvent =
                            serde_json::from_value(result[write.result_field()].clone())?;
                        let status = match event.status.as_str() {
                            "confirmed" => "已确认",
                            "tentative" => "待确认",
                            "cancelled" => "已取消",
                            "dismissed" => "已忽略",
                            other => other,
                        };
                        let action = if result["undo_card_id"].is_string() {
                            "，撤回按钮已发送"
                        } else {
                            ""
                        };
                        corrections.push(format!(
                            "日历写入已核实。「{}」{} 至 {}，{}（ID {}，v{}）{}。",
                            event.title,
                            format_ms_in_tz(event.start_at_ms, &self.timezone),
                            format_ms_in_tz(event.end_at_ms, &self.timezone),
                            status,
                            event.id,
                            event.version,
                            action
                        ));
                    }
                }
            }
        }
        Ok(corrections)
    }

    async fn reconcile_legacy_todo_cards(&self, store: &Store, scope: &str) -> Result<()> {
        for (key, raw) in store.list_kv_prefix(&format!("pending_todo_card:{scope}:"))? {
            let Some(position) = key.strip_prefix("pending_todo_card:") else {
                continue;
            };
            if self.receipt::<serde_json::Value>(position)?.is_none() {
                let LegacyTodoCard { chat_id, todo } = serde_json::from_str(&raw)
                    .context("invalid legacy todo confirmation receipt")?;
                let card = if todo.status == "tentative" {
                    Some(
                        self.card_router
                            .send_tentative_todo_card(self.channel.as_ref(), &chat_id, &todo)
                            .await?,
                    )
                } else {
                    None
                };
                self.save_receipt(
                    position,
                    &serde_json::json!({"todo": todo, "confirmation_card_id": card}),
                )?;
            }
            store.delete_kv(&key)?;
        }
        Ok(())
    }

    /// Only read Hub state for a stopped turn. Keep uncertainty distinct from
    /// a verified rejection when the Hub provides no matching receipt.
    pub(crate) async fn reconcile_stopped(&self, wait_until_ms: i64) -> Result<bool> {
        let Some((store, channel, id)) = &self.inbound else {
            return Ok(false);
        };
        let scope = format!("inbound:{channel}:{id}");
        let mut awaiting_result = false;
        let mut unconfirmed = false;
        for (key, record) in store.calendar_requests::<CalendarRequestRecord>(&scope)? {
            let rejected = format!("{key}:rejected");
            if self.receipt::<serde_json::Value>(&key)?.is_some()
                || self.receipt::<String>(&rejected)?.is_some()
            {
                continue;
            }
            let unconfirmed_key = format!("{key}:stop_unconfirmed");
            if self.receipt::<bool>(&unconfirmed_key)?.is_some() {
                unconfirmed = true;
                continue;
            }
            if let CalendarRequestRecord::Todo { todo: todo_write } = &record {
                let todo_key = format!("{key}:todo");
                let todo = match self.receipt::<CalTodo>(&todo_key)? {
                    Some(todo) => Some(todo),
                    None => match todo_write.find_applied(&self.cal, &key).await {
                        Err(err)
                            if http_status(&err)
                                .is_some_and(|status| matches!(status.as_u16(), 404 | 410)) =>
                        {
                            None
                        }
                        result => result?,
                    },
                };
                if let Some(todo) = todo {
                    self.save_receipt(&todo_key, &todo)?;
                    self.finish_applied_todo(&key, todo_write, todo).await?;
                } else if now_ms() < wait_until_ms {
                    awaiting_result = true;
                } else {
                    self.save_receipt(&unconfirmed_key, &true)?;
                    unconfirmed = true;
                }
                continue;
            }
            let event_key = format!("{key}:event");
            let event = match self.receipt::<CalendarEvent>(&event_key)? {
                Some(event) => Some(event),
                None => {
                    let (write, before) = record.parts().expect("calendar record");
                    match write.find_applied(&self.cal, &key, before).await {
                        Err(err)
                            if http_status(&err)
                                .is_some_and(|status| matches!(status.as_u16(), 404 | 410)) =>
                        {
                            None
                        }
                        result => result?,
                    }
                }
            };
            if let Some(event) = event {
                self.save_receipt(&event_key, &event)?;
                self.finish_applied_write(&key, &record, event).await?;
            } else if now_ms() < wait_until_ms {
                awaiting_result = true;
            } else {
                self.save_receipt(&unconfirmed_key, &true)?;
                unconfirmed = true;
            }
        }
        anyhow::ensure!(
            !awaiting_result,
            "waiting to verify calendar write after /stop"
        );
        Ok(unconfirmed)
    }

    async fn resolve_event(
        &self,
        key: &str,
        record: &CalendarRequestRecord,
        replay: bool,
    ) -> Result<CalendarEvent> {
        let event_key = format!("{key}:event");
        if let Some(event) = self.receipt(&event_key)? {
            return Ok(event);
        }
        let (write, before) = record.parts().expect("calendar record");
        let recovered = if replay {
            match write.find_applied(&self.cal, key, before).await {
                Err(err)
                    if !matches!(write, CalendarWrite::Create(_))
                        && http_status(&err).is_some_and(|s| matches!(s.as_u16(), 404 | 410)) =>
                {
                    self.save_receipt(&format!("{key}:rejected"), &err.to_string())?;
                    return Err(err);
                }
                result => result?,
            }
        } else {
            None
        };
        if let Some(event) = recovered {
            self.save_receipt(&event_key, &event)?;
            return Ok(event);
        }
        self.submit_write(key, record).await
    }

    async fn submit_write(
        &self,
        key: &str,
        record: &CalendarRequestRecord,
    ) -> Result<CalendarEvent> {
        self.ensure_inbound_pending()?;
        let (write, before) = record.parts().expect("calendar record");
        let event = match write.execute(&self.cal.with_write_key(key)).await {
            Ok(event) => event,
            Err(err) => {
                let status = http_status(&err);
                let ambiguous_conflict = matches!(write, CalendarWrite::Create(_))
                    && status.is_some_and(|s| s.as_u16() == 409);
                if !ambiguous_conflict
                    && status.is_some_and(|s| {
                        s.is_client_error() && !matches!(s.as_u16(), 408 | 425 | 429)
                    })
                {
                    self.save_receipt(&format!("{key}:rejected"), &err.to_string())?;
                    return Err(err);
                }
                let Some(event) = write.find_applied(&self.cal, key, before).await? else {
                    return Err(err);
                };
                event
            }
        };
        self.save_receipt(&format!("{key}:event"), &event)?;
        Ok(event)
    }

    async fn finish_write(
        &self,
        key: &str,
        record: &CalendarRequestRecord,
        replay: bool,
    ) -> Result<serde_json::Value> {
        self.ensure_inbound_pending()?;
        if self.inbound.is_some() {
            // Once submitted, a calendar write and its undo-card receipt finish
            // independently of the cancellable model loop.
            let tool = self.clone();
            let key = key.to_owned();
            let record = record.clone();
            return tokio::spawn(
                async move { tool.finish_started_write(&key, &record, replay).await },
            )
            .await
            .context("calendar write task exited")?;
        }
        self.finish_started_write(key, record, replay).await
    }

    async fn finish_started_write(
        &self,
        key: &str,
        record: &CalendarRequestRecord,
        replay: bool,
    ) -> Result<serde_json::Value> {
        if let Some(result) = self.receipt(key)? {
            return Ok(result);
        }
        if let Some(reason) = self.receipt::<String>(&format!("{key}:rejected"))? {
            bail!("{reason}");
        }
        let event = self.resolve_event(key, record, replay).await?;
        self.finish_applied_write(key, record, event).await
    }

    async fn finish_applied_write(
        &self,
        key: &str,
        record: &CalendarRequestRecord,
        event: CalendarEvent,
    ) -> Result<serde_json::Value> {
        let (write, _) = record.parts().expect("calendar record");
        let chat = self
            .origin_chat_id
            .clone()
            .or_else(|| self.channel.default_chat_id());
        let result = match write {
            CalendarWrite::Create(_) | CalendarWrite::Update(..) => {
                let created = matches!(write, CalendarWrite::Create(_));
                if matches!(write, CalendarWrite::Update(_, patch) if patch.start_at_ms.is_some() || patch.end_at_ms.is_some())
                    && let Some((store, request)) = &self.pending_reschedule
                    && request.event_id == event.id
                {
                    store.finish_pending_reschedule(request)?;
                }
                // A recovered creation may have been edited since the original response was lost.
                // Only issue the creation's undo for its original revision.
                let undo = match chat {
                    Some(id) if created && event.version == 1 => Some(
                        self.card_router
                            .send_confirmed_undo_card(self.channel.as_ref(), &id, &event)
                            .await?,
                    ),
                    Some(id) if !created => Some(
                        self.card_router
                            .send_rescheduled_undo_card(self.channel.as_ref(), &id, &event)
                            .await?,
                    ),
                    _ => None,
                };
                serde_json::json!({ (write.result_field()): event, "undo_card_id": undo })
            }
            _ => serde_json::json!({ (write.result_field()): event }),
        };
        self.save_receipt(key, &result)?;
        Ok(result)
    }

    pub(crate) async fn execute_todo_intent(
        &self,
        mut write: TodoWrite,
        legacy_position: Option<&str>,
    ) -> Result<serde_json::Value> {
        let _guard = self.write_lock.lock().await;
        let mut key = match &self.inbound {
            Some((_, channel, id)) => {
                let fingerprint =
                    Sha256::digest(serde_json::to_vec(&write).map_err(anyhow::Error::from)?);
                format!("inbound:{channel}:{id}:calendar:todo_{fingerprint:x}")
            }
            None => format!("cal:todo:{}", uuid::Uuid::new_v4()),
        };
        if let Some(done) = self.receipt(&key)? {
            return Ok(done);
        }
        let mut saved = self.receipt::<CalendarRequestRecord>(&format!("{key}:request"))?;
        if saved.is_none()
            && let Some((store, channel, id)) = &self.inbound
            && let TodoWrite::Create {
                proposal, title, ..
            } = &write
        {
            let scope = format!("inbound:{channel}:{id}");
            for (old_key, record) in store.calendar_requests::<CalendarRequestRecord>(&scope)? {
                if let CalendarRequestRecord::Todo {
                    todo:
                        TodoWrite::Create {
                            proposal: old_proposal,
                            title: old_title,
                            ..
                        },
                } = &record
                    && old_proposal == proposal
                    && old_title == title
                    && self.receipt::<serde_json::Value>(&old_key)?.is_none()
                    && self
                        .receipt::<String>(&format!("{old_key}:rejected"))?
                        .is_none()
                    && self
                        .receipt::<bool>(&format!("{old_key}:tool_error"))?
                        .is_some()
                {
                    key = old_key;
                    saved = Some(record);
                    break;
                }
            }
        }
        let mut replay = saved.is_some();
        let active_write = match saved {
            Some(CalendarRequestRecord::Todo { todo }) => todo,
            _ => {
                if let Some(position) = legacy_position
                    && let TodoWrite::Create {
                        legacy_external_id, ..
                    } = &mut write
                {
                    if let Some(done) = self.receipt::<serde_json::Value>(position)? {
                        self.save_receipt(&key, &done)?;
                        return Ok(done);
                    }
                    // Old checkpoints parked the accepted tool call before sending it.
                    // Carry its external ID in the journal even if Cal's lookup is empty.
                    *legacy_external_id = Some(position.to_owned());
                    replay = true;
                }
                if let Some((store, channel, id)) = &self.inbound {
                    store.prepare_inbound_calendar_write(
                        channel,
                        *id,
                        &format!("{key}:request"),
                        &CalendarRequestRecord::Todo {
                            todo: write.clone(),
                        },
                    )?;
                }
                write
            }
        };
        match self.finish_todo_write(&key, &active_write, replay).await {
            Ok(result) => Ok(result),
            Err(err) => {
                self.save_receipt(&format!("{key}:tool_error"), &true)?;
                Err(err)
            }
        }
    }

    async fn resolve_todo(&self, key: &str, write: &TodoWrite, replay: bool) -> Result<CalTodo> {
        let todo_key = format!("{key}:todo");
        if let Some(todo) = self.receipt(&todo_key)? {
            return Ok(todo);
        }
        let recovered = if replay {
            match write.find_applied(&self.cal, key).await {
                Err(err)
                    if !matches!(write, TodoWrite::Create { .. })
                        && http_status(&err).is_some_and(|s| matches!(s.as_u16(), 404 | 410)) =>
                {
                    self.save_receipt(&format!("{key}:rejected"), &err.to_string())?;
                    return Err(err);
                }
                result => result?,
            }
        } else {
            None
        };
        if let Some(todo) = recovered {
            self.save_receipt(&todo_key, &todo)?;
            return Ok(todo);
        }
        self.submit_todo(key, write).await
    }

    async fn submit_todo(&self, key: &str, write: &TodoWrite) -> Result<CalTodo> {
        self.ensure_inbound_pending()?;
        let todo = match write.execute(&self.cal, key).await {
            Ok(todo) => todo,
            Err(err) => {
                let status = http_status(&err);
                let ambiguous_conflict = matches!(write, TodoWrite::Create { .. })
                    && status.is_some_and(|s| s.as_u16() == 409);
                if !ambiguous_conflict
                    && status.is_some_and(|s| {
                        s.is_client_error() && !matches!(s.as_u16(), 408 | 425 | 429)
                    })
                {
                    self.save_receipt(&format!("{key}:rejected"), &err.to_string())?;
                    return Err(err);
                }
                let Some(todo) = write.find_applied(&self.cal, key).await? else {
                    return Err(err);
                };
                todo
            }
        };
        self.save_receipt(&format!("{key}:todo"), &todo)?;
        Ok(todo)
    }

    async fn finish_todo_write(
        &self,
        key: &str,
        write: &TodoWrite,
        replay: bool,
    ) -> Result<serde_json::Value> {
        self.ensure_inbound_pending()?;
        if self.inbound.is_some() {
            let tool = self.clone();
            let key = key.to_owned();
            let write = write.clone();
            return tokio::spawn(async move {
                tool.finish_started_todo_write(&key, &write, replay).await
            })
            .await
            .context("todo write task exited")?;
        }
        self.finish_started_todo_write(key, write, replay).await
    }

    async fn finish_started_todo_write(
        &self,
        key: &str,
        write: &TodoWrite,
        replay: bool,
    ) -> Result<serde_json::Value> {
        if let Some(result) = self.receipt(key)? {
            return Ok(result);
        }
        if let Some(reason) = self.receipt::<String>(&format!("{key}:rejected"))? {
            bail!("{reason}");
        }
        let todo = self.resolve_todo(key, write, replay).await?;
        self.finish_applied_todo(key, write, todo).await
    }

    async fn finish_applied_todo(
        &self,
        key: &str,
        write: &TodoWrite,
        todo: CalTodo,
    ) -> Result<serde_json::Value> {
        let result = if write.is_proposal() {
            let chat = self
                .origin_chat_id
                .clone()
                .or_else(|| self.channel.default_chat_id())
                .context("todo confirmation requires a chat")?;
            let card = if todo.status == "tentative" {
                Some(
                    self.card_router
                        .send_tentative_todo_card(self.channel.as_ref(), &chat, &todo)
                        .await?,
                )
            } else {
                None
            };
            serde_json::json!({ "todo": todo, "confirmation_card_id": card })
        } else {
            serde_json::to_value(&todo)?
        };
        self.save_receipt(key, &result)?;
        Ok(result)
    }
}

impl Tool for CalendarQuickActTool {
    const NAME: &'static str = "calendar_quick_act";
    type Args = CalendarQuickActArgs;
    type Output = serde_json::Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Fast <10ms direct calendar operation on local aumn-hub ONLY for explicit user commands: \
         `list`, `create_confirmed` (auto-sends `[↩️ 撤回]` card), `reschedule`/`update` an existing `event_id` \
         (auto-sends `[↩️ 撤回]` card), `cancel`, or `restore`."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        if args.op == "list" {
            let from_ms = match &args.start_at {
                Some(s) => parse_flexible_time_ms(s, &self.timezone)?,
                None => now_ms(),
            };
            let to_ms = match &args.end_at {
                Some(e) => parse_flexible_time_ms(e, &self.timezone)?,
                None => from_ms + 7 * 86_400_000,
            };
            let events = self
                .cal
                .list_events(from_ms, to_ms, Some(&["confirmed", "tentative"]))
                .await?;
            return Ok(serde_json::json!({ "events": events }));
        }

        let _guard = self.write_lock.lock().await;
        let intent = CalendarWrite::from_args(args, &self.timezone)?;
        let mut key = match &self.inbound {
            Some((_, channel, id)) => {
                let fingerprint =
                    Sha256::digest(serde_json::to_vec(&intent).map_err(anyhow::Error::from)?);
                format!("inbound:{channel}:{id}:calendar:{fingerprint:x}")
            }
            None => format!("calendar:{}", uuid::Uuid::new_v4()),
        };
        let mut saved = self.receipt::<CalendarRequestRecord>(&format!("{key}:request"))?;
        if saved.is_none()
            && let Some((store, channel, id)) = &self.inbound
        {
            // Look up pre-upgrade requests by their persisted wire arguments.
            // Changing the timestamp spelling must not create a new external_id.
            let scope = format!("inbound:{channel}:{id}");
            for (old_key, write) in store.calendar_requests::<CalendarRequestRecord>(&scope)? {
                if let CalendarRequestRecord::Legacy(old_write) = &write
                    && old_write.matches_legacy_intent(&intent)
                {
                    key = old_key;
                    saved = Some(write);
                    break;
                }
            }
        }
        let replay = saved.is_some();
        let write = match saved {
            Some(write) => write,
            None => {
                let write = self.plan_write(intent, &key).await?;
                if let Some((store, channel, id)) = &self.inbound {
                    store.prepare_inbound_calendar_write(
                        channel,
                        *id,
                        &format!("{key}:request"),
                        &write,
                    )?;
                }
                write
            }
        };
        match self.finish_write(&key, &write, replay).await {
            Ok(result) => Ok(result),
            Err(err) => {
                self.save_receipt(&format!("{key}:tool_error"), &true)?;
                Err(err.into())
            }
        }
    }
}
