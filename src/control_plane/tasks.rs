//! Mission Control Background Task Queue, Worker Claim, Dependency Guard,
//! Live Progress Log Streaming & Retry Lifecycle Controller.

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
use crate::control_plane::storage::{ControlPlaneStore, SqlWhereBuilder};

/// Structured log line recorded inside `BackgroundTaskRecord::logs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskLogLine {
    pub ts_ms: i64,
    pub level: String,
    pub message: String,
}

/// Persisted background task projection managed by Mission Control.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundTaskRecord {
    pub task_id: String,
    pub kind: String,
    pub title: String,
    pub status: String,
    pub priority: i64,
    pub progress_pct: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub worker_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depends_on_task_id: Option<String>,
    pub payload: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    pub logs: Vec<TaskLogLine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_text: Option<String>,
    pub retry_count: u32,
    pub max_retries: u32,
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    pub updated_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EnqueueTaskRequest {
    pub kind: String,
    pub title: String,
    #[serde(default)]
    pub priority: Option<i64>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub worker_name: Option<String>,
    #[serde(default)]
    pub depends_on_task_id: Option<String>,
    #[serde(default)]
    pub payload: Option<Value>,
    #[serde(default)]
    pub max_retries: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ClaimTaskRequest {
    pub worker_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TaskProgressRequest {
    #[serde(default)]
    pub progress_pct: Option<u8>,
    #[serde(default)]
    pub log_level: Option<String>,
    #[serde(default)]
    pub log_message: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CompleteTaskRequest {
    pub succeeded: bool,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error_text: Option<String>,
}

/// Queue telemetry breakdown returned by `/api/v1/tasks/summary`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskQueueSummary {
    pub queued: u64,
    pub running: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub avg_runtime_ms: u64,
    pub max_runtime_ms: u64,
    pub by_kind: Vec<KindBucket>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KindBucket {
    pub kind: String,
    pub total: u64,
    pub active: u64,
}

fn map_task_row(row: &Row<'_>) -> rusqlite::Result<BackgroundTaskRecord> {
    let pct: i64 = row.get(5)?;
    let payload_raw: String = row.get(9)?;
    let result_raw: Option<String> = row.get(10)?;
    let logs_raw: String = row.get(11)?;
    let retries: i64 = row.get(13)?;
    let max_ret: i64 = row.get(14)?;

    Ok(BackgroundTaskRecord {
        task_id: row.get(0)?,
        kind: row.get(1)?,
        title: row.get(2)?,
        status: row.get(3)?,
        priority: row.get(4)?,
        progress_pct: u8::try_from(pct.clamp(0, 100)).unwrap_or(0),
        session_id: row.get(6)?,
        worker_name: row.get(7)?,
        depends_on_task_id: row.get(8)?,
        payload: serde_json::from_str(&payload_raw).unwrap_or_else(|_| json!({})),
        result: result_raw.and_then(|s| serde_json::from_str(&s).ok()),
        logs: serde_json::from_str(&logs_raw).unwrap_or_default(),
        error_text: row.get(12)?,
        retry_count: u32::try_from(retries.max(0)).unwrap_or(0),
        max_retries: u32::try_from(max_ret.max(0)).unwrap_or(0),
        created_at_ms: row.get(15)?,
        started_at_ms: row.get(16)?,
        updated_at_ms: row.get(17)?,
        finished_at_ms: row.get(18)?,
    })
}

pub fn register_task_schemas(registry: &mut OpenApiSchemaRegistry) {
    registry.register_tag(
        "tasks",
        "Background worker queue, dependency tracking, live log/progress streaming, and retry management",
    );
    registry.register_schema(
        "BackgroundTaskRecord",
        json!({
            "type": "object",
            "required": ["task_id", "kind", "title", "status", "priority", "progress_pct", "created_at_ms", "updated_at_ms"],
            "properties": {
                "task_id": { "type": "string" },
                "kind": { "type": "string" },
                "title": { "type": "string" },
                "status": { "type": "string", "enum": ["queued", "running", "succeeded", "failed", "cancelled"] },
                "priority": { "type": "integer", "minimum": 1, "maximum": 100 },
                "progress_pct": { "type": "integer", "minimum": 0, "maximum": 100 },
                "worker_name": { "type": "string" },
                "depends_on_task_id": { "type": ["string", "null"] },
                "retry_count": { "type": "integer" },
                "max_retries": { "type": "integer" }
            }
        }),
    );
}

pub fn register_task_routes(router: &mut Router<ControlPlaneState>) {
    router
        .get("/api/v1/tasks", handle_list_tasks)
        .operation_id("list_background_tasks")
        .summary("List background tasks with status, worker, priority, and text filters")
        .tag("tasks")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param("status", ParamScalarType::String, false, "queued|running|succeeded|failed|cancelled")
        .query_param("kind", ParamScalarType::String, false, "Task category filter")
        .query_param("worker_name", ParamScalarType::String, false, "Assigned worker filter")
        .query_param("session_id", ParamScalarType::String, false, "Origin chat session filter")
        .query_param("min_priority", ParamScalarType::Integer, false, "Minimum priority (1..100)")
        .query_param("q", ParamScalarType::String, false, "Title/kind search");

    router
        .post("/api/v1/tasks", handle_enqueue_task)
        .operation_id("enqueue_background_task")
        .summary("Enqueue a new background task with optional upstream task dependency")
        .tag("tasks")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator))
        .response_schema("BackgroundTaskRecord", HttpStatus::CREATED, "Enqueued task");

    router
        .get("/api/v1/tasks/summary", handle_task_summary)
        .operation_id("get_task_queue_summary")
        .summary("Aggregate task queue depth, failure counts, and runtime latency metrics")
        .tag("tasks")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .get("/api/v1/tasks/:task_id", handle_get_task)
        .operation_id("get_background_task")
        .summary("Inspect a background task including its structured execution log")
        .tag("tasks")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .post("/api/v1/tasks/:task_id/claim", handle_claim_task)
        .operation_id("claim_background_task")
        .summary("Transition a queued task to running once upstream dependencies succeed")
        .tag("tasks")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .patch("/api/v1/tasks/:task_id/progress", handle_task_progress)
        .operation_id("update_task_progress")
        .summary("Report incremental task percentage and append a structured log line")
        .tag("tasks")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .post("/api/v1/tasks/:task_id/complete", handle_complete_task)
        .operation_id("complete_background_task")
        .summary("Mark a running task as succeeded or failed")
        .tag("tasks")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .post("/api/v1/tasks/:task_id/cancel", handle_cancel_task)
        .operation_id("cancel_background_task")
        .summary("Cancel a queued or running background task")
        .tag("tasks")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .post("/api/v1/tasks/:task_id/retry", handle_retry_task)
        .operation_id("retry_background_task")
        .summary("Re-queue a failed or cancelled task within its configured retry budget")
        .tag("tasks")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));
}

pub fn load_task_by_id(store: &ControlPlaneStore, task_id: &str) -> CpResult<BackgroundTaskRecord> {
    let conn = store.lock_conn();
    conn.query_row(
        "SELECT task_id, kind, title, status, priority, progress_pct, session_id,
                worker_name, depends_on_task_id, payload_json, result_json, logs_json,
                error_text, retry_count, max_retries, created_at_ms, started_at_ms,
                updated_at_ms, finished_at_ms
         FROM cp_background_tasks WHERE task_id = ?1",
        [task_id],
        map_task_row,
    )
    .optional()?
    .ok_or_else(|| ControlPlaneError::not_found(format!("background task `{task_id}`")))
}

async fn handle_list_tasks(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<PaginatedEnvelope<BackgroundTaskRecord>> {
    let page = ctx.pagination(25, 100)?;
    let sort = ctx.sort_spec(
        &["priority", "updated_at_ms", "created_at_ms", "progress_pct"],
        "updated_at_ms",
        true,
    )?;

    let mut wb = SqlWhereBuilder::new();
    wb.push_eq_text("status", ctx.request.query.get("status"));
    wb.push_eq_text("kind", ctx.request.query.get("kind"));
    wb.push_eq_text("worker_name", ctx.request.query.get("worker_name"));
    wb.push_eq_text("session_id", ctx.request.query.get("session_id"));
    wb.push_min_int(
        "priority",
        ctx.request.query.get_parsed::<i64>("min_priority")?,
    );
    wb.push_like_any(&["title", "kind", "worker_name"], ctx.request.query.get("q"));

    let where_clause = wb.where_sql();
    let count_sql = format!("SELECT COUNT(*) FROM cp_background_tasks{where_clause}");
    let (query_params, lim_idx, off_idx) = wb.params_with_limit_offset(page.limit, page.offset);
    let list_sql = format!(
        "SELECT task_id, kind, title, status, priority, progress_pct, session_id,
                worker_name, depends_on_task_id, payload_json, result_json, logs_json,
                error_text, retry_count, max_retries, created_at_ms, started_at_ms,
                updated_at_ms, finished_at_ms
         FROM cp_background_tasks{where_clause}
         ORDER BY {} {}, priority DESC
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
            .query_map(params_from_iter(query_params.iter()), map_task_row)?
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

async fn handle_enqueue_task(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<CreatedEnvelope<BackgroundTaskRecord>> {
    let req: EnqueueTaskRequest = ctx.json()?;
    let kind = req.kind.trim();
    let title = req.title.trim();
    if kind.is_empty() || title.is_empty() {
        return Err(ControlPlaneError::bad_request(
            "task `kind` and `title` must be non-empty",
        ));
    }
    let priority = req.priority.unwrap_or(50).clamp(1, 100);
    let max_retries = req.max_retries.unwrap_or(2).min(10);
    let worker = req
        .worker_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("bg-worker");

    if let Some(ref dep_id) = req.depends_on_task_id {
        let _ = load_task_by_id(&ctx.state.store, dep_id)?;
    }

    let task_id = format!("task_{}", Uuid::new_v4().simple());
    let now = now_epoch_ms();
    let init_logs = vec![TaskLogLine {
        ts_ms: now,
        level: "info".to_string(),
        message: format!("Task enqueued for worker `{worker}` with priority {priority}"),
    }];
    let payload_json =
        serde_json::to_string(&req.payload.unwrap_or_else(|| json!({}))).unwrap_or_default();
    let logs_json = serde_json::to_string(&init_logs).unwrap_or_else(|_| "[]".to_string());

    {
        let conn = ctx.state.store.lock_conn();
        conn.execute(
            "INSERT INTO cp_background_tasks (
                task_id, kind, title, status, priority, progress_pct, session_id,
                worker_name, depends_on_task_id, payload_json, logs_json,
                retry_count, max_retries, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, 'queued', ?4, 0, ?5, ?6, ?7, ?8, ?9, 0, ?10, ?11, ?11)",
            params![
                task_id,
                kind,
                title,
                priority,
                req.session_id,
                worker,
                req.depends_on_task_id,
                payload_json,
                logs_json,
                i64::from(max_retries),
                now,
            ],
        )?;
    }

    let created = load_task_by_id(&ctx.state.store, &task_id)?;
    ctx.state
        .sse_hub
        .publish_json("task.queued", "task.queued", &created);
    Ok(CreatedEnvelope::new(
        created,
        ctx.request_id(),
        Some(format!("/api/v1/tasks/{task_id}")),
    ))
}

async fn handle_task_summary(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<TaskQueueSummary>> {
    let conn = ctx.state.store.lock_conn();
    let count_status = |st: &str| -> CpResult<u64> {
        let c: i64 = conn.query_row(
            "SELECT COUNT(*) FROM cp_background_tasks WHERE status = ?1",
            [st],
            |r| r.get(0),
        )?;
        Ok(u64::try_from(c.max(0)).unwrap_or(0))
    };

    let (avg_rt, max_rt): (i64, i64) = conn.query_row(
        "SELECT
            COALESCE(CAST(AVG(finished_at_ms - started_at_ms) AS INTEGER), 0),
            COALESCE(MAX(finished_at_ms - started_at_ms), 0)
         FROM cp_background_tasks
         WHERE started_at_ms IS NOT NULL AND finished_at_ms IS NOT NULL",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;

    let mut stmt = conn.prepare(
        "SELECT kind,
                COUNT(*) AS total,
                SUM(CASE WHEN status IN ('queued', 'running') THEN 1 ELSE 0 END) AS active
         FROM cp_background_tasks
         GROUP BY kind
         ORDER BY total DESC",
    )?;
    let by_kind = stmt
        .query_map([], |r| {
            let tot: i64 = r.get(1)?;
            let act: i64 = r.get(2)?;
            Ok(KindBucket {
                kind: r.get(0)?,
                total: u64::try_from(tot.max(0)).unwrap_or(0),
                active: u64::try_from(act.max(0)).unwrap_or(0),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(ApiEnvelope::new(
        TaskQueueSummary {
            queued: count_status("queued")?,
            running: count_status("running")?,
            succeeded: count_status("succeeded")?,
            failed: count_status("failed")?,
            cancelled: count_status("cancelled")?,
            avg_runtime_ms: u64::try_from(avg_rt.max(0)).unwrap_or(0),
            max_runtime_ms: u64::try_from(max_rt.max(0)).unwrap_or(0),
            by_kind,
        },
        ctx.request_id(),
    ))
}

async fn handle_get_task(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<BackgroundTaskRecord>> {
    let task_id = ctx.path_param("task_id")?;
    let task = load_task_by_id(&ctx.state.store, task_id)?;
    Ok(ApiEnvelope::new(task, ctx.request_id()))
}

async fn handle_claim_task(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<BackgroundTaskRecord>> {
    let task_id = ctx.path_param("task_id")?.to_string();
    let req: ClaimTaskRequest = ctx.json_or_default()?;
    let mut existing = load_task_by_id(&ctx.state.store, &task_id)?;

    if existing.status != "queued" {
        return Err(ControlPlaneError::conflict(format!(
            "cannot claim task `{task_id}` in status `{}`",
            existing.status
        )));
    }
    if let Some(ref dep_id) = existing.depends_on_task_id {
        let dep = load_task_by_id(&ctx.state.store, dep_id)?;
        if dep.status != "succeeded" {
            return Err(ControlPlaneError::precondition_failed(format!(
                "upstream dependency `{dep_id}` is `{}` (must be `succeeded`)",
                dep.status
            )));
        }
    }

    let now = now_epoch_ms();
    let worker = req
        .worker_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&existing.worker_name)
        .to_string();
    existing.logs.push(TaskLogLine {
        ts_ms: now,
        level: "info".to_string(),
        message: format!("Claimed by worker `{worker}`"),
    });
    let logs_json = serde_json::to_string(&existing.logs).unwrap_or_else(|_| "[]".to_string());

    {
        let conn = ctx.state.store.lock_conn();
        conn.execute(
            "UPDATE cp_background_tasks
             SET status = 'running', worker_name = ?2, logs_json = ?3,
                 started_at_ms = ?4, updated_at_ms = ?4
             WHERE task_id = ?1",
            params![task_id, worker, logs_json, now],
        )?;
    }
    let updated = load_task_by_id(&ctx.state.store, &task_id)?;
    ctx.state
        .sse_hub
        .publish_json("task.running", "task.running", &updated);
    Ok(ApiEnvelope::new(updated, ctx.request_id()))
}

async fn handle_task_progress(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<BackgroundTaskRecord>> {
    let task_id = ctx.path_param("task_id")?.to_string();
    let req: TaskProgressRequest = ctx.json()?;
    let mut existing = load_task_by_id(&ctx.state.store, &task_id)?;

    if !matches!(existing.status.as_str(), "queued" | "running") {
        return Err(ControlPlaneError::conflict(format!(
            "cannot update progress on terminal task `{task_id}` (`{}`)",
            existing.status
        )));
    }

    let now = now_epoch_ms();
    let pct = req.progress_pct.unwrap_or(existing.progress_pct).min(100);
    if let Some(msg) = req.log_message.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if existing.logs.len() >= 200 {
            existing.logs.remove(0);
        }
        existing.logs.push(TaskLogLine {
            ts_ms: now,
            level: req.log_level.unwrap_or_else(|| "info".to_string()),
            message: msg.to_string(),
        });
    }
    let logs_json = serde_json::to_string(&existing.logs).unwrap_or_else(|_| "[]".to_string());

    {
        let conn = ctx.state.store.lock_conn();
        conn.execute(
            "UPDATE cp_background_tasks
             SET progress_pct = ?2, logs_json = ?3, updated_at_ms = ?4
             WHERE task_id = ?1",
            params![task_id, i64::from(pct), logs_json, now],
        )?;
    }

    let updated = load_task_by_id(&ctx.state.store, &task_id)?;
    ctx.state
        .sse_hub
        .publish_json("task.progress", "task.progress", &updated);
    Ok(ApiEnvelope::new(updated, ctx.request_id()))
}

async fn handle_complete_task(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<BackgroundTaskRecord>> {
    let task_id = ctx.path_param("task_id")?.to_string();
    let req: CompleteTaskRequest = ctx.json()?;
    let mut existing = load_task_by_id(&ctx.state.store, &task_id)?;

    if matches!(
        existing.status.as_str(),
        "succeeded" | "failed" | "cancelled"
    ) {
        return Err(ControlPlaneError::conflict(format!(
            "task `{task_id}` is already `{}`",
            existing.status
        )));
    }

    let now = now_epoch_ms();
    let (next_status, next_pct, log_lvl, log_msg) = if req.succeeded {
        ("succeeded", 100i64, "info", "Task completed successfully".to_string())
    } else {
        let err = req
            .error_text
            .as_deref()
            .unwrap_or("unspecified worker error");
        (
            "failed",
            i64::from(existing.progress_pct),
            "error",
            format!("Task failed: {err}"),
        )
    };
    existing.logs.push(TaskLogLine {
        ts_ms: now,
        level: log_lvl.to_string(),
        message: log_msg,
    });
    let logs_json = serde_json::to_string(&existing.logs).unwrap_or_else(|_| "[]".to_string());
    let res_json = req
        .result
        .as_ref()
        .and_then(|v| serde_json::to_string(v).ok());

    {
        let conn = ctx.state.store.lock_conn();
        conn.execute(
            "UPDATE cp_background_tasks
             SET status = ?2, progress_pct = ?3, result_json = ?4, error_text = ?5,
                 logs_json = ?6, started_at_ms = COALESCE(started_at_ms, ?7),
                 updated_at_ms = ?7, finished_at_ms = ?7
             WHERE task_id = ?1",
            params![
                task_id,
                next_status,
                next_pct,
                res_json,
                req.error_text,
                logs_json,
                now
            ],
        )?;
    }

    let updated = load_task_by_id(&ctx.state.store, &task_id)?;
    let topic = if req.succeeded {
        "task.completed"
    } else {
        "task.failed"
    };
    ctx.state.sse_hub.publish_json(topic, topic, &updated);
    Ok(ApiEnvelope::new(updated, ctx.request_id()))
}

async fn handle_cancel_task(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<BackgroundTaskRecord>> {
    let task_id = ctx.path_param("task_id")?.to_string();
    let mut existing = load_task_by_id(&ctx.state.store, &task_id)?;
    if matches!(
        existing.status.as_str(),
        "succeeded" | "failed" | "cancelled"
    ) {
        return Ok(ApiEnvelope::new(existing, ctx.request_id()));
    }
    let now = now_epoch_ms();
    existing.logs.push(TaskLogLine {
        ts_ms: now,
        level: "warn".to_string(),
        message: "Task cancelled via Control Plane".to_string(),
    });
    let logs_json = serde_json::to_string(&existing.logs).unwrap_or_else(|_| "[]".to_string());
    {
        let conn = ctx.state.store.lock_conn();
        conn.execute(
            "UPDATE cp_background_tasks
             SET status = 'cancelled', logs_json = ?2, updated_at_ms = ?3, finished_at_ms = ?3
             WHERE task_id = ?1",
            params![task_id, logs_json, now],
        )?;
    }
    let updated = load_task_by_id(&ctx.state.store, &task_id)?;
    ctx.state
        .sse_hub
        .publish_json("task.cancelled", "task.cancelled", &updated);
    Ok(ApiEnvelope::new(updated, ctx.request_id()))
}

async fn handle_retry_task(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<BackgroundTaskRecord>> {
    let task_id = ctx.path_param("task_id")?.to_string();
    let mut existing = load_task_by_id(&ctx.state.store, &task_id)?;
    if !matches!(existing.status.as_str(), "failed" | "cancelled") {
        return Err(ControlPlaneError::conflict(format!(
            "only failed or cancelled tasks can be retried (current: `{}`)",
            existing.status
        )));
    }
    if existing.retry_count >= existing.max_retries {
        return Err(ControlPlaneError::conflict(format!(
            "retry budget exhausted ({}/{})",
            existing.retry_count, existing.max_retries
        )));
    }

    let now = now_epoch_ms();
    let next_retry = existing.retry_count + 1;
    existing.logs.push(TaskLogLine {
        ts_ms: now,
        level: "info".to_string(),
        message: format!("Re-queued for retry attempt {next_retry}/{}", existing.max_retries),
    });
    let logs_json = serde_json::to_string(&existing.logs).unwrap_or_else(|_| "[]".to_string());
    {
        let conn = ctx.state.store.lock_conn();
        conn.execute(
            "UPDATE cp_background_tasks
             SET status = 'queued', progress_pct = 0, error_text = NULL, result_json = NULL,
                 retry_count = ?2, logs_json = ?3, started_at_ms = NULL, finished_at_ms = NULL,
                 updated_at_ms = ?4
             WHERE task_id = ?1",
            params![task_id, i64::from(next_retry), logs_json, now],
        )?;
    }
    let updated = load_task_by_id(&ctx.state.store, &task_id)?;
    ctx.state
        .sse_hub
        .publish_json("task.retried", "task.retried", &updated);
    Ok(ApiEnvelope::new(updated, ctx.request_id()))
}
