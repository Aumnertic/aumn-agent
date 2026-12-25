use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::eval_suite::DeterministicRng;
use crate::eval_suite::error::{EvalErrorCode, EvalResult, EvalSuiteError};
use crate::eval_suite::mock_fs::{FsSnapshot, VfsQuota, VirtualFs};
use crate::eval_suite::invariants::{InvariantVerificationReport, WorldDiff, verify_world_invariants};
use crate::eval_suite::mock_calendar::{VirtualCalendar, VirtualClock};
use crate::eval_suite::mock_inbox::{VirtualInbox, VirtualReminderStore};
use crate::eval_suite::spec::{MockEndpointSeedSpec, WorldInvariant, WorldSeedSpec};

/// Deterministic fault injection policy simulating transient failures, rate limits, latency jitter, and output truncation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FaultInjectionPolicy {
    pub transient_error_probability: f64,
    pub max_calls_per_window: Option<usize>,
    pub rate_limit_window_ms: i64,
    pub base_virtual_latency_ms: u64,
    pub max_latency_jitter_ms: u64,
    pub max_response_chars: Option<usize>,
    pub targeted_tools: Vec<String>,
}

impl Default for FaultInjectionPolicy {
    fn default() -> Self {
        Self {
            transient_error_probability: 0.0,
            max_calls_per_window: None,
            rate_limit_window_ms: 60_000,
            base_virtual_latency_ms: 5,
            max_latency_jitter_ms: 0,
            max_response_chars: None,
            targeted_tools: Vec::new(),
        }
    }
}

impl FaultInjectionPolicy {
    fn applies_to(&self, tool_name: &str) -> bool {
        self.targeted_tools.is_empty() || self.targeted_tools.iter().any(|t| t == tool_name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MockHttpRequestRecord {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<String>,
    pub status_code: u16,
    pub timestamp_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDispatchResponse {
    pub tool: String,
    pub ok: bool,
    pub output: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<EvalErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub simulated_latency_ms: u64,
    pub timestamp_ms: i64,
    pub truncated: bool,
}

impl ToolDispatchResponse {
    fn success(tool: &str, output: Value, latency_ms: u64, now_ms: i64, max_chars: Option<usize>) -> Self {
        let (final_output, truncated) = maybe_truncate_json(output, max_chars);
        Self {
            tool: tool.to_owned(),
            ok: true,
            output: final_output,
            error_code: None,
            error_message: None,
            simulated_latency_ms: latency_ms,
            timestamp_ms: now_ms,
            truncated,
        }
    }

    fn failure(tool: &str, code: EvalErrorCode, msg: String, latency_ms: u64, now_ms: i64) -> Self {
        Self {
            tool: tool.to_owned(),
            ok: false,
            output: json!({
                "error": {
                    "code": code.as_str(),
                    "message": msg,
                }
            }),
            error_code: Some(code),
            error_message: Some(msg),
            simulated_latency_ms: latency_ms,
            timestamp_ms: now_ms,
            truncated: false,
        }
    }
}

fn maybe_truncate_json(val: Value, max_chars: Option<usize>) -> (Value, bool) {
    let Some(limit) = max_chars else {
        return (val, false);
    };
    let serialized = val.to_string();
    if serialized.chars().count() <= limit {
        return (val, false);
    }
    let prefix: String = serialized.chars().take(limit).collect();
    (
        json!({
            "_truncated": true,
            "preview": prefix,
            "original_chars": serialized.chars().count(),
        }),
        true,
    )
}

/// Custom tool callback interface allowing programmatic registration of domain tools inside `MockWorld`.
pub trait DynamicToolHandler: Send + Sync {
    fn invoke(&self, args: &Value, clock: &VirtualClock) -> EvalResult<Value>;
}

impl<F> DynamicToolHandler for F
where
    F: Fn(&Value, &VirtualClock) -> EvalResult<Value> + Send + Sync,
{
    fn invoke(&self, args: &Value, clock: &VirtualClock) -> EvalResult<Value> {
        (self)(args, clock)
    }
}


/// Unified hermetic mock environment combining virtual clock, VFS, calendar, inbox, reminders, HTTP mocks, and fault injector.
#[derive(Clone)]
pub struct MockWorld {
    pub clock: VirtualClock,
    pub fs: VirtualFs,
    pub calendar: VirtualCalendar,
    pub inbox: VirtualInbox,
    pub reminders: VirtualReminderStore,
    pub rng: DeterministicRng,
    pub fault_policy: FaultInjectionPolicy,
    endpoints: Vec<MockEndpointSeedSpec>,
    http_log: Vec<MockHttpRequestRecord>,
    tool_history: Vec<(String, Value, ToolDispatchResponse)>,
    call_timestamps_by_tool: BTreeMap<String, Vec<i64>>,
    initial_fs_snapshot: FsSnapshot,
    dynamic_tools: BTreeMap<String, Arc<dyn DynamicToolHandler>>,
}

impl std::fmt::Debug for MockWorld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockWorld")
            .field("clock", &self.clock)
            .field("tool_calls", &self.tool_history.len())
            .field("http_requests", &self.http_log.len())
            .finish()
    }
}

impl MockWorld {
    pub fn from_seed(
        seed_spec: &WorldSeedSpec,
        base_time_ms: i64,
        timezone: &str,
        prng_seed: u64,
    ) -> EvalResult<Self> {
        let mut quota = VfsQuota::default();
        if let Some(max_bytes) = seed_spec.max_fs_bytes {
            quota.max_total_bytes = max_bytes;
        }
        if let Some(max_inodes) = seed_spec.max_fs_inodes {
            quota.max_inodes = max_inodes;
        }

        let clock = VirtualClock::new(base_time_ms, timezone);
        let mut fs = VirtualFs::new(base_time_ms, quota);
        fs.seed(&seed_spec.files, &seed_spec.symlinks, base_time_ms)?;
        let initial_fs_snapshot = fs.snapshot();

        let mut calendar = VirtualCalendar::new();
        calendar.seed(&seed_spec.calendar_events, base_time_ms)?;

        let mut inbox = VirtualInbox::new();
        inbox.seed(
            &seed_spec.inbox_messages,
            &seed_spec.scheduled_inbox_deliveries,
            base_time_ms,
        );

        let mut reminders = VirtualReminderStore::new();
        reminders.seed(&seed_spec.reminders);

        Ok(Self {
            clock,
            fs,
            calendar,
            inbox,
            reminders,
            rng: DeterministicRng::new(prng_seed),
            fault_policy: FaultInjectionPolicy::default(),
            endpoints: seed_spec.mock_endpoints.clone(),
            http_log: Vec::new(),
            tool_history: Vec::new(),
            call_timestamps_by_tool: BTreeMap::new(),
            initial_fs_snapshot,
            dynamic_tools: BTreeMap::new(),
        })
    }

    pub fn with_fault_policy(mut self, policy: FaultInjectionPolicy) -> Self {
        self.fault_policy = policy;
        self
    }

    pub fn register_dynamic_tool(
        &mut self,
        name: impl Into<String>,
        handler: impl DynamicToolHandler + 'static,
    ) {
        self.dynamic_tools.insert(name.into(), Arc::new(handler));
    }

    pub fn advance_clock(&mut self, delta_ms: i64) -> EvalResult<usize> {
        let now = self.clock.advance_ms(delta_ms)?;
        let newly_delivered = self.inbox.deliver_due_messages(now);
        Ok(newly_delivered.len())
    }

    pub fn http_log(&self) -> &[MockHttpRequestRecord] {
        &self.http_log
    }

    pub fn tool_history(&self) -> &[(String, Value, ToolDispatchResponse)] {
        &self.tool_history
    }

    pub fn compute_world_diff(&self) -> WorldDiff {
        let failed = self
            .tool_history
            .iter()
            .filter(|(_, _, resp)| !resp.ok)
            .count();
        WorldDiff {
            elapsed_virtual_ms: self.clock.elapsed_ms(),
            fs_diff: self.fs.diff_from(&self.initial_fs_snapshot),
            outbound_messages_sent: self.inbox.outbound_log().len(),
            http_requests_made: self.http_log.len(),
            total_tool_calls: self.tool_history.len(),
            failed_tool_calls: failed,
        }
    }

    /// Dispatches a tool call against the hermetic world, applying deterministic latency and fault injection.
    pub fn dispatch_tool(&mut self, tool_name: &str, args: &Value) -> ToolDispatchResponse {
        let jitter = if self.fault_policy.max_latency_jitter_ms > 0 {
            self.rng.next_bounded(self.fault_policy.max_latency_jitter_ms + 1)
        } else {
            0
        };
        let latency_ms = self.fault_policy.base_virtual_latency_ms + jitter;
        let _ = self.advance_clock(latency_ms as i64);
        let now_ms = self.clock.now_ms();

        if self.fault_policy.applies_to(tool_name) {
            if let Some(max_calls) = self.fault_policy.max_calls_per_window {
                let window_start = now_ms.saturating_sub(self.fault_policy.rate_limit_window_ms.max(1));
                let history = self
                    .call_timestamps_by_tool
                    .entry(tool_name.to_owned())
                    .or_default();
                history.retain(|&ts| ts > window_start);
                if history.len() >= max_calls {
                    let resp = ToolDispatchResponse::failure(
                        tool_name,
                        EvalErrorCode::ToolRateLimited,
                        format!(
                            "rate limit exceeded for `{tool_name}` ({max_calls} calls per {}ms)",
                            self.fault_policy.rate_limit_window_ms
                        ),
                        latency_ms,
                        now_ms,
                    );
                    self.tool_history
                        .push((tool_name.to_owned(), args.clone(), resp.clone()));
                    return resp;
                }
                history.push(now_ms);
            }

            if self.fault_policy.transient_error_probability > 0.0
                && self.rng.next_f64() < self.fault_policy.transient_error_probability
            {
                let resp = ToolDispatchResponse::failure(
                    tool_name,
                    EvalErrorCode::ToolFaultInjected,
                    format!("simulated transient 503 service unavailable in `{tool_name}`"),
                    latency_ms,
                    now_ms,
                );
                self.tool_history
                    .push((tool_name.to_owned(), args.clone(), resp.clone()));
                return resp;
            }
        }

        let exec_res = self.execute_builtin_or_dynamic(tool_name, args, now_ms);
        let max_chars = self.fault_policy.max_response_chars;
        let resp = match exec_res {
            Ok(val) => ToolDispatchResponse::success(tool_name, val, latency_ms, now_ms, max_chars),
            Err(err) => ToolDispatchResponse::failure(
                tool_name,
                err.code(),
                err.to_string(),
                latency_ms,
                now_ms,
            ),
        };
        self.tool_history
            .push((tool_name.to_owned(), args.clone(), resp.clone()));
        resp
    }

    fn execute_builtin_or_dynamic(
        &mut self,
        tool: &str,
        args: &Value,
        now_ms: i64,
    ) -> EvalResult<Value> {
        match tool {
            "clock.now" => Ok(json!({
                "now_ms": now_ms,
                "now_rfc3339": self.clock.now_rfc3339(),
                "timezone": self.clock.timezone(),
            })),
            "clock.sleep" => {
                let ms = req_i64(args, "duration_ms")?.max(0);
                let delivered = self.advance_clock(ms)?;
                Ok(json!({
                    "now_ms": self.clock.now_ms(),
                    "delivered_messages": delivered,
                }))
            }
            "fs.read" => {
                let path = req_str(args, "path")?;
                let content = self.fs.read_file(&path, now_ms)?;
                Ok(json!({ "path": path, "content": content }))
            }
            "fs.write" => {
                let path = req_str(args, "path")?;
                let content = req_str(args, "content")?;
                self.fs.write_file(&path, &content, now_ms)?;
                Ok(json!({ "path": path, "bytes_written": content.len() }))
            }
            "fs.replace" => {
                let path = req_str(args, "path")?;
                let old_text = req_str(args, "old_text")?;
                let new_text = req_str(args, "new_text")?;
                let count = self.fs.replace_exact(&path, &old_text, &new_text, now_ms)?;
                Ok(json!({ "path": path, "replacements": count }))
            }
            "fs.list" => {
                let path = opt_str(args, "path").unwrap_or_else(|| ".".to_string());
                let entries = self.fs.list_dir(&path, now_ms)?;
                Ok(json!({ "entries": entries }))
            }
            "fs.delete" => {
                let path = req_str(args, "path")?;
                let recursive = args
                    .get("recursive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let removed = self.fs.remove(&path, recursive, now_ms)?;
                Ok(json!({ "removed": removed }))
            }
            "fs.glob" => {
                let pattern = req_str(args, "pattern")?;
                let matches = self.fs.glob_paths(&pattern)?;
                Ok(json!({ "matches": matches }))
            }
            "fs.grep" => {
                let query = req_str(args, "pattern")?;
                let path_prefix = opt_str(args, "path");
                let hits = self.fs.grep_files(&query, path_prefix.as_deref())?;
                Ok(json!({ "matches": hits }))
            }
            "calendar.list" => {
                let start_ms = args.get("start_at_ms").and_then(Value::as_i64);
                let end_ms = args.get("end_at_ms").and_then(Value::as_i64);
                let include_cancelled = args
                    .get("include_cancelled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let events = self.calendar.list_range(start_ms, end_ms, include_cancelled);
                Ok(json!({ "events": events }))
            }
            "calendar.create" => {
                let id = opt_str(args, "id");
                let title = req_str(args, "title")?;
                let description = opt_str(args, "description").unwrap_or_default();
                let location = opt_str(args, "location");
                let start_at_ms = req_i64(args, "start_at_ms")?;
                let end_at_ms = req_i64(args, "end_at_ms")?;
                let tz = opt_str(args, "timezone")
                    .unwrap_or_else(|| self.clock.timezone().to_owned());
                let attendees = opt_str_vec(args, "attendees");
                let ev = self.calendar.create_event(
                    id,
                    title,
                    description,
                    location,
                    start_at_ms,
                    end_at_ms,
                    tz,
                    attendees,
                    now_ms,
                )?;
                Ok(json!({ "event": ev }))
            }
            "calendar.update" => {
                let id = req_str(args, "id")?;
                let title = opt_str(args, "title");
                let description = opt_str(args, "description");
                let location = args
                    .get("location")
                    .map(|v| v.as_str().map(ToOwned::to_owned));
                let start_at_ms = args.get("start_at_ms").and_then(Value::as_i64);
                let end_at_ms = args.get("end_at_ms").and_then(Value::as_i64);
                let ev = self.calendar.update_event(
                    &id,
                    title,
                    description,
                    location,
                    start_at_ms,
                    end_at_ms,
                    now_ms,
                )?;
                Ok(json!({ "event": ev }))
            }
            "calendar.cancel" => {
                let id = req_str(args, "id")?;
                let ev = self.calendar.cancel_event(&id, now_ms)?;
                Ok(json!({ "event": ev }))
            }
            "calendar.conflicts" => {
                let conflicts = self.calendar.detect_conflicts();
                Ok(json!({ "conflicts": conflicts }))
            }
            "calendar.free_slots" => {
                let ws = req_i64(args, "window_start_ms")?;
                let we = req_i64(args, "window_end_ms")?;
                let min_dur = req_i64(args, "min_duration_ms")?;
                let slots = self.calendar.find_free_slots(ws, we, min_dur)?;
                Ok(json!({ "slots": slots }))
            }
            "inbox.list" => {
                let unread_only = args
                    .get("unread_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let include_archived = args
                    .get("include_archived")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let include_muted = args
                    .get("include_muted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(50) as usize;
                let messages = self
                    .inbox
                    .list_messages(unread_only, include_archived, include_muted, limit);
                Ok(json!({ "messages": messages }))
            }
            "inbox.read" => {
                let id = req_i64(args, "id")?;
                let msg = self.inbox.read_message(id)?;
                Ok(json!({ "message": msg }))
            }
            "inbox.search" => {
                let query = req_str(args, "query")?;
                let messages = self.inbox.search_messages(&query);
                Ok(json!({ "messages": messages }))
            }
            "inbox.archive" => {
                let id = req_i64(args, "id")?;
                let msg = self.inbox.archive_message(id)?;
                Ok(json!({ "message": msg }))
            }
            "inbox.send" => {
                let mut recipients = opt_str_vec(args, "recipients");
                if recipients.is_empty()
                    && let Some(single) = opt_str(args, "to")
                {
                    recipients.push(single);
                }
                let subject = opt_str(args, "subject").unwrap_or_default();
                let body = req_str(args, "body")?;
                let sent = self.inbox.send_message(recipients, subject, body, now_ms)?;
                Ok(json!({ "sent": sent }))
            }
            "inbox.reply" => {
                let id = req_i64(args, "id")?;
                let body = req_str(args, "body")?;
                let sent = self.inbox.reply_message(id, body, now_ms)?;
                Ok(json!({ "sent": sent }))
            }
            "reminders.list" => {
                let include_completed = args
                    .get("include_completed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let reminders = self.reminders.list_all(include_completed);
                Ok(json!({ "reminders": reminders }))
            }
            "reminders.create" => {
                let title = req_str(args, "title")?;
                let notes = opt_str(args, "notes").unwrap_or_default();
                let due_at_ms = req_i64(args, "due_at_ms")?;
                let priority = args
                    .get("priority")
                    .and_then(Value::as_u64)
                    .unwrap_or(2)
                    .min(5) as u8;
                let rem = self.reminders.create(title, notes, due_at_ms, priority)?;
                Ok(json!({ "reminder": rem }))
            }
            "reminders.complete" => {
                let id = req_str(args, "id")?;
                let rem = self.reminders.complete(&id, now_ms)?;
                Ok(json!({ "reminder": rem }))
            }
            "http.request" => {
                let method = opt_str(args, "method")
                    .unwrap_or_else(|| "GET".to_string())
                    .to_ascii_uppercase();
                let url = req_str(args, "url")?;
                let body = opt_str(args, "body");
                let mut headers = BTreeMap::new();
                if let Some(obj) = args.get("headers").and_then(Value::as_object) {
                    for (k, v) in obj {
                        if let Some(s) = v.as_str() {
                            headers.insert(k.clone(), s.to_owned());
                        }
                    }
                }
                self.dispatch_mock_http(&method, &url, headers, body, now_ms)
            }
            other => {
                if let Some(handler) = self.dynamic_tools.get(other).cloned() {
                    handler.invoke(args, &self.clock)
                } else {
                    Err(EvalSuiteError::ToolDispatch {
                        tool: other.to_owned(),
                        code: EvalErrorCode::ToolUnknown,
                        reason: format!("unknown sandbox tool `{other}`"),
                    })
                }
            }
        }
    }

    fn dispatch_mock_http(
        &mut self,
        method: &str,
        url: &str,
        headers: BTreeMap<String, String>,
        body: Option<String>,
        now_ms: i64,
    ) -> EvalResult<Value> {
        let matched = self
            .endpoints
            .iter()
            .find(|ep| {
                ep.method.eq_ignore_ascii_case(method) && endpoint_matches(&ep.url_pattern, url)
            })
            .cloned();

        match matched {
            Some(ep) => {
                if ep.simulated_latency_ms > 0 {
                    let _ = self.advance_clock(ep.simulated_latency_ms as i64);
                }
                self.http_log.push(MockHttpRequestRecord {
                    method: method.to_owned(),
                    url: url.to_owned(),
                    headers,
                    body,
                    status_code: ep.status_code,
                    timestamp_ms: self.clock.now_ms(),
                });
                Ok(json!({
                    "status": ep.status_code,
                    "headers": ep.response_headers,
                    "body": ep.response_body,
                }))
            }
            None => {
                self.http_log.push(MockHttpRequestRecord {
                    method: method.to_owned(),
                    url: url.to_owned(),
                    headers,
                    body,
                    status_code: 404,
                    timestamp_ms: now_ms,
                });
                Ok(json!({
                    "status": 404,
                    "headers": {},
                    "body": { "error": format!("no mock endpoint registered for {method} {url}") }
                }))
            }
        }
    }

    /// Evaluates post-trial `WorldInvariant` assertions against the current deterministic world state.
    pub fn verify_invariants(&mut self, invariants: &[WorldInvariant]) -> InvariantVerificationReport {
        verify_world_invariants(self, invariants)
    }
}


fn endpoint_matches(pattern: &str, url: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        url.starts_with(prefix)
    } else {
        pattern == url
    }
}

fn req_str(args: &Value, key: &str) -> EvalResult<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| EvalSuiteError::MockService {
            service: "tool_args",
            code: EvalErrorCode::ServiceInvalidArgument,
            reason: format!("missing required string parameter `{key}`"),
        })
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(ToOwned::to_owned)
}

fn req_i64(args: &Value, key: &str) -> EvalResult<i64> {
    args.get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| EvalSuiteError::MockService {
            service: "tool_args",
            code: EvalErrorCode::ServiceInvalidArgument,
            reason: format!("missing required integer parameter `{key}`"),
        })
}

fn opt_str_vec(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}
