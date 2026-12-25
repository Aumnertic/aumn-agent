//! Resilient Dual-Service Transport Client (`TrilogyDualClient`) uniting `aumn-hub` & `aumn-cal`
//! over Unix Domain Sockets (`hyper` HTTP/1.1) and Loopback/HTTPS (`reqwest`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::rt::TokioIo;
use reqwest::{Method, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::circuit_breaker::{
    CallOutcomeKind, CircuitAdmission, FederationCircuitMatrix, LaneHealthSnapshot, TransportLane,
};
use super::cursor_store::{FederationCursorStore, PersistedStreamCursor, STREAM_HUB_INBOX};
use super::outbox_queue::{
    FederationOutboxStore, NewOutboxMutation, OutboxEntryStatus, OutboxQueueSummary,
};
use super::protocol::{
    CalBridgeCommand, CalCommandBatchRequest, CalCommandBatchResponse, CalFreeSlotsResponse,
    CalSyncDelta, CalWorkdaysResponse, HEADER_IDEMPOTENCY_KEY, HEADER_SIGNATURE_256,
    HEADER_TIMESTAMP_MS, HubConsumerBacklog, HubEventPage, NegotiatedPeerProfile, SchemaNegotiator,
    compute_trilogy_hmac_signature,
};
use super::sse_codec::{SseFrameDecoder, SseReconnectController, SseStreamItem};
use super::trace::{
    CausalLineageLedger, CausalTraceContext, HEADER_HLC, HlcTimestamp, HybridLogicalClock,
    ProvenanceLink, TrilogyEntityUri, TrilogyServiceId,
};
use crate::cal_client::{
    CalGoal, CalReminder, CalTodo, CalendarEvent, DirectCalendarRequest, PatchCalendarRequest,
    ProposalCalendarRequest,
};
use crate::config::{CalConfig, HubConfig};
use crate::inbox_client::{
    ConsumerCursor, ConversationRecord, InboxEvent, ServiceHttpError, http_status, url_encode,
};
use crate::store::now_ms;

/// Connection & security parameters for one Trilogy peer (`aumn-hub` or `aumn-cal`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerEndpointConfig {
    pub enabled: bool,
    pub uds_path: Option<PathBuf>,
    pub http_base_url: String,
    pub bearer_token: Option<String>,
    pub hmac_signing_secret: Option<String>,
    pub request_timeout_ms: u64,
}

impl PeerEndpointConfig {
    pub fn from_hub_config(cfg: &HubConfig) -> Self {
        Self {
            enabled: cfg.enabled,
            uds_path: cfg.uds_path.clone(),
            http_base_url: cfg.http_base_url.trim_end_matches('/').to_owned(),
            bearer_token: cfg.token.clone().filter(|s| !s.trim().is_empty()),
            hmac_signing_secret: None,
            request_timeout_ms: 15_000,
        }
    }

    pub fn from_cal_config(cfg: &CalConfig) -> Self {
        Self {
            enabled: cfg.enabled,
            uds_path: cfg.uds_path.clone(),
            http_base_url: cfg.http_base_url.trim_end_matches('/').to_owned(),
            bearer_token: cfg.token.clone().filter(|s| !s.trim().is_empty()),
            hmac_signing_secret: None,
            request_timeout_ms: 15_000,
        }
    }

    pub fn validate(&self, service: TrilogyServiceId) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if !self.http_base_url.trim().is_empty() {
            let parsed = Url::parse(&format!("{}/", self.http_base_url.trim_end_matches('/')))
                .with_context(|| format!("invalid {service} http_base_url"))?;
            let is_https = parsed.scheme() == "https";
            let is_loopback = parsed.scheme() == "http"
                && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]" | "::1"));
            ensure!(is_https || is_loopback, "{service} HTTP base URL must use loopback or HTTPS");
            ensure!(
                parsed.username().is_empty()
                    && parsed.password().is_none()
                    && parsed.query().is_none()
                    && parsed.fragment().is_none(),
                "{service} HTTP base URL must not embed credentials, query, or fragment"
            );
        } else {
            ensure!(self.uds_path.is_some(), "{service} requires uds_path or http_base_url");
        }
        Ok(())
    }

    pub fn has_http(&self) -> bool {
        !self.http_base_url.trim().is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrilogyTransportConfig {
    pub hub: PeerEndpointConfig,
    pub cal: PeerEndpointConfig,
    pub hub_consumer_id: String,
    pub queue_writes_when_offline: bool,
    pub self_echo_ttl_ms: i64,
}

impl Default for TrilogyTransportConfig {
    fn default() -> Self {
        Self {
            hub: PeerEndpointConfig {
                enabled: true,
                uds_path: None,
                http_base_url: "http://127.0.0.1:8788".to_owned(),
                bearer_token: None,
                hmac_signing_secret: None,
                request_timeout_ms: 15_000,
            },
            cal: PeerEndpointConfig {
                enabled: true,
                uds_path: None,
                http_base_url: "http://127.0.0.1:8789".to_owned(),
                bearer_token: None,
                hmac_signing_secret: None,
                request_timeout_ms: 15_000,
            },
            hub_consumer_id: "aumn-agent-trilogy".to_owned(),
            queue_writes_when_offline: true,
            self_echo_ttl_ms: 30_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "delivery", rename_all = "snake_case")]
pub enum ResilientWriteOutcome<T> {
    Live {
        value: T,
        lane: TransportLane,
        trace_id: String,
    },
    QueuedOffline {
        outbox_id: String,
        idempotency_key: String,
        deduplicated: bool,
        reason: String,
    },
}

impl<T> ResilientWriteOutcome<T> {
    pub const fn is_live(&self) -> bool {
        matches!(self, Self::Live { .. })
    }

    pub fn into_live(self) -> Option<T> {
        match self {
            Self::Live { value, .. } => Some(value),
            Self::QueuedOffline { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxDrainReport {
    pub claimed: usize,
    pub delivered: usize,
    pub retried_later: usize,
    pub dead_lettered: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransportHealthOverview {
    pub circuits: Vec<LaneHealthSnapshot>,
    pub cursors: Vec<PersistedStreamCursor>,
    pub outbox: OutboxQueueSummary,
    pub cal_profile: Option<NegotiatedPeerProfile>,
    pub hub_profile: Option<NegotiatedPeerProfile>,
    pub lineage_links_cached: usize,
    pub hlc_current: String,
}

struct RawPeerResponse {
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: Bytes,
    lane: TransportLane,
}

/// Resilient dual-service federation client shared across all Trilogy engines.
#[derive(Clone)]
pub struct TrilogyDualClient {
    cfg: Arc<TrilogyTransportConfig>,
    http: reqwest::Client,
    stream_http: reqwest::Client,
    hlc: Arc<HybridLogicalClock>,
    lineage: Arc<CausalLineageLedger>,
    negotiator: Arc<SchemaNegotiator>,
    circuits: Arc<FederationCircuitMatrix>,
    cursors: FederationCursorStore,
    outbox: FederationOutboxStore,
}

impl TrilogyDualClient {
    pub fn new(
        cfg: TrilogyTransportConfig,
        cursors: FederationCursorStore,
        outbox: FederationOutboxStore,
        circuits: Arc<FederationCircuitMatrix>,
        lineage: Arc<CausalLineageLedger>,
    ) -> Result<Self> {
        cfg.hub.validate(TrilogyServiceId::AumnHub)?;
        cfg.cal.validate(TrilogyServiceId::AumnCal)?;
        let max_to = cfg.hub.request_timeout_ms.max(cfg.cal.request_timeout_ms).clamp(1_000, 120_000);
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_millis(max_to))
            .build()?;
        let stream_http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            cfg: Arc::new(cfg),
            http,
            stream_http,
            hlc: Arc::new(HybridLogicalClock::new(TrilogyServiceId::AumnAgent, now_ms())),
            lineage,
            negotiator: Arc::new(SchemaNegotiator::default()),
            circuits,
            cursors,
            outbox,
        })
    }

    pub fn config(&self) -> &TrilogyTransportConfig { &self.cfg }
    pub fn hlc(&self) -> &HybridLogicalClock { &self.hlc }
    pub fn lineage(&self) -> &Arc<CausalLineageLedger> { &self.lineage }
    pub fn negotiator(&self) -> &SchemaNegotiator { &self.negotiator }
    pub fn circuits(&self) -> &FederationCircuitMatrix { &self.circuits }
    pub fn cursors(&self) -> &FederationCursorStore { &self.cursors }
    pub fn outbox(&self) -> &FederationOutboxStore { &self.outbox }

    pub fn new_trace(&self, operation: &str, entity: Option<TrilogyEntityUri>) -> CausalTraceContext {
        CausalTraceContext::new_root(TrilogyServiceId::AumnAgent, operation, self.hlc.tick(now_ms()), entity)
    }

    pub fn child_trace(&self, parent: &CausalTraceContext, operation: &str) -> Result<CausalTraceContext> {
        parent.child_span(TrilogyServiceId::AumnAgent, operation, self.hlc.tick(now_ms()))
    }

    fn peer_config(&self, peer: TrilogyServiceId) -> Result<&PeerEndpointConfig> {
        match peer {
            TrilogyServiceId::AumnHub => Ok(&self.cfg.hub),
            TrilogyServiceId::AumnCal => Ok(&self.cfg.cal),
            TrilogyServiceId::AumnAgent => bail!("TrilogyDualClient targets Hub or Cal peers only"),
        }
    }

    async fn execute_raw(
        &self,
        peer: TrilogyServiceId,
        method: Method,
        path_and_query: &str,
        body: Option<&Value>,
        idempotency_key: Option<&str>,
        trace: &CausalTraceContext,
    ) -> Result<RawPeerResponse> {
        let endpoint = self.peer_config(peer)?;
        ensure!(endpoint.enabled, "{peer} integration is disabled");
        let payload_bytes = match body {
            Some(v) => Bytes::from(serde_json::to_vec(v)?),
            None => Bytes::new(),
        };
        let call_now = now_ms();
        let (primary_lane, is_probe) = self
            .circuits
            .select_best_rpc_lane(peer, endpoint.uds_path.as_deref(), endpoint.has_http(), call_now)
            .map_err(|retry_at| anyhow::anyhow!("{peer} circuit open across all lanes (retry_at_ms={retry_at})"))?;

        let headers = self.build_outbound_headers(endpoint, &method, &payload_bytes, idempotency_key, trace, call_now);
        match self
            .send_on_lane(peer, endpoint, primary_lane, is_probe, method.clone(), path_and_query, payload_bytes.clone(), &headers)
            .await
        {
            Ok(resp) => Ok(resp),
            Err(uds_err) if primary_lane == TransportLane::UnixSocket && endpoint.has_http() => {
                if let CircuitAdmission::Admitted { is_half_open_probe, .. } =
                    self.circuits.check_admission(peer, TransportLane::HttpLoopbackOrTls, now_ms())
                {
                    return self
                        .send_on_lane(
                            peer,
                            endpoint,
                            TransportLane::HttpLoopbackOrTls,
                            is_half_open_probe,
                            method,
                            path_and_query,
                            payload_bytes,
                            &headers,
                        )
                        .await;
                }
                Err(uds_err)
            }
            Err(err) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_on_lane(
        &self,
        peer: TrilogyServiceId,
        endpoint: &PeerEndpointConfig,
        lane: TransportLane,
        is_probe: bool,
        method: Method,
        path_and_query: &str,
        payload: Bytes,
        headers: &[(String, String)],
    ) -> Result<RawPeerResponse> {
        let started = Instant::now();
        let timeout_dur = Duration::from_millis(endpoint.request_timeout_ms.clamp(1_000, 120_000));
        let raw_result = match lane {
            TransportLane::UnixSocket => {
                let sock = endpoint.uds_path.as_deref().context("UnixSocket selected without uds_path")?;
                tokio::time::timeout(
                    timeout_dur,
                    self.request_uds(sock, endpoint.bearer_token.as_deref(), method, path_and_query, payload, headers),
                )
                .await
                .with_context(|| format!("{peer} UDS timed out at {path_and_query}"))
                .and_then(|r| r)
            }
            TransportLane::HttpLoopbackOrTls | TransportLane::SseStream => {
                self.request_http(endpoint, method, path_and_query, payload, headers).await
            }
        };

        let elapsed_ms = started.elapsed().as_millis() as u64;
        let finish_now = now_ms();
        match raw_result {
            Ok(resp) => {
                let outcome = CallOutcomeKind::from_http_status(
                    resp.status.as_u16(),
                    elapsed_ms,
                    parse_retry_after_ms(&resp.headers),
                );
                self.circuits.record_outcome(peer, lane, outcome, is_probe, finish_now);
                for (k, v) in &resp.headers {
                    if k.eq_ignore_ascii_case(HEADER_HLC) && let Ok(r_hlc) = HlcTimestamp::decode(v) {
                        let _ = self.hlc.witness(r_hlc, finish_now);
                    }
                }
                if !resp.status.is_success() {
                    return Err(ServiceHttpError::new(peer.as_str(), resp.status, path_and_query, &resp.body).into());
                }
                Ok(resp)
            }
            Err(err) => {
                self.circuits.record_outcome(
                    peer,
                    lane,
                    CallOutcomeKind::TransientFailure { reason: format!("{err:#}") },
                    is_probe,
                    finish_now,
                );
                Err(err)
            }
        }
    }

    async fn request_http(
        &self,
        endpoint: &PeerEndpointConfig,
        method: Method,
        path_and_query: &str,
        payload: Bytes,
        headers: &[(String, String)],
    ) -> Result<RawPeerResponse> {
        let mut req = self.http.request(method, format!("{}{}", endpoint.http_base_url, path_and_query));
        if let Some(tok) = &endpoint.bearer_token {
            req = req.bearer_auth(tok);
        }
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if !payload.is_empty() {
            req = req.header(reqwest::header::CONTENT_TYPE, "application/json").body(payload);
        }
        let resp = req.send().await.map_err(reqwest::Error::without_url)?;
        let status = resp.status();
        let resp_headers = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| v.to_str().ok().map(|s| (k.as_str().to_owned(), s.to_owned())))
            .collect();
        let body = resp.bytes().await.map_err(reqwest::Error::without_url)?;
        Ok(RawPeerResponse { status, headers: resp_headers, body, lane: TransportLane::HttpLoopbackOrTls })
    }

    async fn request_uds(
        &self,
        sock_path: &Path,
        bearer_token: Option<&str>,
        method: Method,
        path_and_query: &str,
        payload: Bytes,
        headers: &[(String, String)],
    ) -> Result<RawPeerResponse> {
        let stream = tokio::net::UnixStream::connect(sock_path)
            .await
            .with_context(|| format!("connect UDS {}", sock_path.display()))?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        let mut builder = Request::builder()
            .method(hyper::Method::from_bytes(method.as_str().as_bytes())?)
            .uri(path_and_query)
            .header(hyper::header::HOST, "localhost");
        if let Some(tok) = bearer_token {
            let mut auth_val = hyper::header::HeaderValue::from_str(&format!("Bearer {tok}"))?;
            auth_val.set_sensitive(true);
            builder = builder.header(hyper::header::AUTHORIZATION, auth_val);
        }
        for (k, v) in headers {
            builder = builder.header(k.as_str(), v.as_str());
        }
        if !payload.is_empty() {
            builder = builder.header(hyper::header::CONTENT_TYPE, "application/json");
        }
        let req = builder.body(Full::new(payload))?;
        let read_fut = async {
            let resp = sender.send_request(req).await?;
            let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let resp_headers = resp
                .headers()
                .iter()
                .filter_map(|(k, v)| v.to_str().ok().map(|s| (k.as_str().to_owned(), s.to_owned())))
                .collect();
            let body = resp.into_body().collect().await?.to_bytes();
            Ok::<RawPeerResponse, anyhow::Error>(RawPeerResponse {
                status,
                headers: resp_headers,
                body,
                lane: TransportLane::UnixSocket,
            })
        };
        tokio::pin!(read_fut);
        tokio::select! {
            biased;
            res = &mut read_fut => res,
            closed = conn => { closed?; read_fut.await }
        }
    }

    fn build_outbound_headers(
        &self,
        endpoint: &PeerEndpointConfig,
        method: &Method,
        payload: &[u8],
        idempotency_key: Option<&str>,
        trace: &CausalTraceContext,
        timestamp_ms: i64,
    ) -> Vec<(String, String)> {
        let mut out = trace.to_wire_headers();
        out.extend(self.negotiator.local_headers());
        if *method != Method::GET && let Some(key) = idempotency_key.filter(|k| !k.trim().is_empty()) {
            out.push((HEADER_IDEMPOTENCY_KEY.to_owned(), key.to_owned()));
        }
        if let Some(secret) = endpoint.hmac_signing_secret.as_deref().filter(|s| !s.is_empty()) {
            out.push((HEADER_TIMESTAMP_MS.to_owned(), timestamp_ms.to_string()));
            out.push((HEADER_SIGNATURE_256.to_owned(), compute_trilogy_hmac_signature(secret, timestamp_ms, payload)));
        }
        out
    }

    pub async fn call_json_typed<T: DeserializeOwned>(
        &self,
        peer: TrilogyServiceId,
        method: Method,
        path_and_query: &str,
        body: Option<&Value>,
        idempotency_key: Option<&str>,
        trace: &CausalTraceContext,
    ) -> Result<(T, TransportLane)> {
        let child = self.child_trace(trace, &format!("{}_{}", method.as_str(), peer.short_tag()))?;
        let raw = self.execute_raw(peer, method, path_and_query, body, idempotency_key, &child).await?;
        let decoded: T = serde_json::from_slice(&raw.body)
            .with_context(|| format!("decode JSON from {peer} {path_and_query}"))?;
        Ok((decoded, raw.lane))
    }

    async fn get_from<T: DeserializeOwned>(
        &self,
        peer: TrilogyServiceId,
        path: &str,
        trace: &CausalTraceContext,
    ) -> Result<T> {
        Ok(self.call_json_typed(peer, Method::GET, path, None, None, trace).await?.0)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn mutate_or_outbox<T, F>(
        &self,
        peer: TrilogyServiceId,
        method: Method,
        path_and_query: &str,
        operation_kind: &str,
        body: Option<Value>,
        explicit_idempotency_key: Option<String>,
        depends_on_id: Option<String>,
        priority: i32,
        trace: &CausalTraceContext,
        decode_fn: F,
    ) -> Result<ResilientWriteOutcome<T>>
    where
        F: FnOnce(Value) -> Result<T>,
    {
        let outbox_spec = NewOutboxMutation {
            idempotency_key: explicit_idempotency_key,
            target_service: peer,
            http_method: method.as_str().to_owned(),
            endpoint_path: path_and_query.to_owned(),
            operation_kind: operation_kind.to_owned(),
            payload: body.clone(),
            trace: trace.clone(),
            depends_on_id: depends_on_id.clone(),
            priority,
            max_attempts: 8,
        };
        let idem_key = outbox_spec.effective_idempotency_key();

        if let Some(dep_id) = depends_on_id.as_deref()
            && let Some(dep) = self.outbox.get_entry(dep_id)?
            && dep.status != OutboxEntryStatus::Delivered
        {
            let receipt = self.outbox.enqueue(&outbox_spec, now_ms())?;
            return Ok(ResilientWriteOutcome::QueuedOffline {
                outbox_id: receipt.record.outbox_id,
                idempotency_key: idem_key,
                deduplicated: receipt.deduplicated,
                reason: format!("waiting on causal parent `{dep_id}`"),
            });
        }

        let child = self.child_trace(trace, operation_kind)?;
        match self.execute_raw(peer, method, path_and_query, body.as_ref(), Some(&idem_key), &child).await {
            Ok(raw) => {
                let val = if raw.body.is_empty() {
                    json!({"ok": true})
                } else {
                    serde_json::from_slice(&raw.body)?
                };
                Ok(ResilientWriteOutcome::Live {
                    value: decode_fn(val)?,
                    lane: raw.lane,
                    trace_id: child.trace_id,
                })
            }
            Err(err) => {
                let domain_err = http_status(&err).is_some_and(|st| {
                    let c = st.as_u16();
                    (400..500).contains(&c) && c != 408 && c != 429
                });
                if domain_err || !self.cfg.queue_writes_when_offline {
                    return Err(err);
                }
                let receipt = self.outbox.enqueue(&outbox_spec, now_ms())?;
                Ok(ResilientWriteOutcome::QueuedOffline {
                    outbox_id: receipt.record.outbox_id,
                    idempotency_key: idem_key,
                    deduplicated: receipt.deduplicated,
                    reason: format!("{err:#}"),
                })
            }
        }
    }

    pub async fn negotiate_peer(
        &self,
        peer: TrilogyServiceId,
        trace: &CausalTraceContext,
    ) -> Result<NegotiatedPeerProfile> {
        let raw = self.execute_raw(peer, Method::GET, "/healthz", None, None, trace).await?;
        let health_json: Value = serde_json::from_slice(&raw.body).unwrap_or_else(|_| json!({"ok": true}));
        let hdrs: Vec<(&str, &str)> = raw.headers.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        self.negotiator.negotiate_from_healthz(peer, &health_json, &hdrs, now_ms())
    }

    pub async fn flush_outbox_once(&self, worker_id: &str, batch_limit: usize) -> Result<OutboxDrainReport> {
        let claimed = self.outbox.claim_due_batch(None, worker_id, 30_000, batch_limit, now_ms())?;
        let mut report = OutboxDrainReport { claimed: claimed.len(), ..Default::default() };
        for item in claimed {
            if !self.circuits.is_peer_healthy(item.target_service, now_ms()) {
                let _ = self.outbox.mark_attempt_failed(&item.outbox_id, None, "peer circuit open", false, now_ms());
                report.retried_later += 1;
                continue;
            }
            let method = Method::from_bytes(item.http_method.as_bytes()).unwrap_or(Method::POST);
            match self
                .execute_raw(
                    item.target_service,
                    method,
                    &item.endpoint_path,
                    item.payload.as_ref(),
                    Some(&item.idempotency_key),
                    &item.trace,
                )
                .await
            {
                Ok(raw) => {
                    let resp_val: Option<Value> = (!raw.body.is_empty()).then(|| serde_json::from_slice(&raw.body).ok()).flatten();
                    self.outbox.mark_delivered(&item.outbox_id, raw.status.as_u16(), resp_val.as_ref(), now_ms())?;
                    report.delivered += 1;
                }
                Err(err) => {
                    let code = http_status(&err).map(|s| s.as_u16());
                    let perm = code.is_some_and(|c| matches!(c, 400 | 404 | 410 | 413 | 422));
                    let st = self.outbox.mark_attempt_failed(&item.outbox_id, code, &format!("{err:#}"), perm, now_ms())?;
                    if st == OutboxEntryStatus::DeadLetter {
                        report.dead_lettered += 1;
                    } else {
                        report.retried_later += 1;
                    }
                }
            }
        }
        Ok(report)
    }

    // ---- Typed `aumn-cal` Methods ----

    pub async fn fetch_cal_sync_delta(&self, updated_since_ms: i64, trace: &CausalTraceContext) -> Result<CalSyncDelta> {
        let mut delta: CalSyncDelta = self
            .get_from(TrilogyServiceId::AumnCal, &format!("/v1/sync?updated_since_ms={}", updated_since_ms.max(0)), trace)
            .await?;
        for ev in &mut delta.events {
            hydrate_event_hub_provenance(ev);
        }
        Ok(delta)
    }

    pub async fn fetch_cal_free_slots(&self, from_ms: i64, to_ms: i64, min_mins: u32, trace: &CausalTraceContext) -> Result<CalFreeSlotsResponse> {
        self.get_from(
            TrilogyServiceId::AumnCal,
            &format!("/v1/free-slots?from_ms={from_ms}&to_ms={to_ms}&min_mins={}", min_mins.clamp(1, 1_440)),
            trace,
        )
        .await
    }

    pub async fn fetch_cal_workdays(&self, from_date: &str, to_date: &str, trace: &CausalTraceContext) -> Result<CalWorkdaysResponse> {
        self.get_from(
            TrilogyServiceId::AumnCal,
            &format!("/v1/workdays?from={}&to={}", url_encode(from_date), url_encode(to_date)),
            trace,
        )
        .await
    }

    pub async fn fetch_cal_due_reminders(&self, within_mins: u32, trace: &CausalTraceContext) -> Result<Vec<CalReminder>> {
        #[derive(Deserialize)]
        struct Env { #[serde(default)] reminders: Vec<CalReminder> }
        let env: Env = self
            .get_from(TrilogyServiceId::AumnCal, &format!("/v1/reminders/due?within_mins={}", within_mins.clamp(1, 1_440)), trace)
            .await?;
        Ok(env.reminders)
    }

    pub async fn list_cal_events(&self, from_ms: i64, to_ms: i64, statuses: Option<&[&str]>, trace: &CausalTraceContext) -> Result<Vec<CalendarEvent>> {
        let mut path = format!("/v1/events?from_ms={from_ms}&to_ms={to_ms}");
        if let Some(st) = statuses.filter(|s| !s.is_empty()) {
            path.push_str(&format!("&status={}", url_encode(&st.join(","))));
        }
        let val: Value = self.get_from(TrilogyServiceId::AumnCal, &path, trace).await?;
        let mut events = extract_cal_events_array(val)?;
        for ev in &mut events {
            hydrate_event_hub_provenance(ev);
        }
        Ok(events)
    }

    pub async fn get_cal_event(&self, event_id: &str, trace: &CausalTraceContext) -> Result<CalendarEvent> {
        let val: Value = self.get_from(TrilogyServiceId::AumnCal, &format!("/v1/events/{}", url_encode(event_id)), trace).await?;
        parse_cal_event_envelope(val)
    }

    pub async fn list_cal_todos(&self, status: Option<&str>, list_slug: Option<&str>, trace: &CausalTraceContext) -> Result<Vec<CalTodo>> {
        let mut params = Vec::new();
        if let Some(s) = status.filter(|s| !s.is_empty()) { params.push(format!("status={}", url_encode(s))); }
        if let Some(l) = list_slug.filter(|s| !s.is_empty()) { params.push(format!("list_slug={}", url_encode(l))); }
        let path = if params.is_empty() { "/v1/todos".to_owned() } else { format!("/v1/todos?{}", params.join("&")) };
        extract_cal_todos_array(self.get_from(TrilogyServiceId::AumnCal, &path, trace).await?)
    }

    pub async fn list_cal_goals(&self, status: Option<&str>, trace: &CausalTraceContext) -> Result<Vec<CalGoal>> {
        let path = match status.filter(|s| !s.is_empty()) {
            Some(s) => format!("/v1/goals?status={}", url_encode(s)),
            None => "/v1/goals".to_owned(),
        };
        let val: Value = self.get_from(TrilogyServiceId::AumnCal, &path, trace).await?;
        if val.is_array() { return Ok(serde_json::from_value(val)?); }
        if let Some(arr) = val.get("goals").or_else(|| val.get("items")) {
            return Ok(serde_json::from_value(arr.clone())?);
        }
        Ok(Vec::new())
    }

    fn record_cal_write_lineage(&self, entity: TrilogyEntityUri, version: i64, source_hub_id: Option<i64>, relation: &str, trace: &CausalTraceContext) {
        self.lineage.register_self_mutation(entity.clone(), format!("v{version}"), now_ms(), self.cfg.self_echo_ttl_ms);
        if let Some(hub_id) = source_hub_id {
            self.lineage.record_link(ProvenanceLink {
                trace_id: trace.trace_id.clone(),
                from_entity: TrilogyEntityUri::hub_message(hub_id),
                to_entity: entity,
                relation: relation.to_owned(),
                actor_service: TrilogyServiceId::AumnAgent,
                hlc: self.hlc.current(),
            });
        }
    }

    pub async fn propose_cal_event_resilient(&self, proposal: &ProposalCalendarRequest, idempotency_key: Option<String>, trace: &CausalTraceContext) -> Result<ResilientWriteOutcome<CalendarEvent>> {
        let mut body = serde_json::to_value(proposal)?;
        if let Some(obj) = body.as_object_mut() {
            obj.remove("source_inbox_id");
            if let Some(hub_id) = proposal.source_inbox_id { obj.insert("source_ref".to_owned(), json!(format!("aumn-hub:{hub_id}"))); }
            populate_all_day_dates(obj, proposal.all_day, proposal.start_at_ms, proposal.end_at_ms, &proposal.timezone)?;
        }
        let outcome = self.mutate_or_outbox(TrilogyServiceId::AumnCal, Method::POST, "/v1/events/proposals", "propose_cal_event", Some(body), idempotency_key, None, 70, trace, parse_cal_event_envelope).await?;
        if let ResilientWriteOutcome::Live { value, .. } = &outcome {
            self.record_cal_write_lineage(TrilogyEntityUri::cal_event(&value.id), value.version, proposal.source_inbox_id.or(value.source_inbox_id), "compiled_event_proposal", trace);
        }
        Ok(outcome)
    }

    pub async fn create_direct_cal_event_resilient(&self, req: &DirectCalendarRequest, idempotency_key: Option<String>, trace: &CausalTraceContext) -> Result<ResilientWriteOutcome<CalendarEvent>> {
        let mut body = serde_json::to_value(req)?;
        if let Some(obj) = body.as_object_mut() {
            if let Some(rem) = obj.remove("reminders_minutes") { obj.insert("reminders".to_owned(), rem); }
            populate_all_day_dates(obj, req.all_day, req.start_at_ms, req.end_at_ms, &req.timezone)?;
        }
        let outcome = self.mutate_or_outbox(TrilogyServiceId::AumnCal, Method::POST, "/v1/events", "create_direct_cal_event", Some(body), idempotency_key, None, 75, trace, parse_cal_event_envelope).await?;
        if let ResilientWriteOutcome::Live { value, .. } = &outcome {
            self.record_cal_write_lineage(TrilogyEntityUri::cal_event(&value.id), value.version, None, "direct_event", trace);
        }
        Ok(outcome)
    }

    pub async fn patch_cal_event_resilient(&self, event_id: &str, version: i64, patch: &PatchCalendarRequest, idempotency_key: Option<String>, trace: &CausalTraceContext) -> Result<ResilientWriteOutcome<CalendarEvent>> {
        let mut body = serde_json::to_value(patch)?;
        if let Some(obj) = body.as_object_mut() {
            obj.remove("status");
            obj.insert("version".to_owned(), json!(version));
        }
        let path = format!("/v1/events/{}", url_encode(event_id));
        let outcome = self.mutate_or_outbox(TrilogyServiceId::AumnCal, Method::PATCH, &path, "patch_cal_event", Some(body), idempotency_key, None, 75, trace, parse_cal_event_envelope).await?;
        if let ResilientWriteOutcome::Live { value, .. } = &outcome {
            self.record_cal_write_lineage(TrilogyEntityUri::cal_event(&value.id), value.version, value.source_inbox_id, "patched_event", trace);
        }
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn transition_cal_event_resilient(&self, event_id: &str, action: &str, version: i64, patch: Option<Map<String, Value>>, note: Option<&str>, idempotency_key: Option<String>, trace: &CausalTraceContext) -> Result<ResilientWriteOutcome<CalendarEvent>> {
        let mut body = json!({ "version": version });
        if let Some(p) = patch.filter(|m| !m.is_empty()) { body["patch"] = Value::Object(p); }
        if let Some(n) = note.filter(|s| !s.trim().is_empty()) { body["note"] = json!(n); }
        let path = format!("/v1/events/{}/{}", url_encode(event_id), url_encode(action));
        let outcome = self.mutate_or_outbox(TrilogyServiceId::AumnCal, Method::POST, &path, &format!("cal_event_{action}"), Some(body), idempotency_key, None, 90, trace, parse_cal_event_envelope).await?;
        if let ResilientWriteOutcome::Live { value, .. } = &outcome {
            self.record_cal_write_lineage(TrilogyEntityUri::cal_event(&value.id), value.version, value.source_inbox_id, action, trace);
        }
        Ok(outcome)
    }

    pub async fn propose_cal_todo_resilient(&self, todo_payload: Value, source_hub_id: Option<i64>, idempotency_key: Option<String>, trace: &CausalTraceContext) -> Result<ResilientWriteOutcome<CalTodo>> {
        let outcome = self.mutate_or_outbox(TrilogyServiceId::AumnCal, Method::POST, "/v1/todos/proposals", "propose_cal_todo", Some(todo_payload), idempotency_key, None, 70, trace, parse_cal_todo_envelope).await?;
        if let ResilientWriteOutcome::Live { value, .. } = &outcome {
            self.record_cal_write_lineage(TrilogyEntityUri::cal_todo(&value.id), value.version, source_hub_id, "compiled_todo_proposal", trace);
        }
        Ok(outcome)
    }

    pub async fn add_cal_todo_resilient(&self, todo_payload: Value, depends_on_outbox_id: Option<String>, idempotency_key: Option<String>, trace: &CausalTraceContext) -> Result<ResilientWriteOutcome<CalTodo>> {
        let outcome = self.mutate_or_outbox(TrilogyServiceId::AumnCal, Method::POST, "/v1/todos", "add_cal_todo", Some(todo_payload), idempotency_key, depends_on_outbox_id, 75, trace, parse_cal_todo_envelope).await?;
        if let ResilientWriteOutcome::Live { value, .. } = &outcome {
            self.record_cal_write_lineage(TrilogyEntityUri::cal_todo(&value.id), value.version, None, "direct_todo", trace);
        }
        Ok(outcome)
    }

    pub async fn sync_cal_tracking_resilient(&self, sync_payload: Value, item_id: &str, idempotency_key: Option<String>, trace: &CausalTraceContext) -> Result<ResilientWriteOutcome<Value>> {
        let outcome = self.mutate_or_outbox(TrilogyServiceId::AumnCal, Method::POST, "/v1/tracking/sync", "sync_cal_tracking", Some(sync_payload), idempotency_key, None, 60, trace, Ok).await?;
        if outcome.is_live() {
            self.lineage.register_self_mutation(TrilogyEntityUri::agent_tracking(item_id), "synced", now_ms(), self.cfg.self_echo_ttl_ms);
        }
        Ok(outcome)
    }

    pub async fn execute_cal_bridge_commands(&self, commands: Vec<CalBridgeCommand>, idempotency_key: Option<String>, trace: &CausalTraceContext) -> Result<ResilientWriteOutcome<CalCommandBatchResponse>> {
        let req = CalCommandBatchRequest { commands };
        self.mutate_or_outbox(TrilogyServiceId::AumnCal, Method::POST, "/v1/bridge/commands", "cal_bridge_commands", Some(serde_json::to_value(req)?), idempotency_key, None, 85, trace, |v| Ok(serde_json::from_value(v)?)).await
    }

    // ---- Typed `aumn-hub` Methods ----

    #[allow(clippy::too_many_arguments)]
    pub async fn fetch_hub_page(&self, after_id: Option<i64>, to_id: Option<i64>, source: Option<&str>, conversation_id: Option<&str>, query: Option<&str>, exclude_policy: Option<&str>, limit: usize, trace: &CausalTraceContext) -> Result<HubEventPage> {
        let mut params = vec![format!("limit={}", limit.clamp(1, 200))];
        if let Some(aid) = after_id { params.push(format!("after_id={aid}")); }
        if let Some(tid) = to_id { params.push(format!("to_id={tid}")); }
        if let Some(src) = source.filter(|s| !s.trim().is_empty()) { params.push(format!("source={}", url_encode(src))); }
        if let Some(cid) = conversation_id.filter(|s| !s.trim().is_empty()) { params.push(format!("conversation_id={}", url_encode(cid))); }
        if let Some(q) = query.filter(|s| !s.trim().is_empty()) { params.push(format!("q={}", url_encode(q))); }
        if let Some(ep) = exclude_policy.filter(|s| !s.trim().is_empty()) { params.push(format!("exclude_policy={}", url_encode(ep))); }
        let val: Value = self.get_from(TrilogyServiceId::AumnHub, &format!("/v1/inbox?{}", params.join("&")), trace).await?;
        if val.is_array() {
            let events: Vec<InboxEvent> = serde_json::from_value(val)?;
            let max_id = events.iter().map(|e| e.id).max().unwrap_or(after_id.unwrap_or(0));
            return Ok(HubEventPage { events, next_cursor: max_id, latest_event_id: max_id, has_more: false });
        }
        Ok(serde_json::from_value(val)?)
    }

    pub async fn fetch_hub_event(&self, event_id: i64, include_raw: bool, trace: &CausalTraceContext) -> Result<InboxEvent> {
        let path = if include_raw { format!("/v1/inbox/{event_id}?include_raw=1") } else { format!("/v1/inbox/{event_id}") };
        self.get_from(TrilogyServiceId::AumnHub, &path, trace).await
    }

    pub async fn fetch_hub_context(&self, source: &str, conversation_id: &str, around_id: i64, limit: usize, trace: &CausalTraceContext) -> Result<Vec<InboxEvent>> {
        let path = format!("/v1/inbox/context?source={}&conversation_id={}&around_id={around_id}&limit={}", url_encode(source), url_encode(conversation_id), limit.clamp(1, 200));
        let val: Value = self.get_from(TrilogyServiceId::AumnHub, &path, trace).await?;
        if val.is_array() { return Ok(serde_json::from_value(val)?); }
        if let Some(arr) = val.get("events").or_else(|| val.get("items")) { return Ok(serde_json::from_value(arr.clone())?); }
        Ok(Vec::new())
    }

    pub async fn list_hub_conversations(&self, source: Option<&str>, policy: Option<&str>, limit: usize, trace: &CausalTraceContext) -> Result<Vec<ConversationRecord>> {
        let mut params = vec![format!("limit={}", limit.clamp(1, 200))];
        if let Some(s) = source.filter(|s| !s.trim().is_empty()) { params.push(format!("source={}", url_encode(s))); }
        if let Some(p) = policy.filter(|s| !s.trim().is_empty()) { params.push(format!("policy={}", url_encode(p))); }
        #[derive(Deserialize)]
        struct Env { #[serde(default)] conversations: Vec<ConversationRecord> }
        let env: Env = self.get_from(TrilogyServiceId::AumnHub, &format!("/v1/conversations?{}", params.join("&")), trace).await?;
        Ok(env.conversations)
    }

    pub async fn patch_hub_conversation_resilient(&self, source: &str, conversation_id: &str, policy: Option<&str>, alias: Option<&str>, idempotency_key: Option<String>, trace: &CausalTraceContext) -> Result<ResilientWriteOutcome<ConversationRecord>> {
        let mut body = Map::new();
        if let Some(p) = policy { body.insert("policy".to_owned(), Value::String(p.to_owned())); }
        if let Some(a) = alias { body.insert("alias".to_owned(), Value::String(a.to_owned())); }
        let path = format!("/v1/conversations/{}/{}", url_encode(source), url_encode(conversation_id));
        self.mutate_or_outbox(TrilogyServiceId::AumnHub, Method::PATCH, &path, "patch_hub_conversation", Some(Value::Object(body)), idempotency_key, None, 80, trace, |v| Ok(serde_json::from_value(v)?)).await
    }

    pub async fn get_hub_cursor(&self, consumer_id: &str, trace: &CausalTraceContext) -> Result<ConsumerCursor> {
        self.get_from(TrilogyServiceId::AumnHub, &format!("/v1/consumers/{}", url_encode(consumer_id)), trace).await
    }

    pub async fn get_hub_backlog(&self, consumer_id: &str, trace: &CausalTraceContext) -> Result<HubConsumerBacklog> {
        self.get_from(TrilogyServiceId::AumnHub, &format!("/v1/consumers/{}/backlog", url_encode(consumer_id)), trace).await
    }

    pub async fn ack_hub_cursor_resilient(&self, consumer_id: &str, last_event_id: i64, meta: Option<Map<String, Value>>, depends_on_outbox_id: Option<String>, trace: &CausalTraceContext) -> Result<ResilientWriteOutcome<Value>> {
        let path = format!("/v1/consumers/{}/ack", url_encode(consumer_id));
        let mut body = json!({ "id": last_event_id });
        if let Some(m) = meta.filter(|m| !m.is_empty()) { body["meta"] = Value::Object(m); }
        let outcome = self.mutate_or_outbox(TrilogyServiceId::AumnHub, Method::POST, &path, "ack_hub_cursor", Some(body), Some(format!("hub_ack:{consumer_id}:{last_event_id}")), depends_on_outbox_id, 65, trace, Ok).await?;
        if outcome.is_live() {
            let _ = self.cursors.record_remote_ack(STREAM_HUB_INBOX, last_event_id, now_ms());
        }
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn post_hub_followup_marker_resilient(&self, conversation_id: &str, external_id: &str, title: &str, body_markdown: &str, meta: Value, depends_on_outbox_id: Option<String>, trace: &CausalTraceContext) -> Result<ResilientWriteOutcome<Value>> {
        let payload = json!({
            "external_id": external_id, "conversation_id": conversation_id, "chat_type": "system",
            "sender_id": "aumn-agent-trilogy", "sender_name": "Aumnertic Trilogy",
            "title": title, "body": body_markdown, "occurred_at_ms": now_ms(), "meta_json": meta,
        });
        let outcome = self.mutate_or_outbox(TrilogyServiceId::AumnHub, Method::POST, "/webhooks/custom", "post_hub_followup_marker", Some(payload), Some(format!("hub_marker:{external_id}")), depends_on_outbox_id, 60, trace, Ok).await?;
        if outcome.is_live() {
            self.lineage.register_self_mutation(TrilogyEntityUri::hub_conversation("custom", conversation_id), external_id.to_owned(), now_ms(), self.cfg.self_echo_ttl_ms);
        }
        Ok(outcome)
    }

    pub async fn pump_sse_once(
        &self,
        peer: TrilogyServiceId,
        path_and_query: &str,
        decoder: &mut SseFrameDecoder,
        reconnect: &mut SseReconnectController,
        tx: &mpsc::Sender<SseStreamItem>,
    ) -> Result<()> {
        let endpoint = self.peer_config(peer)?;
        ensure!(endpoint.enabled && endpoint.has_http(), "{peer} SSE requires enabled http_base_url");
        let mut headers = SseReconnectController::resume_headers(decoder.last_event_id());
        headers.extend(self.new_trace("sse_subscribe", None).to_wire_headers());
        headers.extend(self.negotiator.local_headers());

        let mut req = self.stream_http.get(format!("{}{}", endpoint.http_base_url, path_and_query));
        if let Some(tok) = &endpoint.bearer_token {
            req = req.bearer_auth(tok);
        }
        for (k, v) in &headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let mut resp = req.send().await.map_err(reqwest::Error::without_url)?;
        if !resp.status().is_success() {
            let st = resp.status();
            let body = resp.bytes().await.unwrap_or_default();
            return Err(ServiceHttpError::new(peer.as_str(), st, path_and_query, &body).into());
        }
        decoder.reset_for_reconnect();
        reconnect.record_activity(now_ms());
        let idle_limit = reconnect.idle_timeout();

        while let Some(chunk) = tokio::time::timeout(idle_limit, resp.chunk())
            .await
            .with_context(|| format!("{peer} SSE idle timeout exceeded"))?
            .map_err(reqwest::Error::without_url)?
        {
            reconnect.record_activity(now_ms());
            decoder.push_chunk(&chunk)?;
            while let Some(item) = decoder.next_item() {
                if tx.send(item).await.is_err() {
                    return Ok(());
                }
            }
        }
        decoder.finish_stream()
    }

    pub fn diagnostic_snapshot(&self) -> Result<TransportHealthOverview> {
        Ok(TransportHealthOverview {
            circuits: self.circuits.snapshots(),
            cursors: self.cursors.list_cursors()?,
            outbox: self.outbox.summary()?,
            cal_profile: self.negotiator.cached_profile(TrilogyServiceId::AumnCal),
            hub_profile: self.negotiator.cached_profile(TrilogyServiceId::AumnHub),
            lineage_links_cached: self.lineage.link_count(),
            hlc_current: self.hlc.current().encode(),
        })
    }
}

fn parse_retry_after_ms(headers: &[(String, String)]) -> Option<u64> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
        .and_then(|(_, v)| v.trim().parse::<u64>().ok())
        .map(|s| s.saturating_mul(1_000))
}

fn hydrate_event_hub_provenance(ev: &mut CalendarEvent) {
    if ev.source_inbox_id.is_none()
        && let Some(id) = ev.source_ref.as_deref().and_then(|r| r.strip_prefix("aumn-hub:")).and_then(|s| s.parse::<i64>().ok())
    {
        ev.source_inbox_id = Some(id);
    }
}

fn populate_all_day_dates(obj: &mut Map<String, Value>, all_day: bool, start_ms: i64, end_ms: i64, tz_name: &str) -> Result<()> {
    if all_day {
        let tz = jiff::tz::TimeZone::get(tz_name).unwrap_or(jiff::tz::TimeZone::UTC);
        obj.insert("start_date".to_owned(), json!(jiff::Timestamp::from_millisecond(start_ms)?.to_zoned(tz.clone()).date().to_string()));
        obj.insert("end_date".to_owned(), json!(jiff::Timestamp::from_millisecond(end_ms)?.to_zoned(tz).date().to_string()));
    }
    Ok(())
}

fn extract_cal_events_array(val: Value) -> Result<Vec<CalendarEvent>> {
    if val.is_array() { return Ok(serde_json::from_value(val)?); }
    if let Some(arr) = val.get("events").or_else(|| val.get("items")) {
        return Ok(serde_json::from_value(arr.clone())?);
    }
    bail!("aumn-cal event list missing `events` / `items` array")
}

fn extract_cal_todos_array(val: Value) -> Result<Vec<CalTodo>> {
    if val.is_array() { return Ok(serde_json::from_value(val)?); }
    if let Some(arr) = val.get("todos").or_else(|| val.get("items")) {
        return Ok(serde_json::from_value(arr.clone())?);
    }
    Ok(Vec::new())
}

fn parse_cal_event_envelope(mut val: Value) -> Result<CalendarEvent> {
    if let Some(inner) = val.get("event").cloned() && !inner.is_null() {
        val = inner;
    }
    let mut ev: CalendarEvent = serde_json::from_value(val).context("decode CalendarEvent")?;
    hydrate_event_hub_provenance(&mut ev);
    Ok(ev)
}

fn parse_cal_todo_envelope(mut val: Value) -> Result<CalTodo> {
    if let Some(inner) = val.get("todo").cloned() && !inner.is_null() {
        val = inner;
    }
    serde_json::from_value(val).context("decode CalTodo")
}
