use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::chunker::{ChunkerConfig, LengthMetric, MarkdownChunker};
use super::error::PlatformId;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamCoalescePolicy {
    pub platform: PlatformId,
    pub min_edit_interval_ms: u64,
    pub max_backoff_interval_ms: u64,
    pub initial_send_min_chars: usize,
    pub min_delta_chars: usize,
    pub max_message_len: usize,
    pub length_metric: LengthMetric,
    pub auto_heal_markdown_preview: bool,
    pub in_progress_cursor: String,
    pub typing_heartbeat_interval_ms: u64,
}

impl StreamCoalescePolicy {
    pub fn for_platform(platform: PlatformId) -> Self {
        let base_interval = platform.default_stream_edit_interval_ms();
        Self {
            platform,
            min_edit_interval_ms: base_interval,
            max_backoff_interval_ms: (base_interval * 12).max(15_000),
            initial_send_min_chars: 24,
            min_delta_chars: 32,
            max_message_len: platform.default_message_char_limit(),
            length_metric: LengthMetric::for_platform(platform),
            auto_heal_markdown_preview: true,
            in_progress_cursor: " ▍".to_string(),
            typing_heartbeat_interval_ms: 4_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum CoalescedStreamOp {
    EmitTypingIndicator,
    SendInitialSegment {
        segment_index: usize,
        rendered_text: String,
        is_final: bool,
    },
    EditActiveSegment {
        segment_index: usize,
        message_id: String,
        rendered_text: String,
        is_final: bool,
    },
    RolloverSegment {
        finished_segment_index: usize,
        finished_message_id: Option<String>,
        finished_final_text: String,
        next_segment_index: usize,
        next_initial_text: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoalescerStats {
    pub tokens_ingested: usize,
    pub chars_ingested: usize,
    pub edits_emitted: usize,
    pub coalesced_suppressed_deltas: usize,
    pub rate_limit_events: usize,
    pub segments_rolled_over: usize,
}

/// Per-stream state machine coalescing token deltas into rate-limit-safe message sends/edits.
pub struct StreamEditCoalescer {
    policy: StreamCoalescePolicy,
    active_segment_index: usize,
    active_message_id: Option<String>,
    segment_buffer: String,
    last_flushed_raw_chars: usize,
    last_dispatch_at_ms: Option<i64>,
    cooldown_until_ms: i64,
    adaptive_interval_ms: u64,
    last_typing_at_ms: Option<i64>,
    finished: bool,
    stats: CoalescerStats,
}

impl StreamEditCoalescer {
    pub fn new(policy: StreamCoalescePolicy) -> Self {
        let adaptive_interval_ms = policy.min_edit_interval_ms;
        Self {
            policy,
            active_segment_index: 0,
            active_message_id: None,
            segment_buffer: String::new(),
            last_flushed_raw_chars: 0,
            last_dispatch_at_ms: None,
            cooldown_until_ms: 0,
            adaptive_interval_ms,
            last_typing_at_ms: None,
            finished: false,
            stats: CoalescerStats::default(),
        }
    }

    pub fn for_platform(platform: PlatformId) -> Self {
        Self::new(StreamCoalescePolicy::for_platform(platform))
    }

    pub fn stats(&self) -> &CoalescerStats {
        &self.stats
    }

    pub fn current_adaptive_interval_ms(&self) -> u64 {
        self.adaptive_interval_ms
    }

    pub fn active_segment_index(&self) -> usize {
        self.active_segment_index
    }

    pub fn active_buffer(&self) -> &str {
        &self.segment_buffer
    }

    pub fn bind_active_message_id(&mut self, segment_index: usize, message_id: impl Into<String>) {
        if segment_index == self.active_segment_index {
            self.active_message_id = Some(message_id.into());
        }
    }

    pub fn notify_rate_limited(&mut self, now_ms: i64, retry_after_ms: u64) {
        self.stats.rate_limit_events += 1;
        let wait = retry_after_ms.max(self.adaptive_interval_ms);
        self.cooldown_until_ms = self.cooldown_until_ms.max(now_ms.saturating_add(wait as i64));
        self.adaptive_interval_ms = (self.adaptive_interval_ms.saturating_mul(2))
            .max(retry_after_ms)
            .min(self.policy.max_backoff_interval_ms);
    }

    pub fn notify_edit_succeeded(&mut self) {
        let step = (self.policy.min_edit_interval_ms / 4).max(100);
        self.adaptive_interval_ms = self
            .adaptive_interval_ms
            .saturating_sub(step)
            .max(self.policy.min_edit_interval_ms);
    }

    pub fn push_delta(&mut self, delta: &str, now_ms: i64) -> Option<CoalescedStreamOp> {
        if self.finished || delta.is_empty() {
            return None;
        }
        self.stats.tokens_ingested += 1;
        self.stats.chars_ingested += delta.chars().count();
        self.segment_buffer.push_str(delta);
        self.poll(now_ms)
    }

    pub fn poll(&mut self, now_ms: i64) -> Option<CoalescedStreamOp> {
        if self.finished || self.segment_buffer.is_empty() {
            return None;
        }
        if !self.policy.platform.supports_in_place_edit() {
            return self.maybe_typing_heartbeat(now_ms);
        }
        if now_ms < self.cooldown_until_ms {
            self.stats.coalesced_suppressed_deltas += 1;
            return None;
        }

        let cursor_overhead = self.policy.length_metric.measure(&self.policy.in_progress_cursor) + 16;
        let safe_cap = self.policy.max_message_len.saturating_sub(cursor_overhead).max(64);
        if self.policy.length_metric.measure(&self.segment_buffer) > safe_cap {
            return Some(self.perform_rollover(now_ms, safe_cap));
        }

        let current_chars = self.segment_buffer.chars().count();
        if self.active_message_id.is_none() && self.last_flushed_raw_chars == 0 {
            if current_chars < self.policy.initial_send_min_chars && !self.segment_buffer.contains('\n') {
                return self.maybe_typing_heartbeat(now_ms);
            }
            if let Some(last_ts) = self.last_dispatch_at_ms
                && now_ms.saturating_sub(last_ts) < self.adaptive_interval_ms as i64
            {
                return None;
            }
            let rendered = self.render_preview_frame(&self.segment_buffer);
            self.last_flushed_raw_chars = current_chars;
            self.last_dispatch_at_ms = Some(now_ms);
            self.stats.edits_emitted += 1;
            return Some(CoalescedStreamOp::SendInitialSegment {
                segment_index: self.active_segment_index,
                rendered_text: rendered,
                is_final: false,
            });
        }

        let Some(msg_id) = self.active_message_id.clone() else {
            self.stats.coalesced_suppressed_deltas += 1;
            return None;
        };

        if current_chars.saturating_sub(self.last_flushed_raw_chars) < self.policy.min_delta_chars {
            self.stats.coalesced_suppressed_deltas += 1;
            return None;
        }
        if let Some(last_ts) = self.last_dispatch_at_ms
            && now_ms.saturating_sub(last_ts) < self.adaptive_interval_ms as i64
        {
            self.stats.coalesced_suppressed_deltas += 1;
            return None;
        }

        let rendered = self.render_preview_frame(&self.segment_buffer);
        self.last_flushed_raw_chars = current_chars;
        self.last_dispatch_at_ms = Some(now_ms);
        self.stats.edits_emitted += 1;
        Some(CoalescedStreamOp::EditActiveSegment {
            segment_index: self.active_segment_index,
            message_id: msg_id,
            rendered_text: rendered,
            is_final: false,
        })
    }

    pub fn finish(&mut self, now_ms: i64) -> Vec<CoalescedStreamOp> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        if self.segment_buffer.trim().is_empty() && self.active_message_id.is_none() {
            return Vec::new();
        }

        let chunker = MarkdownChunker::new(
            ChunkerConfig::for_platform(self.policy.platform).with_limit(self.policy.max_message_len),
        );
        let chunks = chunker.chunk(&self.segment_buffer);
        let mut ops = Vec::new();

        if chunks.is_empty() {
            if let Some(msg_id) = self.active_message_id.clone() {
                ops.push(CoalescedStreamOp::EditActiveSegment {
                    segment_index: self.active_segment_index,
                    message_id: msg_id,
                    rendered_text: self.segment_buffer.clone(),
                    is_final: true,
                });
            }
            return ops;
        }

        for (offset, chunk) in chunks.into_iter().enumerate() {
            let seg_idx = self.active_segment_index + offset;
            if offset == 0
                && let Some(msg_id) = self.active_message_id.clone()
            {
                ops.push(CoalescedStreamOp::EditActiveSegment {
                    segment_index: seg_idx,
                    message_id: msg_id,
                    rendered_text: chunk.content,
                    is_final: true,
                });
            } else {
                ops.push(CoalescedStreamOp::SendInitialSegment {
                    segment_index: seg_idx,
                    rendered_text: chunk.content,
                    is_final: true,
                });
            }
            self.stats.edits_emitted += 1;
        }
        self.last_dispatch_at_ms = Some(now_ms);
        ops
    }

    fn perform_rollover(&mut self, now_ms: i64, safe_cap: usize) -> CoalescedStreamOp {
        let chunker = MarkdownChunker::new(ChunkerConfig::for_platform(self.policy.platform).with_limit(safe_cap));
        let chunks = chunker.chunk(&self.segment_buffer);
        let (finished_text, remainder) = if chunks.len() >= 2 {
            let first = chunks[0].content.clone();
            let rest = chunks[1..].iter().map(|c| c.content.as_str()).collect::<Vec<_>>().join("\n");
            (first, rest)
        } else {
            let (split_at, _) = chunker.choose_split_point(&self.segment_buffer, safe_cap);
            (self.segment_buffer[..split_at].to_string(), self.segment_buffer[split_at..].to_string())
        };

        let finished_seg = self.active_segment_index;
        let finished_msg_id = self.active_message_id.take();
        self.active_segment_index += 1;
        self.segment_buffer = remainder;
        self.last_flushed_raw_chars = self.segment_buffer.chars().count();
        self.last_dispatch_at_ms = Some(now_ms);
        self.stats.segments_rolled_over += 1;
        self.stats.edits_emitted += 1;
        let next_preview = self.render_preview_frame(&self.segment_buffer);

        CoalescedStreamOp::RolloverSegment {
            finished_segment_index: finished_seg,
            finished_message_id: finished_msg_id,
            finished_final_text: finished_text,
            next_segment_index: self.active_segment_index,
            next_initial_text: next_preview,
        }
    }

    fn maybe_typing_heartbeat(&mut self, now_ms: i64) -> Option<CoalescedStreamOp> {
        let due = self.last_typing_at_ms.is_none_or(|ts| {
            now_ms.saturating_sub(ts) >= self.policy.typing_heartbeat_interval_ms as i64
        });
        if due {
            self.last_typing_at_ms = Some(now_ms);
            Some(CoalescedStreamOp::EmitTypingIndicator)
        } else {
            None
        }
    }

    fn render_preview_frame(&self, raw: &str) -> String {
        if self.policy.auto_heal_markdown_preview {
            heal_streaming_markdown(raw, &self.policy.in_progress_cursor)
        } else {
            format!("{raw}{}", self.policy.in_progress_cursor)
        }
    }
}

pub fn heal_streaming_markdown(raw: &str, cursor: &str) -> String {
    let mut open_fence: Option<(char, usize)> = None;
    for raw_line in raw.lines() {
        let trimmed = raw_line.strip_suffix('\r').unwrap_or(raw_line).trim_start();
        if let Some(first) = trimmed.chars().next()
            && (first == '`' || first == '~')
        {
            let count = trimmed.chars().take_while(|&c| c == first).count();
            if count >= 3 {
                let rest = trimmed[count * first.len_utf8()..].trim();
                match open_fence {
                    None if first != '`' || !rest.contains('`') => open_fence = Some((first, count)),
                    Some((f_ch, f_cnt)) if first == f_ch && count >= f_cnt && rest.is_empty() => open_fence = None,
                    _ => {}
                }
            }
        }
    }

    let mut out = String::with_capacity(raw.len() + cursor.len() + 16);
    out.push_str(raw);
    if let Some((fence_ch, fence_cnt)) = open_fence {
        out.push_str(cursor);
        if !out.ends_with('\n') {
            out.push('\n');
        }
        for _ in 0..fence_cnt {
            out.push(fence_ch);
        }
        return out;
    }

    let last_line = raw.rsplit('\n').next().unwrap_or(raw);
    if last_line.chars().filter(|&c| c == '`').count() % 2 == 1 {
        out.push('`');
    } else if last_line.matches("**").count() % 2 == 1 {
        out.push_str("**");
    }
    out.push_str(cursor);
    out
}

#[derive(Default)]
pub struct CoalescerPool {
    streams: HashMap<String, StreamEditCoalescer>,
}

impl CoalescerPool {
    pub fn new() -> Self {
        Self { streams: HashMap::new() }
    }

    pub fn start_stream(&mut self, stream_key: impl Into<String>, policy: StreamCoalescePolicy) -> &mut StreamEditCoalescer {
        self.streams.entry(stream_key.into()).or_insert_with(|| StreamEditCoalescer::new(policy))
    }

    pub fn get_mut(&mut self, stream_key: &str) -> Option<&mut StreamEditCoalescer> {
        self.streams.get_mut(stream_key)
    }

    pub fn push_stream_delta(&mut self, stream_key: &str, platform: PlatformId, delta: &str, now_ms: i64) -> Option<CoalescedStreamOp> {
        self.streams
            .entry(stream_key.to_string())
            .or_insert_with(|| StreamEditCoalescer::for_platform(platform))
            .push_delta(delta, now_ms)
    }

    pub fn poll_all_due(&mut self, now_ms: i64) -> Vec<(String, CoalescedStreamOp)> {
        let mut ready = Vec::new();
        for (key, stream) in &mut self.streams {
            if let Some(op) = stream.poll(now_ms) {
                ready.push((key.clone(), op));
            }
        }
        ready
    }

    pub fn finish_stream(&mut self, stream_key: &str, now_ms: i64) -> Vec<CoalescedStreamOp> {
        self.streams.remove(stream_key).map_or_else(Vec::new, |mut s| s.finish(now_ms))
    }

    pub fn active_count(&self) -> usize {
        self.streams.len()
    }
}
