//! Mission Control Cron & Calendar Schedule CRUD, DST-Aware Multi-Occurrence
//! Dry-Run Preview, Calendar Window Collision Projection, and Manual Trigger API.

use jiff::{Timestamp, tz::TimeZone};
use rusqlite::{OptionalExtension, Row, params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::control_plane::ControlPlaneState;
use crate::control_plane::error::{ControlPlaneError, CpResult, HttpStatus, now_epoch_ms};
use crate::control_plane::extract::{
    AccessRole, ApiEnvelope, AuthPolicy, CreatedEnvelope, CursorToken, PageMeta,
    PaginatedEnvelope, RequestContext,
};
use crate::control_plane::openapi::OpenApiSchemaRegistry;
use crate::control_plane::router::{ParamScalarType, Router};
use crate::control_plane::storage::{
    ControlPlaneStore, SqlWhereBuilder, encode_json_string_vec, parse_json_string_vec,
};
use crate::scheduler::cron::validate_and_next_occurrence_ms;

/// Persisted recurring cron schedule managed by Mission Control.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleRecord {
    pub schedule_id: String,
    pub name: String,
    pub cron_expr: String,
    pub timezone: String,
    pub prompt: String,
    pub target_channel: String,
    pub enabled: bool,
    pub misfire_policy: String,
    pub max_runtime_secs: u64,
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at_ms: Option<i64>,
    pub run_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateScheduleRequest {
    pub name: String,
    pub cron_expr: String,
    #[serde(default)]
    pub timezone: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub target_channel: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub misfire_policy: Option<String>,
    #[serde(default)]
    pub max_runtime_secs: Option<u64>,
    #[serde(default)]
    pub tags: Vec<String>,
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateScheduleRequest {
    pub name: Option<String>,
    pub cron_expr: Option<String>,
    pub timezone: Option<String>,
    pub prompt: Option<String>,
    pub target_channel: Option<String>,
    pub enabled: Option<bool>,
    pub misfire_policy: Option<String>,
    pub max_runtime_secs: Option<u64>,
    pub tags: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScheduleDryRunRequest {
    pub cron_expr: String,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub count: Option<usize>,
    #[serde(default)]
    pub start_after_ms: Option<i64>,
}

/// Single projected firing slot returned by dry-run preview and calendar horizon endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectedOccurrence {
    pub index: usize,
    pub epoch_ms: i64,
    pub utc_iso: String,
    pub local_iso: String,
    pub utc_offset_seconds: i32,
    pub delta_from_previous_secs: Option<i64>,
    pub dst_offset_changed: bool,
}

/// Parsed structural explanation of a 5-field cron expression for Studio UI previews.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronFieldBreakdown {
    pub minute: String,
    pub hour: String,
    pub day_of_month: String,
    pub month: String,
    pub day_of_week: String,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleDryRunResponse {
    pub cron_expr: String,
    pub timezone: String,
    pub start_after_ms: i64,
    pub breakdown: CronFieldBreakdown,
    pub occurrences: Vec<ProjectedOccurrence>,
}

/// Calendar event slot projected across all active schedules within a time window.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalendarScheduleSlot {
    pub schedule_id: String,
    pub schedule_name: String,
    pub target_channel: String,
    pub epoch_ms: i64,
    pub local_iso: String,
    pub estimated_end_ms: i64,
    pub overlaps_neighbor: bool,
}

fn map_schedule_row(row: &Row<'_>) -> rusqlite::Result<ScheduleRecord> {
    let enabled_i: i64 = row.get(6)?;
    let max_rt: i64 = row.get(8)?;
    let tags_raw: String = row.get(9)?;
    let runs: i64 = row.get(12)?;
    Ok(ScheduleRecord {
        schedule_id: row.get(0)?,
        name: row.get(1)?,
        cron_expr: row.get(2)?,
        timezone: row.get(3)?,
        prompt: row.get(4)?,
        target_channel: row.get(5)?,
        enabled: enabled_i != 0,
        misfire_policy: row.get(7)?,
        max_runtime_secs: u64::try_from(max_rt.max(1)).unwrap_or(300),
        tags: parse_json_string_vec(&tags_raw),
        last_run_at_ms: row.get(10)?,
        next_run_at_ms: row.get(11)?,
        run_count: u64::try_from(runs.max(0)).unwrap_or(0),
        last_status: row.get(13)?,
        created_at_ms: row.get(14)?,
        updated_at_ms: row.get(15)?,
    })
}

pub fn explain_five_field_cron(expr: &str) -> CpResult<CronFieldBreakdown> {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    if parts.len() != 5 {
        return Err(ControlPlaneError::single_violation(
            "cron_expr",
            "invalid_field_count",
            format!(
                "expected 5-field cron expression (min hour dom mon dow), got {} fields",
                parts.len()
            ),
        ));
    }
    let describe_part = |val: &str, unit: &str| -> String {
        if val == "*" {
            format!("every {unit}")
        } else if let Some(step) = val.strip_prefix("*/") {
            format!("every {step} {unit}(s)")
        } else {
            format!("{unit} matching `{val}`")
        }
    };
    let summary = format!(
        "{}, {}, {}, {}, {}",
        describe_part(parts[0], "minute"),
        describe_part(parts[1], "hour"),
        describe_part(parts[2], "day-of-month"),
        describe_part(parts[3], "month"),
        describe_part(parts[4], "weekday"),
    );
    Ok(CronFieldBreakdown {
        minute: parts[0].to_string(),
        hour: parts[1].to_string(),
        day_of_month: parts[2].to_string(),
        month: parts[3].to_string(),
        day_of_week: parts[4].to_string(),
        summary,
    })
}

/// Computes `count` upcoming occurrences strictly after `start_after_ms`, honoring IANA DST rules.
pub fn compute_dry_run_occurrences(
    cron_expr: &str,
    tz_name: &str,
    start_after_ms: i64,
    count: usize,
) -> CpResult<Vec<ProjectedOccurrence>> {
    let tz = TimeZone::get(tz_name.trim()).map_err(|_| {
        ControlPlaneError::single_violation(
            "timezone",
            "invalid_timezone",
            format!("unrecognized IANA timezone `{}`", tz_name.trim()),
        )
    })?;

    // Validate expression upfront even if count == 0.
    let first_check =
        validate_and_next_occurrence_ms(cron_expr.trim(), tz_name.trim(), start_after_ms).map_err(
            |e| {
                ControlPlaneError::single_violation(
                    "cron_expr",
                    "invalid_cron_expression",
                    e.to_string(),
                )
            },
        )?;

    let capped = count.clamp(1, 50);
    let mut out = Vec::with_capacity(capped);
    let mut cursor = start_after_ms;
    let mut prev_ms: Option<i64> = None;
    let mut prev_offset: Option<i32> = Timestamp::from_millisecond(start_after_ms)
        .ok()
        .map(|ts| ts.to_zoned(tz.clone()).offset().seconds());
    let mut precomputed_first = Some(first_check);

    for idx in 0..capped {
        let next_opt = match precomputed_first.take() {
            Some(v) => v,
            None => validate_and_next_occurrence_ms(cron_expr.trim(), tz_name.trim(), cursor)
                .map_err(|e| {
                    ControlPlaneError::single_violation(
                        "cron_expr",
                        "invalid_cron_expression",
                        e.to_string(),
                    )
                })?,
        };
        let Some(occ_ms) = next_opt else {
            break;
        };
        let ts = Timestamp::from_millisecond(occ_ms)
            .map_err(|e| ControlPlaneError::internal(format!("timestamp range error: {e}")))?;
        let zoned = ts.to_zoned(tz.clone());
        let offset_secs = zoned.offset().seconds();
        let dst_changed = prev_offset.is_some_and(|prev| prev != offset_secs);
        let delta_secs = prev_ms.map(|p| (occ_ms - p) / 1000);

        out.push(ProjectedOccurrence {
            index: idx + 1,
            epoch_ms: occ_ms,
            utc_iso: ts.to_string(),
            local_iso: zoned.to_string(),
            utc_offset_seconds: offset_secs,
            delta_from_previous_secs: delta_secs,
            dst_offset_changed: dst_changed,
        });

        prev_ms = Some(occ_ms);
        prev_offset = Some(offset_secs);
        cursor = occ_ms;
    }

    Ok(out)
}

fn validate_misfire_policy(raw: &str) -> CpResult<&str> {
    match raw {
        "skip" | "fire_once" | "catch_up_all" => Ok(raw),
        _ => Err(ControlPlaneError::single_violation(
            "misfire_policy",
            "invalid_misfire_policy",
            "misfire_policy must be `skip`, `fire_once`, or `catch_up_all`",
        )),
    }
}

pub fn register_schedule_schemas(registry: &mut OpenApiSchemaRegistry) {
    registry.register_tag(
        "schedules",
        "Cron & calendar schedule CRUD, DST-aware dry-run previews, collision horizons, and manual triggers",
    );
    registry.register_schema(
        "ScheduleRecord",
        json!({
            "type": "object",
            "required": ["schedule_id", "name", "cron_expr", "timezone", "prompt", "enabled", "misfire_policy"],
            "properties": {
                "schedule_id": { "type": "string" },
                "name": { "type": "string" },
                "cron_expr": { "type": "string" },
                "timezone": { "type": "string" },
                "prompt": { "type": "string" },
                "target_channel": { "type": "string" },
                "enabled": { "type": "boolean" },
                "misfire_policy": { "type": "string", "enum": ["skip", "fire_once", "catch_up_all"] },
                "next_run_at_ms": { "type": ["integer", "null"] },
                "run_count": { "type": "integer" }
            }
        }),
    );
}

pub fn register_schedule_routes(router: &mut Router<ControlPlaneState>) {
    router
        .get("/api/v1/schedules", handle_list_schedules)
        .operation_id("list_schedules")
        .summary("List recurring cron schedules with timezone, status, and text filters")
        .tag("schedules")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param("enabled", ParamScalarType::Boolean, false, "Filter enabled/paused schedules")
        .query_param("timezone", ParamScalarType::String, false, "Filter by IANA timezone")
        .query_param("target_channel", ParamScalarType::String, false, "Filter delivery channel")
        .query_param("q", ParamScalarType::String, false, "Search name or prompt");

    router
        .post("/api/v1/schedules", handle_create_schedule)
        .operation_id("create_schedule")
        .summary("Create and validate a 5-field recurring cron schedule")
        .tag("schedules")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator))
        .response_schema("ScheduleRecord", HttpStatus::CREATED, "Created schedule");

    router
        .post("/api/v1/schedules/dry-run", handle_dry_run_schedule)
        .operation_id("preview_schedule_dry_run")
        .summary("Compute DST-aware upcoming occurrences and field breakdown without persisting")
        .tag("schedules")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .get("/api/v1/schedules/calendar", handle_schedule_calendar)
        .operation_id("get_schedule_calendar_horizon")
        .summary("Project all active schedules across a calendar window with overlap detection")
        .tag("schedules")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param("start_ms", ParamScalarType::Integer, false, "Window start epoch ms")
        .query_param("hours", ParamScalarType::Integer, false, "Horizon hours (1..168)");

    router
        .get("/api/v1/schedules/:schedule_id", handle_get_schedule)
        .operation_id("get_schedule")
        .summary("Inspect a single schedule and its next 5 upcoming occurrences")
        .tag("schedules")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .patch("/api/v1/schedules/:schedule_id", handle_update_schedule)
        .operation_id("update_schedule")
        .summary("Modify cron expression, timezone, prompt, or enabled state")
        .tag("schedules")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .delete("/api/v1/schedules/:schedule_id", handle_delete_schedule)
        .operation_id("delete_schedule")
        .summary("Delete a recurring cron schedule")
        .tag("schedules")
        .auth(AuthPolicy::RequireRole(AccessRole::Admin));

    router
        .post("/api/v1/schedules/:schedule_id/trigger", handle_trigger_schedule)
        .operation_id("trigger_schedule_now")
        .summary("Immediately enqueue an ad-hoc background task execution for this schedule")
        .tag("schedules")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));
}

pub fn load_schedule_by_id(
    store: &ControlPlaneStore,
    schedule_id: &str,
) -> CpResult<ScheduleRecord> {
    let conn = store.lock_conn();
    conn.query_row(
        "SELECT schedule_id, name, cron_expr, timezone, prompt, target_channel,
                enabled, misfire_policy, max_runtime_secs, tags_json,
                last_run_at_ms, next_run_at_ms, run_count, last_status,
                created_at_ms, updated_at_ms
         FROM cp_schedules WHERE schedule_id = ?1",
        [schedule_id],
        map_schedule_row,
    )
    .optional()?
    .ok_or_else(|| ControlPlaneError::not_found(format!("schedule `{schedule_id}`")))
}

async fn handle_list_schedules(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<PaginatedEnvelope<ScheduleRecord>> {
    let page = ctx.pagination(25, 100)?;
    let sort = ctx.sort_spec(
        &["next_run_at_ms", "updated_at_ms", "created_at_ms", "name", "run_count"],
        "next_run_at_ms",
        false,
    )?;

    let mut wb = SqlWhereBuilder::new();
    if let Some(enabled) = ctx.request.query.get_bool("enabled")? {
        wb.push_eq_int("enabled", Some(i64::from(enabled)));
    }
    wb.push_eq_text("timezone", ctx.request.query.get("timezone"));
    wb.push_eq_text("target_channel", ctx.request.query.get("target_channel"));
    wb.push_like_any(&["name", "prompt", "tags_json"], ctx.request.query.get("q"));

    let where_clause = wb.where_sql();
    let count_sql = format!("SELECT COUNT(*) FROM cp_schedules{where_clause}");
    let (query_params, lim_idx, off_idx) = wb.params_with_limit_offset(page.limit, page.offset);
    let list_sql = format!(
        "SELECT schedule_id, name, cron_expr, timezone, prompt, target_channel,
                enabled, misfire_policy, max_runtime_secs, tags_json,
                last_run_at_ms, next_run_at_ms, run_count, last_status,
                created_at_ms, updated_at_ms
         FROM cp_schedules{where_clause}
         ORDER BY {} {}
         LIMIT ?{lim_idx} OFFSET ?{off_idx}",
        sort.field,
        sort.direction.sql_keyword()
    );

    let (items, total) = {
        let conn = ctx.state.store.lock_conn();
        let total_i64: i64 = conn.query_row(
            &count_sql,
            params_from_iter(wb.params_slice().iter()),
            |r| r.get(0),
        )?;
        let mut stmt = conn.prepare(&list_sql)?;
        let rows = stmt
            .query_map(params_from_iter(query_params.iter()), map_schedule_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        (rows, u64::try_from(total_i64.max(0)).unwrap_or(0))
    };

    let next_offset = page.offset + items.len();
    let has_more = (next_offset as u64) < total;
    let meta = PageMeta {
        limit: page.limit,
        offset: page.offset,
        returned: items.len(),
        total_estimate: Some(total),
        has_more,
        next_cursor: has_more.then(|| CursorToken::from_offset(next_offset).encode()),
    };
    Ok(PaginatedEnvelope::new(items, meta, ctx.request_id()))
}

async fn handle_create_schedule(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<CreatedEnvelope<ScheduleRecord>> {
    let req: CreateScheduleRequest = ctx.json()?;
    let name = req.name.trim();
    let prompt = req.prompt.trim();
    if name.is_empty() || prompt.is_empty() {
        return Err(ControlPlaneError::bad_request(
            "schedule `name` and `prompt` must be non-empty",
        ));
    }
    let tz = req
        .timezone
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("UTC");
    let misfire = validate_misfire_policy(
        req.misfire_policy
            .as_deref()
            .unwrap_or("fire_once")
            .trim(),
    )?;
    let now = now_epoch_ms();
    let preview = compute_dry_run_occurrences(&req.cron_expr, tz, now, 1)?;
    let next_run = if req.enabled {
        preview.first().map(|o| o.epoch_ms)
    } else {
        None
    };

    let schedule_id = format!("sched_{}", Uuid::new_v4().simple());
    let channel = req
        .target_channel
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("studio");
    let max_rt = req.max_runtime_secs.unwrap_or(300).clamp(10, 86_400);
    let tags_json = encode_json_string_vec(&req.tags);

    {
        let conn = ctx.state.store.lock_conn();
        conn.execute(
            "INSERT INTO cp_schedules (
                schedule_id, name, cron_expr, timezone, prompt, target_channel,
                enabled, misfire_policy, max_runtime_secs, tags_json,
                next_run_at_ms, run_count, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0, ?12, ?12)",
            params![
                schedule_id,
                name,
                req.cron_expr.trim(),
                tz,
                prompt,
                channel,
                i64::from(req.enabled),
                misfire,
                max_rt as i64,
                tags_json,
                next_run,
                now,
            ],
        )?;
    }

    let created = load_schedule_by_id(&ctx.state.store, &schedule_id)?;
    ctx.state
        .sse_hub
        .publish_json("schedule.created", "schedule.created", &created);
    Ok(CreatedEnvelope::new(
        created,
        ctx.request_id(),
        Some(format!("/api/v1/schedules/{schedule_id}")),
    ))
}

async fn handle_dry_run_schedule(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<ScheduleDryRunResponse>> {
    let req: ScheduleDryRunRequest = ctx.json()?;
    let tz = req
        .timezone
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("UTC");
    let count = req.count.unwrap_or(10).clamp(1, 50);
    let start_ms = req.start_after_ms.unwrap_or_else(now_epoch_ms);
    let breakdown = explain_five_field_cron(req.cron_expr.trim())?;
    let occurrences = compute_dry_run_occurrences(&req.cron_expr, tz, start_ms, count)?;

    Ok(ApiEnvelope::new(
        ScheduleDryRunResponse {
            cron_expr: req.cron_expr.trim().to_string(),
            timezone: tz.to_string(),
            start_after_ms: start_ms,
            breakdown,
            occurrences,
        },
        ctx.request_id(),
    ))
}

async fn handle_schedule_calendar(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let start_ms = ctx
        .request
        .query
        .get_parsed::<i64>("start_ms")?
        .unwrap_or_else(now_epoch_ms);
    let hours = ctx
        .request
        .query
        .get_parsed::<i64>("hours")?
        .unwrap_or(24)
        .clamp(1, 168);
    let end_ms = start_ms + hours * 3_600_000;

    let enabled_schedules = {
        let conn = ctx.state.store.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT schedule_id, name, cron_expr, timezone, prompt, target_channel,
                    enabled, misfire_policy, max_runtime_secs, tags_json,
                    last_run_at_ms, next_run_at_ms, run_count, last_status,
                    created_at_ms, updated_at_ms
             FROM cp_schedules WHERE enabled = 1",
        )?;
        let rows = stmt
            .query_map([], map_schedule_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    let mut slots: Vec<CalendarScheduleSlot> = Vec::new();
    for sched in &enabled_schedules {
        if let Ok(occs) = compute_dry_run_occurrences(&sched.cron_expr, &sched.timezone, start_ms, 48) {
            for occ in occs {
                if occ.epoch_ms > end_ms {
                    break;
                }
                slots.push(CalendarScheduleSlot {
                    schedule_id: sched.schedule_id.clone(),
                    schedule_name: sched.name.clone(),
                    target_channel: sched.target_channel.clone(),
                    epoch_ms: occ.epoch_ms,
                    local_iso: occ.local_iso,
                    estimated_end_ms: occ.epoch_ms + (sched.max_runtime_secs as i64) * 1000,
                    overlaps_neighbor: false,
                });
            }
        }
    }

    slots.sort_by_key(|s| s.epoch_ms);
    for i in 0..slots.len() {
        let cur_end = slots[i].estimated_end_ms;
        if i + 1 < slots.len() && slots[i + 1].epoch_ms < cur_end {
            slots[i].overlaps_neighbor = true;
            slots[i + 1].overlaps_neighbor = true;
        }
    }
    let collision_count = slots.iter().filter(|s| s.overlaps_neighbor).count();

    Ok(ApiEnvelope::new(
        json!({
            "window_start_ms": start_ms,
            "window_end_ms": end_ms,
            "active_schedules": enabled_schedules.len(),
            "slot_count": slots.len(),
            "collision_slots": collision_count,
            "slots": slots,
        }),
        ctx.request_id(),
    ))
}

async fn handle_get_schedule(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let schedule_id = ctx.path_param("schedule_id")?;
    let sched = load_schedule_by_id(&ctx.state.store, schedule_id)?;
    let breakdown = explain_five_field_cron(&sched.cron_expr)?;
    let upcoming = compute_dry_run_occurrences(
        &sched.cron_expr,
        &sched.timezone,
        now_epoch_ms(),
        5,
    )
    .unwrap_or_default();

    Ok(ApiEnvelope::new(
        json!({
            "schedule": sched,
            "breakdown": breakdown,
            "upcoming_occurrences": upcoming,
        }),
        ctx.request_id(),
    ))
}

async fn handle_update_schedule(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<ScheduleRecord>> {
    let schedule_id = ctx.path_param("schedule_id")?.to_string();
    let patch: UpdateScheduleRequest = ctx.json()?;
    let existing = load_schedule_by_id(&ctx.state.store, &schedule_id)?;

    let name = patch.name.as_deref().map(str::trim).unwrap_or(&existing.name);
    let cron_expr = patch
        .cron_expr
        .as_deref()
        .map(str::trim)
        .unwrap_or(&existing.cron_expr);
    let timezone = patch
        .timezone
        .as_deref()
        .map(str::trim)
        .unwrap_or(&existing.timezone);
    let prompt = patch
        .prompt
        .as_deref()
        .map(str::trim)
        .unwrap_or(&existing.prompt);
    if name.is_empty() || prompt.is_empty() {
        return Err(ControlPlaneError::bad_request(
            "schedule `name` and `prompt` cannot be empty",
        ));
    }
    let channel = patch
        .target_channel
        .as_deref()
        .map(str::trim)
        .unwrap_or(&existing.target_channel);
    let enabled = patch.enabled.unwrap_or(existing.enabled);
    let misfire = validate_misfire_policy(
        patch
            .misfire_policy
            .as_deref()
            .unwrap_or(&existing.misfire_policy)
            .trim(),
    )?;
    let max_rt = patch
        .max_runtime_secs
        .unwrap_or(existing.max_runtime_secs)
        .clamp(10, 86_400);
    let tags_json = patch
        .tags
        .as_ref()
        .map(|t| encode_json_string_vec(t))
        .unwrap_or_else(|| encode_json_string_vec(&existing.tags));

    let now = now_epoch_ms();
    let preview = compute_dry_run_occurrences(cron_expr, timezone, now, 1)?;
    let next_run = if enabled {
        preview.first().map(|o| o.epoch_ms)
    } else {
        None
    };

    {
        let conn = ctx.state.store.lock_conn();
        conn.execute(
            "UPDATE cp_schedules
             SET name = ?2, cron_expr = ?3, timezone = ?4, prompt = ?5,
                 target_channel = ?6, enabled = ?7, misfire_policy = ?8,
                 max_runtime_secs = ?9, tags_json = ?10, next_run_at_ms = ?11,
                 updated_at_ms = ?12
             WHERE schedule_id = ?1",
            params![
                schedule_id,
                name,
                cron_expr,
                timezone,
                prompt,
                channel,
                i64::from(enabled),
                misfire,
                max_rt as i64,
                tags_json,
                next_run,
                now,
            ],
        )?;
    }

    let updated = load_schedule_by_id(&ctx.state.store, &schedule_id)?;
    ctx.state
        .sse_hub
        .publish_json("schedule.updated", "schedule.updated", &updated);
    Ok(ApiEnvelope::new(updated, ctx.request_id()))
}

async fn handle_delete_schedule(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let schedule_id = ctx.path_param("schedule_id")?.to_string();
    let rows = {
        let conn = ctx.state.store.lock_conn();
        conn.execute(
            "DELETE FROM cp_schedules WHERE schedule_id = ?1",
            [&schedule_id],
        )?
    };
    if rows == 0 {
        return Err(ControlPlaneError::not_found(format!(
            "schedule `{schedule_id}`"
        )));
    }
    ctx.state.sse_hub.publish_json(
        "schedule.deleted",
        "schedule.deleted",
        &json!({ "schedule_id": schedule_id }),
    );
    Ok(ApiEnvelope::new(
        json!({ "deleted": true, "schedule_id": schedule_id }),
        ctx.request_id(),
    ))
}

async fn handle_trigger_schedule(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<CreatedEnvelope<Value>> {
    let schedule_id = ctx.path_param("schedule_id")?.to_string();
    let sched = load_schedule_by_id(&ctx.state.store, &schedule_id)?;
    let now = now_epoch_ms();
    let task_id = format!("task_{}", Uuid::new_v4().simple());
    let next_run = if sched.enabled {
        compute_dry_run_occurrences(&sched.cron_expr, &sched.timezone, now, 1)?
            .first()
            .map(|o| o.epoch_ms)
    } else {
        None
    };

    ctx.state.store.with_write_tx(|tx| {
        tx.execute(
            "INSERT INTO cp_background_tasks (
                task_id, kind, title, status, priority, progress_pct,
                worker_name, payload_json, logs_json, retry_count, max_retries,
                created_at_ms, updated_at_ms
             ) VALUES (?1, 'scheduled_cron', ?2, 'queued', 70, 0, 'scheduler-worker', ?3, ?4, 0, 1, ?5, ?5)",
            params![
                task_id,
                format!("Scheduled: {}", sched.name),
                json!({
                    "schedule_id": schedule_id,
                    "prompt": sched.prompt,
                    "target_channel": sched.target_channel,
                })
                .to_string(),
                json!([{
                    "ts_ms": now,
                    "level": "info",
                    "message": format!("Triggered manually from schedule `{}`", sched.name)
                }])
                .to_string(),
                now,
            ],
        )?;
        tx.execute(
            "UPDATE cp_schedules
             SET last_run_at_ms = ?2,
                 next_run_at_ms = ?3,
                 run_count = run_count + 1,
                 last_status = 'triggered',
                 updated_at_ms = ?2
             WHERE schedule_id = ?1",
            params![schedule_id, now, next_run],
        )?;
        Ok(())
    })?;

    let updated = load_schedule_by_id(&ctx.state.store, &schedule_id)?;
    ctx.state.sse_hub.publish_json(
        "schedule.triggered",
        "schedule.triggered",
        &json!({ "schedule": updated, "enqueued_task_id": task_id }),
    );
    Ok(CreatedEnvelope::new(
        json!({
            "schedule": updated,
            "enqueued_task_id": task_id,
        }),
        ctx.request_id(),
        Some(format!("/api/v1/tasks/{task_id}")),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dry_run_computes_dst_aware_occurrences_and_cron_breakdown() {
        // 2026-03-08 06:30:00Z is right before US Eastern spring-forward DST jump (02:00 -> 03:00).
        let base_ms = 1_772_951_400_000i64;
        let occs =
            compute_dry_run_occurrences("15 * * * *", "America/New_York", base_ms, 4).unwrap();
        assert_eq!(occs.len(), 4);
        assert!(occs.iter().any(|o| o.dst_offset_changed));

        let bd = explain_five_field_cron("*/15 9-17 * * 1-5").unwrap();
        assert_eq!(bd.minute, "*/15");
        assert!(bd.summary.contains("every 15 minute(s)"));
        assert!(compute_dry_run_occurrences("bad cron", "UTC", base_ms, 2).is_err());
    }
}
