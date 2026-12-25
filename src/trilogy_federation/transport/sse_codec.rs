//! WHATWG / W3C Server-Sent Events (`text/event-stream`) Incremental Frame Decoder,
//! Wire Encoder, and SplitMix64 Decorrelated-Jitter Reconnect / Liveness Controller.

use std::collections::VecDeque;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};

pub const DEFAULT_MAX_SSE_FRAME_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_SSE_RETRY_MS: u64 = 1_500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SseStreamItem {
    Event(SseEventFrame),
    Heartbeat { comment: String },
    RetryUpdated { retry_ms: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SseEventFrame {
    pub event_type: String,
    pub data: String,
    pub last_event_id: Option<String>,
    pub frame_seq: u64,
}

impl SseEventFrame {
    pub fn decode_json<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_str::<T>(&self.data).map_err(|err| {
            anyhow::anyhow!("failed decoding SSE `{}` JSON (id={:?}): {err}", self.event_type, self.last_event_id)
        })
    }
}

pub struct SseFrameDecoder {
    max_frame_bytes: usize,
    raw_buf: Vec<u8>,
    pending_cr: bool,
    stream_started: bool,
    current_event_type: String,
    current_data: String,
    has_data_field: bool,
    last_event_id: Option<String>,
    server_retry_ms: Option<u64>,
    dispatched_frames: u64,
    heartbeat_count: u64,
    ready_queue: VecDeque<SseStreamItem>,
}

impl Default for SseFrameDecoder {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_SSE_FRAME_BYTES)
    }
}

impl SseFrameDecoder {
    pub fn new(max_frame_bytes: usize) -> Self {
        Self {
            max_frame_bytes: max_frame_bytes.clamp(4 * 1024, 32 * 1024 * 1024),
            raw_buf: Vec::with_capacity(4096),
            pending_cr: false,
            stream_started: false,
            current_event_type: String::new(),
            current_data: String::new(),
            has_data_field: false,
            last_event_id: None,
            server_retry_ms: None,
            dispatched_frames: 0,
            heartbeat_count: 0,
            ready_queue: VecDeque::new(),
        }
    }

    pub fn with_initial_last_event_id(mut self, id: Option<String>) -> Self {
        self.last_event_id = id.filter(|s| !s.is_empty() && !s.contains('\0'));
        self
    }

    pub fn reset_for_reconnect(&mut self) {
        self.raw_buf.clear();
        self.pending_cr = false;
        self.stream_started = false;
        self.current_event_type.clear();
        self.current_data.clear();
        self.has_data_field = false;
    }

    pub fn last_event_id(&self) -> Option<&str> { self.last_event_id.as_deref() }
    pub fn server_retry_ms(&self) -> Option<u64> { self.server_retry_ms }
    pub fn dispatched_frames(&self) -> u64 { self.dispatched_frames }
    pub fn heartbeat_count(&self) -> u64 { self.heartbeat_count }
    pub fn next_item(&mut self) -> Option<SseStreamItem> { self.ready_queue.pop_front() }
    pub fn drain_items(&mut self) -> Vec<SseStreamItem> { self.ready_queue.drain(..).collect() }

    pub fn push_chunk(&mut self, chunk: &[u8]) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        ensure!(
            self.raw_buf.len().saturating_add(self.current_data.len()).saturating_add(chunk.len()) <= self.max_frame_bytes,
            "SSE frame buffer exceeded maximum size limit ({} bytes)",
            self.max_frame_bytes
        );
        for &byte in chunk {
            if self.pending_cr {
                self.pending_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            match byte {
                b'\r' => {
                    self.consume_complete_line_bytes()?;
                    self.pending_cr = true;
                }
                b'\n' => self.consume_complete_line_bytes()?,
                other => self.raw_buf.push(other),
            }
        }
        Ok(())
    }

    pub fn finish_stream(&mut self) -> Result<()> {
        self.pending_cr = false;
        if !self.raw_buf.is_empty() {
            self.consume_complete_line_bytes()?;
        }
        self.current_event_type.clear();
        self.current_data.clear();
        self.has_data_field = false;
        Ok(())
    }

    fn consume_complete_line_bytes(&mut self) -> Result<()> {
        let raw_line = std::mem::take(&mut self.raw_buf);
        let mut line = String::from_utf8_lossy(&raw_line).into_owned();
        if !self.stream_started {
            self.stream_started = true;
            if let Some(stripped) = line.strip_prefix('\u{FEFF}') {
                line = stripped.to_owned();
            }
        }
        self.process_line(&line)
    }

    fn process_line(&mut self, line: &str) -> Result<()> {
        if line.is_empty() {
            self.dispatch_current_event();
            return Ok(());
        }
        if let Some(comment) = line.strip_prefix(':') {
            self.heartbeat_count = self.heartbeat_count.saturating_add(1);
            self.ready_queue.push_back(SseStreamItem::Heartbeat {
                comment: comment.strip_prefix(' ').unwrap_or(comment).to_owned(),
            });
            return Ok(());
        }
        let (field, raw_val) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => {
                self.current_event_type.clear();
                self.current_event_type.push_str(raw_val);
            }
            "data" => {
                ensure!(
                    self.current_data.len().saturating_add(raw_val.len()).saturating_add(1) <= self.max_frame_bytes,
                    "SSE multi-line data exceeded {} bytes",
                    self.max_frame_bytes
                );
                self.has_data_field = true;
                self.current_data.push_str(raw_val);
                self.current_data.push('\n');
            }
            "id" if !raw_val.contains('\0') => {
                self.last_event_id = (!raw_val.is_empty()).then(|| raw_val.to_owned());
            }
            "retry" if !raw_val.is_empty() && raw_val.bytes().all(|b| b.is_ascii_digit()) => {
                if let Ok(ms) = raw_val.parse::<u64>() {
                    let clamped = ms.clamp(100, 300_000);
                    self.server_retry_ms = Some(clamped);
                    self.ready_queue.push_back(SseStreamItem::RetryUpdated { retry_ms: clamped });
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn dispatch_current_event(&mut self) {
        if !self.has_data_field {
            self.current_event_type.clear();
            self.current_data.clear();
            return;
        }
        if self.current_data.ends_with('\n') {
            self.current_data.pop();
        }
        let event_type = if self.current_event_type.is_empty() {
            "message".to_owned()
        } else {
            std::mem::take(&mut self.current_event_type)
        };
        let data = std::mem::take(&mut self.current_data);
        self.has_data_field = false;
        self.dispatched_frames = self.dispatched_frames.saturating_add(1);
        self.ready_queue.push_back(SseStreamItem::Event(SseEventFrame {
            event_type,
            data,
            last_event_id: self.last_event_id.clone(),
            frame_seq: self.dispatched_frames,
        }));
    }
}

pub fn encode_sse_event_frame(
    event_type: Option<&str>,
    id: Option<&str>,
    retry_ms: Option<u64>,
    data: &str,
) -> Result<String> {
    if event_type.is_some_and(|ev| ev.contains('\r') || ev.contains('\n')) {
        bail!("SSE event_type cannot contain CR/LF");
    }
    if id.is_some_and(|v| v.contains('\r') || v.contains('\n') || v.contains('\0')) {
        bail!("SSE id cannot contain CR, LF, or NUL");
    }
    let mut out = String::with_capacity(data.len() + 64);
    if let Some(ev) = event_type.filter(|s| !s.is_empty()) {
        out.push_str(&format!("event: {ev}\n"));
    }
    if let Some(id_val) = id {
        out.push_str(&format!("id: {id_val}\n"));
    }
    if let Some(r) = retry_ms {
        out.push_str(&format!("retry: {r}\n"));
    }
    for line in data.split('\n') {
        out.push_str("data: ");
        out.push_str(line.strip_suffix('\r').unwrap_or(line));
        out.push('\n');
    }
    out.push('\n');
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct SplitMix64Rng {
    state: u64,
}

impl SplitMix64Rng {
    pub const fn new(seed: u64) -> Self {
        Self { state: if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed } }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = (self.state ^ (self.state >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn range_u64(&mut self, low_inc: u64, high_inc: u64) -> u64 {
        if high_inc <= low_inc { low_inc } else { low_inc + (self.next_u64() % (high_inc - low_inc + 1)) }
    }
}

#[derive(Debug, Clone)]
pub struct SseReconnectController {
    base_delay_ms: u64,
    max_delay_ms: u64,
    stale_idle_timeout_ms: u64,
    consecutive_failures: u32,
    previous_sleep_ms: u64,
    last_activity_at_ms: i64,
    rng: SplitMix64Rng,
}

impl SseReconnectController {
    pub fn new(base_delay_ms: u64, max_delay_ms: u64, stale_idle_timeout_ms: u64, jitter_seed: u64) -> Self {
        let base = base_delay_ms.clamp(100, 60_000);
        let max_d = max_delay_ms.max(base).min(300_000);
        Self {
            base_delay_ms: base,
            max_delay_ms: max_d,
            stale_idle_timeout_ms: stale_idle_timeout_ms.clamp(5_000, 600_000),
            consecutive_failures: 0,
            previous_sleep_ms: base,
            last_activity_at_ms: 0,
            rng: SplitMix64Rng::new(jitter_seed),
        }
    }

    pub fn record_activity(&mut self, now_ms: i64) {
        self.last_activity_at_ms = now_ms;
        if self.consecutive_failures > 0 {
            self.consecutive_failures = 0;
            self.previous_sleep_ms = self.base_delay_ms;
        }
    }

    pub fn is_connection_stale(&self, now_ms: i64) -> bool {
        self.last_activity_at_ms > 0
            && now_ms.saturating_sub(self.last_activity_at_ms) > self.stale_idle_timeout_ms as i64
    }

    pub fn idle_timeout(&self) -> Duration { Duration::from_millis(self.stale_idle_timeout_ms) }
    pub fn consecutive_failures(&self) -> u32 { self.consecutive_failures }

    pub fn next_backoff(&mut self, server_retry_ms: Option<u64>) -> Duration {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let floor = server_retry_ms.unwrap_or(self.base_delay_ms).clamp(100, self.max_delay_ms);
        let upper = self.previous_sleep_ms.saturating_mul(3).max(floor).min(self.max_delay_ms);
        let chosen = self.rng.range_u64(floor, upper).min(self.max_delay_ms);
        self.previous_sleep_ms = chosen;
        Duration::from_millis(chosen)
    }

    pub fn resume_headers(last_event_id: Option<&str>) -> Vec<(String, String)> {
        let mut h = vec![
            ("Accept".to_owned(), "text/event-stream".to_owned()),
            ("Cache-Control".to_owned(), "no-cache".to_owned()),
        ];
        if let Some(id) = last_event_id.filter(|s| !s.is_empty()) {
            h.push(("Last-Event-ID".to_owned(), id.to_owned()));
        }
        h
    }
}
