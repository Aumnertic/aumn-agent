//! Mission Control Human-in-the-Loop Approval Inbox, Heuristic Risk Scorer,
//! Argument Modification Diffing, Batch Decision Engine & SLA Expiration Sweep.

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

/// Persisted human-in-the-loop approval gate request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequestRecord {
    pub approval_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub tool_name: String,
    pub risk_level: String,
    pub summary: String,
    pub arguments: Value,
    pub policy_rule: String,
    pub status: String,
    pub requested_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_arguments: Option<Value>,
    pub expires_at_ms: i64,
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SubmitApprovalRequest {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub turn_id: Option<String>,
    pub tool_name: String,
    #[serde(default)]
    pub risk_level: Option<String>,
    pub summary: String,
    #[serde(default)]
    pub arguments: Option<Value>,
    #[serde(default)]
    pub policy_rule: Option<String>,
    #[serde(default)]
    pub requested_by: Option<String>,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApprovalDecisionPayload {
    /// One of `approve`, `approve_modified`, or `deny`.
    pub action: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub modified_arguments: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BatchApprovalDecisionPayload {
    pub approval_ids: Vec<String>,
    /// Either `approve` or `deny`.
    pub action: String,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalInboxStats {
    pub pending_total: u64,
    pub pending_critical: u64,
    pub pending_high: u64,
    pub approved_total: u64,
    pub modified_total: u64,
    pub denied_total: u64,
    pub expired_total: u64,
    pub avg_decision_latency_ms: u64,
}

fn map_approval_row(row: &Row<'_>) -> rusqlite::Result<ApprovalRequestRecord> {
    let args_raw: String = row.get(6)?;
    let mod_raw: Option<String> = row.get(12)?;
    Ok(ApprovalRequestRecord {
        approval_id: row.get(0)?,
        session_id: row.get(1)?,
        turn_id: row.get(2)?,
        tool_name: row.get(3)?,
        risk_level: row.get(4)?,
        summary: row.get(5)?,
        arguments: serde_json::from_str(&args_raw).unwrap_or_else(|_| json!({})),
        policy_rule: row.get(7)?,
        status: row.get(8)?,
        requested_by: row.get(9)?,
        decided_by: row.get(10)?,
        decision_reason: row.get(11)?,
        modified_arguments: mod_raw.and_then(|s| serde_json::from_str(&s).ok()),
        expires_at_ms: row.get(13)?,
        created_at_ms: row.get(14)?,
        decided_at_ms: row.get(15)?,
    })
}

/// Classifies tool execution risk (`low`, `medium`, `high`, `critical`) from tool name & JSON args.
pub fn classify_tool_risk(tool_name: &str, args: &Value) -> &'static str {
    let lower_tool = tool_name.to_ascii_lowercase();
    let serialized = args.to_string().to_ascii_lowercase();

    if serialized.contains("rm -rf")
        || serialized.contains("drop table")
        || serialized.contains("sudo ")
        || serialized.contains("chmod 777")
        || lower_tool.contains("secret")
        || lower_tool.contains("credential")
    {
        return "critical";
    }
    if lower_tool.contains("bash")
        || lower_tool.contains("shell")
        || lower_tool.contains("exec")
        || lower_tool.contains("pty")
        || lower_tool.contains("delete")
        || serialized.contains("git push")
    {
        return "high";
    }
    if lower_tool.contains("write")
        || lower_tool.contains("edit")
        || lower_tool.contains("http")
        || lower_tool.contains("webhook")
    {
        return "medium";
    }
    "low"
}

fn validate_risk_level(raw: &str) -> CpResult<&str> {
    match raw {
        "low" | "medium" | "high" | "critical" => Ok(raw),
        _ => Err(ControlPlaneError::single_violation(
            "risk_level",
            "invalid_risk_level",
            "risk_level must be `low`, `medium`, `high`, or `critical`",
        )),
    }
}

/// Marks any `pending` approval requests whose `expires_at_ms <= now_ms` as `expired`.
pub fn sweep_expired_approvals(store: &ControlPlaneStore, now_ms: i64) -> CpResult<Vec<String>> {
    store.with_write_tx(|tx| {
        let mut stmt = tx.prepare(
            "SELECT approval_id, session_id, turn_id
             FROM cp_approval_requests
             WHERE status = 'pending' AND expires_at_ms <= ?1",
        )?;
        let due: Vec<(String, Option<String>, Option<String>)> = stmt
            .query_map([now_ms], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);

        if due.is_empty() {
            return Ok(Vec::new());
        }

        let mut expired_ids = Vec::with_capacity(due.len());
        for (app_id, sess_opt, turn_opt) in due {
            tx.execute(
                "UPDATE cp_approval_requests
                 SET status = 'expired',
                     decision_reason = 'TTL expired before human decision',
                     decided_at_ms = ?2
                 WHERE approval_id = ?1",
                params![app_id, now_ms],
            )?;
            if let (Some(sess_id), Some(turn_id)) = (sess_opt, turn_opt) {
                tx.execute(
                    "UPDATE cp_agent_turns
                     SET status = 'failed',
                         active_tool = NULL,
                         error_text = 'approval request timed out',
                         finished_at_ms = ?3
                     WHERE session_id = ?1 AND turn_id = ?2 AND status = 'awaiting_approval'",
                    params![sess_id, turn_id, now_ms],
                )?;
            }
            expired_ids.push(app_id);
        }
        Ok(expired_ids)
    })
}

/// Computes a field-by-field structural diff between original and operator-modified JSON arguments.
pub fn compute_json_argument_diff(original: &Value, modified: &Value) -> Vec<Value> {
    let mut changes = Vec::new();
    match (original, modified) {
        (Value::Object(orig_map), Value::Object(mod_map)) => {
            for (k, orig_v) in orig_map {
                match mod_map.get(k) {
                    Some(mod_v) if mod_v != orig_v => {
                        changes.push(json!({
                            "field": k,
                            "op": "replaced",
                            "before": orig_v,
                            "after": mod_v,
                        }));
                    }
                    None => {
                        changes.push(json!({
                            "field": k,
                            "op": "removed",
                            "before": orig_v,
                        }));
                    }
                    _ => {}
                }
            }
            for (k, mod_v) in mod_map {
                if !orig_map.contains_key(k) {
                    changes.push(json!({
                        "field": k,
                        "op": "added",
                        "after": mod_v,
                    }));
                }
            }
        }
        _ if original != modified => {
            changes.push(json!({
                "field": "$",
                "op": "replaced",
                "before": original,
                "after": modified,
            }));
        }
        _ => {}
    }
    changes
}

pub fn register_approval_schemas(registry: &mut OpenApiSchemaRegistry) {
    registry.register_tag(
        "approvals",
        "Human-in-the-loop tool execution approval inbox, risk classification, and decision audit",
    );
    registry.register_schema(
        "ApprovalRequestRecord",
        json!({
            "type": "object",
            "required": ["approval_id", "tool_name", "risk_level", "summary", "status", "expires_at_ms", "created_at_ms"],
            "properties": {
                "approval_id": { "type": "string" },
                "session_id": { "type": ["string", "null"] },
                "turn_id": { "type": ["string", "null"] },
                "tool_name": { "type": "string" },
                "risk_level": { "type": "string", "enum": ["low", "medium", "high", "critical"] },
                "summary": { "type": "string" },
                "status": { "type": "string", "enum": ["pending", "approved", "approved_modified", "denied", "expired"] },
                "expires_at_ms": { "type": "integer" },
                "created_at_ms": { "type": "integer" }
            }
        }),
    );
}

pub fn register_approval_routes(router: &mut Router<ControlPlaneState>) {
    router
        .get("/api/v1/approvals", handle_list_approvals)
        .operation_id("list_approval_requests")
        .summary("List approval inbox requests with status, risk tier, and session filters")
        .tag("approvals")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param("status", ParamScalarType::String, false, "pending|approved|approved_modified|denied|expired")
        .query_param("risk_level", ParamScalarType::String, false, "low|medium|high|critical")
        .query_param("tool_name", ParamScalarType::String, false, "Filter by gated tool name")
        .query_param("session_id", ParamScalarType::String, false, "Filter by chat session")
        .query_param("q", ParamScalarType::String, false, "Search summary or tool name");

    router
        .post("/api/v1/approvals", handle_submit_approval)
        .operation_id("submit_approval_request")
        .summary("Enqueue a human-in-the-loop tool execution gate request")
        .tag("approvals")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator))
        .response_schema("ApprovalRequestRecord", HttpStatus::CREATED, "Created approval request");

    router
        .get("/api/v1/approvals/stats", handle_approval_stats)
        .operation_id("get_approval_inbox_stats")
        .summary("Aggregate pending risk counts, decision outcomes, and mean human SLA latency")
        .tag("approvals")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .post("/api/v1/approvals/batch-decide", handle_batch_decide)
        .operation_id("batch_decide_approvals")
        .summary("Atomically approve or deny a batch of pending approval requests")
        .tag("approvals")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .post("/api/v1/approvals/expire-sweep", handle_expire_sweep)
        .operation_id("sweep_expired_approval_requests")
        .summary("Expire all past-due pending approval requests and notify SSE subscribers")
        .tag("approvals")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .get("/api/v1/approvals/:approval_id", handle_get_approval)
        .operation_id("get_approval_request")
        .summary("Inspect an approval request and any modified-argument field diff")
        .tag("approvals")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .post("/api/v1/approvals/:approval_id/decide", handle_decide_approval)
        .operation_id("decide_approval_request")
        .summary("Approve, approve with modified arguments, or deny a pending gate request")
        .tag("approvals")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));
}

pub fn load_approval_by_id(
    store: &ControlPlaneStore,
    approval_id: &str,
) -> CpResult<ApprovalRequestRecord> {
    let conn = store.lock_conn();
    conn.query_row(
        "SELECT approval_id, session_id, turn_id, tool_name, risk_level, summary,
                arguments_json, policy_rule, status, requested_by, decided_by,
                decision_reason, modified_arguments_json, expires_at_ms,
                created_at_ms, decided_at_ms
         FROM cp_approval_requests WHERE approval_id = ?1",
        [approval_id],
        map_approval_row,
    )
    .optional()?
    .ok_or_else(|| ControlPlaneError::not_found(format!("approval request `{approval_id}`")))
}

async fn handle_list_approvals(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<PaginatedEnvelope<ApprovalRequestRecord>> {
    let _ = sweep_expired_approvals(&ctx.state.store, now_epoch_ms())?;
    let page = ctx.pagination(25, 100)?;
    let sort = ctx.sort_spec(
        &["created_at_ms", "expires_at_ms", "decided_at_ms", "risk_level"],
        "created_at_ms",
        true,
    )?;

    let mut wb = SqlWhereBuilder::new();
    wb.push_eq_text("status", ctx.request.query.get("status"));
    wb.push_eq_text("risk_level", ctx.request.query.get("risk_level"));
    wb.push_eq_text("tool_name", ctx.request.query.get("tool_name"));
    wb.push_eq_text("session_id", ctx.request.query.get("session_id"));
    wb.push_like_any(
        &["summary", "tool_name", "policy_rule"],
        ctx.request.query.get("q"),
    );

    let where_clause = wb.where_sql();
    let count_sql = format!("SELECT COUNT(*) FROM cp_approval_requests{where_clause}");
    let (query_params, lim_idx, off_idx) = wb.params_with_limit_offset(page.limit, page.offset);
    let list_sql = format!(
        "SELECT approval_id, session_id, turn_id, tool_name, risk_level, summary,
                arguments_json, policy_rule, status, requested_by, decided_by,
                decision_reason, modified_arguments_json, expires_at_ms,
                created_at_ms, decided_at_ms
         FROM cp_approval_requests{where_clause}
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
            .query_map(params_from_iter(query_params.iter()), map_approval_row)?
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

async fn handle_submit_approval(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<CreatedEnvelope<ApprovalRequestRecord>> {
    let req: SubmitApprovalRequest = ctx.json()?;
    let tool_name = req.tool_name.trim();
    let summary = req.summary.trim();
    if tool_name.is_empty() || summary.is_empty() {
        return Err(ControlPlaneError::bad_request(
            "`tool_name` and `summary` must be non-empty",
        ));
    }

    let args = req.arguments.unwrap_or_else(|| json!({}));
    let risk = match req.risk_level.as_deref() {
        Some(explicit) => validate_risk_level(explicit.trim())?.to_string(),
        None => classify_tool_risk(tool_name, &args).to_string(),
    };
    let policy_rule = req
        .policy_rule
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("tool_execution_gate");
    let requested_by = req
        .requested_by
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("main_agent");
    let ttl_secs = req.ttl_secs.unwrap_or(900).clamp(30, 86_400);

    let approval_id = format!("appr_{}", Uuid::new_v4().simple());
    let now = now_epoch_ms();
    let expires_at = now + (ttl_secs as i64) * 1000;
    let args_json = serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string());

    ctx.state.store.with_write_tx(|tx| {
        tx.execute(
            "INSERT INTO cp_approval_requests (
                approval_id, session_id, turn_id, tool_name, risk_level, summary,
                arguments_json, policy_rule, status, requested_by, expires_at_ms, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?10, ?11)",
            params![
                approval_id,
                req.session_id,
                req.turn_id,
                tool_name,
                risk,
                summary,
                args_json,
                policy_rule,
                requested_by,
                expires_at,
                now,
            ],
        )?;
        if let (Some(s_id), Some(t_id)) = (&req.session_id, &req.turn_id) {
            tx.execute(
                "UPDATE cp_agent_turns
                 SET status = 'awaiting_approval', active_tool = ?3
                 WHERE session_id = ?1 AND turn_id = ?2 AND status = 'running'",
                params![s_id, t_id, tool_name],
            )?;
        }
        Ok(())
    })?;

    let created = load_approval_by_id(&ctx.state.store, &approval_id)?;
    ctx.state
        .sse_hub
        .publish_json("approval.requested", "approval.requested", &created);
    Ok(CreatedEnvelope::new(
        created,
        ctx.request_id(),
        Some(format!("/api/v1/approvals/{approval_id}")),
    ))
}

async fn handle_approval_stats(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<ApprovalInboxStats>> {
    let _ = sweep_expired_approvals(&ctx.state.store, now_epoch_ms())?;
    let conn = ctx.state.store.lock_conn();
    let count_q = |sql: &str| -> CpResult<u64> {
        let v: i64 = conn.query_row(sql, [], |r| r.get(0))?;
        Ok(u64::try_from(v.max(0)).unwrap_or(0))
    };

    let avg_lat: i64 = conn.query_row(
        "SELECT COALESCE(CAST(AVG(decided_at_ms - created_at_ms) AS INTEGER), 0)
         FROM cp_approval_requests
         WHERE decided_at_ms IS NOT NULL AND status IN ('approved', 'approved_modified', 'denied')",
        [],
        |r| r.get(0),
    )?;

    Ok(ApiEnvelope::new(
        ApprovalInboxStats {
            pending_total: count_q(
                "SELECT COUNT(*) FROM cp_approval_requests WHERE status = 'pending'",
            )?,
            pending_critical: count_q(
                "SELECT COUNT(*) FROM cp_approval_requests WHERE status = 'pending' AND risk_level = 'critical'",
            )?,
            pending_high: count_q(
                "SELECT COUNT(*) FROM cp_approval_requests WHERE status = 'pending' AND risk_level = 'high'",
            )?,
            approved_total: count_q(
                "SELECT COUNT(*) FROM cp_approval_requests WHERE status = 'approved'",
            )?,
            modified_total: count_q(
                "SELECT COUNT(*) FROM cp_approval_requests WHERE status = 'approved_modified'",
            )?,
            denied_total: count_q(
                "SELECT COUNT(*) FROM cp_approval_requests WHERE status = 'denied'",
            )?,
            expired_total: count_q(
                "SELECT COUNT(*) FROM cp_approval_requests WHERE status = 'expired'",
            )?,
            avg_decision_latency_ms: u64::try_from(avg_lat.max(0)).unwrap_or(0),
        },
        ctx.request_id(),
    ))
}

async fn handle_get_approval(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let approval_id = ctx.path_param("approval_id")?;
    let rec = load_approval_by_id(&ctx.state.store, approval_id)?;
    let arg_diff = rec
        .modified_arguments
        .as_ref()
        .map(|m| compute_json_argument_diff(&rec.arguments, m))
        .unwrap_or_default();

    Ok(ApiEnvelope::new(
        json!({
            "approval": rec,
            "argument_diff": arg_diff,
        }),
        ctx.request_id(),
    ))
}

async fn handle_decide_approval(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<ApprovalRequestRecord>> {
    let principal = ctx.require_role(AccessRole::Operator)?.clone();
    let approval_id = ctx.path_param("approval_id")?.to_string();
    let payload: ApprovalDecisionPayload = ctx.json()?;

    let now = now_epoch_ms();
    let _ = sweep_expired_approvals(&ctx.state.store, now)?;
    let existing = load_approval_by_id(&ctx.state.store, &approval_id)?;

    if existing.status != "pending" {
        return Err(ControlPlaneError::conflict(format!(
            "approval `{approval_id}` has already transitioned to `{}`",
            existing.status
        )));
    }

    // Critical risk gates require Admin privileges to approve!
    if existing.risk_level == "critical"
        && payload.action != "deny"
        && !principal.role.satisfies(AccessRole::Admin)
    {
        return Err(ControlPlaneError::insufficient_scope(
            "admin (required to approve critical-risk tool execution)",
        ));
    }

    let (next_status, mod_args_json, resume_turn) = match payload.action.as_str() {
        "approve" => ("approved", None, true),
        "approve_modified" => {
            let Some(ref modified) = payload.modified_arguments else {
                return Err(ControlPlaneError::single_violation(
                    "modified_arguments",
                    "missing_modified_arguments",
                    "`modified_arguments` is required when action is `approve_modified`",
                ));
            };
            (
                "approved_modified",
                Some(serde_json::to_string(modified)?),
                true,
            )
        }
        "deny" => ("denied", None, false),
        other => {
            return Err(ControlPlaneError::single_violation(
                "action",
                "invalid_decision_action",
                format!("decision action must be `approve`, `approve_modified`, or `deny`, got `{other}`"),
            ));
        }
    };

    ctx.state.store.with_write_tx(|tx| {
        tx.execute(
            "UPDATE cp_approval_requests
             SET status = ?2,
                 decided_by = ?3,
                 decision_reason = ?4,
                 modified_arguments_json = ?5,
                 decided_at_ms = ?6
             WHERE approval_id = ?1",
            params![
                approval_id,
                next_status,
                principal.subject,
                payload.reason,
                mod_args_json,
                now,
            ],
        )?;
        if let (Some(s_id), Some(t_id)) = (&existing.session_id, &existing.turn_id) {
            if resume_turn {
                tx.execute(
                    "UPDATE cp_agent_turns
                     SET status = 'running'
                     WHERE session_id = ?1 AND turn_id = ?2 AND status = 'awaiting_approval'",
                    params![s_id, t_id],
                )?;
            } else {
                tx.execute(
                    "UPDATE cp_agent_turns
                     SET status = 'cancelled',
                         active_tool = NULL,
                         error_text = ?3,
                         finished_at_ms = ?4
                     WHERE session_id = ?1 AND turn_id = ?2 AND status = 'awaiting_approval'",
                    params![
                        s_id,
                        t_id,
                        payload
                            .reason
                            .as_deref()
                            .unwrap_or("denied by human operator"),
                        now,
                    ],
                )?;
            }
        }
        Ok(())
    })?;

    let decided = load_approval_by_id(&ctx.state.store, &approval_id)?;
    ctx.state
        .sse_hub
        .publish_json("approval.decided", "approval.decided", &decided);
    Ok(ApiEnvelope::new(decided, ctx.request_id()))
}

async fn handle_batch_decide(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let principal = ctx.require_role(AccessRole::Operator)?.clone();
    let payload: BatchApprovalDecisionPayload = ctx.json()?;
    if payload.approval_ids.is_empty() || payload.approval_ids.len() > 100 {
        return Err(ControlPlaneError::single_violation(
            "approval_ids",
            "invalid_batch_size",
            "batch decision requires between 1 and 100 approval_ids",
        ));
    }
    let next_status = match payload.action.as_str() {
        "approve" => "approved",
        "deny" => "denied",
        _ => {
            return Err(ControlPlaneError::single_violation(
                "action",
                "invalid_batch_action",
                "batch action must be `approve` or `deny`",
            ));
        }
    };

    let now = now_epoch_ms();
    let _ = sweep_expired_approvals(&ctx.state.store, now)?;
    let is_admin = principal.role.satisfies(AccessRole::Admin);

    let updated_ids = ctx.state.store.with_write_tx(|tx| {
        let mut changed = Vec::new();
        for id in &payload.approval_ids {
            let row_opt: Option<(String, String)> = tx
                .query_row(
                    "SELECT status, risk_level FROM cp_approval_requests WHERE approval_id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((st, risk)) = row_opt else {
                continue;
            };
            if st != "pending" {
                continue;
            }
            if risk == "critical" && next_status == "approved" && !is_admin {
                return Err(ControlPlaneError::insufficient_scope(
                    "admin (required for batch approval containing critical-risk items)",
                ));
            }
            tx.execute(
                "UPDATE cp_approval_requests
                 SET status = ?2, decided_by = ?3, decision_reason = ?4, decided_at_ms = ?5
                 WHERE approval_id = ?1",
                params![id, next_status, principal.subject, payload.reason, now],
            )?;
            changed.push(id.clone());
        }
        Ok(changed)
    })?;

    ctx.state.sse_hub.publish_json(
        "approval.batch_decided",
        "approval.batch_decided",
        &json!({
            "action": next_status,
            "decided_by": principal.subject,
            "updated_ids": updated_ids,
        }),
    );

    Ok(ApiEnvelope::new(
        json!({
            "updated_count": updated_ids.len(),
            "updated_ids": updated_ids,
            "status": next_status,
        }),
        ctx.request_id(),
    ))
}

async fn handle_expire_sweep(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let expired = sweep_expired_approvals(&ctx.state.store, now_epoch_ms())?;
    if !expired.is_empty() {
        ctx.state.sse_hub.publish_json(
            "approval.expired",
            "approval.expired",
            &json!({ "expired_ids": expired }),
        );
    }
    Ok(ApiEnvelope::new(
        json!({
            "expired_count": expired.len(),
            "expired_ids": expired,
        }),
        ctx.request_id(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn risk_classifier_and_argument_diff_detect_critical_mutations() {
        assert_eq!(
            classify_tool_risk("shell_exec", &json!({"cmd": "sudo rm -rf /var/tmp/x"})),
            "critical"
        );
        assert_eq!(
            classify_tool_risk("bash_run", &json!({"cmd": "cargo check"})),
            "high"
        );
        assert_eq!(
            classify_tool_risk("view_file", &json!({"path": "README.md"})),
            "low"
        );

        let diff = compute_json_argument_diff(
            &json!({"cmd": "rm -rf build", "timeout": 30}),
            &json!({"cmd": "rm -rf build/cache", "dry_run": true}),
        );
        assert_eq!(diff.len(), 3);
    }
}
