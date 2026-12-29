use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use http_body_util::Full;
use hyper::Request;
use hyper_util::rt::TokioIo;
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::config::CalConfig;
use crate::inbox_client::{ServiceHttpError, url_encode};
use crate::service_probe::{self, ProbeResult, RequestMode};

const CAL_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub struct CalClient {
    enabled: bool,
    http: reqwest::Client,
    http_base_url: String,
    uds_path: Option<PathBuf>,
    token: Option<String>,
    idempotency_key: Option<String>,
    reminder_hook: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct CalReminder {
    pub key: String,
    pub kind: String,
    pub id: String,
    pub title: String,
    pub location: Option<String>,
    pub version: i64,
    pub start_at_ms: i64,
    pub trigger_at_ms: i64,
}

#[derive(Deserialize)]
pub(crate) struct Reminders {
    pub reminders: Vec<CalReminder>,
}

/// Todo fields introduced in Calx 3.0 that older Calx 1.x servers reject under `deny_unknown_fields`.
pub const CALX3_TODO_FIELDS: &[&str] = &[
    "important",
    "urgent",
    "size",
    "difficulty",
    "repeat_rule",
    "inferred_fields",
];

/// Todo attributes that may be recorded in `inferred_fields`.
pub const INFERABLE_TODO_FIELDS: &[&str] = &[
    "important",
    "urgent",
    "size",
    "difficulty",
    "repeat_rule",
];

/// Validate a Calx 3.0 todo `size` value (`"short"` | `"medium"` | `"long"`).
pub fn validate_todo_size(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(
        matches!(trimmed, "short" | "medium" | "long"),
        "size must be one of short, medium, long"
    );
    Ok(trimmed.to_owned())
}

/// Validate a Calx 3.0 todo `difficulty` value (`"easy"` | `"hard"`).
pub fn validate_todo_difficulty(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(
        matches!(trimmed, "easy" | "hard"),
        "difficulty must be one of easy, hard"
    );
    Ok(trimmed.to_owned())
}

/// Validate and canonicalize a Calx 3.0 `repeat_rule`.
pub fn canonicalize_repeat_rule(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if matches!(
        trimmed,
        "daily" | "weekdays" | "weekends" | "workdays" | "offdays"
    ) {
        return Ok(trimmed.to_owned());
    }
    if trimmed.starts_with('[') {
        let mut days: Vec<i64> = serde_json::from_str(trimmed).map_err(|_| {
            anyhow::anyhow!(
                "repeat_rule must be daily, weekdays, weekends, workdays, offdays, or a non-empty JSON array of ISO weekdays 1..=7"
            )
        })?;
        ensure!(
            !days.is_empty() && days.iter().all(|&d| (1..=7).contains(&d)),
            "custom repeat_rule must be a non-empty JSON array of ISO weekdays 1..=7"
        );
        days.sort_unstable();
        days.dedup();
        return Ok(serde_json::to_string(&days)?);
    }
    anyhow::bail!(
        "repeat_rule must be daily, weekdays, weekends, workdays, offdays, or a non-empty JSON array of ISO weekdays 1..=7"
    )
}

/// Validate, deduplicate, and canonically sort `inferred_fields`.
pub fn canonicalize_inferred_fields(fields: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(fields.len());
    for raw in fields {
        let trimmed = raw.trim();
        ensure!(
            INFERABLE_TODO_FIELDS.contains(&trimmed),
            "unknown inferred_fields entry `{trimmed}`; expected one of important, urgent, size, difficulty, repeat_rule"
        );
        out.push(trimmed.to_owned());
    }
    out.sort();
    out.dedup();
    Ok(out)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct CalTodo {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub due_date: Option<String>,
    #[serde(default)]
    pub due_at_ms: Option<i64>,
    #[serde(default = "default_inbox_slug")]
    pub list_slug: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub scheduled_event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracked_item_id: Option<String>,
    #[serde(default = "default_priority")]
    pub priority: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub important: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub urgent: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub difficulty: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_done_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_skipped_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inferred_fields: Option<Vec<String>>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<i64>,
    #[serde(default = "default_version")]
    pub version: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct CalMilestone {
    #[serde(default)]
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_date: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct CalGoalStats {
    #[serde(default)]
    pub milestones_done: usize,
    #[serde(default)]
    pub milestones_total: usize,
    #[serde(default)]
    pub todos_done: usize,
    #[serde(default)]
    pub todos_total: usize,
    #[serde(default)]
    pub tracking_completed: usize,
    #[serde(default)]
    pub tracking_total: usize,
    #[serde(default)]
    pub computed_progress_pct: u8,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct CalGoal {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default = "default_general")]
    pub category: String,
    #[serde(default)]
    pub horizon: String,
    #[serde(default)]
    pub target_date: Option<String>,
    #[serde(default)]
    pub milestones: Vec<CalMilestone>,
    #[serde(default)]
    pub progress_pct: Option<u8>,
    #[serde(default = "default_priority")]
    pub priority: i64,
    pub status: String,
    #[serde(default)]
    pub status_reason: Option<String>,
    #[serde(default)]
    pub completed_at_ms: Option<i64>,
    #[serde(default = "default_version")]
    pub version: i64,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub updated_at_ms: i64,
    #[serde(default)]
    pub stats: CalGoalStats,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct CalTrackedItem {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub background: String,
    #[serde(default)]
    pub current_state: String,
    pub status: String,
    #[serde(default)]
    pub status_reason: Option<String>,
    #[serde(default)]
    pub goal_id: Option<String>,
    #[serde(default)]
    pub event_id: Option<String>,
    #[serde(default)]
    pub todo_id: Option<String>,
    #[serde(default)]
    pub refs: Vec<String>,
    #[serde(default = "default_priority")]
    pub priority: i64,
    #[serde(default)]
    pub update_count: i64,
    #[serde(default)]
    pub last_effective_at_ms: Option<i64>,
    #[serde(default = "default_version")]
    pub version: i64,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct CalTrackedUpdate {
    pub id: String,
    pub item_id: String,
    pub seq: i64,
    pub title: String,
    pub current_state: String,
    #[serde(default)]
    pub description: String,
    pub effective_at_ms: i64,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub updated_at_ms: i64,
    #[serde(default)]
    pub source_kind: Option<String>,
    #[serde(default)]
    pub source_event_id: Option<String>,
    #[serde(default)]
    pub source_ref: Option<String>,
    #[serde(default)]
    pub notified: bool,
}

fn default_inbox_slug() -> String {
    "inbox".into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalendarEvent {
    pub id: String,
    #[serde(default)]
    pub ics_uid: String,
    pub source: String,
    #[serde(default)]
    pub external_id: Option<String>,
    #[serde(default)]
    pub source_ref: Option<String>,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default = "default_general")]
    pub category: String,
    #[serde(default = "default_span")]
    pub event_kind: String,
    #[serde(default)]
    pub all_day: bool,
    pub start_at_ms: i64,
    pub end_at_ms: i64,
    #[serde(default)]
    pub start_date: Option<String>,
    #[serde(default)]
    pub end_date: Option<String>,
    #[serde(default = "default_tz")]
    pub timezone: String,
    #[serde(default)]
    pub rrule: Option<String>,
    pub status: String,
    #[serde(default = "default_priority")]
    pub priority: i64,
    #[serde(default)]
    pub confidence: Option<f64>,
    #[serde(default)]
    pub source_inbox_id: Option<i64>,
    #[serde(default, alias = "reminders")]
    pub reminders_minutes: Vec<i64>,
    #[serde(default = "default_agent")]
    pub created_by: String,
    #[serde(default = "default_version")]
    pub version: i64,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub updated_at_ms: i64,
}

fn default_general() -> String {
    "general".to_string()
}
fn default_span() -> String {
    "span".to_string()
}
fn default_tz() -> String {
    "Asia/Shanghai".to_string()
}
fn default_priority() -> i64 {
    2
}
fn default_agent() -> String {
    "agent".to_string()
}
fn default_version() -> i64 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProposalCalendarRequest {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default = "default_general")]
    pub category: String,
    #[serde(default = "default_span")]
    pub event_kind: String,
    #[serde(default)]
    pub all_day: bool,
    pub start_at_ms: i64,
    pub end_at_ms: i64,
    #[serde(default = "default_tz")]
    pub timezone: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_inbox_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DirectCalendarRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default = "default_general")]
    pub category: String,
    #[serde(default = "default_span")]
    pub event_kind: String,
    #[serde(default)]
    pub all_day: bool,
    pub start_at_ms: i64,
    pub end_at_ms: i64,
    #[serde(default = "default_tz")]
    pub timezone: String,
    #[serde(default)]
    pub reminders_minutes: Vec<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PatchCalendarRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_location",
        skip_serializing_if = "Option::is_none"
    )]
    pub location: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

impl PatchCalendarRequest {
    pub(crate) fn produced(&self, before: &CalendarEvent, current: &CalendarEvent) -> bool {
        if before.version.checked_add(1) != Some(current.version) {
            return false;
        }
        let mut expected = before.clone();
        if let Some(value) = &self.title {
            expected.title.clone_from(value);
        }
        if let Some(value) = &self.description {
            expected.description.clone_from(value);
        }
        if let Some(value) = &self.location {
            expected.location.clone_from(value);
        }
        if let Some(value) = self.start_at_ms {
            expected.start_at_ms = value;
        }
        if let Some(value) = self.end_at_ms {
            expected.end_at_ms = value;
        }
        if let Some(value) = &self.start_date {
            expected.start_date = Some(value.clone());
        }
        if let Some(value) = &self.end_date {
            expected.end_date = Some(value.clone());
        }
        if let Some(value) = &self.status {
            expected.status.clone_from(value);
        }
        expected.version = current.version;
        expected.updated_at_ms = current.updated_at_ms;
        &expected == current
    }
}

fn deserialize_location<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> std::result::Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(de).map(Some)
}

#[derive(Debug, Deserialize)]
struct EventsListEnvelope {
    events: Option<Vec<CalendarEvent>>,
    items: Option<Vec<CalendarEvent>>,
}

impl CalClient {
    pub fn new(config: &CalConfig) -> Result<Self> {
        let base_url = config.http_base_url.trim_end_matches('/').to_string();
        if config.enabled {
            let url = Url::parse(&format!("{base_url}/"))?;
            ensure!(
                service_probe::allowed_http_endpoint(&url),
                "aumn-cal HTTP URL must use loopback or HTTPS"
            );
            ensure!(
                service_probe::clean_http_base(&url),
                "invalid aumn-cal base URL"
            );
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(CAL_REQUEST_TIMEOUT)
            .build()?;
        Ok(Self {
            http,
            enabled: config.enabled,
            http_base_url: base_url,
            uds_path: config.uds_path.clone(),
            token: config.token.clone().filter(|t| !t.trim().is_empty()),
            idempotency_key: None,
            reminder_hook: config.reminder_hook.clone(),
        })
    }

    pub fn with_write_key(&self, key: &str) -> Self {
        Self {
            idempotency_key: Some(key.into()),
            ..self.clone()
        }
    }

    pub async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        key: Option<&str>,
    ) -> Result<T> {
        let effective_key = key.or(self.idempotency_key.as_deref());
        let bytes = self
            .request_bytes(method, path, body, effective_key, RequestMode::Normal)
            .await?;
        serde_json::from_slice(&bytes).context("decode aumn-cal response")
    }

    pub async fn call_json(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        self.call(method, path, body, None).await
    }

    async fn request_bytes(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<&Value>,
        idempotency_key: Option<&str>,
        mode: RequestMode<'_>,
    ) -> Result<Bytes> {
        ensure!(self.enabled, "aumn-cal is disabled (cal.enabled = false)");
        let payload = match body {
            Some(v) => Bytes::from(serde_json::to_vec(v)?),
            None => Bytes::new(),
        };

        #[cfg(unix)]
        if let Some(sock_path) = mode.socket(self.uds_path.as_deref()) {
            return tokio::time::timeout(
                CAL_REQUEST_TIMEOUT,
                self.request_uds_bytes(
                    sock_path,
                    method,
                    path_and_query,
                    payload,
                    idempotency_key,
                    mode,
                ),
            )
            .await
            .with_context(|| {
                format!("aumn-cal Unix socket request timed out at {path_and_query}")
            })?;
        }

        let url = format!("{}{}", self.http_base_url, path_and_query);
        let mut request = self.http.request(method.clone(), &url);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        if method != Method::GET
            && let Some(key) = idempotency_key
        {
            request = request.header("Idempotency-Key", key);
        }
        if !payload.is_empty() {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(payload);
        }
        let response = request
            .send()
            .await
            .map_err(|err| err.without_url())
            .with_context(|| format!("call aumn-cal {path_and_query}"))?;
        let status = response.status();
        let bytes = mode.http_body(response, "aumn-cal", path_and_query).await?;
        if !status.is_success() {
            return Err(ServiceHttpError::new("aumn-cal", status, path_and_query, &bytes).into());
        }
        Ok(bytes)
    }

    #[cfg(unix)]
    async fn request_uds_bytes(
        &self,
        sock_path: &Path,
        method: Method,
        path_and_query: &str,
        payload: Bytes,
        idempotency_key: Option<&str>,
        mode: RequestMode<'_>,
    ) -> Result<Bytes> {
        let stream = tokio::net::UnixStream::connect(sock_path)
            .await
            .with_context(|| format!("connect {}", sock_path.display()))?;
        let (mut sender, conn) =
            hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        let hyper_method = hyper::Method::from_bytes(method.as_str().as_bytes())?;
        let mut req = Request::builder()
            .uri(path_and_query)
            .method(hyper_method)
            .header(hyper::header::HOST, "localhost");
        if let Some(token) = &self.token {
            req = req.header(
                hyper::header::AUTHORIZATION,
                service_probe::bearer_header(token)?,
            );
        }
        if method != Method::GET
            && let Some(key) = idempotency_key
        {
            req = req.header("Idempotency-Key", key);
        }
        if !payload.is_empty() {
            req = req.header(hyper::header::CONTENT_TYPE, "application/json");
        }
        let request = req.body(Full::new(payload))?;
        let read = async {
            let response = sender.send_request(request).await?;
            let status = response.status();
            let bytes = mode.uds_body(response, "aumn-cal", path_and_query).await?;
            if !status.is_success() {
                return Err(
                    ServiceHttpError::new("aumn-cal", status, path_and_query, &bytes).into(),
                );
            }
            Ok(bytes)
        };
        tokio::pin!(read);
        tokio::select! {
            biased;
            response = &mut read => response,
            closed = conn => { closed?; read.await }
        }
    }

    pub async fn healthz(&self) -> Result<bool> {
        let _ = self
            .request_bytes(Method::GET, "/healthz", None, None, RequestMode::Normal)
            .await?;
        Ok(true)
    }

    pub async fn agenda(
        &self,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
        include_todos: bool,
    ) -> Result<Value> {
        self.request_agenda(from_ms, to_ms, include_todos, RequestMode::Normal)
            .await
    }

    pub(crate) async fn probe_agenda(&self) -> ProbeResult {
        service_probe::run(
            self.uds_path.as_deref(),
            &self.http_base_url,
            async |mode| {
                #[derive(Deserialize)]
                struct Agenda {
                    #[serde(rename = "events")]
                    _events: Vec<serde::de::IgnoredAny>,
                }

                let now = crate::store::now_ms();
                let _: Agenda = self
                    .request_agenda(Some(now), Some(now + 60_000), false, mode)
                    .await?;
                Ok(())
            },
        )
        .await
    }

    async fn request_agenda<T: DeserializeOwned>(
        &self,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
        include_todos: bool,
        mode: RequestMode<'_>,
    ) -> Result<T> {
        let mut params = vec![format!("include_todos={}", u8::from(include_todos))];
        if let (Some(from), Some(to)) = (from_ms, to_ms) {
            params.push(format!("from_ms={from}"));
            params.push(format!("to_ms={to}"));
        }
        let path = format!("/v1/agenda?{}", params.join("&"));
        let bytes = self
            .request_bytes(Method::GET, &path, None, None, mode)
            .await?;
        serde_json::from_slice(&bytes).context("decode aumn-cal response")
    }

    pub async fn due_reminders(
        &self,
        within_mins: u32,
        use_hook: bool,
    ) -> Result<Vec<CalReminder>> {
        if use_hook && let Some(result) = self.reminder_probe().await? {
            return Ok(result);
        }
        let path = format!("/v1/reminders/due?within_mins={within_mins}");
        let response: Reminders = self.call(Method::GET, &path, None, None).await?;
        Ok(response.reminders)
    }

    pub async fn reminder_probe(&self) -> Result<Option<Vec<CalReminder>>> {
        if !self.enabled {
            return Ok(None);
        }
        let Some(script) = &self.reminder_hook else {
            return Ok(None);
        };
        let mut command = tokio::process::Command::new(script);
        command
            .kill_on_drop(true)
            .env_remove("AUMN_CAL_TOKEN")
            .env_remove("AUMN_CAL_URL")
            .env_remove("AUMN_CAL_SOCKET");
        if let Some(tok) = &self.token {
            command.env("AUMN_CAL_TOKEN", tok);
        }
        if let Some(socket) = &self.uds_path {
            command.env("AUMN_CAL_SOCKET", socket);
        } else {
            command.env("AUMN_CAL_URL", &self.http_base_url);
        }
        let output = tokio::time::timeout(Duration::from_secs(12), command.output())
            .await
            .context("aumn-cal reminder hook timed out")?
            .context("run aumn-cal reminder hook")?;
        ensure!(
            output.status.success(),
            "aumn-cal reminder hook exited {}",
            output.status
        );
        let result: Reminders = serde_json::from_slice(&output.stdout)
            .context("decode aumn-cal reminder hook output")?;
        Ok(Some(result.reminders))
    }

    pub async fn list_events(
        &self,
        from_ms: i64,
        to_ms: i64,
        statuses: Option<&[&str]>,
    ) -> Result<Vec<CalendarEvent>> {
        let mut params = vec![format!("from_ms={from_ms}"), format!("to_ms={to_ms}")];
        if let Some(st) = statuses
            && !st.is_empty()
        {
            params.push(format!("status={}", url_encode(&st.join(","))));
        }
        let path = format!("/v1/events?{}", params.join("&"));
        let mut val: Value = self.call_json(Method::GET, &path, None).await?;
        if let Some(rows) = val.get_mut("events").and_then(Value::as_array_mut) {
            for event in rows {
                cal_provenance(event);
            }
        }
        parse_calendar_list(val)
    }

    pub async fn get_event(&self, event_id: &str) -> Result<CalendarEvent> {
        self.cal_event(
            Method::GET,
            &format!("/v1/events/{}", url_encode(event_id)),
            None,
        )
        .await
    }

    pub async fn propose_event(&self, proposal: &ProposalCalendarRequest) -> Result<CalendarEvent> {
        let mut body = serde_json::to_value(proposal)?;
        let data = body.as_object_mut().expect("event request object");
        data.remove("source_inbox_id");
        if let Some(id) = proposal.source_inbox_id {
            data.insert("source_ref".into(), json!(format!("aumn-hub:{id}")));
        }
        cal_all_day(
            &mut body,
            proposal.all_day,
            proposal.start_at_ms,
            proposal.end_at_ms,
            &proposal.timezone,
        )?;
        self.cal_event(Method::POST, "/v1/events/proposals", Some(&body))
            .await
    }

    pub async fn create_direct_event(&self, req: &DirectCalendarRequest) -> Result<CalendarEvent> {
        let mut body = serde_json::to_value(req)?;
        let data = body.as_object_mut().expect("event request object");
        if let Some(reminders) = data.remove("reminders_minutes") {
            data.insert("reminders".into(), reminders);
        }
        cal_all_day(
            &mut body,
            req.all_day,
            req.start_at_ms,
            req.end_at_ms,
            &req.timezone,
        )?;
        self.cal_event(Method::POST, "/v1/events", Some(&body))
            .await
    }

    pub async fn patch_event(
        &self,
        event_id: &str,
        patch: &PatchCalendarRequest,
    ) -> Result<CalendarEvent> {
        let path = format!("/v1/events/{}", url_encode(event_id));
        let current = self.get_event(event_id).await?;
        let version = patch.version.unwrap_or(current.version);
        if self.idempotency_key.is_none() && current.version != version {
            let body = json!({"error":{"code":"conflict","current_version":current.version}});
            return Err(ServiceHttpError::new(
                "aumn-cal",
                reqwest::StatusCode::CONFLICT,
                &path,
                body.to_string().as_bytes(),
            )
            .into());
        }
        let mut body = serde_json::to_value(patch)?;
        let fields = body.as_object_mut().expect("event patch object");
        fields.remove("status");
        fields.remove("version");
        if patch.start_date.is_some() || patch.end_date.is_some() {
            fields.remove("start_at_ms");
            fields.remove("end_at_ms");
        } else if current.all_day && (patch.start_at_ms.is_some() || patch.end_at_ms.is_some()) {
            let mut dates = json!({});
            cal_all_day(
                &mut dates,
                true,
                patch.start_at_ms.unwrap_or(current.start_at_ms),
                patch.end_at_ms.unwrap_or(current.end_at_ms),
                &current.timezone,
            )?;
            fields.remove("start_at_ms");
            fields.remove("end_at_ms");
            fields.extend(dates.as_object().expect("date patch object").clone());
        }
        if patch.status.as_deref() == Some("confirmed") && current.status == "tentative" {
            let body = json!({"version": version, "patch": fields});
            return self
                .cal_event(Method::POST, &format!("{path}/confirm"), Some(&body))
                .await;
        }
        if patch.status.as_deref() == Some("cancelled")
            && (current.status != "cancelled" || self.idempotency_key.is_some())
        {
            let body = json!({"version": version});
            return self
                .cal_event(Method::POST, &format!("{path}/cancel"), Some(&body))
                .await;
        }
        ensure!(
            patch
                .status
                .as_deref()
                .is_none_or(|status| status == current.status),
            "the event status changed; use a versioned transition"
        );
        fields.insert("version".into(), json!(version));
        self.cal_event(Method::PATCH, &path, Some(&body)).await
    }

    pub async fn confirm_event(
        &self,
        event_id: &str,
        version: Option<i64>,
    ) -> Result<CalendarEvent> {
        self.transition_event(event_id, "confirm", version).await
    }

    pub async fn dismiss_event(
        &self,
        event_id: &str,
        version: Option<i64>,
    ) -> Result<CalendarEvent> {
        self.transition_event(event_id, "dismiss", version).await
    }

    pub async fn cancel_event(
        &self,
        event_id: &str,
        version: Option<i64>,
    ) -> Result<CalendarEvent> {
        self.transition_event(event_id, "cancel", version).await
    }

    pub async fn restore_event(&self, event_id: &str) -> Result<CalendarEvent> {
        self.transition_event(event_id, "restore", None).await
    }

    pub async fn transition_event(
        &self,
        event_id: &str,
        action: &str,
        version: Option<i64>,
    ) -> Result<CalendarEvent> {
        let version = match version {
            Some(version) => version,
            None => self.get_event(event_id).await?.version,
        };
        let path = format!("/v1/events/{}/{action}", url_encode(event_id));
        self.cal_event(Method::POST, &path, Some(&json!({"version": version})))
            .await
    }

    pub async fn list_todos(&self, status: Option<&str>, list_slug: Option<&str>) -> Result<Value> {
        let mut params = Vec::new();
        if let Some(status) = status {
            params.push(format!("status={}", url_encode(status)));
        }
        if let Some(list) = list_slug {
            params.push(format!("list_slug={}", url_encode(list)));
        }
        let path = if params.is_empty() {
            "/v1/todos".to_string()
        } else {
            format!("/v1/todos?{}", params.join("&"))
        };
        self.call_json(Method::GET, &path, None).await
    }

    pub async fn get_todo(&self, todo_id: &str) -> Result<CalTodo> {
        self.call(
            Method::GET,
            &format!("/v1/todos/{}", url_encode(todo_id)),
            None,
            None,
        )
        .await
    }

    pub async fn add_todo(&self, body: &Value) -> Result<CalTodo> {
        self.call_todo_with_calx1_fallback(Method::POST, "/v1/todos", body)
            .await
    }

    pub async fn propose_todo(&self, body: &Value) -> Result<CalTodo> {
        self.call_todo_with_calx1_fallback(Method::POST, "/v1/todos/proposals", body)
            .await
    }

    pub async fn transition_todo(
        &self,
        todo_id: &str,
        action: &str,
        version: Option<i64>,
    ) -> Result<CalTodo> {
        let version = match version {
            Some(v) => v,
            None => self.get_todo(todo_id).await?.version,
        };
        let path = format!("/v1/todos/{}/{action}", url_encode(todo_id));
        self.call(
            Method::POST,
            &path,
            Some(&json!({"version": version})),
            None,
        )
        .await
    }

    pub async fn patch_todo(
        &self,
        todo_id: &str,
        mut patch_fields: Value,
        version: Option<i64>,
    ) -> Result<CalTodo> {
        let version = match version {
            Some(v) => v,
            None => self.get_todo(todo_id).await?.version,
        };
        if let Some(obj) = patch_fields.as_object_mut() {
            obj.insert("version".into(), json!(version));
        }
        let path = format!("/v1/todos/{}", url_encode(todo_id));
        self.call_todo_with_calx1_fallback(Method::PATCH, &path, &patch_fields)
            .await
    }

    pub async fn daily_done_todo(
        &self,
        todo_id: &str,
        version: Option<i64>,
        done: bool,
        date: Option<&str>,
    ) -> Result<CalTodo> {
        let mut body = json!({ "done": done });
        if let Some(v) = version {
            body["version"] = json!(v);
        }
        if let Some(d) = date.map(str::trim).filter(|s| !s.is_empty()) {
            body["date"] = json!(d);
        }
        let path = format!("/v1/todos/{}/daily-done", url_encode(todo_id));
        self.call(Method::POST, &path, Some(&body), None).await
    }

    pub async fn daily_skip_todo(
        &self,
        todo_id: &str,
        version: Option<i64>,
        skip: bool,
        date: Option<&str>,
    ) -> Result<CalTodo> {
        let mut body = json!({ "skip": skip });
        if let Some(v) = version {
            body["version"] = json!(v);
        }
        if let Some(d) = date.map(str::trim).filter(|s| !s.is_empty()) {
            body["date"] = json!(d);
        }
        let path = format!("/v1/todos/{}/daily-skip", url_encode(todo_id));
        self.call(Method::POST, &path, Some(&body), None).await
    }

    pub async fn flow(&self, date: Option<&str>) -> Result<Value> {
        let path = match date.map(str::trim).filter(|s| !s.is_empty()) {
            Some(d) => format!("/v1/flow?date={}", url_encode(d)),
            None => "/v1/flow".to_string(),
        };
        self.call_json(Method::GET, &path, None).await
    }

    async fn call_todo_with_calx1_fallback(
        &self,
        method: Method,
        path: &str,
        body: &Value,
    ) -> Result<CalTodo> {
        match self.call(method.clone(), path, Some(body), None).await {
            Ok(todo) => Ok(todo),
            Err(err) if is_calx3_unknown_field_error(&err) => {
                let Some(fallback_body) = strip_calx3_todo_fields(body) else {
                    return Err(err);
                };
                tracing::debug!(
                    %path,
                    "aumn-cal rejected Calx 3.0 todo fields; retrying without 3.0 fields for Calx 1.x compatibility"
                );
                self.call(method, path, Some(&fallback_body), None).await
            }
            Err(err) => Err(err),
        }
    }

    pub async fn list_goals(
        &self,
        status: Option<&str>,
        horizon: Option<&str>,
        category: Option<&str>,
    ) -> Result<Value> {
        let mut params = Vec::new();
        if let Some(s) = status {
            params.push(format!("status={}", url_encode(s)));
        }
        if let Some(h) = horizon {
            params.push(format!("horizon={}", url_encode(h)));
        }
        if let Some(c) = category {
            params.push(format!("category={}", url_encode(c)));
        }
        let path = if params.is_empty() {
            "/v1/goals".to_string()
        } else {
            format!("/v1/goals?{}", params.join("&"))
        };
        self.call_json(Method::GET, &path, None).await
    }

    pub async fn get_goal(&self, goal_id: &str) -> Result<Value> {
        self.call_json(Method::GET, &format!("/v1/goals/{}", url_encode(goal_id)), None)
            .await
    }

    pub async fn add_goal(&self, body: &Value) -> Result<CalGoal> {
        self.call(Method::POST, "/v1/goals", Some(body), None).await
    }

    pub async fn patch_goal(
        &self,
        goal_id: &str,
        mut patch_fields: Value,
        version: Option<i64>,
    ) -> Result<CalGoal> {
        let version = match version {
            Some(v) => v,
            None => self
                .get_goal(goal_id)
                .await?
                .get("version")
                .and_then(Value::as_i64)
                .context("missing goal version")?,
        };
        if let Some(obj) = patch_fields.as_object_mut() {
            obj.insert("version".into(), json!(version));
        }
        let path = format!("/v1/goals/{}", url_encode(goal_id));
        self.call(Method::PATCH, &path, Some(&patch_fields), None)
            .await
    }

    pub async fn transition_goal(
        &self,
        goal_id: &str,
        action: &str,
        version: Option<i64>,
        reason: Option<&str>,
        milestone_id: Option<&str>,
    ) -> Result<CalGoal> {
        let version = match version {
            Some(v) => v,
            None => self
                .get_goal(goal_id)
                .await?
                .get("version")
                .and_then(Value::as_i64)
                .context("missing goal version")?,
        };
        let mut body = json!({"version": version});
        if let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) {
            body["reason"] = json!(r);
        }
        if let Some(mid) = milestone_id.map(str::trim).filter(|s| !s.is_empty()) {
            body["milestone_id"] = json!(mid);
        }
        let path = format!("/v1/goals/{}/{action}", url_encode(goal_id));
        self.call(Method::POST, &path, Some(&body), None).await
    }

    pub async fn sync_tracked_item(
        &self,
        item: &crate::store::TrackedItemRecord,
        updates: &[crate::store::TrackedItemUpdateRecord],
        goal_id: Option<&str>,
    ) -> Result<Value> {
        self.sync_tracked_item_with_status(item, updates, goal_id, None)
            .await
    }

    async fn sync_tracked_item_with_status(
        &self,
        item: &crate::store::TrackedItemRecord,
        updates: &[crate::store::TrackedItemUpdateRecord],
        goal_id: Option<&str>,
        status_override: Option<&str>,
    ) -> Result<Value> {
        let resolved_goal = goal_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| extract_goal_id_from_refs(&item.refs));
        let clean_refs: Vec<&str> = item
            .refs
            .iter()
            .map(String::as_str)
            .filter(|r| !r.trim().starts_with("goal:"))
            .collect();
        let item_json = json!({
            "item_id": item.item_id,
            "title": item.title,
            "background": item.background,
            "current_state": item.current_state,
            "status": status_override.unwrap_or(item.status.as_str()),
            "status_reason": item.status_reason,
            "goal_id": resolved_goal,
            "cal_event_id": item.cal_event_id,
            "cal_todo_id": item.cal_todo_id,
            "refs": clean_refs,
            "created_at_ms": item.created_at_ms,
            "updated_at_ms": item.updated_at_ms,
        });
        let upd_json: Vec<Value> = updates
            .iter()
            .map(|u| {
                json!({
                    "update_id": u.update_id,
                    "seq": u.seq,
                    "title": u.title,
                    "current_state": u.current_state,
                    "description": u.description,
                    "effective_at_ms": u.effective_at_ms,
                    "created_at_ms": u.created_at_ms,
                    "source_kind": u.source_kind,
                    "source_event_id": u.source_event_id,
                    "source_ref": u.source_ref,
                    "notified": u.notified,
                })
            })
            .collect();
        let payload = json!({
            "item": item_json,
            "updates": upd_json,
        });
        self.call_json(Method::POST, "/v1/tracking/sync", Some(&payload))
            .await
    }

    /// Best-effort outbound mirror of an `aumn-agent` tracked item & timeline into `aumn-cal`.
    /// Never fails or blocks local ledger operations when `aumn-cal` is offline or mocked.
    pub async fn mirror_tracked_item_best_effort(
        &self,
        store: &crate::store::Store,
        item_id: &str,
        goal_id: Option<&str>,
    ) {
        let Ok(Some((item, updates))) = store.get_tracked_item_with_timeline(item_id, 50) else {
            return;
        };
        let paused = store.is_tracked_item_cal_paused(item_id).unwrap_or(false);
        let status_override = (item.status == "active" && paused).then_some("paused");
        if let Err(err) = tokio::time::timeout(
            Duration::from_secs(3),
            self.sync_tracked_item_with_status(&item, &updates, goal_id, status_override),
        )
        .await
        {
            tracing::debug!(%item_id, %err, "aumn-cal tracking mirror timed out");
        }
    }

    /// One-way authoritative reconciliation from `aumn-agent` to `aumn-cal` read-only board.
    /// `aumn-agent` is the sole editing & orchestration entrypoint for Goal and Tracking;
    /// `aumn-cal` Web UI acts strictly as a read-only visual projection.
    pub async fn reconcile_tracked_items_to_cal_best_effort(&self, store: &crate::store::Store) {
        let Ok(items) = store.list_tracked_items(None, None, 200) else {
            return;
        };
        for item in items {
            let gid = extract_goal_id_from_refs(&item.refs).map(str::to_owned);
            self.mirror_tracked_item_best_effort(store, &item.item_id, gid.as_deref())
                .await;
        }
    }

    async fn cal_event(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<CalendarEvent> {
        let mut event = self.call_json(method, path, body).await?;
        cal_provenance(&mut event);
        parse_single_calendar_event(event)
    }
}

fn cal_provenance(event: &mut Value) {
    if let Some(id) = event["source_ref"]
        .as_str()
        .and_then(|r| r.strip_prefix("aumn-hub:"))
        .and_then(|id| id.parse::<i64>().ok())
    {
        event["source_inbox_id"] = json!(id);
    }
}

fn cal_all_day(
    event: &mut Value,
    all_day: bool,
    start: i64,
    end: i64,
    timezone: &str,
) -> Result<()> {
    if all_day {
        let tz = jiff::tz::TimeZone::get(timezone)?;
        let date = |ts| -> Result<String> {
            Ok(jiff::Timestamp::from_millisecond(ts)?
                .to_zoned(tz.clone())
                .date()
                .to_string())
        };
        event["start_date"] = json!(date(start)?);
        event["end_date"] = json!(date(end)?);
    }
    Ok(())
}

fn parse_calendar_list(val: Value) -> Result<Vec<CalendarEvent>> {
    if val.is_array() {
        return Ok(serde_json::from_value(val)?);
    }
    let env: EventsListEnvelope = serde_json::from_value(val)?;
    match (env.events, env.items) {
        (Some(events), _) if !events.is_empty() => Ok(events),
        (_, Some(items)) => Ok(items),
        (Some(events), None) => Ok(events),
        (None, None) => anyhow::bail!("aumn-cal event list omitted events/items"),
    }
}

fn parse_single_calendar_event(val: Value) -> Result<CalendarEvent> {
    if let Some(ev_val) = val.get("event").cloned()
        && !ev_val.is_null()
    {
        return serde_json::from_value(ev_val)
            .context("invalid nested CalendarEvent payload from aumn-cal");
    }
    serde_json::from_value(val).context("invalid CalendarEvent payload from aumn-cal")
}

pub(crate) fn extract_goal_id_from_refs(refs: &[String]) -> Option<&str> {
    refs.iter()
        .find_map(|r| r.trim().strip_prefix("goal:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_calx3_unknown_field_error(err: &anyhow::Error) -> bool {
    let Some(http_err) = err.downcast_ref::<ServiceHttpError>() else {
        return false;
    };
    if http_err.status != reqwest::StatusCode::BAD_REQUEST {
        return false;
    }
    let lower = http_err.body.to_ascii_lowercase();
    CALX3_TODO_FIELDS.iter().any(|field| {
        lower.contains(&format!("unknown field `{field}`"))
            || lower.contains(&format!("unknown field \"{field}\""))
            || lower.contains(&format!("unknown field '{field}'"))
            || lower.contains(&format!("unknown field {field}"))
    })
}

fn strip_calx3_todo_fields(body: &Value) -> Option<Value> {
    let obj = body.as_object()?;
    let mut stripped = obj.clone();
    let mut removed = false;
    for field in CALX3_TODO_FIELDS {
        if stripped.remove(*field).is_some() {
            removed = true;
        }
    }
    removed.then_some(Value::Object(stripped))
}
