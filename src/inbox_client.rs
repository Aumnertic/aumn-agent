use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use http_body_util::Full;
use hyper::Request;
use hyper_util::rt::TokioIo;
use reqwest::{Method, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::config::HubConfig;
use crate::service_probe::{self, ProbeResult, RequestMode};

const HUB_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, thiserror::Error)]
#[error("{service} {path} returned {status}: {body}")]
pub struct ServiceHttpError {
    pub service: &'static str,
    pub status: reqwest::StatusCode,
    pub path: String,
    pub body: String,
}

impl ServiceHttpError {
    pub fn new(
        service: &'static str,
        status: reqwest::StatusCode,
        path: &str,
        body: &[u8],
    ) -> Self {
        let lossy = String::from_utf8_lossy(body);
        Self {
            service,
            status,
            path: path.to_owned(),
            body: crate::reliability::utf8::truncate_grapheme_bytes(&lossy, 2048, "…"),
        }
    }
}

pub fn http_status(error: &anyhow::Error) -> Option<reqwest::StatusCode> {
    error.downcast_ref::<ServiceHttpError>().map(|err| err.status)
}

pub fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxEvent {
    pub id: i64,
    pub source: String,
    #[serde(default)]
    pub external_id: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default = "default_unknown")]
    pub chat_type: String,
    #[serde(default)]
    pub conversation_title: Option<String>,
    #[serde(default)]
    pub conversation_alias: Option<String>,
    #[serde(default)]
    pub display_title: Option<String>,
    #[serde(default)]
    pub sender_id: Option<String>,
    #[serde(default)]
    pub sender_name: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    pub body: String,
    #[serde(default)]
    pub occurred_at_ms: Option<i64>,
    pub received_at_ms: i64,
    #[serde(default)]
    pub policy: Option<String>,
    #[serde(default, alias = "meta")]
    pub meta_json: serde_json::Value,
}

fn default_unknown() -> String {
    "unknown".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationRecord {
    pub source: String,
    pub conversation_id: String,
    #[serde(default = "default_unknown")]
    pub chat_type: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default)]
    pub policy: String,
    #[serde(default)]
    pub last_event_id: Option<i64>,
    #[serde(default)]
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsumerCursor {
    pub consumer_id: String,
    pub last_event_id: i64,
    #[serde(default)]
    pub updated_at_ms: Option<i64>,
    #[serde(default)]
    pub latest_inbox_id: i64,
}

#[derive(Debug, Deserialize)]
struct InboxListEnvelope {
    #[serde(default)]
    events: Vec<InboxEvent>,
    #[serde(default)]
    items: Vec<InboxEvent>,
}

#[derive(Debug, Deserialize)]
struct ConversationListEnvelope {
    #[serde(default)]
    conversations: Vec<ConversationRecord>,
}

/// Thin pure-data client for `aumn-hub` (Unix Domain Socket first, loopback/HTTPS REST fallback).
#[derive(Clone)]
pub struct InboxClient {
    enabled: bool,
    uds_path: Option<PathBuf>,
    http_base_url: String,
    token: Option<String>,
    idempotency_key: Option<String>,
    http: reqwest::Client,
}

impl InboxClient {
    pub fn new(cfg: &HubConfig) -> Self {
        Self::with_http(cfg, Self::http_builder().build().unwrap_or_default())
    }

    fn http_builder() -> reqwest::ClientBuilder {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(HUB_REQUEST_TIMEOUT)
    }

    fn with_http(cfg: &HubConfig, http: reqwest::Client) -> Self {
        Self {
            enabled: cfg.enabled,
            uds_path: cfg.uds_path.clone(),
            http_base_url: cfg.http_base_url.trim_end_matches('/').to_string(),
            token: cfg.token.clone(),
            idempotency_key: None,
            http,
        }
    }

    pub fn validated(cfg: &HubConfig) -> Result<Self> {
        if cfg.enabled
            && let Ok(url) = Url::parse(&cfg.http_base_url)
        {
            ensure!(
                service_probe::allowed_http_endpoint(&url),
                "aumn-hub HTTP URL must use loopback or HTTPS"
            );
        }
        Ok(Self::with_http(cfg, Self::http_builder().build()?))
    }

    pub fn with_write_key(&self, key: &str) -> Self {
        Self {
            idempotency_key: Some(key.into()),
            ..self.clone()
        }
    }

    async fn request_json<T: DeserializeOwned>(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<T> {
        let raw = self
            .request_bytes(method, path_and_query, body, RequestMode::Normal)
            .await?;
        serde_json::from_slice::<T>(&raw)
            .with_context(|| format!("failed to decode JSON from aumn-hub {path_and_query}"))
    }

    async fn request_bytes(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<&serde_json::Value>,
        mode: RequestMode<'_>,
    ) -> Result<Bytes> {
        ensure!(self.enabled, "aumn-hub is disabled (hub.enabled = false)");
        let payload = match body {
            Some(v) => Bytes::from(serde_json::to_vec(v)?),
            None => Bytes::new(),
        };

        #[cfg(unix)]
        if let Some(sock_path) = mode.socket(self.uds_path.as_deref()) {
            return tokio::time::timeout(
                HUB_REQUEST_TIMEOUT,
                self.request_uds_bytes(sock_path, method, path_and_query, payload, mode),
            )
            .await
            .with_context(|| format!("aumn-hub UDS request timed out at {path_and_query}"))?;
        }

        let url = format!("{}{}", self.http_base_url, path_and_query);
        let mut req = self.http.request(method.clone(), &url);
        if method != Method::GET
            && let Some(key) = &self.idempotency_key
        {
            req = req.header("Idempotency-Key", key);
        }
        if let Some(tok) = &self.token {
            req = req.bearer_auth(tok);
        }
        if !payload.is_empty() {
            req = req
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(payload);
        }
        let resp = req
            .send()
            .await
            .map_err(|err| err.without_url())
            .with_context(|| format!("failed HTTP call to aumn-hub {path_and_query}"))?;
        let status = resp.status();
        let bytes = mode.http_body(resp, "aumn-hub", path_and_query).await?;
        if !status.is_success() {
            return Err(ServiceHttpError::new("aumn-hub", status, path_and_query, &bytes).into());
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
        mode: RequestMode<'_>,
    ) -> Result<Bytes> {
        let stream = tokio::net::UnixStream::connect(sock_path)
            .await
            .with_context(|| format!("failed to connect UDS {}", sock_path.display()))?;
        let io = TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await?;

        let hyper_method = hyper::Method::from_bytes(method.as_str().as_bytes())?;
        let mut builder = Request::builder()
            .method(hyper_method)
            .uri(path_and_query)
            .header("Host", "localhost");
        if let Some(tok) = &self.token {
            builder = builder.header("Authorization", service_probe::bearer_header(tok)?);
        }
        if method != Method::GET
            && let Some(key) = &self.idempotency_key
        {
            builder = builder.header("Idempotency-Key", key);
        }
        if !payload.is_empty() {
            builder = builder.header("Content-Type", "application/json");
        }
        let req = builder.body(Full::new(payload))?;
        let read_response = async {
            let resp = sender.send_request(req).await?;
            let status = resp.status();
            let body = mode.uds_body(resp, "aumn-hub", path_and_query).await?;
            if !status.is_success() {
                return Err(
                    ServiceHttpError::new("aumn-hub", status, path_and_query, &body).into(),
                );
            }
            Ok(body)
        };
        tokio::pin!(read_response);
        tokio::select! {
            biased;
            response = &mut read_response => response,
            closed = conn => { closed?; read_response.await }
        }
    }

    pub async fn healthz(&self) -> Result<bool> {
        let _ = self
            .request_bytes(Method::GET, "/healthz", None, RequestMode::Normal)
            .await?;
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn search_inbox(
        &self,
        query: Option<&str>,
        source: Option<&str>,
        conversation_id: Option<&str>,
        after_id: Option<i64>,
        to_id: Option<i64>,
        exclude_policy: Option<&str>,
        limit: usize,
    ) -> Result<Vec<InboxEvent>> {
        let mut params = vec![format!("limit={limit}")];
        if let Some(q) = query.filter(|s| !s.trim().is_empty()) {
            params.push(format!("q={}", url_encode(q)));
        }
        if let Some(src) = source.filter(|s| !s.trim().is_empty()) {
            params.push(format!("source={}", url_encode(src)));
        }
        if let Some(cid) = conversation_id.filter(|s| !s.trim().is_empty()) {
            params.push(format!("conversation_id={}", url_encode(cid)));
        }
        if let Some(aid) = after_id {
            params.push(format!("after_id={aid}"));
        }
        if let Some(tid) = to_id {
            params.push(format!("to_id={tid}"));
        }
        if let Some(ep) = exclude_policy.filter(|s| !s.trim().is_empty()) {
            params.push(format!("exclude_policy={}", url_encode(ep)));
        }
        let path = format!("/v1/inbox?{}", params.join("&"));
        let val: serde_json::Value = self.request_json(Method::GET, &path, None).await?;
        parse_inbox_list(val)
    }

    pub async fn get_inbox_event(&self, id: i64, include_raw: bool) -> Result<InboxEvent> {
        let path = if include_raw {
            format!("/v1/inbox/{id}?include_raw=1")
        } else {
            format!("/v1/inbox/{id}")
        };
        self.request_json(Method::GET, &path, None).await
    }

    pub async fn inbox_context(
        &self,
        source: &str,
        conversation_id: &str,
        around_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<InboxEvent>> {
        let anchor = match around_id {
            Some(id) => id,
            None => {
                let latest = self
                    .search_inbox(None, Some(source), Some(conversation_id), None, None, None, 1)
                    .await?;
                match latest.into_iter().map(|ev| ev.id).max() {
                    Some(id) => id,
                    None => return Ok(Vec::new()),
                }
            }
        };
        let params = [
            format!("source={}", url_encode(source)),
            format!("conversation_id={}", url_encode(conversation_id)),
            format!("around_id={anchor}"),
            format!("limit={limit}"),
        ];
        let path = format!("/v1/inbox/context?{}", params.join("&"));
        let val: serde_json::Value = self.request_json(Method::GET, &path, None).await?;
        parse_inbox_list(val)
    }

    pub async fn list_conversations(
        &self,
        source: Option<&str>,
        policy: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ConversationRecord>> {
        let mut params = vec![format!("limit={}", limit.clamp(1, 200))];
        if let Some(src) = source.filter(|s| !s.trim().is_empty()) {
            params.push(format!("source={}", url_encode(src)));
        }
        if let Some(pol) = policy.filter(|s| !s.trim().is_empty()) {
            params.push(format!("policy={}", url_encode(pol)));
        }
        let path = format!("/v1/conversations?{}", params.join("&"));
        let env: ConversationListEnvelope = self.request_json(Method::GET, &path, None).await?;
        Ok(env.conversations)
    }

    pub async fn patch_conversation_policy(
        &self,
        source: &str,
        conversation_id: &str,
        policy: Option<&str>,
        alias: Option<&str>,
    ) -> Result<serde_json::Value> {
        let mut body = serde_json::Map::new();
        if let Some(p) = policy {
            body.insert("policy".into(), serde_json::Value::String(p.to_string()));
        }
        if let Some(a) = alias {
            body.insert("alias".into(), serde_json::Value::String(a.to_string()));
        }
        let path = format!(
            "/v1/conversations/{}/{}",
            url_encode(source),
            url_encode(conversation_id)
        );
        self.request_json(Method::PATCH, &path, Some(&serde_json::Value::Object(body)))
            .await
    }

    pub async fn get_cursor(&self, consumer_id: &str) -> Result<ConsumerCursor> {
        self.request_cursor(consumer_id, RequestMode::Normal).await
    }

    pub(crate) async fn probe_cursor(&self, consumer_id: &str) -> ProbeResult {
        service_probe::run(
            self.uds_path.as_deref(),
            &self.http_base_url,
            async |mode| {
                self.request_cursor(consumer_id, mode).await?;
                Ok(())
            },
        )
        .await
    }

    async fn request_cursor(
        &self,
        consumer_id: &str,
        mode: RequestMode<'_>,
    ) -> Result<ConsumerCursor> {
        let path = format!("/v1/consumers/{}", url_encode(consumer_id));
        let raw = self.request_bytes(Method::GET, &path, None, mode).await?;
        serde_json::from_slice(&raw)
            .with_context(|| format!("failed to decode JSON from aumn-hub {path}"))
    }

    pub async fn ack_cursor(&self, consumer_id: &str, last_event_id: i64) -> Result<()> {
        let path = format!("/v1/consumers/{}/ack", url_encode(consumer_id));
        let body = serde_json::json!({ "id": last_event_id });
        let _: serde_json::Value = self.request_json(Method::POST, &path, Some(&body)).await?;
        Ok(())
    }

    pub async fn rewind_cursor(&self, consumer_id: &str, last_event_id: i64) -> Result<()> {
        let path = format!("/v1/consumers/{}/cursor", url_encode(consumer_id));
        let body = serde_json::json!({
            "id": last_event_id,
            "rewind": true
        });
        let _: serde_json::Value = self.request_json(Method::PUT, &path, Some(&body)).await?;
        Ok(())
    }
}

fn parse_inbox_list(val: serde_json::Value) -> Result<Vec<InboxEvent>> {
    if val.is_array() {
        return Ok(serde_json::from_value(val)?);
    }
    let env: InboxListEnvelope = serde_json::from_value(val)?;
    Ok(if !env.events.is_empty() {
        env.events
    } else {
        env.items
    })
}
