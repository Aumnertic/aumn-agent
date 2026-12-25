//! Pure-Tokio HTTP/1.1 & SSE TCP listener loop with connection concurrency
//! semaphores, keep-alive framing, header timeouts, structured request audit
//! ring buffer, runtime telemetry counters, and graceful shutdown draining.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::BufReader;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::control_plane::error::{ControlPlaneError, HttpStatus, now_epoch_ms};
use crate::control_plane::http::{
    HttpLimits, HttpMethod, IntoResponse, read_http_request, write_http_response,
};
use crate::control_plane::router::Router;
use crate::control_plane::security::apply_hardened_security_headers;

/// Configuration governing TCP listener binding, connection timeouts, and concurrency caps.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub bind_addr: SocketAddr,
    pub http_limits: HttpLimits,
    pub max_concurrent_connections: usize,
    pub header_read_timeout_ms: u64,
    pub keep_alive_idle_timeout_ms: u64,
    pub max_requests_per_connection: usize,
    pub graceful_drain_timeout_ms: u64,
    pub audit_log_capacity: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 7788)),
            http_limits: HttpLimits::default(),
            max_concurrent_connections: 256,
            header_read_timeout_ms: 10_000,
            keep_alive_idle_timeout_ms: 45_000,
            max_requests_per_connection: 512,
            graceful_drain_timeout_ms: 5_000,
            audit_log_capacity: 512,
        }
    }
}

impl ServerConfig {
    pub fn ephemeral_loopback() -> Self {
        Self {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            ..Self::default()
        }
    }
}

/// Structured HTTP request/response audit log entry retained in memory for diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestAuditEntry {
    pub request_id: String,
    pub timestamp_ms: i64,
    pub method: String,
    pub path: String,
    pub status: u16,
    pub duration_ms: u64,
    pub request_bytes: usize,
    pub response_bytes: u64,
    pub peer_addr: Option<String>,
    pub is_sse: bool,
}

/// Serializable snapshot of live HTTP/1.1 connection and request telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerMetricsSnapshot {
    pub connections_accepted: u64,
    pub connections_active: usize,
    pub requests_total: u64,
    pub requests_in_flight: usize,
    pub responses_2xx: u64,
    pub responses_3xx: u64,
    pub responses_4xx: u64,
    pub responses_5xx: u64,
    pub sse_streams_opened: u64,
    pub wire_parse_errors: u64,
    pub bytes_received_total: u64,
    pub bytes_sent_total: u64,
    pub latency_total_ms: u64,
    pub avg_latency_ms: u64,
}

/// Lock-free atomic HTTP metrics collector paired with a bounded audit ring buffer.
pub struct ServerMetrics {
    connections_accepted: AtomicU64,
    connections_active: AtomicUsize,
    requests_total: AtomicU64,
    requests_in_flight: AtomicUsize,
    responses_2xx: AtomicU64,
    responses_3xx: AtomicU64,
    responses_4xx: AtomicU64,
    responses_5xx: AtomicU64,
    sse_streams_opened: AtomicU64,
    wire_parse_errors: AtomicU64,
    bytes_received_total: AtomicU64,
    bytes_sent_total: AtomicU64,
    latency_total_ms: AtomicU64,
    audit_capacity: usize,
    audit_ring: Mutex<VecDeque<RequestAuditEntry>>,
}

impl Default for ServerMetrics {
    fn default() -> Self {
        Self::new(512)
    }
}

impl ServerMetrics {
    pub fn new(audit_capacity: usize) -> Self {
        let cap = audit_capacity.max(32);
        Self {
            connections_accepted: AtomicU64::new(0),
            connections_active: AtomicUsize::new(0),
            requests_total: AtomicU64::new(0),
            requests_in_flight: AtomicUsize::new(0),
            responses_2xx: AtomicU64::new(0),
            responses_3xx: AtomicU64::new(0),
            responses_4xx: AtomicU64::new(0),
            responses_5xx: AtomicU64::new(0),
            sse_streams_opened: AtomicU64::new(0),
            wire_parse_errors: AtomicU64::new(0),
            bytes_received_total: AtomicU64::new(0),
            bytes_sent_total: AtomicU64::new(0),
            latency_total_ms: AtomicU64::new(0),
            audit_capacity: cap,
            audit_ring: Mutex::new(VecDeque::with_capacity(cap)),
        }
    }

    pub fn record_wire_error(&self) {
        self.wire_parse_errors.fetch_add(1, Ordering::Relaxed);
        self.responses_4xx.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_completed_request(&self, entry: RequestAuditEntry) {
        self.requests_total.fetch_add(1, Ordering::Relaxed);
        self.bytes_received_total
            .fetch_add(entry.request_bytes as u64, Ordering::Relaxed);
        self.bytes_sent_total
            .fetch_add(entry.response_bytes, Ordering::Relaxed);
        self.latency_total_ms
            .fetch_add(entry.duration_ms, Ordering::Relaxed);

        if entry.is_sse {
            self.sse_streams_opened.fetch_add(1, Ordering::Relaxed);
        }
        match entry.status {
            200..=299 => {
                self.responses_2xx.fetch_add(1, Ordering::Relaxed);
            }
            300..=399 => {
                self.responses_3xx.fetch_add(1, Ordering::Relaxed);
            }
            400..=499 => {
                self.responses_4xx.fetch_add(1, Ordering::Relaxed);
            }
            _ => {
                self.responses_5xx.fetch_add(1, Ordering::Relaxed);
            }
        }

        if let Ok(mut ring) = self.audit_ring.lock() {
            if ring.len() >= self.audit_capacity {
                ring.pop_front();
            }
            ring.push_back(entry);
        }
    }

    pub fn snapshot(&self) -> ServerMetricsSnapshot {
        let total_reqs = self.requests_total.load(Ordering::Relaxed);
        let total_lat = self.latency_total_ms.load(Ordering::Relaxed);
        let avg_latency_ms = if total_reqs > 0 {
            total_lat / total_reqs
        } else {
            0
        };
        ServerMetricsSnapshot {
            connections_accepted: self.connections_accepted.load(Ordering::Relaxed),
            connections_active: self.connections_active.load(Ordering::Relaxed),
            requests_total: total_reqs,
            requests_in_flight: self.requests_in_flight.load(Ordering::Relaxed),
            responses_2xx: self.responses_2xx.load(Ordering::Relaxed),
            responses_3xx: self.responses_3xx.load(Ordering::Relaxed),
            responses_4xx: self.responses_4xx.load(Ordering::Relaxed),
            responses_5xx: self.responses_5xx.load(Ordering::Relaxed),
            sse_streams_opened: self.sse_streams_opened.load(Ordering::Relaxed),
            wire_parse_errors: self.wire_parse_errors.load(Ordering::Relaxed),
            bytes_received_total: self.bytes_received_total.load(Ordering::Relaxed),
            bytes_sent_total: self.bytes_sent_total.load(Ordering::Relaxed),
            latency_total_ms: total_lat,
            avg_latency_ms,
        }
    }

    pub fn recent_audit_entries(
        &self,
        limit: usize,
        min_status: Option<u16>,
    ) -> Vec<RequestAuditEntry> {
        let cap = limit.clamp(1, self.audit_capacity);
        let Ok(ring) = self.audit_ring.lock() else {
            return Vec::new();
        };
        let mut items: Vec<RequestAuditEntry> = ring
            .iter()
            .rev()
            .filter(|e| min_status.is_none_or(|min| e.status >= min))
            .take(cap)
            .cloned()
            .collect();
        items.reverse();
        items
    }
}

/// Handle to a running pure-Tokio HTTP/1.1 & SSE Control Plane server instance.
pub struct RunningControlPlane {
    local_addr: SocketAddr,
    shutdown: CancellationToken,
    metrics: Arc<ServerMetrics>,
    drain_timeout: Duration,
    accept_task: JoinHandle<()>,
}

impl RunningControlPlane {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.local_addr)
    }

    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    pub fn metrics(&self) -> &Arc<ServerMetrics> {
        &self.metrics
    }

    /// Triggers graceful shutdown, cancelling SSE loops and awaiting active connection drain.
    pub async fn shutdown(self) {
        self.shutdown.cancel();
        let _ = tokio::time::timeout(self.drain_timeout, self.accept_task).await;
    }
}

/// Binds a `tokio::net::TcpListener` on `config.bind_addr` and spawns the async HTTP/1.1 accept loop.
pub async fn bind_and_serve<S>(
    config: ServerConfig,
    router: Arc<Router<S>>,
    state: Arc<S>,
    metrics: Arc<ServerMetrics>,
) -> std::io::Result<RunningControlPlane>
where
    S: Send + Sync + 'static,
{
    let listener = TcpListener::bind(config.bind_addr).await?;
    Ok(serve_with_listener(
        listener,
        config,
        router,
        state,
        metrics,
        CancellationToken::new(),
    )?)
}

/// Starts serving HTTP/1.1 and SSE traffic over a pre-bound `TcpListener`.
pub fn serve_with_listener<S>(
    listener: TcpListener,
    config: ServerConfig,
    router: Arc<Router<S>>,
    state: Arc<S>,
    metrics: Arc<ServerMetrics>,
    shutdown: CancellationToken,
) -> std::io::Result<RunningControlPlane>
where
    S: Send + Sync + 'static,
{
    let local_addr = listener.local_addr()?;
    let semaphore = Arc::new(Semaphore::new(config.max_concurrent_connections.max(4)));
    let drain_timeout = Duration::from_millis(config.graceful_drain_timeout_ms.max(250));
    let loop_shutdown = shutdown.clone();
    let loop_metrics = Arc::clone(&metrics);

    let accept_task = tokio::spawn(async move {
        let mut connections = JoinSet::new();

        loop {
            tokio::select! {
                biased;
                () = loop_shutdown.cancelled() => {
                    break;
                }
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
                accept_res = listener.accept() => {
                    let (stream, peer_addr) = match accept_res {
                        Ok(pair) => pair,
                        Err(_) => {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            continue;
                        }
                    };
                    let _ = stream.set_nodelay(true);
                    let permit = match Arc::clone(&semaphore).try_acquire_owned() {
                        Ok(p) => p,
                        Err(_) => {
                            let mut stream = stream;
                            let busy = ControlPlaneError::service_unavailable(
                                "maximum concurrent Control Plane connections reached",
                            )
                            .into_response();
                            let _ = write_http_response(
                                &mut stream,
                                busy,
                                false,
                                false,
                                &loop_shutdown,
                            )
                            .await;
                            continue;
                        }
                    };

                    loop_metrics
                        .connections_accepted
                        .fetch_add(1, Ordering::Relaxed);
                    let conn_router = Arc::clone(&router);
                    let conn_state = Arc::clone(&state);
                    let conn_metrics = Arc::clone(&loop_metrics);
                    let conn_cfg = config.clone();
                    let conn_shutdown = loop_shutdown.clone();

                    connections.spawn(async move {
                        let _permit = permit;
                        handle_tcp_connection(
                            stream,
                            peer_addr,
                            conn_cfg,
                            conn_router,
                            conn_state,
                            conn_metrics,
                            conn_shutdown,
                        )
                        .await;
                    });
                }
            }
        }

        let drain_deadline = tokio::time::sleep(drain_timeout);
        tokio::pin!(drain_deadline);
        while !connections.is_empty() {
            tokio::select! {
                () = &mut drain_deadline => {
                    connections.abort_all();
                    break;
                }
                res = connections.join_next() => {
                    if res.is_none() {
                        break;
                    }
                }
            }
        }
    });

    Ok(RunningControlPlane {
        local_addr,
        shutdown,
        metrics,
        drain_timeout,
        accept_task,
    })
}

async fn handle_tcp_connection<S>(
    stream: TcpStream,
    peer_addr: SocketAddr,
    config: ServerConfig,
    router: Arc<Router<S>>,
    state: Arc<S>,
    metrics: Arc<ServerMetrics>,
    shutdown: CancellationToken,
) where
    S: Send + Sync + 'static,
{
    struct ActiveConnGuard(Arc<ServerMetrics>);
    impl Drop for ActiveConnGuard {
        fn drop(&mut self) {
            self.0.connections_active.fetch_sub(1, Ordering::Relaxed);
        }
    }
    metrics.connections_active.fetch_add(1, Ordering::Relaxed);
    let _conn_guard = ActiveConnGuard(Arc::clone(&metrics));

    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::with_capacity(16 * 1024, read_half);
    let first_timeout = Duration::from_millis(config.header_read_timeout_ms.max(250));
    let idle_timeout = Duration::from_millis(config.keep_alive_idle_timeout_ms.max(500));
    let max_reqs = config.max_requests_per_connection.max(1);

    for req_index in 0..max_reqs {
        let wait_dur = if req_index == 0 {
            first_timeout
        } else {
            idle_timeout
        };

        let parse_outcome = tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            timed = tokio::time::timeout(
                wait_dur,
                read_http_request(
                    &mut reader,
                    Some(&mut write_half),
                    &config.http_limits,
                    Some(peer_addr),
                ),
            ) => timed,
        };

        let request = match parse_outcome {
            Ok(Ok(Some(req))) => req,
            Ok(Ok(None)) => break,
            Ok(Err(wire_err)) => {
                metrics.record_wire_error();
                let mut err_resp = wire_err.to_control_plane_error().into_response();
                apply_hardened_security_headers(&mut err_resp, None);
                let _ =
                    write_http_response(&mut write_half, err_resp, false, false, &shutdown).await;
                break;
            }
            Err(_) => {
                if req_index == 0 {
                    let mut timeout_resp = ControlPlaneError::timeout("request read timed out")
                        .with_status(HttpStatus::REQUEST_TIMEOUT)
                        .into_response();
                    apply_hardened_security_headers(&mut timeout_resp, None);
                    let _ = write_http_response(
                        &mut write_half,
                        timeout_resp,
                        false,
                        false,
                        &shutdown,
                    )
                    .await;
                }
                break;
            }
        };

        let started = Instant::now();
        let method = request.method;
        let head_only = method == HttpMethod::Head;
        let client_wants_ka =
            request.headers.keep_alive(request.version) && (req_index + 1 < max_reqs);
        let req_id = request.request_id.clone();
        let req_path = request.path.clone();
        let req_body_len = request.body.len();

        struct InFlightGuard(Arc<ServerMetrics>);
        impl Drop for InFlightGuard {
            fn drop(&mut self) {
                self.0.requests_in_flight.fetch_sub(1, Ordering::Relaxed);
            }
        }
        metrics.requests_in_flight.fetch_add(1, Ordering::Relaxed);
        let response = {
            let _in_flight = InFlightGuard(Arc::clone(&metrics));
            router.dispatch(request, Arc::clone(&state)).await
        };

        let status_code = response.status.code();
        let is_sse = response.body.is_sse();
        let keep_alive = client_wants_ka && !is_sse && !shutdown.is_cancelled();

        let write_res =
            write_http_response(&mut write_half, response, head_only, keep_alive, &shutdown).await;
        let written_bytes = match write_res {
            Ok(bytes) => bytes,
            Err(_) => break,
        };

        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        metrics.record_completed_request(RequestAuditEntry {
            request_id: req_id,
            timestamp_ms: now_epoch_ms(),
            method: method.as_str().to_string(),
            path: req_path,
            status: status_code,
            duration_ms,
            request_bytes: req_body_len,
            response_bytes: written_bytes,
            peer_addr: Some(peer_addr.to_string()),
            is_sse,
        });

        if !keep_alive || is_sse {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_plane::http::HttpResponse;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn tcp_server_handles_keep_alive_pipeline_and_graceful_shutdown() {
        let mut router: Router<()> = Router::new();
        router.get(
            "/ping",
            |_ctx: crate::control_plane::extract::RequestContext<()>| async {
                HttpResponse::text(HttpStatus::OK, "pong")
            },
        );

        let metrics = Arc::new(ServerMetrics::new(64));
        let server = bind_and_serve(
            ServerConfig::ephemeral_loopback(),
            Arc::new(router),
            Arc::new(()),
            Arc::clone(&metrics),
        )
        .await
        .unwrap();

        let addr = server.local_addr();
        let mut client = TcpStream::connect(addr).await.unwrap();

        // Send two sequential HTTP/1.1 requests over a single keep-alive TCP socket.
        for i in 0..2 {
            let req = format!(
                "GET /ping HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: {}\r\n\r\n",
                if i == 0 { "keep-alive" } else { "close" }
            );
            client.write_all(req.as_bytes()).await.unwrap();
            let mut buf = vec![0u8; 512];
            let n = client.read(&mut buf).await.unwrap();
            let text = String::from_utf8_lossy(&buf[..n]);
            assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
            assert!(text.ends_with("\r\n\r\npong"));
        }

        let snap = metrics.snapshot();
        assert_eq!(snap.requests_total, 2);
        assert_eq!(snap.responses_2xx, 2);
        assert_eq!(metrics.recent_audit_entries(10, None).len(), 2);

        server.shutdown().await;
    }
}
