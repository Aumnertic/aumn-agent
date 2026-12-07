use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{AgentToolError, format_ms_in_tz, parse_flexible_time_ms};
use crate::cal_client::{CalClient, CalendarEvent, DirectCalendarRequest, PatchCalendarRequest};
use crate::channels::{CardRouter, Channel};
use crate::inbox_client::http_status;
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

/// v5 rows contain just the wire request. New rows save the event we read and the
/// conditional request together, before any bytes are sent to the Hub.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum CalendarRequestRecord {
    Prepared {
        write: CalendarWrite,
        before: Option<Box<CalendarEvent>>,
    },
    Legacy(CalendarWrite),
}

impl CalendarRequestRecord {
    fn parts(&self) -> (&CalendarWrite, Option<&CalendarEvent>) {
        match self {
            Self::Prepared { write, before } => (write, before.as_deref()),
            Self::Legacy(write) => (write, None),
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
        for (kv_key, raw) in store.list_kv_prefix(&format!("pending_todo_card:{scope}:"))? {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
                && let (Some(chat), Ok(todo)) = (
                    val["chat_id"].as_str(),
                    serde_json::from_value::<crate::cal_client::CalTodo>(val["todo"].clone()),
                )
            {
                let op_key = kv_key
                    .strip_prefix("pending_todo_card:")
                    .unwrap_or(&kv_key);
                if self.receipt::<serde_json::Value>(op_key)?.is_none() {
                    let card = if todo.status == "tentative" {
                        Some(
                            self.card_router
                                .send_tentative_todo_card(self.channel.as_ref(), chat, &todo)
                                .await?,
                        )
                    } else {
                        None
                    };
                    let out = serde_json::json!({"todo": todo, "confirmation_card_id": card});
                    self.save_receipt(op_key, &out)?;
                }
                let _ = store.delete_kv(&kv_key);
            }
        }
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
                    match self.finish_write(&key, &record, true).await {
                        Ok(result) => result,
                        Err(_) if self.receipt::<String>(&rejected)?.is_some() => continue,
                        Err(err) => return Err(err),
                    }
                }
            };
            if self.receipt::<bool>(&marker)?.is_some() {
                let (write, _) = record.parts();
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
        Ok(corrections)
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
            let event_key = format!("{key}:event");
            let event = match self.receipt::<CalendarEvent>(&event_key)? {
                Some(event) => Some(event),
                None => {
                    let (write, before) = record.parts();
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
        let (write, before) = record.parts();
        let recovered = if replay {
            match write.find_applied(&self.cal, key, before).await {
                Err(err)
                    if !matches!(write, CalendarWrite::Create(_))
                        && http_status(&err)
                            .is_some_and(|s| matches!(s.as_u16(), 404 | 410)) =>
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
        let (write, before) = record.parts();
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
        let (write, _) = record.parts();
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
