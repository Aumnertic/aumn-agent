//! Lossless Content-Addressed Archive Vault & BM25 On-Demand Recall Engine.
//!
//! Stores compacted conversation spans verbatim (in-memory with optional SQLite durable
//! persistence via `rusqlite`) and emits compact [`ArchivePointer`] blocks into the active
//! transcript so any elided turn, file edit, or tool output can be recalled losslessly on demand.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use regex::Regex;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::context_engine::types::{ContentPart, ContextMessage};
use crate::context_engine::{ContextEngineError, Result};

/// Expandable recall handle injected into compacted transcripts in place of folded message spans.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivePointer {
    pub archive_id: String,
    pub start_turn: usize,
    pub end_turn: usize,
    pub message_count: usize,
    pub original_tokens: usize,
    pub sha256_hex: String,
    pub touched_files: Vec<String>,
    pub invoked_tools: Vec<String>,
    pub top_keywords: Vec<String>,
    pub summary: String,
}

impl ArchivePointer {
    /// Converts this pointer into a first-class [`ContentPart::ArchiveReference`] block.
    pub fn to_content_part(&self) -> ContentPart {
        ContentPart::ArchiveReference {
            archive_id: self.archive_id.clone(),
            start_turn: self.start_turn,
            end_turn: self.end_turn,
            original_tokens: self.original_tokens,
            summary: self.summary.clone(),
            touched_files: self.touched_files.clone(),
        }
    }

    /// Renders an XML-tagged inline recall marker suitable for compaction summaries.
    pub fn render_inline_tag(&self) -> String {
        let files_attr = if self.touched_files.is_empty() {
            String::new()
        } else {
            format!(" files=\"{}\"", self.touched_files.join(","))
        };
        let tools_attr = if self.invoked_tools.is_empty() {
            String::new()
        } else {
            format!(" tools=\"{}\"", self.invoked_tools.join(","))
        };
        format!(
            "<archive_pointer id=\"{}\" turns=\"{}..={}\" messages=\"{}\" tokens=\"{}\"{files_attr}{tools_attr}>{}</archive_pointer>",
            self.archive_id,
            self.start_turn,
            self.end_turn,
            self.message_count,
            self.original_tokens,
            self.summary
        )
    }
}

/// Complete verbatim record stored inside [`ArchiveVault`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArchivedSpanRecord {
    pub pointer: ArchivePointer,
    pub archived_unix_ms: u64,
    pub messages: Vec<ContextMessage>,
}

/// Ranked BM25 search hit returned by [`ArchiveVault::search_bm25`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecallQueryHit {
    pub archive_id: String,
    pub bm25_score: f64,
    pub matched_terms: Vec<String>,
    pub pointer: ArchivePointer,
}

/// Lossless archive store with Okapi BM25 inverted index and optional SQLite persistence.
pub struct ArchiveVault {
    records: BTreeMap<String, ArchivedSpanRecord>,
    term_freqs: BTreeMap<String, BTreeMap<String, usize>>,
    doc_lengths: BTreeMap<String, usize>,
    file_path_re: Regex,
    sqlite_conn: Option<Connection>,
}

impl std::fmt::Debug for ArchiveVault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveVault")
            .field("archived_spans", &self.records.len())
            .field("sqlite_backed", &self.sqlite_conn.is_some())
            .finish()
    }
}

impl Default for ArchiveVault {
    fn default() -> Self {
        Self::new_in_memory()
    }
}

impl ArchiveVault {
    /// Creates an in-memory archive vault.
    pub fn new_in_memory() -> Self {
        Self {
            records: BTreeMap::new(),
            term_freqs: BTreeMap::new(),
            doc_lengths: BTreeMap::new(),
            file_path_re: compile_file_path_regex(),
            sqlite_conn: None,
        }
    }

    /// Opens or initializes a SQLite-backed durable archive vault at `db_path`, preloading existing spans.
    pub fn open_sqlite(db_path: &Path) -> Result<Self> {
        let conn = Connection::open(db_path).map_err(|e| ContextEngineError::SerializationError {
            reason: format!("open sqlite archive vault {}: {e}", db_path.display()),
        })?;
        Self::init_with_connection(conn)
    }

    /// Opens an isolated SQLite `:memory:` vault (useful for transactional durability verification).
    pub fn open_sqlite_in_memory() -> Result<Self> {
        let conn =
            Connection::open_in_memory().map_err(|e| ContextEngineError::SerializationError {
                reason: format!("open in-memory sqlite archive vault: {e}"),
            })?;
        Self::init_with_connection(conn)
    }

    fn init_with_connection(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS context_archive_spans (
                archive_id TEXT PRIMARY KEY,
                start_turn INTEGER NOT NULL,
                end_turn INTEGER NOT NULL,
                original_tokens INTEGER NOT NULL,
                sha256_hex TEXT NOT NULL,
                archived_unix_ms INTEGER NOT NULL,
                record_json TEXT NOT NULL
            );",
        )
        .map_err(|e| ContextEngineError::SerializationError {
            reason: format!("initialize context_archive_spans schema: {e}"),
        })?;

        let mut vault = Self {
            records: BTreeMap::new(),
            term_freqs: BTreeMap::new(),
            doc_lengths: BTreeMap::new(),
            file_path_re: compile_file_path_regex(),
            sqlite_conn: Some(conn),
        };
        vault.reload_from_sqlite()?;
        Ok(vault)
    }

    fn reload_from_sqlite(&mut self) -> Result<()> {
        let Some(conn) = &self.sqlite_conn else {
            return Ok(());
        };
        let mut stmt = conn
            .prepare("SELECT record_json FROM context_archive_spans ORDER BY start_turn ASC")
            .map_err(|e| ContextEngineError::SerializationError {
                reason: format!("prepare sqlite archive reload: {e}"),
            })?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| ContextEngineError::SerializationError {
                reason: format!("query sqlite archive spans: {e}"),
            })?;

        let mut loaded = Vec::new();
        for row_res in rows {
            let json_str = row_res.map_err(|e| ContextEngineError::SerializationError {
                reason: format!("read sqlite archive row: {e}"),
            })?;
            let rec: ArchivedSpanRecord = serde_json::from_str(&json_str).map_err(|e| {
                ContextEngineError::SerializationError {
                    reason: format!("deserialize sqlite archive record: {e}"),
                }
            })?;
            loaded.push(rec);
        }
        drop(stmt);

        for rec in loaded {
            self.index_record_in_memory(rec);
        }
        Ok(())
    }

    /// Number of archived conversation spans stored in the vault.
    pub fn span_count(&self) -> usize {
        self.records.len()
    }

    /// Total number of verbatim [`ContextMessage`] objects preserved across all archived spans.
    pub fn total_archived_messages(&self) -> usize {
        self.records.values().map(|r| r.messages.len()).sum()
    }

    /// Checks whether `archive_id` exists in the vault.
    pub fn contains(&self, archive_id: &str) -> bool {
        self.records.contains_key(archive_id)
    }

    /// Archives a non-empty message slice verbatim and returns its deterministic [`ArchivePointer`].
    pub fn archive_span(
        &mut self,
        messages: &[ContextMessage],
        original_tokens: usize,
        summary: impl Into<String>,
        archived_unix_ms: u64,
    ) -> Result<ArchivePointer> {
        if messages.is_empty() {
            return Err(ContextEngineError::IntegrityViolation {
                details: "cannot archive an empty message span".to_owned(),
            });
        }

        let serialized_messages =
            serde_json::to_string(messages).map_err(|e| ContextEngineError::SerializationError {
                reason: e.to_string(),
            })?;
        let sha256_hex = compute_sha256_hex(serialized_messages.as_bytes());
        let archive_id = format!("arc_{}", &sha256_hex[..20]);

        if let Some(existing) = self.records.get(&archive_id) {
            return Ok(existing.pointer.clone());
        }

        let start_turn = messages.iter().map(|m| m.turn_index).min().unwrap_or(0);
        let end_turn = messages.iter().map(|m| m.turn_index).max().unwrap_or(0);
        let (touched_files, invoked_tools, top_keywords) = self.extract_span_facets(messages);

        let pointer = ArchivePointer {
            archive_id: archive_id.clone(),
            start_turn,
            end_turn,
            message_count: messages.len(),
            original_tokens,
            sha256_hex: sha256_hex.clone(),
            touched_files,
            invoked_tools,
            top_keywords,
            summary: summary.into(),
        };

        let record = ArchivedSpanRecord {
            pointer: pointer.clone(),
            archived_unix_ms,
            messages: messages.to_vec(),
        };

        self.persist_to_sqlite(&record)?;
        self.index_record_in_memory(record);
        Ok(pointer)
    }

    /// Expands an [`ArchivePointer`] ID back into its original verbatim [`ContextMessage`] sequence.
    pub fn expand_by_id(&self, archive_id: &str) -> Result<Vec<ContextMessage>> {
        self.records
            .get(archive_id)
            .map(|r| r.messages.clone())
            .ok_or_else(|| ContextEngineError::ArtifactNotFound {
                artifact_id: archive_id.to_owned(),
            })
    }

    /// Expands at most `max_messages` from `archive_id`, returning `(messages, has_more_truncated)`.
    pub fn expand_budgeted(
        &self,
        archive_id: &str,
        max_messages: usize,
    ) -> Result<(Vec<ContextMessage>, bool)> {
        let all = self.expand_by_id(archive_id)?;
        let cap = max_messages.max(1);
        if all.len() <= cap {
            Ok((all, false))
        } else {
            Ok((all.into_iter().take(cap).collect(), true))
        }
    }

    /// Finds all archived span pointers touching a file path matching `path_substring`.
    pub fn recall_by_file_path(&self, path_substring: &str) -> Vec<ArchivePointer> {
        let needle = path_substring.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        self.records
            .values()
            .filter(|rec| {
                rec.pointer
                    .touched_files
                    .iter()
                    .any(|f| f.to_ascii_lowercase().contains(&needle))
            })
            .map(|rec| rec.pointer.clone())
            .collect()
    }

    /// Finds all archived span pointers overlapping `[turn_start..=turn_end]`.
    pub fn recall_turn_range(&self, turn_start: usize, turn_end: usize) -> Vec<ArchivePointer> {
        self.records
            .values()
            .filter(|rec| rec.pointer.end_turn >= turn_start && rec.pointer.start_turn <= turn_end)
            .map(|rec| rec.pointer.clone())
            .collect()
    }

    /// Ranks archived spans against `query` using Okapi BM25 (`k1 = 1.5, b = 0.75`).
    pub fn search_bm25(&self, query: &str, top_k: usize) -> Vec<RecallQueryHit> {
        if self.records.is_empty() || top_k == 0 {
            return Vec::new();
        }
        let query_terms = tokenize_index_terms(query);
        if query_terms.is_empty() {
            return Vec::new();
        }

        let n_docs = self.records.len() as f64;
        let total_len: usize = self.doc_lengths.values().sum();
        let avg_dl = ((total_len as f64) / n_docs).max(1.0);
        let k1 = 1.5_f64;
        let b = 0.75_f64;

        let mut unique_q: Vec<String> = query_terms;
        unique_q.sort();
        unique_q.dedup();

        let mut hits = Vec::new();
        for (arc_id, rec) in &self.records {
            let Some(doc_tf) = self.term_freqs.get(arc_id) else {
                continue;
            };
            let dl = self.doc_lengths.get(arc_id).copied().unwrap_or(1) as f64;
            let mut score = 0.0_f64;
            let mut matched = Vec::new();

            for term in &unique_q {
                let tf = doc_tf.get(term).copied().unwrap_or(0);
                if tf == 0 {
                    continue;
                }
                let df = self
                    .term_freqs
                    .values()
                    .filter(|m| m.contains_key(term))
                    .count() as f64;
                let idf = ((n_docs - df + 0.5) / (df + 0.5) + 1.0).ln();
                let tf_f = tf as f64;
                let denom = tf_f + k1 * (1.0 - b + b * (dl / avg_dl));
                score += idf * ((tf_f * (k1 + 1.0)) / denom);
                matched.push(term.clone());
            }

            if score > 0.0 {
                hits.push(RecallQueryHit {
                    archive_id: arc_id.clone(),
                    bm25_score: score,
                    matched_terms: matched,
                    pointer: rec.pointer.clone(),
                });
            }
        }

        hits.sort_by(|a, b| {
            b.bm25_score
                .total_cmp(&a.bm25_score)
                .then_with(|| a.archive_id.cmp(&b.archive_id))
        });
        hits.truncate(top_k);
        hits
    }

    /// Exports all archived records as a portable bundle for cross-session handoff packets.
    pub fn export_portable_bundle(&self) -> Vec<ArchivedSpanRecord> {
        self.records.values().cloned().collect()
    }

    /// Imports records from a handoff bundle, verifying SHA-256 content hashes before indexing.
    pub fn import_portable_bundle(&mut self, bundle: Vec<ArchivedSpanRecord>) -> Result<usize> {
        let mut imported = 0_usize;
        for rec in bundle {
            let serialized = serde_json::to_string(&rec.messages).map_err(|e| {
                ContextEngineError::SerializationError {
                    reason: e.to_string(),
                }
            })?;
            let actual_sha = compute_sha256_hex(serialized.as_bytes());
            if actual_sha != rec.pointer.sha256_hex {
                return Err(ContextEngineError::IntegrityViolation {
                    details: format!(
                        "SHA-256 mismatch importing archive span `{}`: expected {}, got {actual_sha}",
                        rec.pointer.archive_id, rec.pointer.sha256_hex
                    ),
                });
            }
            if !self.records.contains_key(&rec.pointer.archive_id) {
                self.persist_to_sqlite(&rec)?;
                self.index_record_in_memory(rec);
                imported += 1;
            }
        }
        Ok(imported)
    }

    fn persist_to_sqlite(&self, record: &ArchivedSpanRecord) -> Result<()> {
        let Some(conn) = &self.sqlite_conn else {
            return Ok(());
        };
        let record_json = serde_json::to_string(record).map_err(|e| {
            ContextEngineError::SerializationError {
                reason: e.to_string(),
            }
        })?;
        conn.execute(
            "INSERT OR REPLACE INTO context_archive_spans
             (archive_id, start_turn, end_turn, original_tokens, sha256_hex, archived_unix_ms, record_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                record.pointer.archive_id,
                record.pointer.start_turn as i64,
                record.pointer.end_turn as i64,
                record.pointer.original_tokens as i64,
                record.pointer.sha256_hex,
                record.archived_unix_ms as i64,
                record_json,
            ],
        )
        .map_err(|e| ContextEngineError::SerializationError {
            reason: format!("persist archive span to sqlite: {e}"),
        })?;
        Ok(())
    }

    fn index_record_in_memory(&mut self, record: ArchivedSpanRecord) {
        let arc_id = record.pointer.archive_id.clone();
        let mut combined_text = record.pointer.summary.clone();
        for f in &record.pointer.touched_files {
            combined_text.push(' ');
            combined_text.push_str(f);
        }
        for m in &record.messages {
            combined_text.push(' ');
            combined_text.push_str(&m.flattened_text());
        }

        let terms = tokenize_index_terms(&combined_text);
        let doc_len = terms.len().max(1);
        let mut tf_map: BTreeMap<String, usize> = BTreeMap::new();
        for t in terms {
            *tf_map.entry(t).or_insert(0) += 1;
        }

        self.doc_lengths.insert(arc_id.clone(), doc_len);
        self.term_freqs.insert(arc_id.clone(), tf_map);
        self.records.insert(arc_id, record);
    }

    fn extract_span_facets(
        &self,
        messages: &[ContextMessage],
    ) -> (Vec<String>, Vec<String>, Vec<String>) {
        let mut files = BTreeSet::new();
        let mut tools = BTreeSet::new();
        let mut word_counts: BTreeMap<String, usize> = BTreeMap::new();

        for msg in messages {
            for part in &msg.parts {
                match part {
                    ContentPart::ToolUse {
                        tool_name,
                        arguments,
                        ..
                    } => {
                        tools.insert(tool_name.clone());
                        let arg_str = serde_json::to_string(arguments).unwrap_or_default();
                        for mat in self.file_path_re.find_iter(&arg_str) {
                            files.insert(clean_path_match(mat.as_str()));
                        }
                    }
                    ContentPart::ToolResult {
                        tool_name, content, ..
                    } => {
                        if let Some(tn) = tool_name {
                            tools.insert(tn.clone());
                        }
                        for mat in self.file_path_re.find_iter(content).take(16) {
                            files.insert(clean_path_match(mat.as_str()));
                        }
                    }
                    ContentPart::DocumentChunk { source_uri, .. } => {
                        files.insert(source_uri.clone());
                    }
                    _ => {}
                }
            }

            let text = msg.flattened_text();
            for mat in self.file_path_re.find_iter(&text).take(16) {
                files.insert(clean_path_match(mat.as_str()));
            }
            for term in tokenize_index_terms(&text) {
                if term.len() >= 4 && !is_stopword(&term) {
                    *word_counts.entry(term).or_insert(0) += 1;
                }
            }
        }

        let mut ranked_words: Vec<(String, usize)> = word_counts.into_iter().collect();
        ranked_words.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let top_keywords = ranked_words.into_iter().take(10).map(|(w, _)| w).collect();

        (
            files.into_iter().take(16).collect(),
            tools.into_iter().collect(),
            top_keywords,
        )
    }
}

fn compile_file_path_regex() -> Regex {
    Regex::new(
        r"(?:[A-Za-z0-9_.-]+/)+[A-Za-z0-9_.-]+\.(?:rs|toml|json|yaml|yml|md|py|ts|tsx|js|sh|sql)",
    )
    .expect("valid file_path_re")
}

fn clean_path_match(raw: &str) -> String {
    raw.trim_matches(['"', '\'', ',', ';', ')', '(', '`'])
        .trim_start_matches("./")
        .to_owned()
}

fn compute_sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn tokenize_index_terms(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            for lower in ch.to_lowercase() {
                cur.push(lower);
            }
        } else if !cur.is_empty() {
            if cur.len() >= 2 {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.len() >= 2 {
        out.push(cur);
    }
    out
}

fn is_stopword(term: &str) -> bool {
    matches!(
        term,
        "this"
            | "that"
            | "with"
            | "from"
            | "have"
            | "will"
            | "your"
            | "what"
            | "when"
            | "where"
            | "which"
            | "there"
            | "their"
            | "about"
            | "into"
            | "true"
            | "false"
            | "null"
            | "none"
            | "some"
            | "string"
            | "object"
    )
}
