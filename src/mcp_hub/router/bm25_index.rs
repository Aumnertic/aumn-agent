//! Multi-Field BM25F + Character-Trigram Fuzzy Inverted Index for MCP Tools.
//! Indexes 500+ upstream tool schemas across 5 weighted structural zones
//! (`NameAlias`, `Tag`, `ServerNamespace`, `ParameterName`, `Description`) with
//! incremental per-server updates and typo-tolerant trigram fallback.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::mcp_hub::router::tokenizer::{
    FieldZone, ParsedToolQuery, ToolQueryAnalyzer, char_trigrams,
};

/// Searchable metadata document representing a single routed MCP tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolIndexDocument {
    pub public_alias: String,
    pub server_id: String,
    pub raw_tool_name: String,
    pub tags: Vec<String>,
    pub description: String,
    pub parameter_names: Vec<String>,
    pub parameter_descriptions: String,
    pub is_read_only: bool,
    pub estimated_tokens: usize,
}

impl ToolIndexDocument {
    pub fn from_schema(
        public_alias: impl Into<String>,
        server_id: impl Into<String>,
        raw_tool_name: impl Into<String>,
        description: impl Into<String>,
        input_schema: &Value,
        is_read_only: bool,
        estimated_tokens: usize,
    ) -> Self {
        let mut param_names = Vec::new();
        let mut param_descs = String::new();
        extract_schema_parameters(input_schema, &mut param_names, &mut param_descs, 0);

        Self {
            public_alias: public_alias.into(),
            server_id: server_id.into(),
            raw_tool_name: raw_tool_name.into(),
            tags: Vec::new(),
            description: description.into(),
            parameter_names: param_names,
            parameter_descriptions: param_descs,
            is_read_only,
            estimated_tokens,
        }
    }
}

fn extract_schema_parameters(
    schema: &Value,
    names: &mut Vec<String>,
    descs: &mut String,
    depth: usize,
) {
    if depth > 6 {
        return;
    }
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return;
    };
    for (k, v) in props {
        names.push(k.clone());
        if let Some(d) = v.get("description").and_then(Value::as_str) {
            if !descs.is_empty() {
                descs.push(' ');
            }
            descs.push_str(d);
        }
        extract_schema_parameters(v, names, descs, depth + 1);
    }
}

/// Scored lexical hit produced by `Bm25ToolIndex`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bm25SearchHit {
    pub public_alias: String,
    pub server_id: String,
    pub score: f64,
    pub matched_terms: Vec<String>,
    pub used_fuzzy_trigram: bool,
}

#[derive(Debug, Clone)]
struct StoredDocRecord {
    doc: ToolIndexDocument,
    alias_lower: String,
    raw_name_lower: String,
    server_lower: String,
    zone_tf: BTreeMap<FieldZone, BTreeMap<String, u32>>,
    zone_lengths: BTreeMap<FieldZone, usize>,
    all_terms: BTreeSet<String>,
    name_trigrams: BTreeSet<String>,
}

/// Tunable BM25F saturation (`k1`) and length-normalization (`b`) constants.
#[derive(Debug, Clone, Copy)]
pub struct Bm25Parameters {
    pub k1: f64,
    pub b: f64,
    pub synonym_weight: f64,
    pub fuzzy_min_jaccard: f64,
}

impl Default for Bm25Parameters {
    fn default() -> Self {
        Self {
            k1: 1.25,
            b: 0.72,
            synonym_weight: 0.55,
            fuzzy_min_jaccard: 0.28,
        }
    }
}

/// In-memory multi-field BM25F + 3-gram inverted index supporting incremental
/// tool registration and server hot-swaps without full re-tokenization.
#[derive(Debug, Clone)]
pub struct Bm25ToolIndex {
    params: Bm25Parameters,
    analyzer: ToolQueryAnalyzer,
    docs: BTreeMap<String, StoredDocRecord>,
    /// `term -> set of public_alias`
    postings: BTreeMap<String, BTreeSet<String>>,
    /// `trigram -> set of public_alias`
    trigram_postings: BTreeMap<String, BTreeSet<String>>,
    zone_total_len: BTreeMap<FieldZone, usize>,
}

impl Default for Bm25ToolIndex {
    fn default() -> Self {
        Self::new(Bm25Parameters::default(), ToolQueryAnalyzer::default())
    }
}

impl Bm25ToolIndex {
    pub fn new(params: Bm25Parameters, analyzer: ToolQueryAnalyzer) -> Self {
        Self {
            params,
            analyzer,
            docs: BTreeMap::new(),
            postings: BTreeMap::new(),
            trigram_postings: BTreeMap::new(),
            zone_total_len: BTreeMap::new(),
        }
    }

    pub fn analyzer(&self) -> &ToolQueryAnalyzer {
        &self.analyzer
    }

    pub fn len(&self) -> usize {
        self.docs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    pub fn get_document(&self, public_alias: &str) -> Option<&ToolIndexDocument> {
        self.docs.get(public_alias).map(|r| &r.doc)
    }

    pub fn all_documents(&self) -> impl Iterator<Item = &ToolIndexDocument> {
        self.docs.values().map(|r| &r.doc)
    }

    /// Inserts or updates a tool document in the inverted index in `O(|tokens|)`.
    pub fn upsert_document(&mut self, doc: ToolIndexDocument) {
        let alias = doc.public_alias.clone();
        if self.docs.contains_key(&alias) {
            self.remove_document(&alias);
        }

        let mut zone_tf: BTreeMap<FieldZone, BTreeMap<String, u32>> = BTreeMap::new();
        let mut zone_lengths: BTreeMap<FieldZone, usize> = BTreeMap::new();
        let mut all_terms = BTreeSet::new();

        let name_source = format!("{} {}", doc.public_alias, doc.raw_tool_name);
        self.populate_zone(
            FieldZone::NameAlias,
            &name_source,
            &mut zone_tf,
            &mut zone_lengths,
            &mut all_terms,
        );
        self.populate_zone(
            FieldZone::ServerNamespace,
            &doc.server_id,
            &mut zone_tf,
            &mut zone_lengths,
            &mut all_terms,
        );
        if !doc.tags.is_empty() {
            let joined_tags = doc.tags.join(" ");
            self.populate_zone(
                FieldZone::Tag,
                &joined_tags,
                &mut zone_tf,
                &mut zone_lengths,
                &mut all_terms,
            );
        }
        if !doc.parameter_names.is_empty() {
            let joined_params = doc.parameter_names.join(" ");
            self.populate_zone(
                FieldZone::ParameterName,
                &joined_params,
                &mut zone_tf,
                &mut zone_lengths,
                &mut all_terms,
            );
        }
        let full_desc = format!("{} {}", doc.description, doc.parameter_descriptions);
        self.populate_zone(
            FieldZone::Description,
            &full_desc,
            &mut zone_tf,
            &mut zone_lengths,
            &mut all_terms,
        );

        let name_trigrams = char_trigrams(&name_source);
        for term in &all_terms {
            self.postings
                .entry(term.clone())
                .or_default()
                .insert(alias.clone());
        }
        for gram in &name_trigrams {
            self.trigram_postings
                .entry(gram.clone())
                .or_default()
                .insert(alias.clone());
        }
        for (zone, len) in &zone_lengths {
            *self.zone_total_len.entry(*zone).or_insert(0) += *len;
        }

        let record = StoredDocRecord {
            alias_lower: doc.public_alias.to_lowercase(),
            raw_name_lower: doc.raw_tool_name.to_lowercase(),
            server_lower: doc.server_id.to_lowercase(),
            doc,
            zone_tf,
            zone_lengths,
            all_terms,
            name_trigrams,
        };
        self.docs.insert(alias, record);
    }

    pub fn remove_document(&mut self, public_alias: &str) -> bool {
        let Some(removed) = self.docs.remove(public_alias) else {
            return false;
        };
        for term in &removed.all_terms {
            if let Some(set) = self.postings.get_mut(term) {
                set.remove(public_alias);
                if set.is_empty() {
                    self.postings.remove(term);
                }
            }
        }
        for gram in &removed.name_trigrams {
            if let Some(set) = self.trigram_postings.get_mut(gram) {
                set.remove(public_alias);
                if set.is_empty() {
                    self.trigram_postings.remove(gram);
                }
            }
        }
        for (zone, len) in &removed.zone_lengths {
            if let Some(total) = self.zone_total_len.get_mut(zone) {
                *total = total.saturating_sub(*len);
            }
        }
        true
    }

    pub fn remove_server(&mut self, server_id: &str) -> usize {
        let aliases: Vec<String> = self
            .docs
            .values()
            .filter(|r| r.doc.server_id == server_id)
            .map(|r| r.doc.public_alias.clone())
            .collect();
        let count = aliases.len();
        for a in aliases {
            self.remove_document(&a);
        }
        count
    }

    /// Searches the BM25F index using a `ParsedToolQuery`, falling back to
    /// character-trigram Jaccard similarity when lexical hits are sparse.
    pub fn search(&self, parsed: &ParsedToolQuery, top_k: usize) -> Vec<Bm25SearchHit> {
        if self.docs.is_empty() || top_k == 0 {
            return Vec::new();
        }
        let n_docs = self.docs.len() as f64;
        let query_lower = parsed.raw_query.trim().to_lowercase();

        // Gather candidate document IDs from primary + synonym postings:
        let mut candidates = BTreeSet::new();
        for term in parsed
            .primary_terms
            .iter()
            .chain(parsed.expanded_synonyms.iter())
        {
            if let Some(list) = self.postings.get(term) {
                candidates.extend(list.iter().cloned());
            }
        }
        // If only server/readonly filters were supplied with no terms, scan matching docs:
        if parsed.primary_terms.is_empty()
            && (!parsed.server_filters.is_empty() || parsed.require_read_only)
        {
            candidates.extend(self.docs.keys().cloned());
        }

        let mut results = Vec::new();
        for alias in &candidates {
            let Some(rec) = self.docs.get(alias) else {
                continue;
            };
            if !self.passes_filters(rec, parsed) {
                continue;
            }

            let mut score = 0.0;
            let mut matched_terms = Vec::new();

            for term in &parsed.primary_terms {
                let term_score = self.score_term_bm25f(rec, term, n_docs);
                if term_score > 0.0 {
                    score += term_score;
                    matched_terms.push(term.clone());
                }
            }
            for syn in &parsed.expanded_synonyms {
                let syn_score = self.score_term_bm25f(rec, syn, n_docs);
                if syn_score > 0.0 {
                    score += syn_score * self.params.synonym_weight;
                    if !matched_terms.contains(syn) {
                        matched_terms.push(syn.clone());
                    }
                }
            }

            // Exact & prefix identifier boosts:
            if !query_lower.is_empty() {
                if rec.alias_lower == query_lower || rec.raw_name_lower == query_lower {
                    score += 18.0;
                } else if rec.alias_lower.starts_with(&query_lower)
                    || rec.raw_name_lower.starts_with(&query_lower)
                {
                    score += 8.5;
                } else if rec.alias_lower.contains(&query_lower) {
                    score += 4.0;
                }
            }

            if score > 0.0 || parsed.primary_terms.is_empty() {
                results.push(Bm25SearchHit {
                    public_alias: rec.doc.public_alias.clone(),
                    server_id: rec.doc.server_id.clone(),
                    score: score.max(0.01),
                    matched_terms,
                    used_fuzzy_trigram: false,
                });
            }
        }

        // Typo-tolerant 3-gram fallback when lexical matches are fewer than top_k / 2:
        if results.len() < (top_k / 2).max(1) && !query_lower.is_empty() {
            let q_grams = char_trigrams(&query_lower);
            if !q_grams.is_empty() {
                let mut seen_aliases: BTreeSet<String> =
                    results.iter().map(|h| h.public_alias.clone()).collect();
                let mut gram_candidates = BTreeSet::new();
                for g in &q_grams {
                    if let Some(set) = self.trigram_postings.get(g) {
                        gram_candidates.extend(set.iter().cloned());
                    }
                }
                for alias in gram_candidates {
                    if seen_aliases.contains(&alias) {
                        continue;
                    }
                    let Some(rec) = self.docs.get(&alias) else {
                        continue;
                    };
                    if !self.passes_filters(rec, parsed) {
                        continue;
                    }
                    let inter = q_grams.intersection(&rec.name_trigrams).count();
                    let union = q_grams.len() + rec.name_trigrams.len() - inter;
                    if union == 0 {
                        continue;
                    }
                    let jaccard = (inter as f64) / (union as f64);
                    if jaccard >= self.params.fuzzy_min_jaccard {
                        seen_aliases.insert(alias.clone());
                        results.push(Bm25SearchHit {
                            public_alias: alias,
                            server_id: rec.doc.server_id.clone(),
                            score: jaccard * 6.0,
                            matched_terms: vec!["~fuzzy_trigram".to_owned()],
                            used_fuzzy_trigram: true,
                        });
                    }
                }
            }
        }

        results.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.public_alias.cmp(&b.public_alias))
        });
        results.truncate(top_k);
        results
    }

    fn passes_filters(&self, rec: &StoredDocRecord, parsed: &ParsedToolQuery) -> bool {
        if parsed.require_read_only && !rec.doc.is_read_only {
            return false;
        }
        if !parsed.server_filters.is_empty() && !parsed.server_filters.contains(&rec.server_lower) {
            return false;
        }
        for req in &parsed.mandatory_terms {
            let direct_hit =
                rec.all_terms.contains(req) || rec.alias_lower.contains(req.as_str());
            let syn_hit = self
                .analyzer
                .synonyms_for(req)
                .iter()
                .any(|syn| rec.all_terms.contains(syn));
            if !direct_hit && !syn_hit {
                return false;
            }
        }
        for exc in &parsed.excluded_terms {
            if rec.all_terms.contains(exc) {
                return false;
            }
        }
        true
    }

    fn score_term_bm25f(&self, rec: &StoredDocRecord, term: &str, n_docs: f64) -> f64 {
        let df = self
            .postings
            .get(term)
            .map_or(0usize, BTreeSet::len) as f64;
        if df == 0.0 {
            return 0.0;
        }
        let idf = ((n_docs - df + 0.5) / (df + 0.5) + 1.0).ln();

        let mut pseudo_tf = 0.0;
        for (zone, tf_map) in &rec.zone_tf {
            let Some(&raw_tf) = tf_map.get(term) else {
                continue;
            };
            let dl = *rec.zone_lengths.get(zone).unwrap_or(&1) as f64;
            let avg_dl = self
                .zone_total_len
                .get(zone)
                .map_or(1.0, |&tot| (tot as f64 / n_docs).max(1.0));
            let norm = 1.0 - self.params.b + self.params.b * (dl / avg_dl);
            pseudo_tf += zone.default_weight() * (f64::from(raw_tf) / norm);
        }

        if pseudo_tf <= 0.0 {
            0.0
        } else {
            idf * (pseudo_tf * (self.params.k1 + 1.0)) / (pseudo_tf + self.params.k1)
        }
    }

    fn populate_zone(
        &self,
        zone: FieldZone,
        text: &str,
        zone_tf: &mut BTreeMap<FieldZone, BTreeMap<String, u32>>,
        zone_lengths: &mut BTreeMap<FieldZone, usize>,
        all_terms: &mut BTreeSet<String>,
    ) {
        let tokens = self.analyzer.analyze_for_index(text, false);
        zone_lengths.insert(zone, tokens.len().max(1));
        let map = zone_tf.entry(zone).or_default();
        for tok in tokens {
            *map.entry(tok.clone()).or_insert(0) += 1;
            all_terms.insert(tok);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bm25f_ranks_exact_domain_tools_and_recovers_from_typos() {
        let mut idx = Bm25ToolIndex::default();
        idx.upsert_document(ToolIndexDocument::from_schema(
            "github_create_pull_request",
            "github",
            "create_pull_request",
            "Opens a new pull request merging head into base branch",
            &json!({"type":"object","properties":{"repo":{"type":"string"},"head":{"type":"string"}}}),
            false,
            120,
        ));
        idx.upsert_document(ToolIndexDocument::from_schema(
            "kubernetes_list_pods",
            "k8s_prod",
            "list_pods",
            "Lists running pods in a Kubernetes namespace",
            &json!({"type":"object","properties":{"namespace":{"type":"string"}}}),
            true,
            95,
        ));

        let q1 = idx.analyzer().parse_query("open git pr branch");
        let hits1 = idx.search(&q1, 5);
        assert_eq!(hits1[0].public_alias, "github_create_pull_request");

        // Typo query (`kubernets_lst_pod`) rescued by 3-gram Jaccard fallback:
        let q_typo = idx.analyzer().parse_query("kubernets_lst_pod");
        let hits_typo = idx.search(&q_typo, 5);
        assert_eq!(hits_typo[0].public_alias, "kubernetes_list_pods");
    }
}
