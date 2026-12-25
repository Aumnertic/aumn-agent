//! MemGPT-style Recall Memory Episodic Conversation & Tool-Trace Log with temporal B-tree
//! indexing, session lifecycle tracking, and Jieba multilingual BM25-lite lexical search.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::types::{
    CognitiveMemoryError, ContentDigest, MetadataMap, RecallEntryId, SessionId, SummaryNodeId,
    TimeWindow, TokenEstimator, current_epoch_ms, format_epoch_ms_iso, tokenize_multilingual,
};

/// Participant or system role associated with a Recall Memory entry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallRole {
    System,
    User,
    Assistant,
    ToolCall,
    ToolReturn,
    Heartbeat,
    SummaryStub,
}

impl RecallRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::ToolCall => "tool_call",
            Self::ToolReturn => "tool_return",
            Self::Heartbeat => "heartbeat",
            Self::SummaryStub => "summary_stub",
        }
    }

    pub fn from_tag(tag: &str) -> Self {
        match tag {
            "system" => Self::System,
            "user" => Self::User,
            "assistant" => Self::Assistant,
            "tool_call" => Self::ToolCall,
            "tool_return" => Self::ToolReturn,
            "heartbeat" => Self::Heartbeat,
            "summary_stub" => Self::SummaryStub,
            _ => Self::User,
        }
    }
}

/// Optional structured tool invocation or tool output payload attached to a Recall entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolTracePayload {
    pub tool_name: String,
    pub call_id: String,
    pub arguments_or_output_json: String,
    pub succeeded: bool,
    pub duration_ms: Option<u64>,
}

/// Working-context residency state of an episodic Recall entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResidencyStatus {
    /// Currently resident in active working memory window.
    Resident,
    /// Pinned inside working memory and exempt from automatic eviction.
    Pinned,
    /// Evicted from active prompt window into persistent Recall storage (retrievable via search or page-in).
    Evicted,
}

impl ResidencyStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Resident => "resident",
            Self::Pinned => "pinned",
            Self::Evicted => "evicted",
        }
    }

    pub fn from_tag(tag: &str) -> Self {
        match tag {
            "pinned" => Self::Pinned,
            "evicted" => Self::Evicted,
            _ => Self::Resident,
        }
    }

    pub fn is_in_active_window(self) -> bool {
        matches!(self, Self::Resident | Self::Pinned)
    }
}

/// Single immutable episodic turn or tool event recorded in Recall Memory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecallEntry {
    pub sequence: u64,
    pub id: RecallEntryId,
    pub session_id: SessionId,
    pub turn_index: u32,
    pub timestamp_ms: i64,
    pub role: RecallRole,
    pub content: String,
    pub tool_trace: Option<ToolTracePayload>,
    pub token_count: usize,
    /// Salience/importance weight in `[0.0, 1.0]`, used during salience-weighted page eviction.
    pub importance: f64,
    pub residency: ResidencyStatus,
    pub parent_summary_id: Option<SummaryNodeId>,
    pub content_digest: ContentDigest,
    pub tags: Vec<String>,
    pub metadata: MetadataMap,
}

/// Builder input for appending a new episodic entry into `RecallMemoryLog`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewRecallEntry {
    pub session_id: SessionId,
    pub role: RecallRole,
    pub content: String,
    pub tool_trace: Option<ToolTracePayload>,
    pub importance: f64,
    pub pinned: bool,
    pub timestamp_ms: Option<i64>,
    pub tags: Vec<String>,
    pub metadata: MetadataMap,
}

impl NewRecallEntry {
    pub fn new(
        session_id: SessionId,
        role: RecallRole,
        content: impl Into<String>,
    ) -> Self {
        let default_importance = match role {
            RecallRole::User | RecallRole::Assistant => 0.60,
            RecallRole::System | RecallRole::SummaryStub => 0.80,
            RecallRole::ToolCall | RecallRole::ToolReturn => 0.50,
            RecallRole::Heartbeat => 0.25,
        };
        Self {
            session_id,
            role,
            content: content.into(),
            tool_trace: None,
            importance: default_importance,
            pinned: false,
            timestamp_ms: None,
            tags: Vec::new(),
            metadata: MetadataMap::new(),
        }
    }

    pub fn with_importance(mut self, importance: f64) -> Self {
        self.importance = importance.clamp(0.0, 1.0);
        self
    }

    pub fn with_pinned(mut self, pinned: bool) -> Self {
        self.pinned = pinned;
        self
    }

    pub fn with_timestamp_ms(mut self, ts_ms: i64) -> Self {
        self.timestamp_ms = Some(ts_ms);
        self
    }

    pub fn with_tool_trace(mut self, trace: ToolTracePayload) -> Self {
        self.tool_trace = Some(trace);
        self
    }

    pub fn with_tags(mut self, tags: Vec<String>) -> Self {
        self.tags = tags;
        self
    }
}

/// Lifecycle metadata tracked per conversation/task session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMetadata {
    pub session_id: SessionId,
    pub title: String,
    pub started_at_ms: i64,
    pub last_active_at_ms: i64,
    pub closed_at_ms: Option<i64>,
    pub entry_count: u32,
    pub total_tokens_ingested: usize,
    pub metadata: MetadataMap,
}

/// Structured query parameters for MemGPT `conversation_search` and temporal filtering.
#[derive(Debug, Clone, Default)]
pub struct RecallSearchQuery {
    pub query_text: Option<String>,
    pub session_id: Option<SessionId>,
    pub roles: Option<BTreeSet<RecallRole>>,
    pub required_tags: Vec<String>,
    pub time_window: Option<TimeWindow>,
    pub include_resident: bool,
    pub include_evicted: bool,
    pub limit: usize,
}

impl RecallSearchQuery {
    pub fn text(query: impl Into<String>, limit: usize) -> Self {
        Self {
            query_text: Some(query.into()),
            session_id: None,
            roles: None,
            required_tags: Vec::new(),
            time_window: None,
            include_resident: true,
            include_evicted: true,
            limit: limit.max(1),
        }
    }

    pub fn evicted_only(mut self) -> Self {
        self.include_resident = false;
        self.include_evicted = true;
        self
    }

    pub fn in_session(mut self, session_id: SessionId) -> Self {
        self.session_id = Some(session_id);
        self
    }

    pub fn in_window(mut self, window: TimeWindow) -> Self {
        self.time_window = Some(window);
        self
    }

    pub fn with_roles(mut self, roles: impl IntoIterator<Item = RecallRole>) -> Self {
        self.roles = Some(roles.into_iter().collect());
        self
    }
}

/// Ranked episodic hit returned by `RecallMemoryLog::search`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecallSearchHit {
    pub entry: RecallEntry,
    pub score: f64,
    pub lexical_score: f64,
    pub recency_score: f64,
    pub matched_terms: Vec<String>,
    pub snippet: String,
}

/// Indexed episodic Recall Memory engine maintaining chronological storage, per-session lists,
/// temporal B-tree index, and in-memory Jieba CJK + English inverted postings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecallMemoryLog {
    next_sequence: u64,
    entries_by_seq: BTreeMap<u64, RecallEntry>,
    seq_by_id: BTreeMap<RecallEntryId, u64>,
    seqs_by_session: BTreeMap<SessionId, Vec<u64>>,
    temporal_index: BTreeSet<(i64, u64)>,
    sessions: BTreeMap<SessionId, SessionMetadata>,
    #[serde(skip)]
    term_postings: BTreeMap<String, BTreeMap<u64, u32>>,
    total_indexed_tokens_len: usize,
}

impl RecallMemoryLog {
    pub fn new() -> Self {
        Self {
            next_sequence: 1,
            ..Self::default()
        }
    }

    pub fn total_entries(&self) -> usize {
        self.entries_by_seq.len()
    }

    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Starts or updates a named session in Recall Memory.
    pub fn ensure_session(
        &mut self,
        session_id: SessionId,
        title: impl Into<String>,
        started_at_ms: Option<i64>,
    ) -> &SessionMetadata {
        let now = started_at_ms.unwrap_or_else(current_epoch_ms);
        let title_str = title.into();
        self.sessions
            .entry(session_id.clone())
            .or_insert_with(|| SessionMetadata {
                session_id,
                title: title_str,
                started_at_ms: now,
                last_active_at_ms: now,
                closed_at_ms: None,
                entry_count: 0,
                total_tokens_ingested: 0,
                metadata: MetadataMap::new(),
            })
    }

    /// Marks an existing session as closed at `closed_at_ms`.
    pub fn close_session(
        &mut self,
        session_id: &SessionId,
        closed_at_ms: Option<i64>,
    ) -> Result<&SessionMetadata, CognitiveMemoryError> {
        let sess = self
            .sessions
            .get_mut(session_id)
            .ok_or_else(|| CognitiveMemoryError::SessionNotFound(session_id.0.clone()))?;
        let ts = closed_at_ms.unwrap_or_else(current_epoch_ms);
        sess.closed_at_ms = Some(ts);
        sess.last_active_at_ms = sess.last_active_at_ms.max(ts);
        Ok(sess)
    }

    pub fn get_session(&self, session_id: &SessionId) -> Option<&SessionMetadata> {
        self.sessions.get(session_id)
    }

    pub fn list_sessions(&self) -> Vec<&SessionMetadata> {
        self.sessions.values().collect()
    }

    /// Appends a new episodic turn/event to Recall Memory and updates all secondary indexes.
    pub fn append(&mut self, input: NewRecallEntry) -> RecallEntry {
        if self.next_sequence == 0 {
            self.next_sequence = 1;
        }
        let seq = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);

        let now = input.timestamp_ms.unwrap_or_else(current_epoch_ms);
        let sess_meta = self
            .sessions
            .entry(input.session_id.clone())
            .or_insert_with(|| SessionMetadata {
                session_id: input.session_id.clone(),
                title: format!("Session {}", input.session_id),
                started_at_ms: now,
                last_active_at_ms: now,
                closed_at_ms: None,
                entry_count: 0,
                total_tokens_ingested: 0,
                metadata: MetadataMap::new(),
            });

        let turn_index = sess_meta.entry_count;
        sess_meta.entry_count = sess_meta.entry_count.saturating_add(1);
        sess_meta.last_active_at_ms = sess_meta.last_active_at_ms.max(now);

        let mut token_source = input.content.clone();
        if let Some(trace) = &input.tool_trace {
            token_source.push(' ');
            token_source.push_str(&trace.tool_name);
            token_source.push(' ');
            token_source.push_str(&trace.arguments_or_output_json);
        }
        let token_count = TokenEstimator::estimate_tokens(&token_source);
        sess_meta.total_tokens_ingested =
            sess_meta.total_tokens_ingested.saturating_add(token_count);

        let id = RecallEntryId::generate();
        let residency = if input.pinned {
            ResidencyStatus::Pinned
        } else {
            ResidencyStatus::Resident
        };
        let digest = ContentDigest::compute_parts(&[
            input.session_id.as_str(),
            input.role.as_str(),
            &input.content,
        ]);

        let entry = RecallEntry {
            sequence: seq,
            id: id.clone(),
            session_id: input.session_id.clone(),
            turn_index,
            timestamp_ms: now,
            role: input.role,
            content: input.content,
            tool_trace: input.tool_trace,
            token_count,
            importance: input.importance.clamp(0.0, 1.0),
            residency,
            parent_summary_id: None,
            content_digest: digest,
            tags: input.tags,
            metadata: input.metadata,
        };

        self.insert_indexed_entry(entry.clone());
        entry
    }

    /// Inserts or restores a complete `RecallEntry` (e.g., loaded from SQLite) and indexes it.
    pub fn restore_entry(&mut self, entry: RecallEntry) {
        if entry.sequence >= self.next_sequence {
            self.next_sequence = entry.sequence.saturating_add(1);
        }
        if !self.sessions.contains_key(&entry.session_id) {
            self.sessions.insert(
                entry.session_id.clone(),
                SessionMetadata {
                    session_id: entry.session_id.clone(),
                    title: format!("Session {}", entry.session_id),
                    started_at_ms: entry.timestamp_ms,
                    last_active_at_ms: entry.timestamp_ms,
                    closed_at_ms: None,
                    entry_count: entry.turn_index.saturating_add(1),
                    total_tokens_ingested: entry.token_count,
                    metadata: MetadataMap::new(),
                },
            );
        }
        self.insert_indexed_entry(entry);
    }

    pub fn restore_session(&mut self, session: SessionMetadata) {
        self.sessions.insert(session.session_id.clone(), session);
    }

    fn insert_indexed_entry(&mut self, entry: RecallEntry) {
        let seq = entry.sequence;
        let mut searchable = entry.content.clone();
        if let Some(trace) = &entry.tool_trace {
            searchable.push(' ');
            searchable.push_str(&trace.tool_name);
            searchable.push(' ');
            searchable.push_str(&trace.arguments_or_output_json);
        }
        for tag in &entry.tags {
            searchable.push(' ');
            searchable.push_str(tag);
        }
        let terms = tokenize_multilingual(&searchable);
        self.total_indexed_tokens_len = self.total_indexed_tokens_len.saturating_add(terms.len());
        for term in terms {
            *self
                .term_postings
                .entry(term)
                .or_default()
                .entry(seq)
                .or_insert(0) += 1;
        }

        self.seq_by_id.insert(entry.id.clone(), seq);
        self.seqs_by_session
            .entry(entry.session_id.clone())
            .or_default()
            .push(seq);
        self.temporal_index.insert((entry.timestamp_ms, seq));
        self.entries_by_seq.insert(seq, entry);
    }

    pub fn get_by_id(&self, id: &RecallEntryId) -> Option<&RecallEntry> {
        let seq = self.seq_by_id.get(id)?;
        self.entries_by_seq.get(seq)
    }

    pub fn get_by_sequence(&self, seq: u64) -> Option<&RecallEntry> {
        self.entries_by_seq.get(&seq)
    }

    /// Returns all entries currently resident or pinned in the active working context window.
    pub fn active_window_entries(&self) -> Vec<&RecallEntry> {
        self.entries_by_seq
            .values()
            .filter(|e| e.residency.is_in_active_window())
            .collect()
    }

    /// Total estimated tokens across all currently resident and pinned entries.
    pub fn active_window_tokens(&self) -> usize {
        self.entries_by_seq
            .values()
            .filter(|e| e.residency.is_in_active_window())
            .map(|e| e.token_count)
            .sum()
    }

    /// Returns entries belonging to `session_id` ordered chronologically.
    pub fn entries_for_session(&self, session_id: &SessionId) -> Vec<&RecallEntry> {
        let Some(seqs) = self.seqs_by_session.get(session_id) else {
            return Vec::new();
        };
        seqs.iter()
            .filter_map(|seq| self.entries_by_seq.get(seq))
            .collect()
    }

    /// Returns surrounding episodic turns within `[seq - before, seq + after]` inside the same session.
    pub fn surrounding_context_window(
        &self,
        center_id: &RecallEntryId,
        before: usize,
        after: usize,
    ) -> Result<Vec<&RecallEntry>, CognitiveMemoryError> {
        let &center_seq = self
            .seq_by_id
            .get(center_id)
            .ok_or_else(|| CognitiveMemoryError::RecallEntryNotFound(center_id.0.clone()))?;
        let center_entry = self
            .entries_by_seq
            .get(&center_seq)
            .ok_or_else(|| CognitiveMemoryError::RecallEntryNotFound(center_id.0.clone()))?;

        let sess_seqs = self
            .seqs_by_session
            .get(&center_entry.session_id)
            .ok_or_else(|| {
                CognitiveMemoryError::SessionNotFound(center_entry.session_id.0.clone())
            })?;

        let pos = sess_seqs.binary_search(&center_seq).unwrap_or_else(|idx| idx);
        let start = pos.saturating_sub(before);
        let end = (pos + after + 1).min(sess_seqs.len());
        Ok(sess_seqs[start..end]
            .iter()
            .filter_map(|s| self.entries_by_seq.get(s))
            .collect())
    }

    /// Transitions an entry's working-memory residency status and optionally links a summary node.
    pub fn update_residency(
        &mut self,
        id: &RecallEntryId,
        new_status: ResidencyStatus,
        parent_summary: Option<SummaryNodeId>,
    ) -> Result<(), CognitiveMemoryError> {
        let &seq = self
            .seq_by_id
            .get(id)
            .ok_or_else(|| CognitiveMemoryError::RecallEntryNotFound(id.0.clone()))?;
        let entry = self
            .entries_by_seq
            .get_mut(&seq)
            .ok_or_else(|| CognitiveMemoryError::RecallEntryNotFound(id.0.clone()))?;
        entry.residency = new_status;
        if parent_summary.is_some() {
            entry.parent_summary_id = parent_summary;
        }
        Ok(())
    }

    /// MemGPT `conversation_search_by_date`: scans the temporal B-tree index in `O(log N + K)`.
    pub fn search_by_date(
        &self,
        window: TimeWindow,
        session_filter: Option<&SessionId>,
        limit: usize,
    ) -> Vec<&RecallEntry> {
        let lower_ts = window.start_ms.unwrap_or(i64::MIN);
        let upper_ts = window.end_ms.unwrap_or(i64::MAX);
        let mut results = Vec::new();
        for &(_ts, seq) in self
            .temporal_index
            .range((lower_ts, 0)..=(upper_ts, u64::MAX))
        {
            if let Some(entry) = self.entries_by_seq.get(&seq) {
                if let Some(sess) = session_filter
                    && &entry.session_id != sess
                {
                    continue;
                }
                results.push(entry);
                if results.len() >= limit.max(1) {
                    break;
                }
            }
        }
        results
    }

    /// MemGPT `conversation_search`: executes BM25-inspired multilingual lexical retrieval combined
    /// with phrase match boost, recency score, and importance weight.
    pub fn search(&self, query: &RecallSearchQuery) -> Vec<RecallSearchHit> {
        if self.entries_by_seq.is_empty() {
            return Vec::new();
        }
        let n_docs = self.entries_by_seq.len() as f64;
        let avg_dl = (self.total_indexed_tokens_len as f64 / n_docs).max(1.0);
        let max_ts = self
            .temporal_index
            .iter()
            .next_back()
            .map(|(ts, _)| *ts)
            .unwrap_or(1);
        let min_ts = self
            .temporal_index
            .iter()
            .next()
            .map(|(ts, _)| *ts)
            .unwrap_or(0);
        let ts_span = (max_ts - min_ts).max(1) as f64;

        let query_terms: Vec<String> = query
            .query_text
            .as_deref()
            .map(tokenize_multilingual)
            .unwrap_or_default();
        let raw_phrase = query
            .query_text
            .as_deref()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| s.len() >= 3);

        // Candidate sequence filtering
        let candidate_seqs: Vec<u64> = if !query_terms.is_empty() {
            let mut union_seqs = BTreeSet::new();
            for term in &query_terms {
                if let Some(postings) = self.term_postings.get(term) {
                    union_seqs.extend(postings.keys().copied());
                }
            }
            union_seqs.into_iter().collect()
        } else {
            self.entries_by_seq.keys().copied().collect()
        };

        let k1 = 1.2_f64;
        let b = 0.75_f64;
        let mut hits = Vec::new();

        for seq in candidate_seqs {
            let Some(entry) = self.entries_by_seq.get(&seq) else {
                continue;
            };
            if !matches_filters(entry, query) {
                continue;
            }

            let mut bm25 = 0.0_f64;
            let mut matched_terms = Vec::new();
            let doc_len = (entry.token_count as f64).max(1.0);

            for term in &query_terms {
                if let Some(postings) = self.term_postings.get(term)
                    && let Some(&tf_raw) = postings.get(&seq)
                {
                    let df = postings.len() as f64;
                    let idf = ((n_docs - df + 0.5) / (df + 0.5) + 1.0).ln();
                    let tf = tf_raw as f64;
                    let denom = tf + k1 * (1.0 - b + b * (doc_len / avg_dl));
                    bm25 += idf * ((tf * (k1 + 1.0)) / denom);
                    if !matched_terms.contains(term) {
                        matched_terms.push(term.clone());
                    }
                }
            }

            if !query_terms.is_empty() && matched_terms.is_empty() {
                continue;
            }

            if let Some(phrase) = &raw_phrase
                && entry.content.to_lowercase().contains(phrase)
            {
                bm25 += 1.75;
            }

            let recency = ((entry.timestamp_ms - min_ts).max(0) as f64 / ts_span).clamp(0.0, 1.0);
            let combined = if query_terms.is_empty() {
                0.70 * recency + 0.30 * entry.importance
            } else {
                bm25 + 0.35 * recency + 0.25 * entry.importance
            };

            let snippet = build_highlighted_snippet(&entry.content, &matched_terms, 140);
            hits.push(RecallSearchHit {
                entry: entry.clone(),
                score: combined,
                lexical_score: bm25,
                recency_score: recency,
                matched_terms,
                snippet,
            });
        }

        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.entry.sequence.cmp(&a.entry.sequence))
        });
        hits.truncate(query.limit.max(1));
        hits
    }

    /// Formats active working-window Recall entries into a chronological conversation transcript.
    pub fn format_active_transcript(&self) -> String {
        let mut out = String::new();
        use std::fmt::Write as _;
        for entry in self.active_window_entries() {
            let pin_badge = if entry.residency == ResidencyStatus::Pinned {
                " [PINNED]"
            } else {
                ""
            };
            let _ = writeln!(
                &mut out,
                "[{} | #{} | {}{}] {}",
                format_epoch_ms_iso(entry.timestamp_ms),
                entry.sequence,
                entry.role.as_str(),
                pin_badge,
                entry.content
            );
        }
        out
    }
}

fn matches_filters(entry: &RecallEntry, query: &RecallSearchQuery) -> bool {
    match entry.residency {
        ResidencyStatus::Resident | ResidencyStatus::Pinned if !query.include_resident => {
            return false;
        }
        ResidencyStatus::Evicted if !query.include_evicted => return false,
        _ => {}
    }
    if let Some(sess) = &query.session_id
        && &entry.session_id != sess
    {
        return false;
    }
    if let Some(roles) = &query.roles
        && !roles.contains(&entry.role)
    {
        return false;
    }
    if let Some(win) = &query.time_window
        && !win.contains(entry.timestamp_ms)
    {
        return false;
    }
    for req_tag in &query.required_tags {
        if !entry.tags.iter().any(|t| t.eq_ignore_ascii_case(req_tag)) {
            return false;
        }
    }
    true
}

fn build_highlighted_snippet(content: &str, matched_terms: &[String], max_chars: usize) -> String {
    if content.is_empty() {
        return String::new();
    }
    let lower = content.to_lowercase();
    let first_hit_char = matched_terms
        .iter()
        .filter_map(|term| lower.find(term))
        .min()
        .map(|byte_idx| lower[..byte_idx].chars().count())
        .unwrap_or(0);

    let chars: Vec<char> = content.chars().collect();
    if chars.len() <= max_chars {
        return content.replace('\n', " ");
    }
    let half = max_chars / 2;
    let start = first_hit_char.saturating_sub(half);
    let end = (start + max_chars).min(chars.len());
    let adjusted_start = end.saturating_sub(max_chars);

    let mut snippet = String::with_capacity(max_chars + 8);
    if adjusted_start > 0 {
        snippet.push_str("...");
    }
    for &ch in &chars[adjusted_start..end] {
        if ch == '\n' || ch == '\r' {
            snippet.push(' ');
        } else {
            snippet.push(ch);
        }
    }
    if end < chars.len() {
        snippet.push_str("...");
    }
    snippet
}
