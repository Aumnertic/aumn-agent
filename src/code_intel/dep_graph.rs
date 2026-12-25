use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::code_intel::types::{FileOutline, RefKind, SymbolDef, SymbolId, SymbolRef};
use crate::code_intel::workspace::resolve_import_targets;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SymbolEdge {
    pub from_symbol: Option<SymbolId>,
    pub to_symbol: SymbolId,
    pub from_file: String,
    pub to_file: String,
    pub kind: RefKind,
    pub weight: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileCoupling {
    pub file_path: String,
    /// Number of distinct external files depending on this file.
    pub afferent_ca: usize,
    /// Number of distinct external files this file depends on.
    pub efferent_ce: usize,
    /// Robert C. Martin instability metric `Ce / (Ca + Ce)` in `[0.0, 1.0]`.
    pub instability: f64,
}

/// Cross-file dependency and symbol reference multigraph across an indexed repository.
#[derive(Debug, Clone, Default)]
pub struct RepoGraph {
    symbols: HashMap<SymbolId, SymbolDef>,
    by_name: HashMap<String, Vec<SymbolId>>,
    by_file: BTreeMap<String, Vec<SymbolId>>,
    file_imports: BTreeMap<String, BTreeSet<String>>,
    file_dependents: BTreeMap<String, BTreeSet<String>>,
    outgoing_symbol_edges: HashMap<SymbolId, Vec<SymbolEdge>>,
    incoming_symbol_edges: HashMap<SymbolId, Vec<SymbolEdge>>,
    all_edges: Vec<SymbolEdge>,
}

impl RepoGraph {
    pub fn build(outlines: &BTreeMap<String, FileOutline>) -> Self {
        let mut graph = Self::default();

        // Pass 1: Register all symbol definitions and resolve file-level import edges.
        for (path, outline) in outlines {
            graph.file_imports.entry(path.clone()).or_default();
            graph.file_dependents.entry(path.clone()).or_default();
            let mut file_syms = Vec::with_capacity(outline.definitions.len());

            for def in &outline.definitions {
                graph.symbols.insert(def.id, def.clone());
                graph
                    .by_name
                    .entry(def.name.clone())
                    .or_default()
                    .push(def.id);
                if def.language_case_insensitive(outline.language) {
                    let lower = def.name.to_ascii_lowercase();
                    if lower != def.name {
                        graph.by_name.entry(lower).or_default().push(def.id);
                    }
                }
                file_syms.push(def.id);
            }
            graph.by_file.insert(path.clone(), file_syms);

            for imp in &outline.imports {
                for target_file in resolve_import_targets(path, outline.language, imp, outlines) {
                    if &target_file != path {
                        graph
                            .file_imports
                            .entry(path.clone())
                            .or_default()
                            .insert(target_file.clone());
                        graph
                            .file_dependents
                            .entry(target_file)
                            .or_default()
                            .insert(path.clone());
                    }
                }
            }
        }

        // Pass 2: Bind symbol references using scope/import-prioritized resolution.
        for (path, outline) in outlines {
            let imported_files = graph
                .file_imports
                .get(path)
                .cloned()
                .unwrap_or_default();
            let alias_map = build_local_import_alias_map(outline);

            for sref in &outline.references {
                let lookup_name = alias_map
                    .get(&sref.name)
                    .map(String::as_str)
                    .unwrap_or(&sref.name);

                for target_id in graph.resolve_reference_targets(path, lookup_name, sref, &imported_files) {
                    if Some(target_id) == sref.enclosing_symbol {
                        continue;
                    }
                    let Some(target_def) = graph.symbols.get(&target_id) else {
                        continue;
                    };
                    let to_file = target_def.file_path.clone();
                    if &to_file != path {
                        graph
                            .file_imports
                            .entry(path.clone())
                            .or_default()
                            .insert(to_file.clone());
                        graph
                            .file_dependents
                            .entry(to_file.clone())
                            .or_default()
                            .insert(path.clone());
                    }
                    let edge = SymbolEdge {
                        from_symbol: sref.enclosing_symbol,
                        to_symbol: target_id,
                        from_file: path.clone(),
                        to_file,
                        kind: sref.kind,
                        weight: sref.kind.edge_weight(),
                    };
                    if let Some(src_id) = edge.from_symbol {
                        graph
                            .outgoing_symbol_edges
                            .entry(src_id)
                            .or_default()
                            .push(edge.clone());
                    }
                    graph
                        .incoming_symbol_edges
                        .entry(target_id)
                        .or_default()
                        .push(edge.clone());
                    graph.all_edges.push(edge);
                }
            }
        }

        graph
    }

    pub fn symbol(&self, id: SymbolId) -> Option<&SymbolDef> {
        self.symbols.get(&id)
    }

    pub fn symbols_in_file(&self, file_path: &str) -> Vec<&SymbolDef> {
        self.by_file
            .get(file_path)
            .into_iter()
            .flatten()
            .filter_map(|id| self.symbols.get(id))
            .collect()
    }

    pub fn all_symbols(&self) -> impl Iterator<Item = &SymbolDef> {
        self.symbols.values()
    }

    pub fn symbol_count(&self) -> usize {
        self.symbols.len()
    }

    pub fn edge_count(&self) -> usize {
        self.all_edges.len()
    }

    pub fn all_edges(&self) -> &[SymbolEdge] {
        &self.all_edges
    }

    pub fn find_symbols_named(&self, name: &str) -> Vec<&SymbolDef> {
        self.by_name
            .get(name)
            .into_iter()
            .flatten()
            .filter_map(|id| self.symbols.get(id))
            .collect()
    }

    pub fn incoming_edges(&self, target: SymbolId) -> &[SymbolEdge] {
        self.incoming_symbol_edges
            .get(&target)
            .map_or(&[], Vec::as_slice)
    }

    pub fn outgoing_edges(&self, source: SymbolId) -> &[SymbolEdge] {
        self.outgoing_symbol_edges
            .get(&source)
            .map_or(&[], Vec::as_slice)
    }

    /// Returns distinct caller symbols invoking or referencing `target`.
    pub fn callers_of(&self, target: SymbolId) -> Vec<&SymbolDef> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for edge in self.incoming_edges(target) {
            if let Some(caller_id) = edge.from_symbol
                && seen.insert(caller_id)
                && let Some(def) = self.symbols.get(&caller_id)
            {
                out.push(def);
            }
        }
        out.sort_by(|a, b| (&a.file_path, a.span.start.line).cmp(&(&b.file_path, b.span.start.line)));
        out
    }

    /// Returns distinct callee/target symbols referenced from `source_sym`.
    pub fn callees_of(&self, source_sym: SymbolId) -> Vec<&SymbolDef> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for edge in self.outgoing_edges(source_sym) {
            if seen.insert(edge.to_symbol)
                && let Some(def) = self.symbols.get(&edge.to_symbol)
            {
                out.push(def);
            }
        }
        out.sort_by(|a, b| (&a.file_path, a.span.start.line).cmp(&(&b.file_path, b.span.start.line)));
        out
    }

    /// Returns types implementing or inheriting from `interface_or_base`.
    pub fn subtypes_of(&self, interface_or_base: SymbolId) -> Vec<&SymbolDef> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for edge in self.incoming_edges(interface_or_base) {
            if matches!(edge.kind, RefKind::Inherit | RefKind::Implement) {
                if let Some(sub_id) = edge.from_symbol {
                    if seen.insert(sub_id)
                        && let Some(def) = self.symbols.get(&sub_id)
                    {
                        out.push(def);
                    }
                } else {
                    for sym_id in self.by_file.get(&edge.from_file).into_iter().flatten() {
                        if let Some(def) = self.symbols.get(sym_id)
                            && def.kind.is_type_definition()
                            && seen.insert(*sym_id)
                        {
                            out.push(def);
                        }
                    }
                }
            }
        }
        out
    }

    pub fn file_dependencies(&self, file_path: &str) -> Vec<String> {
        self.file_imports
            .get(file_path)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn file_dependents(&self, file_path: &str) -> Vec<String> {
        self.file_dependents
            .get(file_path)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn file_coupling_metrics(&self) -> Vec<FileCoupling> {
        let mut metrics = Vec::with_capacity(self.by_file.len());
        for file in self.by_file.keys() {
            let ca = self.file_dependents.get(file).map_or(0, BTreeSet::len);
            let ce = self.file_imports.get(file).map_or(0, BTreeSet::len);
            let total = ca + ce;
            let instability = if total == 0 {
                0.0
            } else {
                ce as f64 / total as f64
            };
            metrics.push(FileCoupling {
                file_path: file.clone(),
                afferent_ca: ca,
                efferent_ce: ce,
                instability,
            });
        }
        metrics
    }

    /// Detects circular file dependency clusters via Tarjan's Strongly Connected Components algorithm.
    pub fn detect_file_cycles(&self) -> Vec<Vec<String>> {
        let nodes: Vec<String> = self.by_file.keys().cloned().collect();
        let node_idx: HashMap<&str, usize> = nodes
            .iter()
            .enumerate()
            .map(|(i, s)| (s.as_str(), i))
            .collect();
        let adj: Vec<Vec<usize>> = nodes
            .iter()
            .map(|f| {
                self.file_imports
                    .get(f)
                    .into_iter()
                    .flatten()
                    .filter_map(|dep| node_idx.get(dep.as_str()).copied())
                    .collect()
            })
            .collect();

        tarjan_scc_cycles(nodes.len(), &adj)
            .into_iter()
            .map(|comp| {
                let mut cycle: Vec<String> = comp.into_iter().map(|i| nodes[i].clone()).collect();
                cycle.sort();
                cycle
            })
            .collect()
    }

    /// Detects circular call/reference cycles among symbols via Tarjan's SCC algorithm.
    pub fn detect_symbol_cycles(&self) -> Vec<Vec<SymbolId>> {
        let mut nodes: Vec<SymbolId> = self.symbols.keys().copied().collect();
        nodes.sort();
        let node_idx: HashMap<SymbolId, usize> =
            nodes.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let adj: Vec<Vec<usize>> = nodes
            .iter()
            .map(|id| {
                let mut targets: Vec<usize> = self
                    .outgoing_edges(*id)
                    .iter()
                    .filter_map(|e| node_idx.get(&e.to_symbol).copied())
                    .collect();
                targets.sort_unstable();
                targets.dedup();
                targets
            })
            .collect();

        tarjan_scc_cycles(nodes.len(), &adj)
            .into_iter()
            .map(|comp| comp.into_iter().map(|i| nodes[i]).collect())
            .collect()
    }

    fn resolve_reference_targets(
        &self,
        from_file: &str,
        lookup_name: &str,
        sref: &SymbolRef,
        imported_files: &BTreeSet<String>,
    ) -> Vec<SymbolId> {
        let candidates = match self.by_name.get(lookup_name) {
            Some(c) if !c.is_empty() => c.clone(),
            _ => match self.by_name.get(&lookup_name.to_ascii_lowercase()) {
                Some(c) if sref.kind == RefKind::TableRef => c.clone(),
                _ => return Vec::new(),
            },
        };

        // Filter by qualifier if present (e.g. `Type::method` or `pkg.Func`).
        let qual_filtered: Vec<SymbolId> = if let Some(qual) = &sref.qualifier {
            let matching: Vec<SymbolId> = candidates
                .iter()
                .copied()
                .filter(|id| {
                    self.symbols.get(id).is_some_and(|d| {
                        d.qualified_name.contains(qual) || d.file_path.contains(qual)
                    })
                })
                .collect();
            if matching.is_empty() {
                candidates
            } else {
                matching
            }
        } else {
            candidates
        };

        // Tier 1: Explicitly imported files.
        let tier_imported: Vec<SymbolId> = qual_filtered
            .iter()
            .copied()
            .filter(|id| {
                self.symbols
                    .get(id)
                    .is_some_and(|d| imported_files.contains(&d.file_path) && d.visibility.is_exported())
            })
            .collect();
        if !tier_imported.is_empty() {
            return tier_imported;
        }

        // Tier 2: Same file definition.
        let tier_same_file: Vec<SymbolId> = qual_filtered
            .iter()
            .copied()
            .filter(|id| self.symbols.get(id).is_some_and(|d| d.file_path == from_file))
            .collect();
        if !tier_same_file.is_empty() {
            return tier_same_file;
        }

        // Tier 3: Same directory / package sibling file.
        let from_dir = Path::new(from_file).parent();
        let tier_sibling: Vec<SymbolId> = qual_filtered
            .iter()
            .copied()
            .filter(|id| {
                self.symbols
                    .get(id)
                    .is_some_and(|d| Path::new(&d.file_path).parent() == from_dir)
            })
            .collect();
        if !tier_sibling.is_empty() {
            return tier_sibling;
        }

        // Tier 4: Exported workspace-wide definitions when unambiguous (<= 3 matches).
        let exported_global: Vec<SymbolId> = qual_filtered
            .iter()
            .copied()
            .filter(|id| self.symbols.get(id).is_some_and(|d| d.visibility.is_exported()))
            .collect();
        if exported_global.len() <= 3 {
            exported_global
        } else {
            Vec::new()
        }
    }
}

trait CaseInsensitiveExt {
    fn language_case_insensitive(&self, lang: crate::code_intel::types::Language) -> bool;
}

impl CaseInsensitiveExt for SymbolDef {
    fn language_case_insensitive(&self, lang: crate::code_intel::types::Language) -> bool {
        lang == crate::code_intel::types::Language::Sql
    }
}

fn build_local_import_alias_map(outline: &FileOutline) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for imp in &outline.imports {
        for item in &imp.items {
            if let Some(alias) = &item.local_alias
                && item.original_name != "default"
            {
                map.insert(alias.clone(), item.original_name.clone());
            }
        }
    }
    map
}

fn tarjan_scc_cycles(n: usize, adj: &[Vec<usize>]) -> Vec<Vec<usize>> {
    struct TarjanState<'a> {
        adj: &'a [Vec<usize>],
        index_counter: usize,
        indices: Vec<Option<usize>>,
        lowlink: Vec<usize>,
        on_stack: Vec<bool>,
        stack: Vec<usize>,
        cycles: Vec<Vec<usize>>,
    }

    fn strongconnect(v: usize, st: &mut TarjanState<'_>) {
        let idx = st.index_counter;
        st.index_counter += 1;
        st.indices[v] = Some(idx);
        st.lowlink[v] = idx;
        st.stack.push(v);
        st.on_stack[v] = true;

        for &w in &st.adj[v] {
            if st.indices[w].is_none() {
                strongconnect(w, st);
                st.lowlink[v] = st.lowlink[v].min(st.lowlink[w]);
            } else if st.on_stack[w] {
                st.lowlink[v] = st.lowlink[v].min(st.indices[w].unwrap());
            }
        }

        if Some(st.lowlink[v]) == st.indices[v] {
            let mut scc = Vec::new();
            while let Some(w) = st.stack.pop() {
                st.on_stack[w] = false;
                scc.push(w);
                if w == v {
                    break;
                }
            }
            if scc.len() > 1 || (scc.len() == 1 && st.adj[scc[0]].contains(&scc[0])) {
                st.cycles.push(scc);
            }
        }
    }

    let mut st = TarjanState {
        adj,
        index_counter: 0,
        indices: vec![None; n],
        lowlink: vec![0; n],
        on_stack: vec![false; n],
        stack: Vec::new(),
        cycles: Vec::new(),
    };
    for v in 0..n {
        if st.indices[v].is_none() {
            strongconnect(v, &mut st);
        }
    }
    st.cycles
}
