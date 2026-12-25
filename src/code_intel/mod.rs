#![forbid(unsafe_code)]

//! Repository Map, Polyglot Structural Code Intelligence, and Atomic Patch Engine.
//!
//! Inspired by Claude Code, Aider RepoMap, and SWE-agent workbenches, `code_intel` provides:
//! - Hand-crafted pure-Rust multi-language lexical scanning and structural symbol/reference
//!   extraction (`span`, `types`, `lexer`, `cursor`, `extract_*`).

pub mod cursor;
pub mod dep_graph;
pub mod extract_c_cpp;
pub mod extract_doc;
pub mod extract_go;
pub mod extract_java;
pub mod extract_python;
pub mod extract_rust;
mod extract_rust_refs;
pub mod extract_sql;
mod extract_ts_imports;
pub mod extract_ts_js;
pub mod lexer;
pub mod lsp;
pub mod patch;
pub mod repomap;
pub mod span;
pub mod types;
pub mod workbench;
pub mod workspace;

use std::path::Path;

pub use cursor::{TokenCursor, clean_doc_summary, normalize_signature};
pub use dep_graph::{FileCoupling, RepoGraph, SymbolEdge};
pub use extract_c_cpp::extract_c_cpp_outline;
pub use extract_doc::{extract_markdown_outline, extract_toml_outline};
pub use extract_go::extract_go_outline;
pub use extract_java::extract_java_outline;
pub use extract_python::extract_python_outline;
pub use extract_rust::extract_rust_outline;
pub use extract_sql::extract_sql_outline;
pub use extract_ts_js::extract_ts_js_outline;
pub use lexer::{LexProfile, LexToken, SourceScanner, TokenKind};
pub use lsp::{
    BuildCheckReport, DiagLevel, DiagTool, LspClient, LspDiagnostic, LspHover, LspLocation,
    LspPosition, LspRange, LspTransport, ParsedTestFailure, ReplacementEdit, StructuredDiagnostic,
    file_path_to_uri, parse_cargo_output, parse_eslint_output, parse_go_test_output,
    parse_pytest_output, parse_tsc_output, uri_to_file_path,
};
pub use patch::{
    AppliedFileReceipt, AtomicEditTransaction, BufferPatchApplier, CascadeConfig, CascadeMatcher,
    EditJournal, FileEditKind, FilePatchSpec, MatchLevel, MatchResolution, PatchDialect,
    PatchFailureReason, SearchReplaceBlock, TransactionPreview, generate_unified_diff, parse_patch,
};
pub use repomap::{
    PageRankConfig, RankedSymbol, RenderedRepoMap, RepoMapBuilder, RepoMapQuery, estimate_tokens,
};
pub use types::{
    CodeIntelError, CodeIntelResult, FileOutline, ImportDecl, ImportItem, Language, LineCol,
    LineIndex, OutlineDiagnostic, ParamSpec, RefKind, SymbolDef, SymbolId, SymbolKind, SymbolRef,
    TextSpan, Visibility,
};
pub use workbench::{
    BlastRadiusAnalyzer, BlastRadiusReport, CodebaseWorkbench, ConflictCategory, ContextPacker,
    DiagnosticRepairPlanner, ExperimentReport, ExperimentSpec, ImpactSeverity, LoopHealthStatus,
    PatchEvaluationBundle, PreCommitGate, QualityGateConfig, QualityGateReport,
    SemanticDiffAnalyzer, SemanticDiffReport, SymbolChangeKind, TestSelectionPlan, TestSelector,
    ThreeWayMergeOutcome, ThreeWayMerger, WorkbenchConfig, WorktreeExperimentRunner,
};
pub use workspace::{IndexConfig, IndexSummary, WorkspaceIndexer, resolve_import_targets};

/// Extracts a structural [`FileOutline`] from `source` based on `file_path` and optional content cues.
pub fn extract_file_outline(file_path: &str, source: &str) -> FileOutline {
    let language = Language::from_path_and_content(Path::new(file_path), source);
    extract_outline_for_language(file_path, source, language)
}

/// Extracts a structural [`FileOutline`] for an explicitly specified [`Language`].
pub fn extract_outline_for_language(
    file_path: &str,
    source: &str,
    language: Language,
) -> FileOutline {
    match language {
        Language::Rust => extract_rust_outline(file_path, source),
        Language::Python => extract_python_outline(file_path, source),
        Language::TypeScript | Language::JavaScript => {
            extract_ts_js_outline(file_path, source, language)
        }
        Language::Go => extract_go_outline(file_path, source),
        Language::Java => extract_java_outline(file_path, source),
        Language::C | Language::Cpp => extract_c_cpp_outline(file_path, source, language),
        Language::Sql => extract_sql_outline(file_path, source),
        Language::Markdown => extract_markdown_outline(file_path, source),
        Language::Toml => extract_toml_outline(file_path, source),
        Language::Unknown => {
            let index = LineIndex::new(source);
            FileOutline::new(
                file_path,
                Language::Unknown,
                source,
                index.line_count(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_line_index_and_utf8_safe_span_slicing() {
        let src = "fn alpha() {}\n// 你好世界 emoji 🚀\npub struct Beta;\n";
        let idx = LineIndex::new(src);
        assert_eq!(idx.line_count(), 4);
        assert_eq!(idx.line_text(2, src), Some("// 你好世界 emoji 🚀"));

        let beta_pos = src.find("Beta").unwrap();
        let lc = idx.line_col(beta_pos, src);
        assert_eq!(lc, LineCol::new(3, 12));
        assert_eq!(idx.byte_offset(3, 12, src), Some(beta_pos));

        // Intentionally pick mid-codepoint byte offsets inside CJK comment and ensure slice_safe snaps cleanly.
        let cjk_pos = src.find('好').unwrap();
        let bad_span = TextSpan {
            start_byte: cjk_pos + 1,
            end_byte: cjk_pos + 2,
            start: LineCol::default(),
            end: LineCol::default(),
        };
        assert_eq!(bad_span.slice_safe(src), "好");
    }

    #[test]
    fn test_language_detection_and_cpp_header_disambiguation() {
        assert_eq!(
            Language::from_path_and_content(Path::new("src/main.rs"), ""),
            Language::Rust
        );
        assert_eq!(
            Language::from_path_and_content(Path::new("include/plain.h"), "struct foo { int x; };"),
            Language::C
        );
        assert_eq!(
            Language::from_path_and_content(
                Path::new("include/engine.h"),
                "namespace core {\ntemplate<typename T>\nclass Engine {};\n}"
            ),
            Language::Cpp
        );
        assert_eq!(
            Language::from_path_and_content(Path::new("scripts/run"), "#!/usr/bin/env python3\n"),
            Language::Python
        );
    }

    #[test]
    fn test_lexer_nested_comments_raw_strings_and_lifetimes() {
        let src = r####"
            /* outer /* inner */ still comment */
            /// Doc for lifetime fn
            pub fn borrow<'a>(r#type: &'a str) -> &'a str {
                let pat = r##"raw " } string"##;
                let ch = 'x';
                let _ = pat;
                let _ = ch;
                r#type
            }
        "####;
        let tokens = SourceScanner::tokenize_all(src, Language::Rust);
        assert!(tokens.iter().any(|t| t.kind == TokenKind::DocComment));
        assert!(tokens.iter().any(|t| t.kind == TokenKind::Lifetime && t.text == "'a"));
        assert!(tokens.iter().any(|t| t.kind == TokenKind::Ident && t.text == "type"));
        assert!(tokens.iter().any(|t| t.kind == TokenKind::CharLit && t.text == "'x'"));
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::StringLit && t.text.contains("raw \" } string"))
        );
    }

    #[test]
    fn test_rust_outline_use_trees_traits_impls_and_refs() {
        let src = r#"
use std::collections::{HashMap, HashSet as Set};
use crate::engine::{self, Driver, Runner as EngineRunner};

/// Executes repository indexing passes.
#[derive(Debug, Clone)]
pub struct Indexer {
    pub max_files: usize,
    driver: Driver,
}

pub trait Runnable: Send + Sync {
    fn execute(&self, limit: usize) -> Result<usize, EngineError>;
}

impl Runnable for Indexer {
    fn execute(&self, limit: usize) -> Result<usize, EngineError> {
        tracing::info!("running");
        helper_call(limit)
    }
}

pub(crate) async fn helper_call(n: usize) -> Result<usize, EngineError> {
    Ok(n)
}

#[macro_export]
macro_rules! declare_pass {
    ($name:ident) => {};
}
"#;
        let outline = extract_rust_outline("src/indexer.rs", src);
        assert_eq!(outline.imports.len(), 5);
        assert!(
            outline
                .imports
                .iter()
                .any(|i| i.items.iter().any(|it| it.original_name == "HashSet"
                    && it.local_alias.as_deref() == Some("Set")))
        );

        let indexer = outline.find_by_name("Indexer")[0];
        assert_eq!(indexer.kind, SymbolKind::Struct);
        assert_eq!(indexer.visibility, Visibility::Public);
        assert_eq!(
            indexer.doc_summary.as_deref(),
            Some("Executes repository indexing passes.")
        );
        let children = outline.children_of(indexer.id);
        assert_eq!(children.len(), 3);
        assert_eq!(
            children.iter().filter(|c| c.kind == SymbolKind::Field).count(),
            2
        );

        let method = outline.find_by_name("Indexer::execute")[0];
        assert_eq!(method.kind, SymbolKind::Method);
        assert_eq!(method.parent_id, Some(indexer.id));
        assert_eq!(method.parameters.len(), 2);

        let helper = outline.find_by_name("helper_call")[0];
        assert_eq!(helper.visibility, Visibility::Crate);

        let mac = outline.find_by_name("declare_pass")[0];
        assert_eq!(mac.kind, SymbolKind::Macro);
        assert_eq!(mac.visibility, Visibility::Public);

        assert!(
            outline
                .references
                .iter()
                .any(|r| r.name == "Runnable" && r.kind == RefKind::Implement)
        );
        assert!(
            outline
                .references
                .iter()
                .any(|r| r.name == "helper_call" && r.kind == RefKind::Call)
        );
        assert!(
            outline
                .references
                .iter()
                .any(|r| r.name == "info" && r.kind == RefKind::MacroInvoke)
        );
    }

    #[test]
    fn test_python_outline_indentation_scopes_docstrings_and_all() {
        let src = r#"
from ..core.base import (BaseAgent, AgentConfig as Cfg)
import os.path as osp

__all__ = ["PlannerAgent", "DEFAULT_STEPS"]

DEFAULT_STEPS = 12
_INTERNAL_FLAG = True

@register_agent("planner")
class PlannerAgent(BaseAgent):
    """Coordinates multi-step repository edits."""

    max_retries: int = 3

    def __init__(self, cfg: Cfg, verbose: bool = False) -> None:
        self.cfg = cfg

    async def plan(self, prompt: str, *tools: ToolSpec) -> PlanResult:
        """Synthesize an execution plan."""
        return build_plan(prompt)

def _private_helper(x: int) -> int:
    return x + 1
"#;
        let outline = extract_python_outline("agents/planner.py", src);
        assert_eq!(outline.imports.len(), 2);
        let rel_imp = &outline.imports[0];
        assert!(rel_imp.is_relative);
        assert_eq!(rel_imp.relative_up, 2);
        assert_eq!(rel_imp.module_path, vec!["core", "base"]);

        let cls = outline.find_by_name("PlannerAgent")[0];
        assert_eq!(cls.kind, SymbolKind::Class);
        assert_eq!(cls.visibility, Visibility::Public);
        assert_eq!(
            cls.doc_summary.as_deref(),
            Some("Coordinates multi-step repository edits.")
        );
        assert_eq!(cls.attributes, vec!["@register_agent(\"planner\")"]);

        let ctor = outline.find_by_name("PlannerAgent.__init__")[0];
        assert_eq!(ctor.kind, SymbolKind::Constructor);
        assert_eq!(ctor.parent_id, Some(cls.id));

        let plan = outline.find_by_name("PlannerAgent.plan")[0];
        assert_eq!(plan.kind, SymbolKind::Method);
        assert_eq!(plan.return_type.as_deref(), Some("PlanResult"));
        assert!(plan.parameters.iter().any(|p| p.name == "tools" && p.is_variadic));

        let priv_fn = outline.find_by_name("_private_helper")[0];
        assert_eq!(priv_fn.visibility, Visibility::Private);

        assert!(
            outline
                .references
                .iter()
                .any(|r| r.name == "BaseAgent" && r.kind == RefKind::Inherit)
        );
        assert!(
            outline
                .references
                .iter()
                .any(|r| r.name == "build_plan" && r.kind == RefKind::Call)
        );
    }

    #[test]
    fn test_typescript_outline_classes_interfaces_arrows_and_jsx() {
        let src = r#"
import React, { useState, type FC } from 'react';
import * as api from '../client/api';
const legacy = require('./legacy');

export interface PanelProps extends BaseProps {
    title: string;
    onSave(id: string): Promise<void>;
}

export type PanelMode = 'compact' | 'expanded';

/** Interactive code review panel. */
@observer
export class ReviewPanel extends BaseComponent implements Disposable {
    private activeId?: string;

    constructor(props: PanelProps) {
        super(props);
    }

    public async submitReview(note: string): Promise<ReviewReceipt> {
        return submitToServer(note);
    }
}

export const ToolbarView: FC<PanelProps> = ({ title }) => {
    return <ActionButton label={title} />;
};
"#;
        let outline = extract_ts_js_outline("ui/ReviewPanel.tsx", src, Language::TypeScript);
        assert_eq!(outline.imports.len(), 3);
        assert!(outline.find_by_name("PanelProps")[0].kind == SymbolKind::Interface);
        assert!(outline.find_by_name("PanelMode")[0].kind == SymbolKind::TypeAlias);

        let cls = outline.find_by_name("ReviewPanel")[0];
        assert_eq!(cls.kind, SymbolKind::Class);
        assert_eq!(cls.visibility, Visibility::Public);
        assert_eq!(
            cls.doc_summary.as_deref(),
            Some("Interactive code review panel.")
        );

        let method = outline.find_by_name("ReviewPanel.submitReview")[0];
        assert_eq!(method.kind, SymbolKind::Method);
        assert_eq!(method.return_type.as_deref(), Some("Promise<ReviewReceipt>"));

        let arrow = outline.find_by_name("ToolbarView")[0];
        assert_eq!(arrow.kind, SymbolKind::Function);
        assert_eq!(arrow.visibility, Visibility::Public);

        assert!(
            outline
                .references
                .iter()
                .any(|r| r.name == "BaseComponent" && r.kind == RefKind::Inherit)
        );
        assert!(
            outline
                .references
                .iter()
                .any(|r| r.name == "Disposable" && r.kind == RefKind::Implement)
        );
        assert!(
            outline
                .references
                .iter()
                .any(|r| r.name == "ActionButton" && r.kind == RefKind::Call)
        );
    }

    #[test]
    fn test_go_and_java_structural_extractors() {
        let go_src = r#"
package server

import (
    "context"
    mux "github.com/acme/router"
)

type Handler interface {
    Serve(ctx context.Context, req Request) Response
}

// Engine dispatches RPC calls.
type Engine struct {
    BaseEngine
    Port int
    secret string
}

func (e *Engine) Serve(ctx context.Context, req Request) Response {
    return dispatchReq(req)
}

func newInternalHelper() {}
"#;
        let go_out = extract_go_outline("server/engine.go", go_src);
        assert_eq!(go_out.imports.len(), 2);
        assert_eq!(go_out.find_by_name("Handler")[0].kind, SymbolKind::Interface);
        let eng = go_out.find_by_name("Engine")[0];
        assert_eq!(eng.visibility, Visibility::Public);
        let serve = go_out.find_by_name("Engine.Serve")[0];
        assert_eq!(serve.kind, SymbolKind::Method);
        assert_eq!(serve.parent_id, Some(eng.id));
        assert_eq!(
            go_out.find_by_name("newInternalHelper")[0].visibility,
            Visibility::PackagePrivate
        );
        assert!(
            go_out
                .references
                .iter()
                .any(|r| r.name == "BaseEngine" && r.kind == RefKind::Inherit)
        );

        let java_src = r#"
package com.acme.agent;

import java.util.List;
import static com.acme.util.Checks.verify;

@Service
public class TaskExecutor extends AbstractExecutor implements Runnable {
    public static final int MAX_WORKERS = 8;
    private WorkerPool pool;

    public TaskExecutor(WorkerPool pool) {
        this.pool = pool;
    }

    @Override
    public void run() {
        verify(pool);
    }
}
"#;
        let java_out = extract_java_outline("src/com/acme/agent/TaskExecutor.java", java_src);
        assert_eq!(java_out.imports.len(), 2);
        let cls = java_out.find_by_name("TaskExecutor")[0];
        assert_eq!(cls.kind, SymbolKind::Class);
        assert_eq!(cls.attributes, vec!["@Service"]);
        assert!(
            java_out
                .definitions
                .iter()
                .any(|d| d.name == "MAX_WORKERS" && d.kind == SymbolKind::Constant)
        );
        assert!(
            java_out
                .definitions
                .iter()
                .any(|d| d.kind == SymbolKind::Constructor && d.name == "TaskExecutor")
        );
        let run_m = java_out.find_by_name("TaskExecutor.run")[0];
        assert_eq!(run_m.attributes, vec!["@Override"]);
        assert!(
            java_out
                .references
                .iter()
                .any(|r| r.name == "AbstractExecutor" && r.kind == RefKind::Inherit)
        );
        assert!(
            java_out
                .references
                .iter()
                .any(|r| r.name == "Runnable" && r.kind == RefKind::Implement)
        );
    }

    #[test]
    fn test_cpp_sql_markdown_and_toml_extractors() {
        let cpp_src = r#"
#include <memory>
#include "core/scheduler.hpp"
#define MAX_SLOTS 64
#define CLAMP_VAL(x) ((x) > 0 ? (x) : 0)

namespace aumn::runtime {
using TaskHandle = uint64_t;

class WorkerNode : public BaseNode {
public:
    WorkerNode(int id);
    ~WorkerNode();
    bool step(TaskContext& ctx);
private:
    int node_id;
};
}

bool WorkerNode::step(TaskContext& ctx) {
    return execute_step(ctx);
}
"#;
        let cpp_out = extract_c_cpp_outline("src/worker.cpp", cpp_src, Language::Cpp);
        assert_eq!(cpp_out.imports.len(), 2);
        assert_eq!(cpp_out.find_by_name("MAX_SLOTS")[0].kind, SymbolKind::Constant);
        assert_eq!(cpp_out.find_by_name("CLAMP_VAL")[0].kind, SymbolKind::Macro);
        assert_eq!(
            cpp_out.find_by_name("aumn::runtime")[0].kind,
            SymbolKind::Namespace
        );
        assert_eq!(
            cpp_out.find_by_name("aumn::runtime::WorkerNode")[0].kind,
            SymbolKind::Class
        );
        assert!(
            cpp_out
                .definitions
                .iter()
                .any(|d| d.qualified_name == "WorkerNode::step" && d.kind == SymbolKind::Method)
        );

        let sql_src = r#"
CREATE TABLE organizations (
    id BIGINT PRIMARY KEY,
    slug TEXT NOT NULL UNIQUE
);

CREATE TABLE members (
    id BIGINT PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES organizations(id),
    role TEXT NOT NULL
);

CREATE VIEW active_members AS
WITH recent AS (SELECT id FROM organizations)
SELECT m.id, m.role FROM members m JOIN recent r ON r.id = m.org_id;

CREATE INDEX idx_members_org ON members(org_id);
"#;
        let sql_out = extract_sql_outline("schema/001_init.sql", sql_src);
        let members_tbl = sql_out.find_by_name("members")[0];
        assert_eq!(members_tbl.kind, SymbolKind::Table);
        assert_eq!(sql_out.children_of(members_tbl.id).len(), 3);
        assert_eq!(sql_out.find_by_name("active_members")[0].kind, SymbolKind::View);
        assert_eq!(sql_out.find_by_name("idx_members_org")[0].kind, SymbolKind::Index);
        assert!(
            sql_out
                .references
                .iter()
                .any(|r| r.name == "organizations" && r.kind == RefKind::TableRef)
        );
        // CTE `recent` should not be emitted as an external table dependency.
        assert!(!sql_out.references.iter().any(|r| r.name == "recent"));

        let md_src = "# Architecture\nSee [Indexer](./src/indexer.rs#L10) and `ignore`.\n```bash\n# Not a heading\n```\n## Storage Layer\nDetails.\n";
        let md_out = extract_markdown_outline("docs/ARCH.md", md_src);
        assert_eq!(md_out.definitions.len(), 2);
        let h1 = md_out.find_by_name("Architecture")[0];
        let h2 = md_out.find_by_name("Storage Layer")[0];
        assert_eq!(h2.parent_id, Some(h1.id));
        assert_eq!(md_out.imports.len(), 1);
        assert_eq!(md_out.imports[0].raw_specifier, "./src/indexer.rs");

        let toml_src = "[package]\nname = \"demo\"\n[dependencies.sub]\npath = \"../subcrate\"\n";
        let toml_out = extract_toml_outline("Cargo.toml", toml_src);
        assert!(toml_out.find_by_name("package")[0].kind == SymbolKind::SectionKey);
        assert_eq!(toml_out.imports.len(), 1);
        assert_eq!(toml_out.imports[0].raw_specifier, "../subcrate");
    }

    #[test]
    fn test_cross_file_repo_graph_cycles_and_pagerank_repomap_budget() {
        let mut indexer = WorkspaceIndexer::default();
        assert!(indexer.upsert_file(
            "src/traits.rs",
            "pub trait StorageBackend {\n    fn load(&self, key: &str) -> Option<String>;\n}\n"
        ));
        // Unchanged SHA-256 content must hit incremental cache (`false`).
        assert!(!indexer.upsert_file(
            "src/traits.rs",
            "pub trait StorageBackend {\n    fn load(&self, key: &str) -> Option<String>;\n}\n"
        ));
        indexer.upsert_file(
            "src/sqlite_store.rs",
            "use crate::traits::StorageBackend;\npub struct SqliteStore;\nimpl StorageBackend for SqliteStore {\n    fn load(&self, key: &str) -> Option<String> { Some(key.to_string()) }\n}\n",
        );
        indexer.upsert_file(
            "src/service.rs",
            "use crate::sqlite_store::SqliteStore;\nuse crate::cycle_b::ping_b;\npub fn run_service(s: &SqliteStore) { ping_b(); }\n",
        );
        indexer.upsert_file(
            "src/cycle_b.rs",
            "use crate::service::run_service;\nuse crate::sqlite_store::SqliteStore;\npub fn ping_b() { let s = SqliteStore; run_service(&s); }\n",
        );

        let graph = RepoGraph::build(indexer.outlines());
        assert!(graph.symbol_count() >= 6);
        assert_eq!(
            graph.file_dependencies("src/sqlite_store.rs"),
            vec!["src/traits.rs".to_string()]
        );

        let trait_sym = graph.find_symbols_named("StorageBackend")[0];
        let implementors = graph.subtypes_of(trait_sym.id);
        assert!(implementors.iter().any(|d| d.name == "SqliteStore"));

        let cycles = graph.detect_file_cycles();
        assert_eq!(cycles.len(), 1);
        assert_eq!(
            cycles[0],
            vec!["src/cycle_b.rs".to_string(), "src/service.rs".to_string()]
        );

        let builder = RepoMapBuilder::with_defaults(&graph);
        let mut query = RepoMapQuery {
            max_tokens: 45,
            include_doc_summaries: true,
            ..RepoMapQuery::default()
        };
        query
            .mentioned_identifiers
            .insert("StorageBackend".to_string());

        let tight_map = builder.build_map(&query);
        assert!(tight_map.estimated_tokens <= 45);
        assert!(tight_map.included_symbols >= 1);
        assert!(tight_map.rendered.contains("StorageBackend"));

        query.max_tokens = 500;
        let full_map = builder.build_map(&query);
        assert!(full_map.estimated_tokens <= 500);
        assert!(full_map.included_symbols > tight_map.included_symbols);
    }
}
