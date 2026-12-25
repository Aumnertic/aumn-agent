#![forbid(unsafe_code)]

//! Repository Map, Polyglot Structural Code Intelligence, and Atomic Patch Engine.
//!
//! Inspired by Claude Code, Aider RepoMap, and SWE-agent workbenches, `code_intel` provides:
//! - Hand-crafted pure-Rust multi-language lexical scanning and structural symbol/reference
//!   extraction (`span`, `types`, `lexer`, `cursor`, `extract_*`).

pub mod cursor;
pub mod extract_python;
pub mod extract_rust;
mod extract_rust_refs;
mod extract_ts_imports;
pub mod extract_ts_js;
pub mod lexer;
pub mod span;
pub mod types;

use std::path::Path;

pub use cursor::{TokenCursor, clean_doc_summary, normalize_signature};
pub use extract_python::extract_python_outline;
pub use extract_rust::extract_rust_outline;
pub use extract_ts_js::extract_ts_js_outline;
pub use lexer::{LexProfile, LexToken, SourceScanner, TokenKind};
pub use types::{
    CodeIntelError, CodeIntelResult, FileOutline, ImportDecl, ImportItem, Language, LineCol,
    LineIndex, OutlineDiagnostic, ParamSpec, RefKind, SymbolDef, SymbolId, SymbolKind, SymbolRef,
    TextSpan, Visibility,
};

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
        other => {
            let index = LineIndex::new(source);
            FileOutline::new(
                file_path,
                other,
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
}
