use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::code_intel::dep_graph::RepoGraph;
use crate::code_intel::types::{SymbolDef, SymbolId};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageRankConfig {
    pub damping: f64,
    pub max_iterations: usize,
    pub tolerance: f64,
    pub chat_file_boost: f64,
    pub recent_edit_boost: f64,
    pub mentioned_ident_boost: f64,
    pub exported_boost: f64,
}

impl Default for PageRankConfig {
    fn default() -> Self {
        Self {
            damping: 0.85,
            max_iterations: 60,
            tolerance: 1e-6,
            chat_file_boost: 12.0,
            recent_edit_boost: 6.0,
            mentioned_ident_boost: 15.0,
            exported_boost: 1.25,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RepoMapQuery {
    /// Files currently open in the active chat context (excluded from map output or boosted as seeds).
    pub chat_files: HashSet<String>,
    /// Files recently edited in the current session.
    pub recently_edited_files: HashSet<String>,
    /// Identifier tokens mentioned in the user's prompt or recent tool traces.
    pub mentioned_identifiers: HashSet<String>,
    /// Maximum token budget for the rendered repository map.
    pub max_tokens: usize,
    /// Whether to omit `chat_files` from the rendered map (since full file text is already in context).
    pub exclude_chat_files_from_output: bool,
    /// Whether to attach 1-line doc summaries on top-ranked definitions.
    pub include_doc_summaries: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RankedSymbol {
    pub id: SymbolId,
    pub file_path: String,
    pub qualified_name: String,
    pub score: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenderedRepoMap {
    pub rendered: String,
    pub estimated_tokens: usize,
    pub included_files: usize,
    pub included_symbols: usize,
    pub total_candidate_symbols: usize,
    pub ranked_symbols: Vec<RankedSymbol>,
}

/// Aider-inspired Personalized PageRank Repository Map builder with dynamic token-budget fitting.
pub struct RepoMapBuilder<'a> {
    graph: &'a RepoGraph,
    config: PageRankConfig,
}

impl<'a> RepoMapBuilder<'a> {
    pub fn new(graph: &'a RepoGraph, config: PageRankConfig) -> Self {
        Self { graph, config }
    }

    pub fn with_defaults(graph: &'a RepoGraph) -> Self {
        Self::new(graph, PageRankConfig::default())
    }

    /// Computes Personalized PageRank scores across all indexed symbols.
    pub fn rank_symbols(&self, query: &RepoMapQuery) -> Vec<RankedSymbol> {
        let mut defs: Vec<&SymbolDef> = self.graph.all_symbols().collect();
        defs.sort_by_key(|d| d.id);
        let n = defs.len();
        if n == 0 {
            return Vec::new();
        }

        let id_to_idx: HashMap<SymbolId, usize> =
            defs.iter().enumerate().map(|(i, d)| (d.id, i)).collect();

        // Build personalization vector `p` incorporating chat files, recent edits, mentioned idents, and structural priors.
        let mut personalization = vec![0.0f64; n];
        for (i, def) in defs.iter().enumerate() {
            let mut w = def.kind.structural_weight();
            if def.visibility.is_exported() {
                w *= self.config.exported_boost;
            }
            if query.chat_files.contains(&def.file_path) {
                w *= self.config.chat_file_boost;
            }
            if query.recently_edited_files.contains(&def.file_path) {
                w *= self.config.recent_edit_boost;
            }
            if query.mentioned_identifiers.contains(&def.name)
                || query.mentioned_identifiers.contains(&def.qualified_name)
            {
                w *= self.config.mentioned_ident_boost;
            }
            personalization[i] = w;
        }
        normalize_prob_vector(&mut personalization);

        // Compute distinct-file incoming degree per symbol for IDF hub-damping (Aider's ubiquitous-utility penalty).
        let mut distinct_in_files: Vec<usize> = vec![0; n];
        for (i, def) in defs.iter().enumerate() {
            let files: HashSet<&str> = self
                .graph
                .incoming_edges(def.id)
                .iter()
                .map(|e| e.from_file.as_str())
                .collect();
            distinct_in_files[i] = files.len();
        }

        // Build weighted outgoing adjacency list `adj[src] = Vec<(dst, normalized_prob)>`.
        // Also propagate child <-> parent structural containment links so containers and methods reinforce one another.
        let mut raw_adj: Vec<HashMap<usize, f64>> = vec![HashMap::new(); n];
        for (src_idx, def) in defs.iter().enumerate() {
            if let Some(parent_id) = def.parent_id
                && let Some(&p_idx) = id_to_idx.get(&parent_id)
            {
                *raw_adj[src_idx].entry(p_idx).or_insert(0.0) += 0.6;
                *raw_adj[p_idx].entry(src_idx).or_insert(0.0) += 0.35;
            }

            for edge in self.graph.outgoing_edges(def.id) {
                if let Some(&dst_idx) = id_to_idx.get(&edge.to_symbol)
                    && dst_idx != src_idx
                {
                    let cross_file_mult = if edge.from_file != edge.to_file {
                        1.75
                    } else {
                        0.75
                    };
                    let hub_damp = 1.0 / ((1 + distinct_in_files[dst_idx]) as f64).sqrt();
                    let target_boost = if query
                        .mentioned_identifiers
                        .contains(&defs[dst_idx].name)
                    {
                        4.0
                    } else {
                        1.0
                    };
                    let weight = edge.weight * cross_file_mult * hub_damp * target_boost;
                    *raw_adj[src_idx].entry(dst_idx).or_insert(0.0) += weight;
                }
            }
        }

        // Also connect file-level references that had no enclosing function (`from_symbol == None`)
        // from top-level symbols in `from_file` to `to_symbol`.
        for edge in self.graph.all_edges() {
            if edge.from_symbol.is_none()
                && let Some(&dst_idx) = id_to_idx.get(&edge.to_symbol)
            {
                for src_def in self.graph.symbols_in_file(&edge.from_file) {
                    if src_def.parent_id.is_none()
                        && let Some(&src_idx) = id_to_idx.get(&src_def.id)
                        && src_idx != dst_idx
                    {
                        *raw_adj[src_idx].entry(dst_idx).or_insert(0.0) += edge.weight * 0.5;
                    }
                }
            }
        }

        let adj: Vec<Vec<(usize, f64)>> = raw_adj
            .into_iter()
            .map(|map| {
                let sum: f64 = map.values().sum();
                if sum <= f64::EPSILON {
                    Vec::new()
                } else {
                    let mut list: Vec<(usize, f64)> =
                        map.into_iter().map(|(k, v)| (k, v / sum)).collect();
                    list.sort_by_key(|(k, _)| *k);
                    list
                }
            })
            .collect();

        // Power-iteration Personalized PageRank with dangling-node teleportation to `personalization`.
        let mut rank = personalization.clone();
        let mut next_rank = vec![0.0f64; n];
        let d = self.config.damping.clamp(0.01, 0.99);

        for _ in 0..self.config.max_iterations {
            let mut dangling_mass = 0.0f64;
            for (i, edges) in adj.iter().enumerate() {
                if edges.is_empty() {
                    dangling_mass += rank[i];
                }
            }

            for i in 0..n {
                next_rank[i] = ((1.0 - d) + d * dangling_mass) * personalization[i];
            }

            for (src, edges) in adj.iter().enumerate() {
                let r_src = d * rank[src];
                for &(dst, prob) in edges {
                    next_rank[dst] += r_src * prob;
                }
            }

            let l1_diff: f64 = rank
                .iter()
                .zip(next_rank.iter())
                .map(|(a, b)| (a - b).abs())
                .sum();
            std::mem::swap(&mut rank, &mut next_rank);
            if l1_diff < self.config.tolerance {
                break;
            }
        }

        // Apply post-PageRank structural multiplier so primary types/callables outrank raw fields at equal centrality.
        let mut ranked: Vec<RankedSymbol> = defs
            .iter()
            .enumerate()
            .map(|(i, def)| RankedSymbol {
                id: def.id,
                file_path: def.file_path.clone(),
                qualified_name: def.qualified_name.clone(),
                score: rank[i] * def.kind.structural_weight(),
            })
            .collect();

        ranked.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.file_path.cmp(&b.file_path))
                .then_with(|| a.qualified_name.cmp(&b.qualified_name))
        });
        ranked
    }

    /// Dynamically selects the highest-ranked prefix of symbols whose formatted RepoMap fits strictly within `query.max_tokens`.
    pub fn build_map(&self, query: &RepoMapQuery) -> RenderedRepoMap {
        let all_ranked = self.rank_symbols(query);
        let candidates: Vec<RankedSymbol> = all_ranked
            .into_iter()
            .filter(|r| {
                !query.exclude_chat_files_from_output || !query.chat_files.contains(&r.file_path)
            })
            .collect();

        let total_candidate_symbols = candidates.len();
        if candidates.is_empty() || query.max_tokens == 0 {
            return RenderedRepoMap {
                rendered: String::new(),
                estimated_tokens: 0,
                included_files: 0,
                included_symbols: 0,
                total_candidate_symbols,
                ranked_symbols: candidates,
            };
        }

        // Binary search the maximum prefix `k` in `0..=candidates.len()` whose rendered tokens <= `max_tokens`.
        let mut low = 0usize;
        let mut high = candidates.len();
        let mut best_render = (String::new(), 0usize, 0usize, 0usize);

        while low <= high {
            let mid = low + (high - low) / 2;
            if mid == 0 {
                low = 1;
                continue;
            }
            let (text, files_cnt, syms_cnt) =
                self.render_selected_prefix(&candidates[..mid], query.include_doc_summaries);
            let tok_est = estimate_tokens(&text);
            if tok_est <= query.max_tokens {
                best_render = (text, tok_est, files_cnt, syms_cnt);
                low = mid + 1;
            } else {
                if mid == 1 {
                    break;
                }
                high = mid - 1;
            }
        }

        RenderedRepoMap {
            rendered: best_render.0,
            estimated_tokens: best_render.1,
            included_files: best_render.2,
            included_symbols: best_render.3,
            total_candidate_symbols,
            ranked_symbols: candidates,
        }
    }

    fn render_selected_prefix(
        &self,
        selected: &[RankedSymbol],
        include_docs: bool,
    ) -> (String, usize, usize) {
        let mut chosen_ids: HashSet<SymbolId> = selected.iter().map(|r| r.id).collect();

        // Automatically pull in ancestor container headers (`struct`, `class`, `trait`, `mod`) for readability.
        let initial: Vec<SymbolId> = chosen_ids.iter().copied().collect();
        for sym_id in initial {
            let mut cur = self.graph.symbol(sym_id).and_then(|d| d.parent_id);
            while let Some(pid) = cur {
                chosen_ids.insert(pid);
                cur = self.graph.symbol(pid).and_then(|d| d.parent_id);
            }
        }

        // Order files by the highest score among their selected symbols.
        let mut file_best_score: HashMap<&str, f64> = HashMap::new();
        for r in selected {
            let entry = file_best_score.entry(r.file_path.as_str()).or_insert(0.0);
            if r.score > *entry {
                *entry = r.score;
            }
        }

        let mut grouped: BTreeMap<&str, Vec<&SymbolDef>> = BTreeMap::new();
        for &id in &chosen_ids {
            if let Some(def) = self.graph.symbol(id) {
                grouped.entry(def.file_path.as_str()).or_default().push(def);
            }
        }

        let mut file_order: Vec<&str> = grouped.keys().copied().collect();
        file_order.sort_by(|a, b| {
            let sa = file_best_score.get(a).copied().unwrap_or(0.0);
            let sb = file_best_score.get(b).copied().unwrap_or(0.0);
            sb.partial_cmp(&sa)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.cmp(b))
        });

        let mut out = String::new();
        let mut total_syms = 0usize;

        for file in &file_order {
            let Some(defs) = grouped.get_mut(file) else {
                continue;
            };
            defs.sort_by_key(|d| (d.span.start.line, d.span.start.col));
            let all_file_lines: BTreeSet<usize> = self
                .graph
                .symbols_in_file(file)
                .into_iter()
                .map(|d| d.span.start.line)
                .collect();

            out.push_str(file);
            out.push_str(":\n");

            let mut prev_end_line = 0usize;
            for def in defs.iter() {
                let depth = self.ancestor_depth(def.id);
                let indent = "  ".repeat(depth);
                if all_file_lines
                    .range((prev_end_line + 1)..def.span.start.line)
                    .next()
                    .is_some()
                {
                    out.push_str(&indent);
                    out.push_str("│ ⋮\n");
                }
                if include_docs
                    && depth <= 1
                    && let Some(doc) = &def.doc_summary
                {
                    out.push_str(&indent);
                    out.push_str("│ // ");
                    out.push_str(&truncate_chars(doc, 88));
                    out.push('\n');
                }
                out.push_str(&indent);
                out.push_str("│ ");
                out.push_str(&truncate_chars(&def.signature, 120));
                out.push('\n');
                prev_end_line = def.span.start.line;
                total_syms += 1;
            }
        }

        (out, file_order.len(), total_syms)
    }

    fn ancestor_depth(&self, id: SymbolId) -> usize {
        let mut depth = 0usize;
        let mut cur = self.graph.symbol(id).and_then(|d| d.parent_id);
        while let Some(pid) = cur {
            depth += 1;
            cur = self.graph.symbol(pid).and_then(|d| d.parent_id);
            if depth > 12 {
                break;
            }
        }
        depth
    }
}

fn normalize_prob_vector(v: &mut [f64]) {
    let sum: f64 = v.iter().sum();
    if sum > f64::EPSILON {
        for x in v.iter_mut() {
            *x /= sum;
        }
    } else if !v.is_empty() {
        let u = 1.0 / v.len() as f64;
        v.fill(u);
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Fast BPE-approximating token estimator calibrated for mixed source code and CJK comments.
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut ascii_alnum_runs = 0usize;
    let mut ascii_alnum_chars = 0usize;
    let mut punct_tokens = 0usize;
    let mut non_ascii_chars = 0usize;
    let mut newlines = 0usize;
    let mut in_word = false;

    for ch in text.chars() {
        if ch == '\n' {
            newlines += 1;
            in_word = false;
        } else if ch.is_ascii_alphanumeric() || ch == '_' {
            ascii_alnum_chars += 1;
            if !in_word {
                ascii_alnum_runs += 1;
                in_word = true;
            }
        } else if ch.is_ascii_whitespace() {
            in_word = false;
        } else if ch.is_ascii() {
            punct_tokens += 1;
            in_word = false;
        } else {
            non_ascii_chars += 1;
            in_word = false;
        }
    }

    // Identifiers longer than ~5 chars often split into multiple BPE sub-tokens.
    let subword_extra = ascii_alnum_chars.saturating_sub(ascii_alnum_runs * 4) / 4;
    let punct_est = (punct_tokens * 2).div_ceil(3);
    let cjk_est = (non_ascii_chars * 3).div_ceil(2);
    ascii_alnum_runs + subword_extra + punct_est + cjk_est + newlines / 2
}
