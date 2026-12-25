use serde::{Deserialize, Serialize};

use super::error::PlatformId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LengthMetric {
    UnicodeChars,
    Utf16CodeUnits,
    Utf8Bytes,
}

impl LengthMetric {
    pub fn for_platform(platform: PlatformId) -> Self {
        match platform {
            PlatformId::Telegram => Self::Utf16CodeUnits,
            PlatformId::WeCom => Self::Utf8Bytes,
            _ => Self::UnicodeChars,
        }
    }

    pub fn measure(self, text: &str) -> usize {
        match self {
            Self::UnicodeChars => text.chars().count(),
            Self::Utf16CodeUnits => text.chars().map(char::len_utf16).sum(),
            Self::Utf8Bytes => text.len(),
        }
    }

    pub fn measure_char(self, ch: char) -> usize {
        match self {
            Self::UnicodeChars => 1,
            Self::Utf16CodeUnits => ch.len_utf16(),
            Self::Utf8Bytes => ch.len_utf8(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkerConfig {
    pub max_limit: usize,
    pub metric: LengthMetric,
    pub preserve_code_fences: bool,
    pub repeat_table_headers: bool,
    pub append_part_indicator: bool,
    pub min_fill_percent: usize,
}

impl ChunkerConfig {
    pub fn for_platform(platform: PlatformId) -> Self {
        Self {
            max_limit: platform.default_message_char_limit(),
            metric: LengthMetric::for_platform(platform),
            preserve_code_fences: true,
            repeat_table_headers: true,
            append_part_indicator: false,
            min_fill_percent: 45,
        }
    }

    pub fn with_limit(mut self, max_limit: usize) -> Self {
        self.max_limit = max_limit.max(64);
        self
    }

    pub fn with_part_indicator(mut self, enabled: bool) -> Self {
        self.append_part_indicator = enabled;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageChunk {
    pub index: usize,
    pub total: usize,
    pub content: String,
    pub measured_len: usize,
    pub closed_fence_at_end: bool,
    pub reopened_fence_at_start: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveCodeFence {
    marker_char: char,
    marker_count: usize,
    info_string: String,
}

impl ActiveCodeFence {
    fn closing_line(&self) -> String {
        std::iter::repeat_n(self.marker_char, self.marker_count).collect()
    }

    fn opening_line(&self) -> String {
        let mut s: String = std::iter::repeat_n(self.marker_char, self.marker_count).collect();
        s.push_str(&self.info_string);
        s
    }
}

#[derive(Debug, Clone)]
struct ActiveTableHeader {
    header_line: String,
    divider_line: String,
}

impl ActiveTableHeader {
    fn prefix_block(&self) -> String {
        format!("{}\n{}\n", self.header_line, self.divider_line)
    }
}

/// Smart UTF-8 / UTF-16 / byte-accurate Markdown message chunker.
pub struct MarkdownChunker {
    config: ChunkerConfig,
}

impl MarkdownChunker {
    pub fn new(config: ChunkerConfig) -> Self {
        Self { config }
    }

    pub fn for_platform(platform: PlatformId) -> Self {
        Self::new(ChunkerConfig::for_platform(platform))
    }

    pub fn config(&self) -> &ChunkerConfig {
        &self.config
    }

    pub fn chunk(&self, input: &str) -> Vec<MessageChunk> {
        if input.is_empty() {
            return Vec::new();
        }
        let metric = self.config.metric;
        let max_limit = self.config.max_limit.max(64);
        let indicator_reserve = if self.config.append_part_indicator {
            metric.measure("\n\n(99/99)")
        } else {
            0
        };
        let effective_budget = max_limit.saturating_sub(indicator_reserve).max(48);

        if metric.measure(input) <= max_limit {
            return vec![MessageChunk {
                index: 0,
                total: 1,
                content: input.to_string(),
                measured_len: metric.measure(input),
                closed_fence_at_end: false,
                reopened_fence_at_start: false,
            }];
        }

        let mut raw_chunks: Vec<(String, bool, bool)> = Vec::new();
        let mut remaining = input;
        let mut carry_fence: Option<ActiveCodeFence> = None;
        let mut carry_table: Option<ActiveTableHeader> = None;

        while !remaining.is_empty() {
            let mut prefix = String::new();
            let reopened_fence = if self.config.preserve_code_fences
                && let Some(fence) = &carry_fence
            {
                prefix.push_str(&fence.opening_line());
                prefix.push('\n');
                true
            } else {
                false
            };

            if !reopened_fence
                && self.config.repeat_table_headers
                && let Some(tbl) = &carry_table
                && remaining.trim_start().starts_with('|')
            {
                let candidate_prefix = tbl.prefix_block();
                if metric.measure(&candidate_prefix) * 3 < effective_budget {
                    prefix.push_str(&candidate_prefix);
                }
            }

            let fence_close_reserve = if self.config.preserve_code_fences {
                metric.measure("\n``````")
            } else {
                0
            };
            let slice_budget = effective_budget
                .saturating_sub(metric.measure(&prefix))
                .saturating_sub(fence_close_reserve)
                .max(16);

            let (take_bytes, reached_end) = self.choose_split_point(remaining, slice_budget);
            let slice = &remaining[..take_bytes];

            let next_fence = if self.config.preserve_code_fences {
                scan_code_fence_state(slice, carry_fence.clone())
            } else {
                None
            };
            let next_table = if self.config.repeat_table_headers && next_fence.is_none() {
                scan_table_state(slice, carry_table.clone())
            } else {
                None
            };

            let mut chunk_body = String::with_capacity(prefix.len() + slice.len() + 16);
            chunk_body.push_str(&prefix);
            chunk_body.push_str(slice);

            let closed_fence = if !reached_end
                && self.config.preserve_code_fences
                && let Some(open_fence) = &next_fence
            {
                if !chunk_body.ends_with('\n') {
                    chunk_body.push('\n');
                }
                chunk_body.push_str(&open_fence.closing_line());
                true
            } else {
                false
            };

            raw_chunks.push((chunk_body, closed_fence, reopened_fence));
            carry_fence = next_fence;
            carry_table = next_table;
            remaining = &remaining[take_bytes..];
            if carry_fence.is_none() && remaining.starts_with('\n') {
                remaining = &remaining[1..];
            }
        }

        let total = raw_chunks.len();
        raw_chunks
            .into_iter()
            .enumerate()
            .map(|(idx, (mut content, closed_fence, reopened_fence))| {
                if self.config.append_part_indicator && total > 1 {
                    let suffix = format!("\n\n({}/{total})", idx + 1);
                    if metric.measure(&content) + metric.measure(&suffix) <= max_limit {
                        content.push_str(&suffix);
                    }
                }
                let measured_len = metric.measure(&content);
                MessageChunk {
                    index: idx,
                    total,
                    content,
                    measured_len,
                    closed_fence_at_end: closed_fence,
                    reopened_fence_at_start: reopened_fence,
                }
            })
            .collect()
    }

    pub fn choose_split_point(&self, text: &str, budget: usize) -> (usize, bool) {
        let metric = self.config.metric;
        if metric.measure(text) <= budget {
            return (text.len(), true);
        }
        let mut used = 0usize;
        let mut hard_max_byte = 0usize;
        for (byte_idx, ch) in text.char_indices() {
            let cost = metric.measure_char(ch);
            if used + cost > budget {
                break;
            }
            used += cost;
            hard_max_byte = byte_idx + ch.len_utf8();
        }
        if hard_max_byte == 0 {
            let first_len = text.chars().next().map_or(0, char::len_utf8);
            return (first_len, first_len == text.len());
        }

        let window = &text[..hard_max_byte];
        let min_cost = (budget * self.config.min_fill_percent.clamp(20, 90)) / 100;
        let safe_cap = avoid_mid_inline_construct(window);
        let candidate = if metric.measure(&text[..safe_cap]) >= min_cost { &text[..safe_cap] } else { window };

        if let Some(pos) = rfind_min_cost(candidate, "\n\n", true, metric, min_cost) {
            return (pos, false);
        }
        if let Some(pos) = rfind_heading_boundary(candidate, metric, min_cost) {
            return (pos, false);
        }
        if let Some(pos) = rfind_min_cost(candidate, "\n", true, metric, min_cost) {
            return (pos, false);
        }
        if let Some(pos) = rfind_sentence_boundary(candidate, metric, min_cost) {
            return (pos, false);
        }
        if let Some(pos) = rfind_whitespace_boundary(candidate, metric, min_cost / 2) {
            return (pos, false);
        }
        (candidate.len(), false)
    }
}

fn rfind_min_cost(window: &str, needle: &str, include_nl: bool, metric: LengthMetric, min_cost: usize) -> Option<usize> {
    let mut slice = window;
    while let Some(idx) = slice.rfind(needle) {
        let split_at = if include_nl { idx + 1 } else { idx };
        if split_at > 0 && metric.measure(&window[..split_at]) >= min_cost {
            return Some(split_at);
        }
        if idx == 0 {
            break;
        }
        slice = &slice[..idx];
    }
    None
}

fn rfind_heading_boundary(window: &str, metric: LengthMetric, min_cost: usize) -> Option<usize> {
    let mut slice = window;
    while let Some(idx) = slice.rfind("\n#") {
        let after = &window[idx + 1..];
        let hashes = after.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && after.as_bytes().get(hashes) == Some(&b' ') {
            let split_at = idx + 1;
            if metric.measure(&window[..split_at]) >= min_cost {
                return Some(split_at);
            }
        }
        if idx == 0 {
            break;
        }
        slice = &slice[..idx];
    }
    None
}

fn rfind_sentence_boundary(window: &str, metric: LengthMetric, min_cost: usize) -> Option<usize> {
    let chars: Vec<(usize, char)> = window.char_indices().collect();
    for i in (0..chars.len()).rev() {
        let (byte_pos, ch) = chars[i];
        let after_pos = byte_pos + ch.len_utf8();
        let cjk = matches!(ch, '。' | '！' | '？' | '；');
        let ascii = matches!(ch, '.' | '!' | '?') && chars.get(i + 1).is_some_and(|(_, n)| n.is_whitespace());
        if (cjk || ascii) && metric.measure(&window[..after_pos]) >= min_cost {
            return Some(after_pos);
        }
    }
    None
}

fn rfind_whitespace_boundary(window: &str, metric: LengthMetric, min_cost: usize) -> Option<usize> {
    for (byte_pos, ch) in window.char_indices().rev() {
        if ch.is_whitespace() {
            let split_at = byte_pos + ch.len_utf8();
            if split_at > 0 && metric.measure(&window[..split_at]) >= min_cost {
                return Some(split_at);
            }
        }
    }
    None
}

fn avoid_mid_inline_construct(window: &str) -> usize {
    let last_line_start = window.rfind('\n').map_or(0, |idx| idx + 1);
    let last_line = &window[last_line_start..];
    if !last_line.trim_start().starts_with("```") && !last_line.trim_start().starts_with("~~~") {
        let mut ticks = 0usize;
        let mut last_open = 0usize;
        for (idx, ch) in last_line.char_indices() {
            if ch == '`' {
                ticks += 1;
                if ticks % 2 == 1 {
                    last_open = last_line_start + idx;
                }
            }
        }
        if ticks % 2 == 1 && last_open > 0 {
            return last_open;
        }
    }
    if let Some(rel_b) = last_line.rfind('[') {
        let tail = &last_line[rel_b..];
        let closed = if let Some(mid) = tail.find("](") {
            tail[mid + 2..].contains(')')
        } else {
            tail.contains(']') && !tail.ends_with(']')
        };
        if !closed && last_line_start + rel_b > 0 {
            return last_line_start + rel_b;
        }
    }
    window.len()
}

fn parse_fence_line(line: &str) -> Option<(char, usize, String)> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    let rest = trimmed[count * first.len_utf8()..].trim_end();
    if first == '`' && rest.contains('`') {
        return None;
    }
    Some((first, count, rest.to_string()))
}

fn scan_code_fence_state(slice: &str, mut state: Option<ActiveCodeFence>) -> Option<ActiveCodeFence> {
    for raw_line in slice.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some((ch, count, info)) = parse_fence_line(line) {
            match &state {
                None => state = Some(ActiveCodeFence { marker_char: ch, marker_count: count, info_string: info }),
                Some(active) if ch == active.marker_char && count >= active.marker_count && info.is_empty() => {
                    state = None;
                }
                _ => {}
            }
        }
    }
    state
}

fn is_table_divider(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('|') && t.contains('-') && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

fn scan_table_state(slice: &str, mut current: Option<ActiveTableHeader>) -> Option<ActiveTableHeader> {
    let lines: Vec<&str> = slice.lines().map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    for (idx, &line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('|') {
            if idx + 1 < lines.len() && is_table_divider(lines[idx + 1]) {
                current = Some(ActiveTableHeader {
                    header_line: line.to_string(),
                    divider_line: lines[idx + 1].to_string(),
                });
            }
        } else if !trimmed.is_empty() {
            current = None;
        }
    }
    current
}
