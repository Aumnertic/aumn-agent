//! Mission Control Chat Sessions & Live Agent Turn/Tool Streaming controller.
//!
//! Provides SQLite-backed CRUD, conversation branching/forking, paginated message
//! history, live agent turn & tool invocation step recording, trace span linkage,
//! and per-session `text/event-stream` SSE subscriptions.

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
use crate::control_plane::http::HttpResponse;
use crate::control_plane::openapi::OpenApiSchemaRegistry;
use crate::control_plane::router::{ParamScalarType, Router};
use crate::control_plane::sse::{SseHub, TopicMatcher};
use crate::control_plane::storage::{
    ControlPlaneStore, SqlWhereBuilder, encode_json_string_vec, parse_json_string_vec,
};

/// Tool call invocation snapshot attached to assistant messages and live turn steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallRecord {
    pub call_id: String,
    pub tool_name: String,
    pub status: String,
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_preview: Option<String>,
    pub duration_ms: u64,
}

/// Persisted chat session projection returned by `/api/v1/sessions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatSessionRecord {
    pub session_id: String,
    pub title: String,
    pub channel: String,
    pub agent_profile: String,
    pub model_id: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    pub pinned: bool,
    pub tags: Vec<String>,
    pub system_prompt: String,
    pub message_count: u64,
    pub total_tokens: u64,
    pub total_cost_micros: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at_ms: Option<i64>,
}

/// Persisted chat message row within a session transcript.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessageRecord {
    pub message_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub seq_no: i64,
    pub role: String,
    pub content: String,
    pub tool_calls: Vec<ToolCallRecord>,
    pub citations: Vec<String>,
    pub token_count: u64,
    pub latency_ms: u64,
    pub created_at_ms: i64,
}

/// Live or completed agent execution turn within a chat session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentTurnRecord {
    pub turn_id: String,
    pub session_id: String,
    pub status: String,
    pub prompt_preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tool: Option<String>,
    pub step_count: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_micros: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_text: Option<String>,
    pub started_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateSessionRequest {
    pub title: String,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub agent_profile: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub initial_user_message: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateSessionRequest {
    pub title: Option<String>,
    pub model_id: Option<String>,
    pub agent_profile: Option<String>,
    pub status: Option<String>,
    pub pinned: Option<bool>,
    pub tags: Option<Vec<String>>,
    pub system_prompt: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ForkSessionRequest {
    pub title: Option<String>,
    pub up_to_seq_no: Option<i64>,
    pub model_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AppendMessageRequest {
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCallRecord>,
    #[serde(default)]
    pub citations: Vec<String>,
    #[serde(default)]
    pub token_count: Option<u64>,
    #[serde(default)]
    pub latency_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StartTurnRequest {
    pub prompt: String,
    #[serde(default)]
    pub model_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TurnStepEventRequest {
    /// One of: `delta`, `tool_start`, `tool_end`, `awaiting_approval`, `complete`, `fail`.
    pub kind: String,
    #[serde(default)]
    pub delta_text: Option<String>,
    #[serde(default)]
    pub final_assistant_message: Option<String>,
    #[serde(default)]
    pub tool_call: Option<ToolCallRecord>,
    #[serde(default)]
    pub input_tokens_delta: u64,
    #[serde(default)]
    pub output_tokens_delta: u64,
    #[serde(default)]
    pub cost_micros_delta: u64,
    #[serde(default)]
    pub error_text: Option<String>,
}

fn map_session_row(row: &Row<'_>) -> rusqlite::Result<ChatSessionRecord> {
    let tags_raw: String = row.get(8)?;
    let pinned_int: i64 = row.get(7)?;
    let msg_cnt: i64 = row.get(10)?;
    let tok_cnt: i64 = row.get(11)?;
    let cost_cnt: i64 = row.get(12)?;
    Ok(ChatSessionRecord {
        session_id: row.get(0)?,
        title: row.get(1)?,
        channel: row.get(2)?,
        agent_profile: row.get(3)?,
        model_id: row.get(4)?,
        status: row.get(5)?,
        parent_session_id: row.get(6)?,
        pinned: pinned_int != 0,
        tags: parse_json_string_vec(&tags_raw),
        system_prompt: row.get(9)?,
        message_count: u64::try_from(msg_cnt.max(0)).unwrap_or(0),
        total_tokens: u64::try_from(tok_cnt.max(0)).unwrap_or(0),
        total_cost_micros: u64::try_from(cost_cnt.max(0)).unwrap_or(0),
        created_at_ms: row.get(13)?,
        updated_at_ms: row.get(14)?,
        archived_at_ms: row.get(15)?,
    })
}

fn map_message_row(row: &Row<'_>) -> rusqlite::Result<ChatMessageRecord> {
    let tools_raw: String = row.get(6)?;
    let cites_raw: String = row.get(7)?;
    let tok: i64 = row.get(8)?;
    let lat: i64 = row.get(9)?;
    let tool_calls = serde_json::from_str::<Vec<ToolCallRecord>>(&tools_raw).unwrap_or_default();
    Ok(ChatMessageRecord {
        message_id: row.get(0)?,
        session_id: row.get(1)?,
        turn_id: row.get(2)?,
        seq_no: row.get(3)?,
        role: row.get(4)?,
        content: row.get(5)?,
        tool_calls,
        citations: parse_json_string_vec(&cites_raw),
        token_count: u64::try_from(tok.max(0)).unwrap_or(0),
        latency_ms: u64::try_from(lat.max(0)).unwrap_or(0),
        created_at_ms: row.get(10)?,
    })
}

fn map_turn_row(row: &Row<'_>) -> rusqlite::Result<AgentTurnRecord> {
    let steps: i64 = row.get(5)?;
    let in_tok: i64 = row.get(6)?;
    let out_tok: i64 = row.get(7)?;
    let cost: i64 = row.get(8)?;
    Ok(AgentTurnRecord {
        turn_id: row.get(0)?,
        session_id: row.get(1)?,
        status: row.get(2)?,
        prompt_preview: row.get(3)?,
        active_tool: row.get(4)?,
        step_count: u64::try_from(steps.max(0)).unwrap_or(0),
        input_tokens: u64::try_from(in_tok.max(0)).unwrap_or(0),
        output_tokens: u64::try_from(out_tok.max(0)).unwrap_or(0),
        cost_micros: u64::try_from(cost.max(0)).unwrap_or(0),
        error_text: row.get(9)?,
        started_at_ms: row.get(10)?,
        finished_at_ms: row.get(11)?,
    })
}

pub fn register_session_schemas(registry: &mut OpenApiSchemaRegistry) {
    registry.register_tag(
        "sessions",
        "Mission Control chat sessions, transcript history, branching, and live turn/tool SSE streaming",
    );
    registry.register_schema(
        "ChatSessionRecord",
        json!({
            "type": "object",
            "required": ["session_id", "title", "channel", "model_id", "status", "message_count", "created_at_ms", "updated_at_ms"],
            "properties": {
                "session_id": { "type": "string" },
                "title": { "type": "string" },
                "channel": { "type": "string" },
                "agent_profile": { "type": "string" },
                "model_id": { "type": "string" },
                "status": { "type": "string", "enum": ["active", "archived"] },
                "pinned": { "type": "boolean" },
                "tags": { "type": "array", "items": { "type": "string" } },
                "message_count": { "type": "integer" },
                "total_tokens": { "type": "integer" },
                "total_cost_micros": { "type": "integer" },
                "created_at_ms": { "type": "integer" },
                "updated_at_ms": { "type": "integer" }
            }
        }),
    );
    registry.register_schema(
        "CreateSessionRequest",
        json!({
            "type": "object",
            "required": ["title"],
            "properties": {
                "title": { "type": "string", "minLength": 1, "maxLength": 200 },
                "channel": { "type": "string" },
                "agent_profile": { "type": "string" },
                "model_id": { "type": "string" },
                "pinned": { "type": "boolean" },
                "tags": { "type": "array", "items": { "type": "string" } },
                "system_prompt": { "type": "string" },
                "initial_user_message": { "type": "string" }
            }
        }),
    );
}

/// Mounts all `/api/v1/sessions` and live turn streaming routes onto `router`.
pub fn register_session_routes(router: &mut Router<ControlPlaneState>) {
    router
        .get("/api/v1/sessions", handle_list_sessions)
        .operation_id("list_chat_sessions")
        .summary("List and filter Mission Control chat sessions with cursor pagination")
        .tag("sessions")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param("status", ParamScalarType::String, false, "Filter by active or archived")
        .query_param("channel", ParamScalarType::String, false, "Filter by source channel")
        .query_param("model_id", ParamScalarType::String, false, "Filter by model identifier")
        .query_param("pinned", ParamScalarType::Boolean, false, "Filter pinned sessions")
        .query_param("q", ParamScalarType::String, false, "Full-text title/tag search")
        .query_param("limit", ParamScalarType::Integer, false, "Page size (1..100)")
        .query_param("cursor", ParamScalarType::String, false, "Opaque pagination cursor");

    router
        .post("/api/v1/sessions", handle_create_session)
        .operation_id("create_chat_session")
        .summary("Create a new Mission Control chat session")
        .tag("sessions")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator))
        .request_schema("CreateSessionRequest", "Session configuration")
        .response_schema("ChatSessionRecord", HttpStatus::CREATED, "Created chat session");

    router
        .get("/api/v1/sessions/:session_id", handle_get_session)
        .operation_id("get_chat_session")
        .summary("Fetch session metadata, active turn state, and recent transcript window")
        .tag("sessions")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .patch("/api/v1/sessions/:session_id", handle_update_session)
        .operation_id("update_chat_session")
        .summary("Update session title, model, tags, pin state, or archive status")
        .tag("sessions")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .delete("/api/v1/sessions/:session_id", handle_delete_session)
        .operation_id("delete_chat_session")
        .summary("Permanently delete a chat session and its transcript")
        .tag("sessions")
        .auth(AuthPolicy::RequireRole(AccessRole::Admin));

    router
        .post("/api/v1/sessions/:session_id/fork", handle_fork_session)
        .operation_id("fork_chat_session")
        .summary("Branch an existing session transcript up to a chosen message sequence number")
        .tag("sessions")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .get("/api/v1/sessions/:session_id/messages", handle_list_messages)
        .operation_id("list_session_messages")
        .summary("Paginate chat transcript messages and tool call payloads")
        .tag("sessions")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .post("/api/v1/sessions/:session_id/messages", handle_append_message)
        .operation_id("append_session_message")
        .summary("Append a user, assistant, or tool message to a session")
        .tag("sessions")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .get("/api/v1/sessions/:session_id/turns", handle_list_turns)
        .operation_id("list_session_turns")
        .summary("List agent execution turns for a chat session")
        .tag("sessions")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .post("/api/v1/sessions/:session_id/turns", handle_start_turn)
        .operation_id("start_agent_turn")
        .summary("Begin a live streaming agent turn in a chat session")
        .tag("sessions")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .post(
            "/api/v1/sessions/:session_id/turns/:turn_id/step",
            handle_turn_step,
        )
        .operation_id("emit_agent_turn_step")
        .summary("Publish a live token delta, tool call invocation, or turn completion")
        .tag("sessions")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .post(
            "/api/v1/sessions/:session_id/turns/:turn_id/cancel",
            handle_cancel_turn,
        )
        .operation_id("cancel_agent_turn")
        .summary("Cancel an in-flight agent turn")
        .tag("sessions")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .get("/api/v1/sessions/:session_id/stream", handle_session_sse)
        .operation_id("stream_session_events")
        .summary("Subscribe to per-session live turn & tool Server-Sent Events")
        .tag("sessions")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .sse_stream("SseEvent", "Per-session SSE delta and tool stream");
}

pub fn load_session_by_id(store: &ControlPlaneStore, session_id: &str) -> CpResult<ChatSessionRecord> {
    let conn = store.lock_conn();
    conn.query_row(
        "SELECT session_id, title, channel, agent_profile, model_id, status,
                parent_session_id, pinned, tags_json, system_prompt, message_count,
                total_tokens, total_cost_micros, created_at_ms, updated_at_ms, archived_at_ms
         FROM cp_chat_sessions WHERE session_id = ?1",
        [session_id],
        map_session_row,
    )
    .optional()?
    .ok_or_else(|| ControlPlaneError::not_found(format!("chat session `{session_id}`")))
}

async fn handle_list_sessions(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<PaginatedEnvelope<ChatSessionRecord>> {
    let page = ctx.pagination(25, 100)?;
    let sort = ctx.sort_spec(
        &["updated_at_ms", "created_at_ms", "message_count", "total_tokens", "title"],
        "updated_at_ms",
        true,
    )?;

    let mut wb = SqlWhereBuilder::new();
    wb.push_eq_text("status", ctx.request.query.get("status"));
    wb.push_eq_text("channel", ctx.request.query.get("channel"));
    wb.push_eq_text("model_id", ctx.request.query.get("model_id"));
    if let Some(pinned) = ctx.request.query.get_bool("pinned")? {
        wb.push_eq_int("pinned", Some(i64::from(pinned)));
    }
    wb.push_like_any(
        &["title", "tags_json", "agent_profile"],
        ctx.request.query.get("q"),
    );

    let where_clause = wb.where_sql();
    let count_sql = format!("SELECT COUNT(*) FROM cp_chat_sessions{where_clause}");
    let (query_params, lim_idx, off_idx) = wb.params_with_limit_offset(page.limit, page.offset);
    let list_sql = format!(
        "SELECT session_id, title, channel, agent_profile, model_id, status,
                parent_session_id, pinned, tags_json, system_prompt, message_count,
                total_tokens, total_cost_micros, created_at_ms, updated_at_ms, archived_at_ms
         FROM cp_chat_sessions{where_clause}
         ORDER BY pinned DESC, {} {}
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
            .query_map(params_from_iter(query_params.iter()), map_session_row)?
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

async fn handle_create_session(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<CreatedEnvelope<ChatSessionRecord>> {
    let req: CreateSessionRequest = ctx.json()?;
    let title = req.title.trim();
    if title.is_empty() || title.len() > 200 {
        return Err(ControlPlaneError::single_violation(
            "title",
            "invalid_length",
            "session title must be between 1 and 200 characters",
        ));
    }

    let session_id = format!("sess_{}", Uuid::new_v4().simple());
    let now = now_epoch_ms();
    let channel = req
        .channel
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("studio");
    let profile = req
        .agent_profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    let model = req
        .model_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("claude-sonnet-4");
    let sys_prompt = req.system_prompt.as_deref().unwrap_or("").trim();
    let tags_json = encode_json_string_vec(&req.tags);
    let init_msg = req
        .initial_user_message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    ctx.state.store.with_write_tx(|tx| {
        let initial_cnt = i64::from(init_msg.is_some());
        let initial_tok = init_msg
            .map(|m| (m.chars().count() as i64 / 4).max(1))
            .unwrap_or(0);
        tx.execute(
            "INSERT INTO cp_chat_sessions (
                session_id, title, channel, agent_profile, model_id, status,
                pinned, tags_json, system_prompt, message_count, total_tokens,
                total_cost_micros, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'active', ?6, ?7, ?8, ?9, ?10, 0, ?11, ?11)",
            params![
                session_id,
                title,
                channel,
                profile,
                model,
                i64::from(req.pinned),
                tags_json,
                sys_prompt,
                initial_cnt,
                initial_tok,
                now,
            ],
        )?;
        if let Some(msg_text) = init_msg {
            let msg_id = format!("msg_{}", Uuid::new_v4().simple());
            tx.execute(
                "INSERT INTO cp_chat_messages (
                    message_id, session_id, seq_no, role, content, token_count, created_at_ms
                 ) VALUES (?1, ?2, 1, 'user', ?3, ?4, ?5)",
                params![msg_id, session_id, msg_text, initial_tok, now],
            )?;
        }
        Ok(())
    })?;

    let created = load_session_by_id(&ctx.state.store, &session_id)?;
    ctx.state.sse_hub.publish_json(
        &format!("chat.{session_id}.session"),
        "chat.session_created",
        &created,
    );
    Ok(CreatedEnvelope::new(
        created,
        ctx.request_id(),
        Some(format!("/api/v1/sessions/{session_id}")),
    ))
}

async fn handle_get_session(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let session_id = ctx.path_param("session_id")?;
    let session = load_session_by_id(&ctx.state.store, session_id)?;
    let (active_turn, recent_messages) = {
        let conn = ctx.state.store.lock_conn();
        let active = conn
            .query_row(
                "SELECT turn_id, session_id, status, prompt_preview, active_tool,
                        step_count, input_tokens, output_tokens, cost_micros,
                        error_text, started_at_ms, finished_at_ms
                 FROM cp_agent_turns
                 WHERE session_id = ?1 AND status IN ('running', 'awaiting_approval')
                 ORDER BY started_at_ms DESC LIMIT 1",
                [session_id],
                map_turn_row,
            )
            .optional()?;
        let mut stmt = conn.prepare(
            "SELECT message_id, session_id, turn_id, seq_no, role, content,
                    tool_calls_json, citations_json, token_count, latency_ms, created_at_ms
             FROM cp_chat_messages
             WHERE session_id = ?1
             ORDER BY seq_no DESC LIMIT 20",
        )?;
        let mut msgs = stmt
            .query_map([session_id], map_message_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        msgs.reverse();
        (active, msgs)
    };

    Ok(ApiEnvelope::new(
        json!({
            "session": session,
            "active_turn": active_turn,
            "recent_messages": recent_messages,
        }),
        ctx.request_id(),
    ))
}

async fn handle_update_session(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<ChatSessionRecord>> {
    let session_id = ctx.path_param("session_id")?.to_string();
    let patch: UpdateSessionRequest = ctx.json()?;
    let existing = load_session_by_id(&ctx.state.store, &session_id)?;

    let new_title = patch
        .title
        .as_deref()
        .map(str::trim)
        .unwrap_or(&existing.title);
    if new_title.is_empty() {
        return Err(ControlPlaneError::single_violation(
            "title",
            "empty_title",
            "title cannot be empty",
        ));
    }
    let new_status = patch
        .status
        .as_deref()
        .unwrap_or(&existing.status);
    if !matches!(new_status, "active" | "archived") {
        return Err(ControlPlaneError::single_violation(
            "status",
            "invalid_status",
            "session status must be `active` or `archived`",
        ));
    }
    let now = now_epoch_ms();
    let archived_at = if new_status == "archived" {
        existing.archived_at_ms.or(Some(now))
    } else {
        None
    };
    let new_model = patch.model_id.as_deref().unwrap_or(&existing.model_id);
    let new_profile = patch
        .agent_profile
        .as_deref()
        .unwrap_or(&existing.agent_profile);
    let new_pinned = patch.pinned.unwrap_or(existing.pinned);
    let new_tags = patch
        .tags
        .as_ref()
        .map(|t| encode_json_string_vec(t))
        .unwrap_or_else(|| encode_json_string_vec(&existing.tags));
    let new_prompt = patch
        .system_prompt
        .as_deref()
        .unwrap_or(&existing.system_prompt);

    {
        let conn = ctx.state.store.lock_conn();
        conn.execute(
            "UPDATE cp_chat_sessions
             SET title = ?2, model_id = ?3, agent_profile = ?4, status = ?5,
                 pinned = ?6, tags_json = ?7, system_prompt = ?8,
                 updated_at_ms = ?9, archived_at_ms = ?10
             WHERE session_id = ?1",
            params![
                session_id,
                new_title,
                new_model,
                new_profile,
                new_status,
                i64::from(new_pinned),
                new_tags,
                new_prompt,
                now,
                archived_at,
            ],
        )?;
    }

    let updated = load_session_by_id(&ctx.state.store, &session_id)?;
    ctx.state.sse_hub.publish_json(
        &format!("chat.{session_id}.session"),
        "chat.session_updated",
        &updated,
    );
    Ok(ApiEnvelope::new(updated, ctx.request_id()))
}

async fn handle_delete_session(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let session_id = ctx.path_param("session_id")?.to_string();
    let deleted = {
        let conn = ctx.state.store.lock_conn();
        conn.execute(
            "DELETE FROM cp_chat_sessions WHERE session_id = ?1",
            [&session_id],
        )?
    };
    if deleted == 0 {
        return Err(ControlPlaneError::not_found(format!(
            "chat session `{session_id}`"
        )));
    }
    ctx.state.sse_hub.publish_json(
        &format!("chat.{session_id}.session"),
        "chat.session_deleted",
        &json!({ "session_id": session_id }),
    );
    Ok(ApiEnvelope::new(
        json!({ "deleted": true, "session_id": session_id }),
        ctx.request_id(),
    ))
}

async fn handle_fork_session(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<CreatedEnvelope<ChatSessionRecord>> {
    let parent_id = ctx.path_param("session_id")?.to_string();
    let req: ForkSessionRequest = ctx.json_or_default()?;
    let parent = load_session_by_id(&ctx.state.store, &parent_id)?;

    let new_id = format!("sess_{}", Uuid::new_v4().simple());
    let fork_title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{} (Fork)", parent.title));
    let model = req.model_id.unwrap_or_else(|| parent.model_id.clone());
    let max_seq = req.up_to_seq_no.unwrap_or(i64::MAX);
    let now = now_epoch_ms();

    ctx.state.store.with_write_tx(|tx| {
        let mut stmt = tx.prepare(
            "SELECT seq_no, role, content, tool_calls_json, citations_json, token_count, latency_ms
             FROM cp_chat_messages
             WHERE session_id = ?1 AND seq_no <= ?2
             ORDER BY seq_no ASC",
        )?;
        let copied: Vec<(i64, String, String, String, String, i64, i64)> = stmt
            .query_map(params![parent_id, max_seq], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);

        let copied_tokens: i64 = copied.iter().map(|c| c.5).sum();
        tx.execute(
            "INSERT INTO cp_chat_sessions (
                session_id, title, channel, agent_profile, model_id, status,
                parent_session_id, pinned, tags_json, system_prompt,
                message_count, total_tokens, total_cost_micros, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'active', ?6, 0, ?7, ?8, ?9, ?10, 0, ?11, ?11)",
            params![
                new_id,
                fork_title,
                parent.channel,
                parent.agent_profile,
                model,
                parent_id,
                encode_json_string_vec(&parent.tags),
                parent.system_prompt,
                copied.len() as i64,
                copied_tokens,
                now,
            ],
        )?;

        for (idx, (_, role, content, tools, cites, tok, lat)) in copied.into_iter().enumerate() {
            let msg_id = format!("msg_{}", Uuid::new_v4().simple());
            tx.execute(
                "INSERT INTO cp_chat_messages (
                    message_id, session_id, seq_no, role, content,
                    tool_calls_json, citations_json, token_count, latency_ms, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    msg_id,
                    new_id,
                    (idx + 1) as i64,
                    role,
                    content,
                    tools,
                    cites,
                    tok,
                    lat,
                    now,
                ],
            )?;
        }
        Ok(())
    })?;

    let forked = load_session_by_id(&ctx.state.store, &new_id)?;
    Ok(CreatedEnvelope::new(
        forked,
        ctx.request_id(),
        Some(format!("/api/v1/sessions/{new_id}")),
    ))
}

async fn handle_list_messages(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<PaginatedEnvelope<ChatMessageRecord>> {
    let session_id = ctx.path_param("session_id")?;
    let _ = load_session_by_id(&ctx.state.store, session_id)?;
    let page = ctx.pagination(50, 200)?;

    let (items, total) = {
        let conn = ctx.state.store.lock_conn();
        let total_i64: i64 = conn.query_row(
            "SELECT COUNT(*) FROM cp_chat_messages WHERE session_id = ?1",
            [session_id],
            |r| r.get(0),
        )?;
        let mut stmt = conn.prepare(
            "SELECT message_id, session_id, turn_id, seq_no, role, content,
                    tool_calls_json, citations_json, token_count, latency_ms, created_at_ms
             FROM cp_chat_messages
             WHERE session_id = ?1
             ORDER BY seq_no ASC
             LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(
                params![session_id, page.limit as i64, page.offset as i64],
                map_message_row,
            )?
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

pub fn append_message_to_store(
    store: &ControlPlaneStore,
    session_id: &str,
    req: &AppendMessageRequest,
) -> CpResult<ChatMessageRecord> {
    if !matches!(req.role.as_str(), "user" | "assistant" | "system" | "tool") {
        return Err(ControlPlaneError::single_violation(
            "role",
            "invalid_role",
            "message role must be user, assistant, system, or tool",
        ));
    }
    let msg_id = format!("msg_{}", Uuid::new_v4().simple());
    let now = now_epoch_ms();
    let est_tokens = req
        .token_count
        .unwrap_or_else(|| (req.content.chars().count() as u64 / 4).max(1));
    let latency = req.latency_ms.unwrap_or(0);
    let tools_json = serde_json::to_string(&req.tool_calls).unwrap_or_else(|_| "[]".to_string());
    let cites_json = encode_json_string_vec(&req.citations);

    let seq_no = store.with_write_tx(|tx| {
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM cp_chat_sessions WHERE session_id = ?1",
                [session_id],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Err(ControlPlaneError::not_found(format!(
                "chat session `{session_id}`"
            )));
        }
        let next_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq_no), 0) + 1 FROM cp_chat_messages WHERE session_id = ?1",
            [session_id],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO cp_chat_messages (
                message_id, session_id, turn_id, seq_no, role, content,
                tool_calls_json, citations_json, token_count, latency_ms, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                msg_id,
                session_id,
                req.turn_id,
                next_seq,
                req.role,
                req.content,
                tools_json,
                cites_json,
                est_tokens as i64,
                latency as i64,
                now,
            ],
        )?;
        tx.execute(
            "UPDATE cp_chat_sessions
             SET message_count = message_count + 1,
                 total_tokens = total_tokens + ?2,
                 updated_at_ms = ?3
             WHERE session_id = ?1",
            params![session_id, est_tokens as i64, now],
        )?;
        Ok(next_seq)
    })?;

    Ok(ChatMessageRecord {
        message_id: msg_id,
        session_id: session_id.to_string(),
        turn_id: req.turn_id.clone(),
        seq_no,
        role: req.role.clone(),
        content: req.content.clone(),
        tool_calls: req.tool_calls.clone(),
        citations: req.citations.clone(),
        token_count: est_tokens,
        latency_ms: latency,
        created_at_ms: now,
    })
}

async fn handle_append_message(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<CreatedEnvelope<ChatMessageRecord>> {
    let session_id = ctx.path_param("session_id")?.to_string();
    let req: AppendMessageRequest = ctx.json()?;
    let created = append_message_to_store(&ctx.state.store, &session_id, &req)?;
    ctx.state.sse_hub.publish_json(
        &format!("chat.{session_id}.message"),
        "chat.message_appended",
        &created,
    );
    Ok(CreatedEnvelope::new(created, ctx.request_id(), None))
}

async fn handle_list_turns(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let session_id = ctx.path_param("session_id")?;
    let _ = load_session_by_id(&ctx.state.store, session_id)?;
    let conn = ctx.state.store.lock_conn();
    let mut stmt = conn.prepare(
        "SELECT turn_id, session_id, status, prompt_preview, active_tool,
                step_count, input_tokens, output_tokens, cost_micros,
                error_text, started_at_ms, finished_at_ms
         FROM cp_agent_turns
         WHERE session_id = ?1
         ORDER BY started_at_ms DESC LIMIT 100",
    )?;
    let turns = stmt
        .query_map([session_id], map_turn_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ApiEnvelope::new(
        json!({ "count": turns.len(), "turns": turns }),
        ctx.request_id(),
    ))
}

async fn handle_start_turn(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<CreatedEnvelope<AgentTurnRecord>> {
    let session_id = ctx.path_param("session_id")?.to_string();
    let req: StartTurnRequest = ctx.json()?;
    let prompt = req.prompt.trim();
    if prompt.is_empty() {
        return Err(ControlPlaneError::single_violation(
            "prompt",
            "empty_prompt",
            "turn prompt cannot be empty",
        ));
    }

    let turn_id = format!("turn_{}", Uuid::new_v4().simple());
    let now = now_epoch_ms();
    let preview: String = prompt.chars().take(160).collect();

    append_message_to_store(
        &ctx.state.store,
        &session_id,
        &AppendMessageRequest {
            role: "user".to_string(),
            content: prompt.to_string(),
            turn_id: Some(turn_id.clone()),
            tool_calls: Vec::new(),
            citations: Vec::new(),
            token_count: None,
            latency_ms: None,
        },
    )?;

    ctx.state.store.with_write_tx(|tx| {
        if let Some(ref model) = req.model_id {
            tx.execute(
                "UPDATE cp_chat_sessions SET model_id = ?2, updated_at_ms = ?3 WHERE session_id = ?1",
                params![session_id, model, now],
            )?;
        }
        tx.execute(
            "INSERT INTO cp_agent_turns (
                turn_id, session_id, status, prompt_preview, step_count,
                input_tokens, output_tokens, cost_micros, started_at_ms
             ) VALUES (?1, ?2, 'running', ?3, 0, 0, 0, 0, ?4)",
            params![turn_id, session_id, preview, now],
        )?;
        Ok(())
    })?;

    let turn = load_turn(&ctx.state.store, &session_id, &turn_id)?;
    ctx.state.sse_hub.publish_json(
        &format!("chat.{session_id}.turn"),
        "chat.turn_started",
        &turn,
    );
    Ok(CreatedEnvelope::new(turn, ctx.request_id(), None))
}

fn load_turn(
    store: &ControlPlaneStore,
    session_id: &str,
    turn_id: &str,
) -> CpResult<AgentTurnRecord> {
    let conn = store.lock_conn();
    conn.query_row(
        "SELECT turn_id, session_id, status, prompt_preview, active_tool,
                step_count, input_tokens, output_tokens, cost_micros,
                error_text, started_at_ms, finished_at_ms
         FROM cp_agent_turns
         WHERE session_id = ?1 AND turn_id = ?2",
        params![session_id, turn_id],
        map_turn_row,
    )
    .optional()?
    .ok_or_else(|| ControlPlaneError::not_found(format!("agent turn `{turn_id}`")))
}

async fn handle_turn_step(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<AgentTurnRecord>> {
    let session_id = ctx.path_param("session_id")?.to_string();
    let turn_id = ctx.path_param("turn_id")?.to_string();
    let step: TurnStepEventRequest = ctx.json()?;
    let existing = load_turn(&ctx.state.store, &session_id, &turn_id)?;
    if matches!(existing.status.as_str(), "completed" | "cancelled" | "failed") {
        return Err(ControlPlaneError::conflict(format!(
            "turn `{turn_id}` is already in terminal state `{}`",
            existing.status
        )));
    }

    let now = now_epoch_ms();
    let (next_status, next_tool, finished_at) = match step.kind.as_str() {
        "delta" => ("running", existing.active_tool.clone(), None),
        "tool_start" => (
            "running",
            step.tool_call.as_ref().map(|tc| tc.tool_name.clone()),
            None,
        ),
        "tool_end" => ("running", None, None),
        "awaiting_approval" => (
            "awaiting_approval",
            step.tool_call
                .as_ref()
                .map(|tc| tc.tool_name.clone())
                .or(existing.active_tool.clone()),
            None,
        ),
        "complete" => ("completed", None, Some(now)),
        "fail" => ("failed", None, Some(now)),
        other => {
            return Err(ControlPlaneError::single_violation(
                "kind",
                "invalid_step_kind",
                format!("unsupported turn step kind `{other}`"),
            ));
        }
    };

    let total_tok_delta = step.input_tokens_delta + step.output_tokens_delta;
    ctx.state.store.with_write_tx(|tx| {
        tx.execute(
            "UPDATE cp_agent_turns
             SET status = ?3,
                 active_tool = ?4,
                 step_count = step_count + 1,
                 input_tokens = input_tokens + ?5,
                 output_tokens = output_tokens + ?6,
                 cost_micros = cost_micros + ?7,
                 error_text = COALESCE(?8, error_text),
                 finished_at_ms = COALESCE(?9, finished_at_ms)
             WHERE session_id = ?1 AND turn_id = ?2",
            params![
                session_id,
                turn_id,
                next_status,
                next_tool,
                step.input_tokens_delta as i64,
                step.output_tokens_delta as i64,
                step.cost_micros_delta as i64,
                step.error_text,
                finished_at,
            ],
        )?;
        tx.execute(
            "UPDATE cp_chat_sessions
             SET total_tokens = total_tokens + ?2,
                 total_cost_micros = total_cost_micros + ?3,
                 updated_at_ms = ?4
             WHERE session_id = ?1",
            params![
                session_id,
                total_tok_delta as i64,
                step.cost_micros_delta as i64,
                now,
            ],
        )?;

        if let Some(ref tc) = step.tool_call
            && matches!(step.kind.as_str(), "tool_end" | "complete")
        {
            let span_id = format!("span_{}", Uuid::new_v4().simple());
            let dur = tc.duration_ms as i64;
            tx.execute(
                "INSERT INTO cp_trace_spans (
                    span_id, trace_id, session_id, operation_name, component,
                    status, start_ms, end_ms, duration_ms, input_tokens, output_tokens,
                    cost_micros, attributes_json
                 ) VALUES (?1, ?2, ?3, ?4, 'tool_runner', ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    span_id,
                    turn_id,
                    session_id,
                    format!("tool:{}", tc.tool_name),
                    tc.status,
                    (now - dur).max(existing.started_at_ms),
                    now,
                    dur.max(1),
                    step.input_tokens_delta as i64,
                    step.output_tokens_delta as i64,
                    step.cost_micros_delta as i64,
                    serde_json::to_string(&tc.arguments).unwrap_or_else(|_| "{}".to_string()),
                ],
            )?;
        }
        Ok(())
    })?;

    if step.kind == "complete"
        && let Some(ref final_msg) = step.final_assistant_message
    {
        let mut tool_vec = Vec::new();
        if let Some(tc) = step.tool_call.clone() {
            tool_vec.push(tc);
        }
        let _ = append_message_to_store(
            &ctx.state.store,
            &session_id,
            &AppendMessageRequest {
                role: "assistant".to_string(),
                content: final_msg.clone(),
                turn_id: Some(turn_id.clone()),
                tool_calls: tool_vec,
                citations: Vec::new(),
                token_count: Some(step.output_tokens_delta.max(1)),
                latency_ms: Some((now - existing.started_at_ms).max(0) as u64),
            },
        )?;
    }

    let updated = load_turn(&ctx.state.store, &session_id, &turn_id)?;
    let sse_event_name = format!("chat.turn_{}", step.kind);
    ctx.state.sse_hub.publish_json(
        &format!("chat.{session_id}.turn"),
        &sse_event_name,
        &json!({
            "session_id": session_id,
            "turn": updated,
            "delta_text": step.delta_text,
            "tool_call": step.tool_call,
        }),
    );
    Ok(ApiEnvelope::new(updated, ctx.request_id()))
}

async fn handle_cancel_turn(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<AgentTurnRecord>> {
    let session_id = ctx.path_param("session_id")?.to_string();
    let turn_id = ctx.path_param("turn_id")?.to_string();
    let existing = load_turn(&ctx.state.store, &session_id, &turn_id)?;
    if matches!(existing.status.as_str(), "completed" | "cancelled" | "failed") {
        return Ok(ApiEnvelope::new(existing, ctx.request_id()));
    }
    let now = now_epoch_ms();
    {
        let conn = ctx.state.store.lock_conn();
        conn.execute(
            "UPDATE cp_agent_turns
             SET status = 'cancelled', active_tool = NULL, finished_at_ms = ?3
             WHERE session_id = ?1 AND turn_id = ?2",
            params![session_id, turn_id, now],
        )?;
    }
    let cancelled = load_turn(&ctx.state.store, &session_id, &turn_id)?;
    ctx.state.sse_hub.publish_json(
        &format!("chat.{session_id}.turn"),
        "chat.turn_cancelled",
        &cancelled,
    );
    Ok(ApiEnvelope::new(cancelled, ctx.request_id()))
}

async fn handle_session_sse(ctx: RequestContext<ControlPlaneState>) -> CpResult<HttpResponse> {
    let session_id = ctx.path_param("session_id")?;
    let _ = load_session_by_id(&ctx.state.store, session_id)?;
    let matcher = TopicMatcher::parse_csv(Some(&format!("chat.{session_id}.*")));
    let last_id = SseHub::parse_last_event_id(
        ctx.request.headers.get("last-event-id"),
        ctx.request.query.get("last_event_id"),
    );
    let stream = ctx.state.sse_hub.subscribe(matcher, last_id);
    Ok(HttpResponse::sse(stream))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_store_message_append_and_load_round_trip() {
        let store = ControlPlaneStore::open_in_memory().unwrap();
        store.seed_welcome_session_if_empty().unwrap();
        let msg = append_message_to_store(
            &store,
            "sess_welcome",
            &AppendMessageRequest {
                role: "user".to_string(),
                content: "Run diagnostics on scheduler".to_string(),
                turn_id: None,
                tool_calls: Vec::new(),
                citations: Vec::new(),
                token_count: Some(12),
                latency_ms: Some(5),
            },
        )
        .unwrap();
        assert_eq!(msg.seq_no, 2);
        let sess = load_session_by_id(&store, "sess_welcome").unwrap();
        assert_eq!(sess.message_count, 2);
        assert_eq!(sess.total_tokens, 60);
    }
}
