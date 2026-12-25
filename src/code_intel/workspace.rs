use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::code_intel::extract_file_outline;
use crate::code_intel::types::{
    CodeIntelError, CodeIntelResult, FileOutline, ImportDecl, Language,
};

const DEFAULT_IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    "dist",
    "build",
    ".next",
    ".turbo",
    ".idea",
    ".vscode",
    "vendor",
];

#[derive(Debug, Clone)]
pub struct IndexConfig {
    pub max_file_bytes: usize,
    pub ignored_dirs: HashSet<String>,
    pub include_docs_and_configs: bool,
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: 1_048_576,
            ignored_dirs: DEFAULT_IGNORED_DIRS.iter().map(|s| (*s).to_string()).collect(),
            include_docs_and_configs: true,
        }
    }
}

/// Incremental repository file indexer with SHA-256 content-hash memoization.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceIndexer {
    config: IndexConfig,
    outlines: BTreeMap<String, FileOutline>,
}

impl WorkspaceIndexer {
    pub fn new(config: IndexConfig) -> Self {
        Self {
            config,
            outlines: BTreeMap::new(),
        }
    }

    pub fn outlines(&self) -> &BTreeMap<String, FileOutline> {
        &self.outlines
    }

    pub fn get_outline(&self, rel_path: &str) -> Option<&FileOutline> {
        self.outlines.get(rel_path)
    }

    pub fn file_count(&self) -> usize {
        self.outlines.len()
    }

    /// Inserts or refreshes an in-memory file; skips re-parsing if SHA-256 hash is unchanged.
    /// Returns `true` if the file was newly parsed or updated.
    pub fn upsert_file(&mut self, rel_path: &str, content: &str) -> bool {
        let normalized = normalize_rel_path(rel_path);
        let hash = FileOutline::compute_sha256(content);
        if self
            .outlines
            .get(&normalized)
            .is_some_and(|existing| existing.content_hash == hash)
        {
            return false;
        }
        let outline = extract_file_outline(&normalized, content);
        if outline.language == Language::Unknown {
            return false;
        }
        if !self.config.include_docs_and_configs && !outline.language.is_code_language() {
            return false;
        }
        self.outlines.insert(normalized, outline);
        true
    }

    pub fn remove_file(&mut self, rel_path: &str) -> Option<FileOutline> {
        self.outlines.remove(&normalize_rel_path(rel_path))
    }

    /// Walks `root` recursively, indexing all supported text files and pruning deleted entries.
    pub fn index_directory(&mut self, root: &Path) -> CodeIntelResult<IndexSummary> {
        let ignore_rules = load_simple_gitignore(root);
        let mut seen = HashSet::new();
        let mut summary = IndexSummary::default();
        self.walk_dir(root, root, &ignore_rules, &mut seen, &mut summary)?;

        let stale: Vec<String> = self
            .outlines
            .keys()
            .filter(|k| !seen.contains(*k))
            .cloned()
            .collect();
        summary.removed_files = stale.len();
        for k in stale {
            self.outlines.remove(&k);
        }
        summary.total_indexed_files = self.outlines.len();
        Ok(summary)
    }

    fn walk_dir(
        &mut self,
        root: &Path,
        dir: &Path,
        ignore_rules: &[String],
        seen: &mut HashSet<String>,
        summary: &mut IndexSummary,
    ) -> CodeIntelResult<()> {
        let entries = fs::read_dir(dir).map_err(|e| CodeIntelError::Io {
            path: dir.display().to_string(),
            message: e.to_string(),
        })?;

        let mut sorted_paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|x| x.path())).collect();
        sorted_paths.sort();

        for path in sorted_paths {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");

            if matches_gitignore(&rel, name, ignore_rules) {
                continue;
            }

            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if self.config.ignored_dirs.contains(name) || name.starts_with('.') {
                    continue;
                }
                self.walk_dir(root, &path, ignore_rules, seen, summary)?;
            } else if meta.is_file() {
                if meta.len() as usize > self.config.max_file_bytes {
                    summary.skipped_files += 1;
                    continue;
                }
                if Language::from_path(&path) == Language::Unknown {
                    continue;
                }
                let bytes = match fs::read(&path) {
                    Ok(b) => b,
                    Err(_) => {
                        summary.skipped_files += 1;
                        continue;
                    }
                };
                // Skip binary files containing NUL bytes in the first 8 KiB.
                if bytes.iter().take(8192).any(|b| *b == 0) {
                    summary.skipped_files += 1;
                    continue;
                }
                let Ok(content) = String::from_utf8(bytes) else {
                    summary.skipped_files += 1;
                    continue;
                };
                seen.insert(rel.clone());
                if self.upsert_file(&rel, &content) {
                    summary.reparsed_files += 1;
                } else {
                    summary.cached_files += 1;
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IndexSummary {
    pub total_indexed_files: usize,
    pub reparsed_files: usize,
    pub cached_files: usize,
    pub removed_files: usize,
    pub skipped_files: usize,
}

pub fn normalize_rel_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    let mut stack: Vec<&str> = Vec::new();
    for seg in replaced.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    stack.join("/")
}

fn parent_dir_segments(rel_file: &str) -> Vec<String> {
    let mut segs: Vec<String> = rel_file
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    segs.pop();
    segs
}

/// Resolves an [`ImportDecl`] from `from_file` against the set of indexed repository paths.
pub fn resolve_import_targets(
    from_file: &str,
    language: Language,
    decl: &ImportDecl,
    known_files: &BTreeMap<String, FileOutline>,
) -> Vec<String> {
    let mut matches = Vec::new();
    match language {
        Language::Rust => resolve_rust_import(from_file, decl, known_files, &mut matches),
        Language::Python => resolve_python_import(from_file, decl, known_files, &mut matches),
        Language::TypeScript | Language::JavaScript => {
            resolve_ts_js_import(from_file, decl, known_files, &mut matches);
        }
        Language::Go => resolve_go_import(decl, known_files, &mut matches),
        Language::Java => resolve_java_import(decl, known_files, &mut matches),
        Language::C | Language::Cpp => {
            resolve_c_cpp_import(from_file, decl, known_files, &mut matches);
        }
        Language::Markdown | Language::Toml => {
            resolve_relative_doc_link(from_file, decl, known_files, &mut matches);
        }
        Language::Sql | Language::Unknown => {}
    }
    matches.sort();
    matches.dedup();
    matches
}

fn resolve_rust_import(
    from_file: &str,
    decl: &ImportDecl,
    known: &BTreeMap<String, FileOutline>,
    out: &mut Vec<String>,
) {
    // Handle `mod child;` relative to current Rust module file.
    if decl.raw_specifier.starts_with("mod ")
        && let Some(mod_name) = decl.module_path.first()
    {
        let mut base_dir = parent_dir_segments(from_file);
        let stem = Path::new(from_file)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if !matches!(stem, "lib" | "main" | "mod") {
            base_dir.push(stem.to_string());
        }
        let prefix = if base_dir.is_empty() {
            String::new()
        } else {
            format!("{}/", base_dir.join("/"))
        };
        for cand in [
            format!("{prefix}{mod_name}.rs"),
            format!("{prefix}{mod_name}/mod.rs"),
        ] {
            if known.contains_key(&cand) {
                out.push(cand);
            }
        }
        return;
    }

    let mut segs = decl.module_path.clone();
    if segs.is_empty() {
        return;
    }
    let crate_root = infer_rust_crate_src_dir(from_file);
    let mut dir_segs = match segs.first().map(String::as_str) {
        Some("crate") => {
            segs.remove(0);
            crate_root
        }
        Some("self") => {
            segs.remove(0);
            rust_current_module_dir(from_file)
        }
        Some("super") => {
            let mut cur = rust_current_module_dir(from_file);
            while segs.first().is_some_and(|s| s == "super") {
                segs.remove(0);
                cur.pop();
            }
            cur
        }
        _ => crate_root,
    };
    dir_segs.extend(segs);

    // Try progressively shorter prefixes because trailing segments may be types/functions inside a module.
    for take_len in (1..=dir_segs.len()).rev() {
        let joined = dir_segs[..take_len].join("/");
        let f1 = format!("{joined}.rs");
        let f2 = format!("{joined}/mod.rs");
        let mut hit = false;
        if known.contains_key(&f1) {
            out.push(f1);
            hit = true;
        }
        if known.contains_key(&f2) {
            out.push(f2);
            hit = true;
        }
        if hit {
            break;
        }
    }
}

fn infer_rust_crate_src_dir(from_file: &str) -> Vec<String> {
    let segs: Vec<String> = from_file.split('/').map(str::to_string).collect();
    if let Some(pos) = segs.iter().rposition(|s| s == "src") {
        segs[..=pos].to_vec()
    } else {
        Vec::new()
    }
}

fn rust_current_module_dir(from_file: &str) -> Vec<String> {
    let mut dir = parent_dir_segments(from_file);
    let stem = Path::new(from_file)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if !matches!(stem, "lib" | "main" | "mod") {
        dir.push(stem.to_string());
    }
    dir
}

fn resolve_python_import(
    from_file: &str,
    decl: &ImportDecl,
    known: &BTreeMap<String, FileOutline>,
    out: &mut Vec<String>,
) {
    let mut base = if decl.is_relative {
        let mut dir = parent_dir_segments(from_file);
        for _ in 1..decl.relative_up {
            dir.pop();
        }
        dir
    } else {
        Vec::new()
    };
    base.extend(decl.module_path.iter().cloned());

    let try_py_candidates = |segs: &[String], out: &mut Vec<String>| {
        if segs.is_empty() {
            return;
        }
        let joined = segs.join("/");
        for ext in [".py", ".pyi", "/__init__.py"] {
            let cand = format!("{joined}{ext}");
            if known.contains_key(&cand) {
                out.push(cand);
            }
        }
    };

    try_py_candidates(&base, out);
    // Also check `from pkg import submodule` where `submodule` is a `.py` file.
    for item in &decl.items {
        let mut sub = base.clone();
        sub.push(item.original_name.clone());
        try_py_candidates(&sub, out);
    }

    if out.is_empty() && !decl.is_relative && !decl.module_path.is_empty() {
        let suffix_py = format!("{}.py", decl.module_path.join("/"));
        let suffix_init = format!("{}/__init__.py", decl.module_path.join("/"));
        for k in known.keys() {
            if k.ends_with(&suffix_py) || k.ends_with(&suffix_init) {
                out.push(k.clone());
            }
        }
    }
}

fn resolve_ts_js_import(
    from_file: &str,
    decl: &ImportDecl,
    known: &BTreeMap<String, FileOutline>,
    out: &mut Vec<String>,
) {
    let mut base = if decl.is_relative {
        let mut dir = parent_dir_segments(from_file);
        for _ in 0..decl.relative_up {
            dir.pop();
        }
        dir
    } else {
        Vec::new()
    };
    base.extend(decl.module_path.iter().cloned());
    if base.is_empty() {
        return;
    }

    let raw_joined = base.join("/");
    let stripped = raw_joined
        .strip_suffix(".js")
        .or_else(|| raw_joined.strip_suffix(".jsx"))
        .or_else(|| raw_joined.strip_suffix(".mjs"))
        .unwrap_or(&raw_joined);

    for cand in [
        raw_joined.clone(),
        format!("{stripped}.ts"),
        format!("{stripped}.tsx"),
        format!("{stripped}.mts"),
        format!("{stripped}.js"),
        format!("{stripped}.jsx"),
        format!("{stripped}.mjs"),
        format!("{stripped}/index.ts"),
        format!("{stripped}/index.tsx"),
        format!("{stripped}/index.js"),
    ] {
        if known.contains_key(&cand) {
            out.push(cand);
        }
    }
}

fn resolve_go_import(
    decl: &ImportDecl,
    known: &BTreeMap<String, FileOutline>,
    out: &mut Vec<String>,
) {
    if decl.module_path.is_empty() {
        return;
    }
    // Match the longest suffix of the Go import path against directory prefixes in the workspace.
    for start in 0..decl.module_path.len() {
        let dir_suffix = decl.module_path[start..].join("/");
        let found: Vec<String> = known
            .iter()
            .filter(|(k, v)| {
                v.language == Language::Go
                    && Path::new(k.as_str())
                        .parent()
                        .and_then(|p| p.to_str())
                        .is_some_and(|p| p == dir_suffix || p.ends_with(&format!("/{dir_suffix}")))
            })
            .map(|(k, _)| k.clone())
            .collect();
        if !found.is_empty() {
            out.extend(found);
            break;
        }
    }
}

fn resolve_java_import(
    decl: &ImportDecl,
    known: &BTreeMap<String, FileOutline>,
    out: &mut Vec<String>,
) {
    if decl.module_path.is_empty() {
        return;
    }
    if decl.is_wildcard {
        let dir_suffix = decl.module_path.join("/");
        for (k, v) in known {
            if v.language == Language::Java && k.contains(&format!("{dir_suffix}/")) {
                out.push(k.clone());
            }
        }
    } else {
        let file_suffix = format!("{}.java", decl.module_path.join("/"));
        for k in known.keys() {
            if k == &file_suffix || k.ends_with(&format!("/{file_suffix}")) {
                out.push(k.clone());
            }
        }
    }
}

fn resolve_c_cpp_import(
    from_file: &str,
    decl: &ImportDecl,
    known: &BTreeMap<String, FileOutline>,
    out: &mut Vec<String>,
) {
    if decl.module_path.is_empty() {
        return;
    }
    if decl.is_relative {
        let mut dir = parent_dir_segments(from_file);
        for _ in 0..decl.relative_up {
            dir.pop();
        }
        dir.extend(decl.module_path.iter().cloned());
        let cand = dir.join("/");
        if known.contains_key(&cand) {
            out.push(cand);
            return;
        }
    }
    let suffix = decl.module_path.join("/");
    for k in known.keys() {
        if k == &suffix || k.ends_with(&format!("/{suffix}")) {
            out.push(k.clone());
        }
    }
}

fn resolve_relative_doc_link(
    from_file: &str,
    decl: &ImportDecl,
    known: &BTreeMap<String, FileOutline>,
    out: &mut Vec<String>,
) {
    let mut dir = if decl.is_relative {
        let mut d = parent_dir_segments(from_file);
        for _ in 0..decl.relative_up {
            d.pop();
        }
        d
    } else {
        Vec::new()
    };
    dir.extend(decl.module_path.iter().cloned());
    let cand = dir.join("/");
    if known.contains_key(&cand) {
        out.push(cand);
    } else {
        for (k, _) in known.range(format!("{cand}/")..) {
            if k.starts_with(&format!("{cand}/")) {
                out.push(k.clone());
            } else {
                break;
            }
        }
    }
}

fn load_simple_gitignore(root: &Path) -> Vec<String> {
    let Ok(raw) = fs::read_to_string(root.join(".gitignore")) else {
        return Vec::new();
    };
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with('!'))
        .map(|l| l.trim_matches('/').to_string())
        .collect()
}

fn matches_gitignore(rel_path: &str, file_name: &str, rules: &[String]) -> bool {
    for rule in rules {
        if let Some(ext) = rule.strip_prefix("*.") {
            if file_name.ends_with(&format!(".{ext}")) {
                return true;
            }
        } else if rel_path == rule
            || file_name == rule
            || rel_path.starts_with(&format!("{rule}/"))
        {
            return true;
        }
    }
    false
}
