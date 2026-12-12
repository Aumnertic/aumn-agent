use anyhow::{anyhow, bail, ensure};
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::CronTaskConfig;
use crate::scheduler::cron::validate_and_next_occurrence_ms;
use crate::store::{
    AppendTrackedUpdateOutcome, NewTrackedItem, NewTrackedItemUpdate, ScheduledCronTaskRecord,
    Store, TrackedItemRecord, TrackedItemUpdateRecord, is_tracked_item_visible_to, now_ms,
};

use super::{AgentToolError, InboundToolCall, format_ms_in_tz, parse_flexible_time_ms};

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct TrackingToolArgs {
    /// Operation:
    /// - `"create"`: create a tracked item (`tracked_items`) and optional initial entry
    /// - `"create_entry"` (or `"append_update"`): append a new progress record to `tracked_item_updates`
    /// - `"update_meta"`: update item title, background, linked calendar/todo IDs, or reference paths
    /// - `"bind_check"`: bind a shared hook (`hub-digest` / `hub-urgent`), dedicated hook, or `cron` schedule
    /// - `"set_status"`: set item status (`"active"`, `"paused"`, or `"completed"`) with a user-visible `reason`
    /// - `"list"` / `"search"`: list or search tracked items
    /// - `"get"` / `"timeline"`: inspect a tracked item and its chronological timeline (newest effective first; pass `cursor` to page older history)
    pub op: String,
    /// Tracked item ID (required for `create_entry`, `update_meta`, `bind_check`, `set_status`, `get`; optional for `create`).
    #[serde(default)]
    pub item_id: Option<String>,
    /// Item title (for `create` / `update_meta`) or progress entry title (for `create_entry`).
    #[serde(default)]
    pub title: Option<String>,
    /// Background context for the item (`create` / `update_meta`).
    #[serde(default)]
    pub background: Option<String>,
    /// Concise conclusion as of this item/update (`create` / `create_entry`).
    #[serde(default)]
    pub current_state: Option<String>,
    /// Detailed description for a progress update (`create_entry`).
    #[serde(default)]
    pub description: Option<String>,
    /// When the progress actually took effect (ISO-8601 / RFC3339 or `YYYY-MM-DD HH:MM`), allowing
    /// late-arriving historical messages to be inserted at their true effective time.
    #[serde(default)]
    pub effective_at: Option<String>,
    /// Provenance kind (e.g. `"user_chat"`, `"inbox"`, `"hook"`, `"cron"`).
    #[serde(default)]
    pub source_kind: Option<String>,
    /// Source event identifier for deduplication and traceability (e.g. inbox event ID `"42"`).
    #[serde(default)]
    pub source_event_id: Option<String>,
    /// Human-readable provenance citation (e.g. `"竞赛群 张老师 2026-12-09 14:20: 报名顺延至周日"`).
    #[serde(default)]
    pub source_ref: Option<String>,
    /// Optional linked `aumn-cal` event ID.
    #[serde(default)]
    pub cal_event_id: Option<String>,
    /// Optional linked `aumn-cal` Todo ID.
    #[serde(default)]
    pub cal_todo_id: Option<String>,
    /// Optional references to memory pages, workspace `GOAL.md`, `goal:<goal_id>`, or attachment paths.
    #[serde(default)]
    pub refs: Option<Vec<String>>,
    /// Target status for `set_status` (`"active"`, `"paused"`, or `"completed"`) or filter for `list`.
    #[serde(default)]
    pub status: Option<String>,
    /// User-visible reason for `set_status` (e.g. `"已完成报名提交"` or `"用户表示不用继续跟进"`).
    #[serde(default)]
    pub reason: Option<String>,
    /// Keyword filter for `list` / `search`.
    #[serde(default)]
    pub query: Option<String>,
    /// Max items or timeline entries to return.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Pagination cursor (`"<effective_at_ms>:<seq>"`, returned as `next_cursor`) to retrieve older timeline pages in `get` / `timeline`.
    #[serde(default)]
    pub cursor: Option<String>,
    /// For `bind_check`: `"shared_hook"` (e.g. `"hub-digest"`), `"dedicated_hook"`, or `"cron"`.
    #[serde(default)]
    pub check_kind: Option<String>,
    /// For `bind_check`: hook name (`"hub-digest"`, `"hub-urgent"`, custom hook) or cron task ID.
    #[serde(default)]
    pub target_name: Option<String>,
    /// For `bind_check` with `check_kind == "cron"`: 5-field cron expression (creates a linked cron schedule).
    #[serde(default)]
    pub cron: Option<String>,
    /// For `bind_check` with `check_kind == "cron"`: check prompt.
    #[serde(default)]
    pub cron_prompt: Option<String>,
    /// Optional inbox source filter (`"dingtalk"`, etc.) when binding to a shared hook.
    #[serde(default)]
    pub source_filter: Option<String>,
    /// Optional inbox conversation ID filter when binding to a shared hook.
    #[serde(default)]
    pub conversation_filter: Option<String>,
    /// Optional keywords matching this tracked item in group messages.
    #[serde(default)]
    pub keywords: Vec<String>,
}

#[derive(Deserialize)]
struct RawTrackingToolArgs {
    op: String,
    #[serde(default)]
    item_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    background: Option<String>,
    #[serde(default)]
    current_state: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    effective_at: Option<String>,
    #[serde(default)]
    source_kind: Option<String>,
    #[serde(default)]
    source_event_id: Option<String>,
    #[serde(default)]
    source_ref: Option<String>,
    #[serde(default)]
    goal_id: Option<String>,
    #[serde(default)]
    cal_event_id: Option<String>,
    #[serde(default)]
    cal_todo_id: Option<String>,
    #[serde(default)]
    refs: Option<Vec<String>>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    before_cursor: Option<String>,
    #[serde(default)]
    check_kind: Option<String>,
    #[serde(default)]
    target_name: Option<String>,
    #[serde(default)]
    cron: Option<String>,
    #[serde(default)]
    cron_prompt: Option<String>,
    #[serde(default)]
    source_filter: Option<String>,
    #[serde(default)]
    conversation_filter: Option<String>,
    #[serde(default)]
    keywords: Vec<String>,
}

impl<'de> Deserialize<'de> for TrackingToolArgs {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawTrackingToolArgs::deserialize(deserializer)?;
        let cursor = match raw.cursor {
            Some(s) if !s.trim().is_empty() => Some(s),
            Some(empty) => raw
                .before_cursor
                .filter(|s| !s.trim().is_empty())
                .or(Some(empty)),
            None => raw.before_cursor,
        };
        let mut refs = raw.refs;
        if let Some(raw_gid) = raw.goal_id.as_deref() {
            let gid = raw_gid.trim();
            match &mut refs {
                Some(list) => {
                    list.retain(|r| !r.trim().starts_with("goal:"));
                    if !gid.is_empty() {
                        list.push(format!("goal:{gid}"));
                    }
                }
                None => {
                    refs = Some(vec![format!("__patch_goal__:{gid}")]);
                }
            }
        }
        Ok(Self {
            op: raw.op,
            item_id: raw.item_id,
            title: raw.title,
            background: raw.background,
            current_state: raw.current_state,
            description: raw.description,
            effective_at: raw.effective_at,
            source_kind: raw.source_kind,
            source_event_id: raw.source_event_id,
            source_ref: raw.source_ref,
            cal_event_id: raw.cal_event_id,
            cal_todo_id: raw.cal_todo_id,
            refs,
            status: raw.status,
            reason: raw.reason,
            query: raw.query,
            limit: raw.limit,
            cursor,
            check_kind: raw.check_kind,
            target_name: raw.target_name,
            cron: raw.cron,
            cron_prompt: raw.cron_prompt,
            source_filter: raw.source_filter,
            conversation_filter: raw.conversation_filter,
            keywords: raw.keywords,
        })
    }
}

#[derive(Clone)]
pub struct TrackingTool {
    pub store: Store,
    pub timezone: String,
    pub origin_channel: Option<String>,
    pub origin_chat_id: Option<String>,
    pub scheduler_enabled: bool,
    pub static_cron_tasks: Vec<CronTaskConfig>,
    pub hooks_enabled: bool,
    pub patrol_enabled: bool,
    pub hooks_seed_builtins: bool,
    pub default_bind_tracking: bool,
}

fn validate_cron_task_id(id: &str) -> anyhow::Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
        "cron target_name must contain 1–64 ASCII letters, digits, hyphens or underscores"
    );
    Ok(())
}

fn parse_timeline_cursor(raw: &str) -> anyhow::Result<(i64, i64)> {
    let (eff_raw, seq_raw) = raw
        .trim()
        .split_once(':')
        .ok_or_else(|| anyhow!("invalid timeline cursor `{raw}`: expected `<effective_at_ms>:<seq>`"))?;
    let eff = eff_raw
        .parse::<i64>()
        .map_err(|_| anyhow!("invalid timeline cursor `{raw}`: expected integer `effective_at_ms`"))?;
    let seq = seq_raw
        .parse::<i64>()
        .map_err(|_| anyhow!("invalid timeline cursor `{raw}`: expected integer `seq`"))?;
    Ok((eff, seq))
}

impl Tool for TrackingTool {
    const NAME: &'static str = "tracking";
    type Args = TrackingToolArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Create, update (`create_entry`), query (`list`/`get`), bind background checks (`bind_check`), \
         or close (`set_status`) cross-session tracked items (`tracked_items` & `tracked_item_updates`). \
         For an undecided plan, track the concrete open question and state what is unconfirmed in `current_state`. \
         Creation may start automatic follow-up. Check existing items with `list`/`search` first."
            .to_string()
    }

    fn parameters(&self) -> Value {
        let mut schema = args_schema::<Self::Args>();
        if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
            props.insert(
                "goal_id".into(),
                json!({
                    "type": ["string", "null"],
                    "description": "Optional linked `aumn-cal` Goal ID (mirrored to the Goal panel in `aumn-cal`)."
                }),
            );
        }
        schema
    }

    async fn call(
        &self,
        context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        self.execute(context, args)
            .await
            .map_err(AgentToolError::from)
    }
}

fn goal_id_from_refs(refs: &[String]) -> Option<&str> {
    refs.iter()
        .find_map(|r| r.trim().strip_prefix("goal:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn resolve_refs_with_goal_patch(
    incoming: Option<&[String]>,
    existing: Option<&[String]>,
) -> Option<Vec<String>> {
    let list = incoming?;
    if list.len() == 1
        && let Some(gid) = list[0].strip_prefix("__patch_goal__:")
    {
        let mut base: Vec<String> = existing
            .unwrap_or(&[])
            .iter()
            .filter(|r| !r.trim().starts_with("goal:"))
            .cloned()
            .collect();
        let gid = gid.trim();
        if !gid.is_empty() {
            base.push(format!("goal:{gid}"));
        }
        return Some(base);
    }
    Some(list.to_vec())
}

impl TrackingTool {
    fn ensure_item_visible(&self, item_id: &str) -> anyhow::Result<TrackedItemRecord> {
        let item = self
            .store
            .get_tracked_item(item_id)?
            .ok_or_else(|| anyhow!("tracked item `{item_id}` not found"))?;
        ensure!(
            is_tracked_item_visible_to(
                &item,
                self.origin_channel.as_deref(),
                self.origin_chat_id.as_deref(),
            ),
            "tracked item `{item_id}` not found"
        );
        Ok(item)
    }

    async fn execute(
        &self,
        context: &mut ToolContext,
        args: TrackingToolArgs,
    ) -> anyhow::Result<Value> {
        let tz = &self.timezone;
        match args.op.trim() {
            "create" => {
                let title = args
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`title` is required for `create`"))?;
                let initial_state = args
                    .current_state
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("已建项，等待后续进展");
                let effective_at_ms = match args
                    .effective_at
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw) => Some(parse_flexible_time_ms(raw, tz)?),
                    None => None,
                };
                let item_id = match args
                    .item_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(id) => id.to_owned(),
                    None => match InboundToolCall::from_context(context).map_err(|e| anyhow!(e.0))?
                    {
                        Some(key) => format!(
                            "trk_{:.16}",
                            format!("{:x}", Sha256::digest(key.as_bytes()))
                        ),
                        None => format!("trk_{}", uuid::Uuid::now_v7().simple()),
                    },
                };
                let resolved_refs =
                    resolve_refs_with_goal_patch(args.refs.as_deref(), None).unwrap_or_default();
                let schedule = if let Some(cron_expr) = args
                    .cron
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    ensure!(
                        self.scheduler_enabled,
                        "cannot schedule cron follow-up while `scheduler.enabled` is false"
                    );
                    validate_and_next_occurrence_ms(cron_expr, tz, now_ms())?;
                    let cid = args
                        .target_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("cron_trk_{}", item_id));
                    validate_cron_task_id(&cid)?;
                    if self.static_cron_tasks.iter().any(|t| t.id == cid) {
                        bail!(
                            "cron target_name `{cid}` conflicts with a static `agent.toml` cron task"
                        );
                    }
                    let prompt = args.cron_prompt.unwrap_or_else(|| {
                        format!(
                            "复查跟踪项「{}」（{}）的最新进展，若有实质信息增量或可代办事项先处理并交主 Agent 选发。",
                            title, item_id
                        )
                    });
                    let now = now_ms();
                    Some(ScheduledCronTaskRecord {
                        task_id: cid,
                        title: format!("复查：{}", title),
                        cron_expr: cron_expr.to_owned(),
                        timezone: tz.clone(),
                        prompt,
                        target_channel: self.origin_channel.clone(),
                        target_chat_id: self.origin_chat_id.clone(),
                        tracked_item_id: Some(item_id.clone()),
                        status: "active".into(),
                        cancel_reason: None,
                        created_at_ms: now,
                        updated_at_ms: now,
                    })
                } else {
                    None
                };
                let (item, initial_update) = self.store.create_tracked_item_with_schedule(
                    &NewTrackedItem {
                        item_id,
                        title: title.to_owned(),
                        background: args.background.unwrap_or_default(),
                        initial_state: initial_state.to_owned(),
                        initial_update_title: Some("初始状态".into()),
                        initial_description: args.description,
                        effective_at_ms,
                        cal_event_id: args.cal_event_id,
                        cal_todo_id: args.cal_todo_id,
                        refs: resolved_refs,
                        origin_channel: self.origin_channel.clone(),
                        origin_chat_id: self.origin_chat_id.clone(),
                        source_kind: args.source_kind.or_else(|| Some("user_chat".into())),
                        source_event_id: args.source_event_id,
                        source_ref: args.source_ref,
                    },
                    self.default_bind_tracking,
                    schedule.as_ref(),
                )?;
                let mut auto_subscriptions = Vec::new();
                if self.default_bind_tracking && self.hooks_enabled && self.patrol_enabled {
                    let hub_digest_ready = match self.store.get_hook("hub-digest")? {
                        Some(hook) => hook.enabled,
                        None => self.hooks_seed_builtins,
                    };
                    if hub_digest_ready {
                        let default_kws = if args.keywords.is_empty() {
                            vec![title.to_owned()]
                        } else {
                            args.keywords.clone()
                        };
                        if let Ok(sub) = self.store.upsert_tracked_item_subscription(
                            &item.item_id,
                            "shared_hook",
                            "hub-digest",
                            args.source_filter.as_deref(),
                            args.conversation_filter.as_deref(),
                            &default_kws,
                        ) {
                            auto_subscriptions.push(sub);
                        }
                    }
                }
                if let Some(saved) = schedule {
                    let sub = self.store.upsert_tracked_item_subscription(
                        &item.item_id,
                        "cron",
                        &saved.task_id,
                        None,
                        None,
                        &args.keywords,
                    )?;
                    auto_subscriptions.push(sub);
                }
                if let Some(cal) = self.store.cal_client() {
                    cal.mirror_tracked_item_best_effort(
                        &self.store,
                        &item.item_id,
                        goal_id_from_refs(&item.refs),
                    )
                    .await;
                }
                Ok(json!({
                    "item": item_view_with_store(&self.store, &item, tz),
                    "initial_update": initial_update.as_ref().map(|u| update_view(u, tz)),
                    "auto_scheduled": self.default_bind_tracking || !auto_subscriptions.is_empty(),
                    "subscriptions": auto_subscriptions,
                }))
            }
            "create_entry" | "append_update" | "update" => {
                let item_id = args
                    .item_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`item_id` is required for `create_entry`"))?;
                self.ensure_item_visible(item_id)?;
                let current_state = args
                    .current_state
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`current_state` is required for `create_entry`"))?;
                let title = args
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        let end = current_state.floor_char_boundary(36);
                        &current_state[..end]
                    });
                let effective_at_ms = match args
                    .effective_at
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw) => Some(parse_flexible_time_ms(raw, tz)?),
                    None => None,
                };
                let deterministic_uid = InboundToolCall::from_context(context)
                    .map_err(|e| anyhow!(e.0))?
                    .map(|key| {
                        format!(
                            "upd_{:.20}",
                            format!("{:x}", Sha256::digest(key.as_bytes()))
                        )
                    });
                let outcome = self.store.append_tracked_item_update(&NewTrackedItemUpdate {
                    update_id: deterministic_uid,
                    item_id: item_id.to_owned(),
                    title: title.to_owned(),
                    current_state: current_state.to_owned(),
                    description: args.description.unwrap_or_default(),
                    effective_at_ms,
                    source_kind: args.source_kind,
                    source_event_id: args.source_event_id,
                    source_ref: args.source_ref,
                    notified: false,
                    require_active: true,
                })?;
                match outcome {
                    AppendTrackedUpdateOutcome::Appended { item, update } => {
                        if let Some(cal) = self.store.cal_client() {
                            cal.mirror_tracked_item_best_effort(
                                &self.store,
                                &item.item_id,
                                goal_id_from_refs(&item.refs),
                            )
                            .await;
                        }
                        Ok(json!({
                            "status": "appended",
                            "deduplicated": false,
                            "item": item_view_with_store(&self.store, &item, tz),
                            "update": update_view(&update, tz),
                        }))
                    }
                    AppendTrackedUpdateOutcome::Deduplicated { item, existing } => Ok(json!({
                        "status": "deduplicated",
                        "deduplicated": true,
                        "item": item_view_with_store(&self.store, &item, tz),
                        "update": update_view(&existing, tz),
                    })),
                    AppendTrackedUpdateOutcome::InactiveItem { item } => Ok(json!({
                        "status": "inactive_ignored",
                        "deduplicated": false,
                        "item": item_view_with_store(&self.store, &item, tz),
                        "note": "Tracked item is already completed; no update was recorded.",
                    })),
                }
            }
            "update_meta" => {
                let item_id = args
                    .item_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`item_id` is required for `update_meta`"))?;
                let existing = self.ensure_item_visible(item_id)?;
                let resolved_refs =
                    resolve_refs_with_goal_patch(args.refs.as_deref(), Some(&existing.refs));
                let updated = self
                    .store
                    .update_tracked_item_metadata(
                        item_id,
                        args.title.as_deref(),
                        args.background.as_deref(),
                        args.cal_event_id.as_deref(),
                        args.cal_todo_id.as_deref(),
                        resolved_refs.as_deref(),
                    )?
                    .ok_or_else(|| anyhow!("tracked item `{item_id}` not found"))?;
                if let Some(cal) = self.store.cal_client() {
                    cal.mirror_tracked_item_best_effort(
                        &self.store,
                        &updated.item_id,
                        goal_id_from_refs(&updated.refs),
                    )
                    .await;
                }
                Ok(json!({ "item": item_view_with_store(&self.store, &updated, tz) }))
            }
            "bind_check" => {
                let item_id = args
                    .item_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`item_id` is required for `bind_check`"))?;
                self.ensure_item_visible(item_id)?;
                let kind = args
                    .check_kind
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("shared_hook");
                if kind == "cron" {
                    ensure!(
                        self.scheduler_enabled,
                        "cannot schedule cron follow-up while `scheduler.enabled` is false"
                    );
                    if let Some(cron_expr) =
                        args.cron.as_deref().map(str::trim).filter(|s| !s.is_empty())
                    {
                        validate_and_next_occurrence_ms(cron_expr, tz, now_ms())?;
                        let cid = args
                            .target_name
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("cron_trk_{item_id}"));
                        validate_cron_task_id(&cid)?;
                        if self.static_cron_tasks.iter().any(|t| t.id == cid) {
                            bail!(
                                "cron target_name `{cid}` conflicts with a static `agent.toml` cron task"
                            );
                        }
                        let item = self
                            .store
                            .get_tracked_item(item_id)?
                            .ok_or_else(|| anyhow!("tracked item `{item_id}` not found"))?;
                        ensure!(
                            item.status == "active",
                            "cannot bind subscription to completed tracked item `{item_id}`"
                        );
                        let prompt = args.cron_prompt.unwrap_or_else(|| {
                            format!(
                                "复查跟踪项「{}」（{item_id}）的最新进展，仅在截止变更或需用户决策时提醒。",
                                item.title
                            )
                        });
                        let now = now_ms();
                        let saved =
                            self.store
                                .insert_scheduled_cron_task(&ScheduledCronTaskRecord {
                                    task_id: cid,
                                    title: format!("复查：{}", item.title),
                                    cron_expr: cron_expr.to_owned(),
                                    timezone: tz.clone(),
                                    prompt,
                                    target_channel: self.origin_channel.clone(),
                                    target_chat_id: self.origin_chat_id.clone(),
                                    tracked_item_id: Some(item_id.to_owned()),
                                    status: "active".into(),
                                    cancel_reason: None,
                                    created_at_ms: now,
                                    updated_at_ms: now,
                                })?;
                        let sub = self.store.upsert_tracked_item_subscription(
                            item_id,
                            "cron",
                            &saved.task_id,
                            None,
                            None,
                            &args.keywords,
                        )?;
                        return Ok(json!({ "subscription": sub }));
                    }
                    let existing_id = args
                        .target_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            anyhow!(
                                "`cron` expression or existing `target_name` is required for `check_kind = \"cron\"`"
                            )
                        })?;
                    if self.static_cron_tasks.iter().any(|t| t.id == existing_id) {
                        bail!(
                            "static `agent.toml` cron task `{existing_id}` cannot be dynamically bound to a tracked item"
                        );
                    }
                    let (_, sub) = self.store.bind_existing_cron_task_to_tracked_item(
                        existing_id,
                        item_id,
                        &args.keywords,
                    )?;
                    return Ok(json!({ "subscription": sub }));
                }

                ensure!(
                    matches!(kind, "shared_hook" | "dedicated_hook"),
                    "invalid check_kind `{kind}`: expected `shared_hook`, `dedicated_hook`, or `cron`"
                );
                ensure!(
                    self.hooks_enabled,
                    "cannot bind hook follow-up while `hooks.enabled` is false"
                );
                let target = args
                    .target_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("hub-digest");
                if matches!(target, "hub-digest" | "hub-urgent") {
                    ensure!(
                        self.patrol_enabled,
                        "cannot bind `{target}` while `patrol.enabled` is false"
                    );
                } else if target == "cal-reminders" {
                    ensure!(
                        self.scheduler_enabled,
                        "cannot bind `cal-reminders` while `scheduler.enabled` is false"
                    );
                }
                match self.store.get_hook(target)? {
                    Some(hook) => ensure!(hook.enabled, "hook `{target}` is disabled"),
                    None => {
                        let will_seed_builtin = self.hooks_seed_builtins
                            && matches!(target, "hub-digest" | "hub-urgent" | "cal-reminders");
                        if !will_seed_builtin {
                            bail!("hook `{target}` does not exist");
                        }
                    }
                }
                let sub = self.store.upsert_tracked_item_subscription(
                    item_id,
                    kind,
                    target,
                    args.source_filter.as_deref(),
                    args.conversation_filter.as_deref(),
                    &args.keywords,
                )?;
                Ok(json!({ "subscription": sub }))
            }
            "set_status" | "close" | "complete" => {
                let item_id = args
                    .item_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`item_id` is required for `set_status`"))?;
                self.ensure_item_visible(item_id)?;
                let target_status = match args.op.trim() {
                    "close" | "complete" => "completed",
                    _ => args
                        .status
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            anyhow!("`status` (`active`, `paused`, or `completed`) is required")
                        })?,
                };
                ensure!(
                    matches!(target_status, "active" | "paused" | "completed"),
                    "`status` must be `active`, `paused`, or `completed`"
                );
                let updated = self
                    .store
                    .set_tracked_item_status(item_id, target_status, args.reason.as_deref())?
                    .ok_or_else(|| anyhow!("tracked item `{item_id}` not found"))?;
                if let Some(cal) = self.store.cal_client() {
                    cal.mirror_tracked_item_best_effort(
                        &self.store,
                        &updated.item_id,
                        goal_id_from_refs(&updated.refs),
                    )
                    .await;
                }
                let active_subs = self.store.list_tracked_item_subscriptions(item_id, true)?;
                let view = item_view_with_store(&self.store, &updated, tz);
                Ok(json!({
                    "item": view,
                    "active_subscriptions": active_subs.len(),
                }))
            }
            "list" | "search" => {
                let status_filter = match args.status.as_deref().map(str::trim) {
                    Some("all") => None,
                    Some(s) if !s.is_empty() => Some(s),
                    _ => {
                        if args.op.trim() == "list" && args.query.is_none() {
                            Some("active")
                        } else {
                            None
                        }
                    }
                };
                let limit = args.limit.unwrap_or(20).clamp(1, 100);
                let items = self.store.list_tracked_items_scoped(
                    status_filter,
                    args.query.as_deref(),
                    self.origin_channel.as_deref(),
                    self.origin_chat_id.as_deref(),
                    limit,
                )?;
                Ok(json!({
                    "count": items.len(),
                    "items": items.iter().map(|i| item_view_with_store(&self.store, i, tz)).collect::<Vec<_>>(),
                }))
            }
            "get" | "timeline" => {
                let item_id = args
                    .item_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`item_id` is required for `get`"))?;
                self.ensure_item_visible(item_id)?;
                let limit = args.limit.unwrap_or(50).clamp(1, 200);
                let parsed_cursor = match args
                    .cursor
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw) => Some(parse_timeline_cursor(raw)?),
                    None => None,
                };
                let (item, updates, has_more) = self
                    .store
                    .get_tracked_item_with_timeline_page(item_id, limit, parsed_cursor)?
                    .ok_or_else(|| anyhow!("tracked item `{item_id}` not found"))?;
                let next_cursor = if has_more {
                    updates
                        .last()
                        .map(|u| format!("{}:{}", u.effective_at_ms, u.seq))
                } else {
                    None
                };
                let subs = self.store.list_tracked_item_subscriptions(item_id, false)?;
                let research = self
                    .store
                    .list_tracking_research_runs(Some(item_id), 10)?;
                Ok(json!({
                    "item": item_view_with_store(&self.store, &item, tz),
                    "updates": updates.iter().map(|u| update_view(u, tz)).collect::<Vec<_>>(),
                    "has_more": has_more,
                    "next_cursor": next_cursor,
                    "subscriptions": subs,
                    "recent_research_runs": research,
                }))
            }
            other => bail!(
                "unsupported tracking op `{other}`: expected `create`, `create_entry`, `update_meta`, `bind_check`, `set_status`, `list`, `search`, or `get`"
            ),
        }
    }
}

fn item_view_with_store(store: &Store, item: &TrackedItemRecord, tz: &str) -> Value {
    let paused = item.status == "active"
        && store
            .is_tracked_item_cal_paused(&item.item_id)
            .unwrap_or(false);
    let mut view = item_view(item, tz);
    if paused {
        view["paused"] = json!(true);
        view["effective_status"] = json!("paused");
    } else {
        view["paused"] = json!(false);
        view["effective_status"] = json!(item.status);
    }
    view
}

fn item_view(item: &TrackedItemRecord, tz: &str) -> Value {
    json!({
        "item_id": item.item_id,
        "title": item.title,
        "background": item.background,
        "status": item.status,
        "status_reason": item.status_reason,
        "current_state": item.current_state,
        "cal_event_id": item.cal_event_id,
        "cal_todo_id": item.cal_todo_id,
        "refs": item.refs,
        "origin_channel": item.origin_channel,
        "origin_chat_id": item.origin_chat_id,
        "created_at_ms": item.created_at_ms,
        "updated_at_ms": item.updated_at_ms,
        "updated_at_local": format_ms_in_tz(item.updated_at_ms, tz),
    })
}

fn update_view(upd: &TrackedItemUpdateRecord, tz: &str) -> Value {
    json!({
        "update_id": upd.update_id,
        "item_id": upd.item_id,
        "seq": upd.seq,
        "title": upd.title,
        "current_state": upd.current_state,
        "description": upd.description,
        "effective_at_ms": upd.effective_at_ms,
        "effective_at_local": format_ms_in_tz(upd.effective_at_ms, tz),
        "created_at_ms": upd.created_at_ms,
        "source_kind": upd.source_kind,
        "source_event_id": upd.source_event_id,
        "source_ref": upd.source_ref,
        "notified": upd.notified,
    })
}
