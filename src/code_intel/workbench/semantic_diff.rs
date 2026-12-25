use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::code_intel::extract_file_outline;
use crate::code_intel::lexer::normalize_signature;
use crate::code_intel::types::{FileOutline, SymbolDef, SymbolKind, Visibility};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolChangeKind {
    Added,
    Removed,
    RenamedOrMoved {
        old_qualified_name: String,
        old_file_path: String,
        similarity: f64,
    },
    SignatureModified {
        old_signature: String,
        new_signature: String,
    },
    VisibilityChanged {
        old_visibility: Visibility,
        new_visibility: Visibility,
    },
    BodyModified {
        old_lines: usize,
        new_lines: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticSymbolDelta {
    pub file_path: String,
    pub symbol_name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub visibility: Visibility,
    pub change: SymbolChangeKind,
    pub is_breaking_public_api: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportDelta {
    pub file_path: String,
    pub added_imports: Vec<String>,
    pub removed_imports: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SemanticDiffReport {
    pub files_compared: usize,
    pub symbol_deltas: Vec<SemanticSymbolDelta>,
    pub import_deltas: Vec<ImportDelta>,
    pub breaking_changes_count: usize,
}

impl SemanticDiffReport {
    pub fn render_markdown_summary(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "### Semantic Diff Summary ({} files, {} symbol changes, {} breaking)\n",
            self.files_compared,
            self.symbol_deltas.len(),
            self.breaking_changes_count
        ));

        for d in &self.symbol_deltas {
            let breaking_tag = if d.is_breaking_public_api {
                " **[BREAKING]**"
            } else {
                ""
            };
            let detail = match &d.change {
                SymbolChangeKind::Added => "added".to_string(),
                SymbolChangeKind::Removed => "removed".to_string(),
                SymbolChangeKind::RenamedOrMoved {
                    old_qualified_name,
                    old_file_path,
                    similarity,
                } => format!(
                    "renamed/moved from `{old_qualified_name}` in `{old_file_path}` (sim {:.2})",
                    similarity
                ),
                SymbolChangeKind::SignatureModified {
                    old_signature,
                    new_signature,
                } => format!("signature `{old_signature}` -> `{new_signature}`"),
                SymbolChangeKind::VisibilityChanged {
                    old_visibility,
                    new_visibility,
                } => format!("visibility {:?} -> {:?}", old_visibility, new_visibility),
                SymbolChangeKind::BodyModified {
                    old_lines,
                    new_lines,
                } => format!("implementation updated ({old_lines} -> {new_lines} lines)"),
            };
            out.push_str(&format!(
                "- `{}` ({} `{}`): {}{}\n",
                d.file_path,
                d.kind.as_str(),
                d.qualified_name,
                detail,
                breaking_tag
            ));
        }

        for imp in &self.import_deltas {
            if !imp.added_imports.is_empty() || !imp.removed_imports.is_empty() {
                out.push_str(&format!(
                    "- `{}` imports: +{} / -{}\n",
                    imp.file_path,
                    imp.added_imports.len(),
                    imp.removed_imports.len()
                ));
            }
        }
        out
    }
}

/// AST/Outline-aware semantic diff analyzer classifying structural symbol mutations across snapshots.
#[derive(Debug, Clone)]
pub struct SemanticDiffAnalyzer {
    pub rename_similarity_threshold: f64,
}

impl Default for SemanticDiffAnalyzer {
    fn default() -> Self {
        Self {
            rename_similarity_threshold: 0.58,
        }
    }
}

impl SemanticDiffAnalyzer {
    /// Compares `before_files` and `after_files` (`rel_path -> source_text`) producing symbol-level semantic deltas.
    pub fn compare_snapshots(
        &self,
        before_files: &BTreeMap<String, String>,
        after_files: &BTreeMap<String, String>,
    ) -> SemanticDiffReport {
        let all_paths: BTreeSet<&String> = before_files.keys().chain(after_files.keys()).collect();

        let mut unmatched_removed: Vec<(SymbolDef, String)> = Vec::new();
        let mut unmatched_added: Vec<(SymbolDef, String)> = Vec::new();
        let mut deltas: Vec<SemanticSymbolDelta> = Vec::new();
        let mut import_deltas: Vec<ImportDelta> = Vec::new();
        let mut files_compared = 0usize;

        for path in all_paths {
            let old_src = before_files.get(path.as_str()).map(String::as_str).unwrap_or("");
            let new_src = after_files.get(path.as_str()).map(String::as_str).unwrap_or("");
            if old_src == new_src {
                continue;
            }
            files_compared += 1;

            let old_outline = if old_src.is_empty() {
                empty_outline(path)
            } else {
                extract_file_outline(path, old_src)
            };
            let new_outline = if new_src.is_empty() {
                empty_outline(path)
            } else {
                extract_file_outline(path, new_src)
            };

            if let Some(imp_delta) = compute_import_delta(path, &old_outline, &new_outline) {
                import_deltas.push(imp_delta);
            }

            let mut old_map: HashMap<(String, SymbolKind), &SymbolDef> = HashMap::new();
            for d in &old_outline.definitions {
                old_map.insert((d.qualified_name.clone(), d.kind), d);
            }

            let mut matched_old_keys: HashSet<(String, SymbolKind)> = HashSet::new();

            for new_def in &new_outline.definitions {
                let key = (new_def.qualified_name.clone(), new_def.kind);
                if let Some(old_def) = old_map.get(&key) {
                    matched_old_keys.insert(key);
                    if let Some(delta) = classify_matched_pair(old_def, old_src, new_def, new_src) {
                        deltas.push(delta);
                    }
                } else {
                    let body_slice = new_def.span.slice_safe(new_src).to_string();
                    unmatched_added.push((new_def.clone(), body_slice));
                }
            }

            for old_def in &old_outline.definitions {
                let key = (old_def.qualified_name.clone(), old_def.kind);
                if !matched_old_keys.contains(&key) {
                    let body_slice = old_def.span.slice_safe(old_src).to_string();
                    unmatched_removed.push((old_def.clone(), body_slice));
                }
            }
        }

        // Cross-file & intra-file rename/move matching over unmatched removed vs added symbols.
        let mut used_removed = vec![false; unmatched_removed.len()];
        let mut used_added = vec![false; unmatched_added.len()];

        let mut candidate_pairs: Vec<(usize, usize, f64)> = Vec::new();
        for (r_idx, (r_def, r_body)) in unmatched_removed.iter().enumerate() {
            for (a_idx, (a_def, a_body)) in unmatched_added.iter().enumerate() {
                if r_def.kind != a_def.kind {
                    continue;
                }
                let sim = compute_symbol_similarity(r_def, r_body, a_def, a_body);
                if sim >= self.rename_similarity_threshold {
                    candidate_pairs.push((r_idx, a_idx, sim));
                }
            }
        }
        candidate_pairs.sort_by(|x, y| {
            y.2.partial_cmp(&x.2)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        for (r_idx, a_idx, sim) in candidate_pairs {
            if used_removed[r_idx] || used_added[a_idx] {
                continue;
            }
            used_removed[r_idx] = true;
            used_added[a_idx] = true;
            let (r_def, _) = &unmatched_removed[r_idx];
            let (a_def, _) = &unmatched_added[a_idx];
            let is_breaking = r_def.visibility.is_exported();
            deltas.push(SemanticSymbolDelta {
                file_path: a_def.file_path.clone(),
                symbol_name: a_def.name.clone(),
                qualified_name: a_def.qualified_name.clone(),
                kind: a_def.kind,
                visibility: a_def.visibility,
                change: SymbolChangeKind::RenamedOrMoved {
                    old_qualified_name: r_def.qualified_name.clone(),
                    old_file_path: r_def.file_path.clone(),
                    similarity: sim,
                },
                is_breaking_public_api: is_breaking,
            });
        }

        for (r_idx, (r_def, _)) in unmatched_removed.into_iter().enumerate() {
            if !used_removed[r_idx] {
                let is_breaking = r_def.visibility.is_exported();
                deltas.push(SemanticSymbolDelta {
                    file_path: r_def.file_path,
                    symbol_name: r_def.name,
                    qualified_name: r_def.qualified_name,
                    kind: r_def.kind,
                    visibility: r_def.visibility,
                    change: SymbolChangeKind::Removed,
                    is_breaking_public_api: is_breaking,
                });
            }
        }

        for (a_idx, (a_def, _)) in unmatched_added.into_iter().enumerate() {
            if !used_added[a_idx] {
                deltas.push(SemanticSymbolDelta {
                    file_path: a_def.file_path,
                    symbol_name: a_def.name,
                    qualified_name: a_def.qualified_name,
                    kind: a_def.kind,
                    visibility: a_def.visibility,
                    change: SymbolChangeKind::Added,
                    is_breaking_public_api: false,
                });
            }
        }

        deltas.sort_by(|a, b| {
            (&a.file_path, &a.qualified_name).cmp(&(&b.file_path, &b.qualified_name))
        });
        let breaking_changes_count = deltas.iter().filter(|d| d.is_breaking_public_api).count();

        SemanticDiffReport {
            files_compared,
            symbol_deltas: deltas,
            import_deltas,
            breaking_changes_count,
        }
    }
}

fn classify_matched_pair(
    old_def: &SymbolDef,
    old_src: &str,
    new_def: &SymbolDef,
    new_src: &str,
) -> Option<SemanticSymbolDelta> {
    if old_def.signature != new_def.signature {
        let is_breaking = old_def.visibility.is_exported()
            && (old_def.parameters != new_def.parameters
                || old_def.return_type != new_def.return_type
                || !new_def.visibility.is_exported());
        return Some(SemanticSymbolDelta {
            file_path: new_def.file_path.clone(),
            symbol_name: new_def.name.clone(),
            qualified_name: new_def.qualified_name.clone(),
            kind: new_def.kind,
            visibility: new_def.visibility,
            change: SymbolChangeKind::SignatureModified {
                old_signature: old_def.signature.clone(),
                new_signature: new_def.signature.clone(),
            },
            is_breaking_public_api: is_breaking,
        });
    }

    if old_def.visibility != new_def.visibility {
        let narrowed = old_def.visibility.is_exported() && !new_def.visibility.is_exported();
        return Some(SemanticSymbolDelta {
            file_path: new_def.file_path.clone(),
            symbol_name: new_def.name.clone(),
            qualified_name: new_def.qualified_name.clone(),
            kind: new_def.kind,
            visibility: new_def.visibility,
            change: SymbolChangeKind::VisibilityChanged {
                old_visibility: old_def.visibility,
                new_visibility: new_def.visibility,
            },
            is_breaking_public_api: narrowed,
        });
    }

    // For leaf or non-container definitions, compare whitespace-normalized body slices.
    let old_slice = normalize_signature(old_def.span.slice_safe(old_src));
    let new_slice = normalize_signature(new_def.span.slice_safe(new_src));
    if old_slice != new_slice && !new_def.kind.is_container() {
        return Some(SemanticSymbolDelta {
            file_path: new_def.file_path.clone(),
            symbol_name: new_def.name.clone(),
            qualified_name: new_def.qualified_name.clone(),
            kind: new_def.kind,
            visibility: new_def.visibility,
            change: SymbolChangeKind::BodyModified {
                old_lines: old_def.span.line_span_len(),
                new_lines: new_def.span.line_span_len(),
            },
            is_breaking_public_api: false,
        });
    }
    None
}

fn compute_import_delta(
    file_path: &str,
    old_outline: &FileOutline,
    new_outline: &FileOutline,
) -> Option<ImportDelta> {
    let old_set: BTreeSet<String> = old_outline
        .imports
        .iter()
        .map(|i| i.raw_specifier.clone())
        .collect();
    let new_set: BTreeSet<String> = new_outline
        .imports
        .iter()
        .map(|i| i.raw_specifier.clone())
        .collect();

    let added: Vec<String> = new_set.difference(&old_set).cloned().collect();
    let removed: Vec<String> = old_set.difference(&new_set).cloned().collect();
    if added.is_empty() && removed.is_empty() {
        None
    } else {
        Some(ImportDelta {
            file_path: file_path.to_string(),
            added_imports: added,
            removed_imports: removed,
        })
    }
}

fn compute_symbol_similarity(
    a_def: &SymbolDef,
    a_body: &str,
    b_def: &SymbolDef,
    b_body: &str,
) -> f64 {
    let a_tokens = identifier_bag(a_body, &a_def.name);
    let b_tokens = identifier_bag(b_body, &b_def.name);
    let body_jaccard = if a_tokens.is_empty() && b_tokens.is_empty() {
        1.0
    } else {
        let inter = a_tokens.intersection(&b_tokens).count() as f64;
        let union = a_tokens.union(&b_tokens).count() as f64;
        if union == 0.0 { 0.0 } else { inter / union }
    };

    let param_sim = if a_def.parameters.is_empty() && b_def.parameters.is_empty() {
        1.0
    } else if a_def.parameters.len() == b_def.parameters.len() {
        let matching_types = a_def
            .parameters
            .iter()
            .zip(b_def.parameters.iter())
            .filter(|(pa, pb)| pa.type_annotation == pb.type_annotation)
            .count();
        matching_types as f64 / a_def.parameters.len() as f64
    } else {
        0.2
    };

    let ret_bonus = if a_def.return_type == b_def.return_type {
        1.0
    } else {
        0.4
    };
    0.60 * body_jaccard + 0.25 * param_sim + 0.15 * ret_bonus
}

fn identifier_bag(text: &str, own_name: &str) -> HashSet<String> {
    let mut bag = HashSet::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else if !cur.is_empty() {
            if cur != own_name && cur.len() >= 2 {
                bag.insert(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if !cur.is_empty() && cur != own_name && cur.len() >= 2 {
        bag.insert(cur);
    }
    bag
}

fn empty_outline(path: &str) -> FileOutline {
    FileOutline::new(
        path,
        crate::code_intel::types::Language::Unknown,
        "",
        0,
        Vec::new(),
        Vec::new(),
        Vec::new(),
    )
}
