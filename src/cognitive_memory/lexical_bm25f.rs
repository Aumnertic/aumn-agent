//! Multi-Field BM25F + Jieba CJK + Character N-Gram Inverted Index with Positional Proximity
//! Boosting and SQLite Snapshot Persistence.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::types::{CognitiveMemoryError, is_cjk_or_kana_or_hangul, tokenize_multilingual};

/// Structured multi-field text payload indexed by `Bm25fLexicalIndex`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LexicalDocument {
    pub doc_id: String,
    pub title: String,
    pub body: String,
    pub tags_text: String,
    pub entities_text: String,
}

impl LexicalDocument {
    pub fn new(doc_id: impl Into<String>, title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            doc_id: doc_id.into(),
            title: title.into(),
            body: body.into(),
            tags_text: String::new(),
            entities_text: String::new(),
        }
    }

    pub fn with_tags_and_entities(
        mut self,
        tags_text: impl Into<String>,
        entities_text: impl Into<String>,
    ) -> Self {
        self.tags_text = tags_text.into();
        self.entities_text = entities_text.into();
        self
    }
}

/// Hyperparameters for multi-field BM25F scoring and character n-gram fallback fusion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bm25fConfig {
    pub k1: f64,
    /// Per-field boost weights `[title, body, tags, entities]`.
    pub field_weights: [f64; 4],
    /// Per-field length normalization parameters `b_f` in `[0.0, 1.0]`.
    pub field_b: [f64; 4],
    /// Blend multiplier applied to character n-gram BM25 scores relative to word BM25F scores.
    pub char_ngram_weight: f64,
    /// Additive score bonus awarded when consecutive query terms appear adjacent in `body` or `title`.
    pub phrase_adjacency_boost: f64,
}

impl Default for Bm25fConfig {
    fn default() -> Self {
        Self {
            k1: 1.25,
            field_weights: [2.4, 1.0, 1.8, 2.0],
            field_b: [0.55, 0.75, 0.35, 0.40],
            char_ngram_weight: 0.32,
            phrase_adjacency_boost: 0.85,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FieldTermPosting {
    tf_by_field: [u32; 4],
    body_positions: Vec<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredDocStats {
    doc_id: String,
    field_lengths: [u32; 4],
    ngram_count: u32,
    word_set: BTreeSet<String>,
}

/// Ranked hit emitted by `Bm25fLexicalIndex::search`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LexicalSearchHit {
    pub doc_id: String,
    pub total_score: f64,
    pub word_bm25f_score: f64,
    pub ngram_score: f64,
    pub phrase_bonus: f64,
    pub matched_terms: Vec<String>,
}

/// Pure-Rust multi-field BM25F + Jieba CJK + character n-gram inverted index.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bm25fLexicalIndex {
    config: Bm25fConfig,
    next_internal_id: u32,
    docs: BTreeMap<u32, StoredDocStats>,
    external_to_internal: BTreeMap<String, u32>,
    word_postings: BTreeMap<String, BTreeMap<u32, FieldTermPosting>>,
    ngram_postings: BTreeMap<String, BTreeMap<u32, u32>>,
    total_field_lengths: [u64; 4],
    total_ngram_lengths: u64,
}

impl Default for Bm25fLexicalIndex {
    fn default() -> Self {
        Self::new(Bm25fConfig::default())
    }
}

impl Bm25fLexicalIndex {
    pub fn new(config: Bm25fConfig) -> Self {
        Self {
            config,
            next_internal_id: 1,
            docs: BTreeMap::new(),
            external_to_internal: BTreeMap::new(),
            word_postings: BTreeMap::new(),
            ngram_postings: BTreeMap::new(),
            total_field_lengths: [0; 4],
            total_ngram_lengths: 0,
        }
    }

    pub fn config(&self) -> &Bm25fConfig {
        &self.config
    }

    pub fn document_count(&self) -> usize {
        self.docs.len()
    }

    pub fn vocabulary_size(&self) -> usize {
        self.word_postings.len()
    }

    pub fn ngram_vocabulary_size(&self) -> usize {
        self.ngram_postings.len()
    }

    /// Returns the indexed Jieba word token set for `doc_id` (used by MMR Jaccard diversity).
    pub fn document_terms(&self, doc_id: &str) -> Option<&BTreeSet<String>> {
        let &iid = self.external_to_internal.get(doc_id)?;
        self.docs.get(&iid).map(|d| &d.word_set)
    }

    /// Upserts `doc` into both the multi-field word inverted index and the character n-gram index.
    pub fn upsert_document(&mut self, doc: &LexicalDocument) {
        if self.external_to_internal.contains_key(&doc.doc_id) {
            self.remove_document(&doc.doc_id);
        }

        let iid = self.next_internal_id;
        self.next_internal_id = self.next_internal_id.saturating_add(1);

        let fields = [&doc.title, &doc.body, &doc.tags_text, &doc.entities_text];
        let mut field_lengths = [0u32; 4];
        let mut per_term: BTreeMap<String, FieldTermPosting> = BTreeMap::new();
        let mut word_set = BTreeSet::new();

        for (f_idx, &field_text) in fields.iter().enumerate() {
            let tokens = tokenize_multilingual(field_text);
            field_lengths[f_idx] = tokens.len() as u32;
            self.total_field_lengths[f_idx] = self.total_field_lengths[f_idx]
                .saturating_add(tokens.len() as u64);

            for (pos, tok) in tokens.into_iter().enumerate() {
                word_set.insert(tok.clone());
                let entry = per_term.entry(tok).or_default();
                entry.tf_by_field[f_idx] = entry.tf_by_field[f_idx].saturating_add(1);
                if f_idx == 1 && entry.body_positions.len() < 256 {
                    entry.body_positions.push(pos as u32);
                }
            }
        }

        for (term, posting) in per_term {
            self.word_postings
                .entry(term)
                .or_default()
                .insert(iid, posting);
        }

        let combined_for_ngrams = format!("{} {}", doc.title, doc.body);
        let ngrams = extract_character_ngrams(&combined_for_ngrams);
        let ngram_count = ngrams.len() as u32;
        self.total_ngram_lengths = self
            .total_ngram_lengths
            .saturating_add(u64::from(ngram_count));

        let mut ngram_tf: BTreeMap<String, u32> = BTreeMap::new();
        for ng in ngrams {
            *ngram_tf.entry(ng).or_insert(0) += 1;
        }
        for (ng, tf) in ngram_tf {
            self.ngram_postings.entry(ng).or_default().insert(iid, tf);
        }

        self.external_to_internal.insert(doc.doc_id.clone(), iid);
        self.docs.insert(
            iid,
            StoredDocStats {
                doc_id: doc.doc_id.clone(),
                field_lengths,
                ngram_count,
                word_set,
            },
        );
    }

    /// Removes `doc_id` from all posting lists and decrements corpus field-length totals.
    pub fn remove_document(&mut self, doc_id: &str) -> bool {
        let Some(iid) = self.external_to_internal.remove(doc_id) else {
            return false;
        };
        let Some(stats) = self.docs.remove(&iid) else {
            return false;
        };

        for f_idx in 0..4 {
            self.total_field_lengths[f_idx] = self.total_field_lengths[f_idx]
                .saturating_sub(u64::from(stats.field_lengths[f_idx]));
        }
        self.total_ngram_lengths = self
            .total_ngram_lengths
            .saturating_sub(u64::from(stats.ngram_count));

        for term in &stats.word_set {
            if let Some(postings) = self.word_postings.get_mut(term) {
                postings.remove(&iid);
                if postings.is_empty() {
                    self.word_postings.remove(term);
                }
            }
        }

        self.ngram_postings.retain(|_, map| {
            map.remove(&iid);
            !map.is_empty()
        });
        true
    }

    /// Executes BM25F multi-field word scoring blended with character n-gram fallback and
    /// positional bigram adjacency bonus.
    pub fn search(
        &self,
        query: &str,
        allowed_doc_ids: Option<&BTreeSet<String>>,
        top_k: usize,
    ) -> Vec<LexicalSearchHit> {
        if self.docs.is_empty() || query.trim().is_empty() || top_k == 0 {
            return Vec::new();
        }

        let n_docs = self.docs.len() as f64;
        let mut avg_fl = [1.0_f64; 4];
        for f_idx in 0..4 {
            avg_fl[f_idx] = (self.total_field_lengths[f_idx] as f64 / n_docs).max(1.0);
        }
        let avg_ng_len = (self.total_ngram_lengths as f64 / n_docs).max(1.0);

        let query_terms = tokenize_multilingual(query);
        let mut unique_query_terms = Vec::new();
        for t in &query_terms {
            if !unique_query_terms.contains(t) {
                unique_query_terms.push(t.clone());
            }
        }
        let query_ngrams = extract_unique_ngrams(query);

        let mut word_scores: BTreeMap<u32, f64> = BTreeMap::new();
        let mut matched_by_doc: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        let k1 = self.config.k1.max(0.1);

        // 1. Multi-field BM25F pseudo-frequency accumulation
        for term in &unique_query_terms {
            let Some(postings) = self.word_postings.get(term) else {
                continue;
            };
            let df = postings.len() as f64;
            let idf = ((n_docs - df + 0.5) / (df + 0.5) + 1.0).ln();

            for (&iid, fp) in postings {
                let Some(doc_stats) = self.docs.get(&iid) else {
                    continue;
                };
                if let Some(allowed) = allowed_doc_ids
                    && !allowed.contains(&doc_stats.doc_id)
                {
                    continue;
                }

                let mut pseudo_tf = 0.0_f64;
                for f_idx in 0..4 {
                    let tf_f = fp.tf_by_field[f_idx] as f64;
                    if tf_f > 0.0 {
                        let b_f = self.config.field_b[f_idx];
                        let dl_f = doc_stats.field_lengths[f_idx] as f64;
                        let norm_f = (1.0 - b_f) + b_f * (dl_f / avg_fl[f_idx]);
                        pseudo_tf += self.config.field_weights[f_idx] * (tf_f / norm_f.max(0.1));
                    }
                }
                if pseudo_tf > 0.0 {
                    let term_bm25f = idf * (pseudo_tf / (k1 + pseudo_tf));
                    *word_scores.entry(iid).or_insert(0.0) += term_bm25f;
                    matched_by_doc
                        .entry(iid)
                        .or_default()
                        .push(term.clone());
                }
            }
        }

        // 2. Character n-gram BM25 channel
        let mut ngram_scores: BTreeMap<u32, f64> = BTreeMap::new();
        if self.config.char_ngram_weight > 0.0 {
            for ng in &query_ngrams {
                let Some(postings) = self.ngram_postings.get(ng) else {
                    continue;
                };
                let df = postings.len() as f64;
                let idf = ((n_docs - df + 0.5) / (df + 0.5) + 1.0).ln();
                for (&iid, &tf_raw) in postings {
                    let Some(doc_stats) = self.docs.get(&iid) else {
                        continue;
                    };
                    if let Some(allowed) = allowed_doc_ids
                        && !allowed.contains(&doc_stats.doc_id)
                    {
                        continue;
                    }
                    let tf = tf_raw as f64;
                    let dl = doc_stats.ngram_count as f64;
                    let denom = tf + k1 * (0.35 + 0.65 * (dl / avg_ng_len));
                    let ng_score = idf * ((tf * (k1 + 1.0)) / denom);
                    *ngram_scores.entry(iid).or_insert(0.0) += ng_score;
                }
            }
        }

        let ng_norm = (query_ngrams.len().max(1) as f64).sqrt();
        let mut candidate_iids: BTreeSet<u32> = word_scores.keys().copied().collect();
        candidate_iids.extend(ngram_scores.keys().copied());

        let mut hits = Vec::with_capacity(candidate_iids.len());
        for iid in candidate_iids {
            let Some(doc_stats) = self.docs.get(&iid) else {
                continue;
            };
            let w_score = *word_scores.get(&iid).unwrap_or(&0.0);
            let raw_ng = *ngram_scores.get(&iid).unwrap_or(&0.0) / ng_norm;
            let ng_contrib = self.config.char_ngram_weight * raw_ng;
            let phrase_bonus = self.compute_phrase_proximity_bonus(iid, &query_terms);
            let total = w_score + ng_contrib + phrase_bonus;
            if total <= 1e-9 {
                continue;
            }
            hits.push(LexicalSearchHit {
                doc_id: doc_stats.doc_id.clone(),
                total_score: total,
                word_bm25f_score: w_score,
                ngram_score: ng_contrib,
                phrase_bonus,
                matched_terms: matched_by_doc.remove(&iid).unwrap_or_default(),
            });
        }

        hits.sort_by(|a, b| {
            b.total_score
                .total_cmp(&a.total_score)
                .then_with(|| a.doc_id.cmp(&b.doc_id))
        });
        hits.truncate(top_k);
        hits
    }

    fn compute_phrase_proximity_bonus(&self, iid: u32, ordered_query_terms: &[String]) -> f64 {
        if ordered_query_terms.len() < 2 || self.config.phrase_adjacency_boost <= 0.0 {
            return 0.0;
        }
        let mut adjacent_pairs = 0usize;
        for pair in ordered_query_terms.windows(2) {
            let (Some(p_a), Some(p_b)) = (
                self.word_postings
                    .get(&pair[0])
                    .and_then(|m| m.get(&iid)),
                self.word_postings
                    .get(&pair[1])
                    .and_then(|m| m.get(&iid)),
            ) else {
                continue;
            };
            if has_near_position(&p_a.body_positions, &p_b.body_positions, 2) {
                adjacent_pairs += 1;
            }
        }
        if adjacent_pairs == 0 {
            0.0
        } else {
            self.config.phrase_adjacency_boost * (adjacent_pairs as f64)
        }
    }

    /// Persists this BM25F inverted index snapshot into a SQLite `BLOB` row (`cm_lexical_blobs`).
    pub fn save_to_sqlite(
        &self,
        conn: &Connection,
        index_name: &str,
    ) -> Result<(), CognitiveMemoryError> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS cm_lexical_blobs (
                index_name  TEXT PRIMARY KEY,
                doc_count   INTEGER NOT NULL,
                vocab_size  INTEGER NOT NULL,
                payload     BLOB NOT NULL
            );
            "#,
        )?;
        let payload = serde_json::to_vec(self)?;
        conn.execute(
            r#"
            INSERT OR REPLACE INTO cm_lexical_blobs (index_name, doc_count, vocab_size, payload)
            VALUES (?1, ?2, ?3, ?4)
            "#,
            params![
                index_name,
                self.document_count() as i64,
                self.vocabulary_size() as i64,
                payload,
            ],
        )?;
        Ok(())
    }

    /// Restores a `Bm25fLexicalIndex` from `cm_lexical_blobs` if present.
    pub fn load_from_sqlite(
        conn: &Connection,
        index_name: &str,
    ) -> Result<Option<Self>, CognitiveMemoryError> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS cm_lexical_blobs (
                index_name  TEXT PRIMARY KEY,
                doc_count   INTEGER NOT NULL,
                vocab_size  INTEGER NOT NULL,
                payload     BLOB NOT NULL
            );
            "#,
        )?;
        let payload: Option<Vec<u8>> = conn
            .query_row(
                "SELECT payload FROM cm_lexical_blobs WHERE index_name = ?1",
                params![index_name],
                |row| row.get(0),
            )
            .optional()?;
        match payload {
            Some(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            None => Ok(None),
        }
    }
}

fn has_near_position(pos_a: &[u32], pos_b: &[u32], max_gap: u32) -> bool {
    let mut i = 0usize;
    let mut j = 0usize;
    while i < pos_a.len() && j < pos_b.len() {
        let a = pos_a[i];
        let b = pos_b[j];
        if b > a && b - a <= max_gap {
            return true;
        }
        if a < b {
            i += 1;
        } else {
            j += 1;
        }
    }
    false
}

/// Extracts overlapping character 3-grams for Latin/identifier runs and 2-grams for CJK runs.
pub fn extract_character_ngrams(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut latin_buf: Vec<char> = Vec::new();
    let mut cjk_buf: Vec<char> = Vec::new();

    let flush_latin = |buf: &mut Vec<char>, dest: &mut Vec<String>| {
        if buf.len() >= 3 {
            for win in buf.windows(3) {
                let s: String = win.iter().collect();
                dest.push(s);
            }
        }
        buf.clear();
    };
    let flush_cjk = |buf: &mut Vec<char>, dest: &mut Vec<String>| {
        if buf.len() >= 2 {
            for win in buf.windows(2) {
                let s: String = win.iter().collect();
                dest.push(s);
            }
        } else if buf.len() == 1 {
            dest.push(buf[0].to_string());
        }
        buf.clear();
    };

    for ch in text.chars() {
        if is_cjk_or_kana_or_hangul(ch) {
            flush_latin(&mut latin_buf, &mut out);
            cjk_buf.push(ch);
        } else if ch.is_alphanumeric() || ch == '_' {
            flush_cjk(&mut cjk_buf, &mut out);
            for lc in ch.to_lowercase() {
                latin_buf.push(lc);
            }
        } else {
            flush_latin(&mut latin_buf, &mut out);
            flush_cjk(&mut cjk_buf, &mut out);
        }
    }
    flush_latin(&mut latin_buf, &mut out);
    flush_cjk(&mut cjk_buf, &mut out);
    out
}

fn extract_unique_ngrams(text: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for ng in extract_character_ngrams(text) {
        if seen.insert(ng.clone()) {
            out.push(ng);
        }
    }
    out
}
