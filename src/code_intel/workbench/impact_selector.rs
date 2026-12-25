use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::code_intel::dep_graph::RepoGraph;
use crate::code_intel::types::{FileOutline, Language, SymbolDef};
use crate::code_intel::workbench::blast_radius::BlastRadiusReport;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestSelectionReason {
    DirectEdit,
    GraphImpact { hop_distance: usize },
    StemPairing { source_file: String },
    SiblingModule { source_file: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelectedTestTarget {
    pub file_path: String,
    pub language: Language,
    pub test_symbol: Option<String>,
    pub confidence: f64,
    pub reason: TestSelectionReason,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct TestSelectionPlan {
    pub targets: Vec<SelectedTestTarget>,
    pub recommended_commands: Vec<String>,
}

/// Impact-driven test selector combining `RepoGraph` blast-radius reachability with polyglot naming conventions.
#[derive(Debug, Clone)]
pub struct TestSelector {
    pub max_selected_targets: usize,
    pub min_confidence: f64,
}

impl Default for TestSelector {
    fn default() -> Self {
        Self {
            max_selected_targets: 32,
            min_confidence: 0.35,
        }
    }
}

impl TestSelector {
    pub fn select_tests(
        &self,
        outlines: &BTreeMap<String, FileOutline>,
        graph: &RepoGraph,
        edited_files: &[String],
        blast_radius: &BlastRadiusReport,
    ) -> TestSelectionPlan {
        let edited_set: HashSet<&str> = edited_files.iter().map(String::as_str).collect();
        let edited_stems: HashMap<String, String> = edited_files
            .iter()
            .filter_map(|f| normalize_source_stem(f).map(|st| (st, f.clone())))
            .collect();
        let edited_dirs: HashMap<String, String> = edited_files
            .iter()
            .filter_map(|f| {
                Path::new(f)
                    .parent()
                    .and_then(|p| p.to_str())
                    .map(|d| (d.to_string(), f.clone()))
            })
            .collect();

        // Index blast-radius scores and hops by symbol ID and by file path.
        let mut sym_impact: HashMap<crate::code_intel::types::SymbolId, (usize, f64)> =
            HashMap::new();
        let mut file_impact_hop: HashMap<&str, usize> = HashMap::new();

        for &seed_id in &blast_radius.seed_symbols {
            sym_impact.insert(seed_id, (0, 1.0));
        }
        for imp in blast_radius
            .directly_impacted
            .iter()
            .chain(blast_radius.transitively_impacted.iter())
        {
            sym_impact.insert(imp.symbol_id, (imp.hop_distance, imp.impact_score));
            file_impact_hop
                .entry(imp.file_path.as_str())
                .and_modify(|h| *h = (*h).min(imp.hop_distance))
                .or_insert(imp.hop_distance);
        }

        let mut candidates: Vec<SelectedTestTarget> = Vec::new();
        let mut covered_test_files: HashSet<String> = HashSet::new();

        // Pass 1: Score explicit test symbols across all indexed files.
        for (path, outline) in outlines {
            let file_is_test = is_test_file_path(path);
            for def in &outline.definitions {
                if !is_test_symbol(outline.language, file_is_test, def) {
                    continue;
                }

                let mut best: Option<(f64, TestSelectionReason)> = None;
                if edited_set.contains(path.as_str()) {
                    best = Some((1.0, TestSelectionReason::DirectEdit));
                } else if let Some(&(hop, raw_score)) = sym_impact.get(&def.id) {
                    let conf = (0.95 * raw_score.min(1.0)).max(0.55);
                    best = Some((conf, TestSelectionReason::GraphImpact { hop_distance: hop }));
                } else if let Some(&hop) = file_impact_hop.get(path.as_str()) {
                    let conf = (0.85 * 0.78f64.powi(hop.saturating_sub(1) as i32)).max(0.45);
                    best = Some((conf, TestSelectionReason::GraphImpact { hop_distance: hop }));
                } else if file_is_test
                    && let Some(stem) = normalize_source_stem(path)
                    && let Some(src_file) = edited_stems.get(&stem)
                {
                    best = Some((
                        0.76,
                        TestSelectionReason::StemPairing {
                            source_file: src_file.clone(),
                        },
                    ));
                } else if file_is_test
                    && let Some(dir) = Path::new(path).parent().and_then(|p| p.to_str())
                    && let Some(src_file) = edited_dirs.get(dir)
                {
                    best = Some((
                        0.48,
                        TestSelectionReason::SiblingModule {
                            source_file: src_file.clone(),
                        },
                    ));
                }

                if let Some((conf, reason)) = best
                    && conf >= self.min_confidence
                {
                    covered_test_files.insert(path.clone());
                    candidates.push(SelectedTestTarget {
                        file_path: path.clone(),
                        language: outline.language,
                        test_symbol: Some(def.name.clone()),
                        confidence: conf,
                        reason,
                    });
                }
            }

            // Pass 2: File-level fallback for dedicated test files without extracted test functions (e.g. TS `describe`/`it`).
            if file_is_test && !covered_test_files.contains(path) {
                let fallback = if edited_set.contains(path.as_str()) {
                    Some((1.0, TestSelectionReason::DirectEdit))
                } else if !graph
                    .file_dependencies(path)
                    .iter()
                    .filter(|dep| edited_set.contains(dep.as_str()))
                    .count()
                    .eq(&0)
                {
                    Some((0.88, TestSelectionReason::GraphImpact { hop_distance: 1 }))
                } else if let Some(stem) = normalize_source_stem(path)
                    && let Some(src_file) = edited_stems.get(&stem)
                {
                    Some((
                        0.74,
                        TestSelectionReason::StemPairing {
                            source_file: src_file.clone(),
                        },
                    ))
                } else {
                    None
                };

                if let Some((conf, reason)) = fallback
                    && conf >= self.min_confidence
                {
                    candidates.push(SelectedTestTarget {
                        file_path: path.clone(),
                        language: outline.language,
                        test_symbol: None,
                        confidence: conf,
                        reason,
                    });
                }
            }
        }

        candidates.sort_by(|a, b| {
            b.confidence
                .partial_cmp(&a.confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.file_path.cmp(&b.file_path))
                .then_with(|| a.test_symbol.cmp(&b.test_symbol))
        });
        candidates.truncate(self.max_selected_targets);

        let recommended_commands = synthesize_runner_commands(&candidates);
        TestSelectionPlan {
            targets: candidates,
            recommended_commands,
        }
    }
}

pub fn is_test_file_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    let file_name = Path::new(&lower)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");

    lower.starts_with("tests/")
        || lower.contains("/tests/")
        || lower.contains("/__tests__/")
        || file_name.starts_with("test_")
        || file_name.ends_with("_test.rs")
        || file_name.ends_with("_test.py")
        || file_name.ends_with("_test.go")
        || file_name.ends_with(".test.ts")
        || file_name.ends_with(".spec.ts")
        || file_name.ends_with(".test.tsx")
        || file_name.ends_with(".spec.tsx")
        || file_name.ends_with(".test.js")
        || file_name.ends_with(".spec.js")
        || file_name.ends_with("test.java")
        || file_name.ends_with("tests.java")
}

pub fn is_test_symbol(language: Language, in_test_file: bool, def: &SymbolDef) -> bool {
    if !def.kind.is_callable() {
        return false;
    }
    match language {
        Language::Rust => {
            def.attributes
                .iter()
                .any(|a| a.contains("test"))
                || (in_test_file && def.name.starts_with("test_"))
        }
        Language::Python => {
            def.name.starts_with("test_")
                || def.qualified_name.starts_with("Test") && def.name.starts_with("test")
        }
        Language::Go => in_test_file && (def.name.starts_with("Test") || def.name.starts_with("Benchmark")),
        Language::Java => {
            def.attributes.iter().any(|a| a.contains("@Test"))
                || (in_test_file && def.name.starts_with("test"))
        }
        Language::TypeScript | Language::JavaScript => in_test_file && def.name.starts_with("test"),
        Language::C | Language::Cpp => in_test_file && (def.name.starts_with("test_") || def.name.starts_with("TEST")),
        _ => false,
    }
}

fn normalize_source_stem(rel_path: &str) -> Option<String> {
    let name = Path::new(rel_path).file_name()?.to_str()?.to_ascii_lowercase();
    let without_ext = name.split('.').next()?;
    let stripped = without_ext
        .strip_prefix("test_")
        .or_else(|| without_ext.strip_suffix("_test"))
        .or_else(|| without_ext.strip_suffix("_tests"))
        .or_else(|| without_ext.strip_suffix("tests"))
        .or_else(|| without_ext.strip_suffix("test"))
        .unwrap_or(without_ext);
    (!stripped.is_empty() && stripped != "mod" && stripped != "lib" && stripped != "index")
        .then(|| stripped.to_string())
}

fn synthesize_runner_commands(targets: &[SelectedTestTarget]) -> Vec<String> {
    let mut cmds = Vec::new();

    // Rust `cargo test` invocations
    let rust_syms: BTreeSet<&str> = targets
        .iter()
        .filter(|t| t.language == Language::Rust)
        .filter_map(|t| t.test_symbol.as_deref())
        .collect();
    for sym in rust_syms.into_iter().take(6) {
        cmds.push(format!("cargo test {sym}"));
    }

    // Python `pytest` invocations
    let mut py_nodes: BTreeSet<String> = BTreeSet::new();
    for t in targets.iter().filter(|t| t.language == Language::Python) {
        match &t.test_symbol {
            Some(sym) => py_nodes.insert(format!("{} -k {sym}", t.file_path)),
            None => py_nodes.insert(t.file_path.clone()),
        };
    }
    for node in py_nodes.into_iter().take(6) {
        cmds.push(format!("pytest {node}"));
    }

    // Go `go test` invocations grouped by package directory
    let mut go_by_dir: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for t in targets.iter().filter(|t| t.language == Language::Go) {
        let dir = Path::new(&t.file_path)
            .parent()
            .and_then(|p| p.to_str())
            .filter(|s| !s.is_empty())
            .map_or_else(|| ".".to_string(), |d| format!("./{d}"));
        let entry = go_by_dir.entry(dir).or_default();
        if let Some(sym) = &t.test_symbol {
            entry.insert(sym.clone());
        }
    }
    for (dir, syms) in go_by_dir {
        if syms.is_empty() {
            cmds.push(format!("go test {dir}"));
        } else {
            let pattern = syms.into_iter().collect::<Vec<_>>().join("|");
            cmds.push(format!("go test {dir} -run '^({pattern})$'"));
        }
    }

    // TS/JS test files
    let ts_files: BTreeSet<&str> = targets
        .iter()
        .filter(|t| matches!(t.language, Language::TypeScript | Language::JavaScript))
        .map(|t| t.file_path.as_str())
        .collect();
    if !ts_files.is_empty() {
        let joined = ts_files.into_iter().take(6).collect::<Vec<_>>().join(" ");
        cmds.push(format!("npx vitest run {joined}"));
    }

    cmds
}
