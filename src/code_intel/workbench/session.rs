use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::code_intel::dep_graph::RepoGraph;
use crate::code_intel::lsp::BuildCheckReport;
use crate::code_intel::patch::{
    AtomicEditTransaction, CascadeConfig, EditJournal, FileEditKind, JournalEntry, PatchDialect,
    PatchFailureReason, TransactionPreview, resolve_confined_path,
};
use crate::code_intel::repomap::{PageRankConfig, RenderedRepoMap, RepoMapBuilder, RepoMapQuery};
use crate::code_intel::types::{CodeIntelError, CodeIntelResult};
use crate::code_intel::workbench::blast_radius::{BlastRadiusAnalyzer, BlastRadiusReport};
use crate::code_intel::workbench::context_packer::{
    ContextPackRequest, ContextPacker, PackedAgentContext,
};
use crate::code_intel::workbench::quality_gate::{
    PreCommitGate, QualityGateConfig, QualityGateReport,
};
use crate::code_intel::workbench::semantic_diff::{SemanticDiffAnalyzer, SemanticDiffReport};
use crate::code_intel::workbench::impact_selector::{TestSelectionPlan, TestSelector};
use crate::code_intel::workspace::{IndexConfig, IndexSummary, WorkspaceIndexer};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatchEvaluationBundle {
    pub transaction_preview: TransactionPreview,
    pub semantic_diff: SemanticDiffReport,
    pub blast_radius: BlastRadiusReport,
    pub test_plan: TestSelectionPlan,
    pub quality_gate: QualityGateReport,
}

impl PatchEvaluationBundle {
    pub fn is_ready_to_commit(&self) -> bool {
        self.quality_gate.passed
    }
}

#[derive(Debug, Clone)]
pub struct WorkbenchConfig {
    pub index_config: IndexConfig,
    pub pagerank_config: PageRankConfig,
    pub cascade_config: CascadeConfig,
    pub quality_gate_config: QualityGateConfig,
    pub max_journal_entries: usize,
}

impl Default for WorkbenchConfig {
    fn default() -> Self {
        Self {
            index_config: IndexConfig::default(),
            pagerank_config: PageRankConfig::default(),
            cascade_config: CascadeConfig::default(),
            quality_gate_config: QualityGateConfig::default(),
            max_journal_entries: 64,
        }
    }
}

/// End-to-end SWE-agent Codebase Workbench uniting incremental polyglot indexing, PageRank RepoMap,
/// fuzzy transactional patching, semantic diffing, blast-radius analysis, test selection, and pre-commit gating.
pub struct CodebaseWorkbench {
    workspace_root: PathBuf,
    config: WorkbenchConfig,
    indexer: WorkspaceIndexer,
    graph: RepoGraph,
    journal: EditJournal,
}

impl CodebaseWorkbench {
    pub fn open(workspace_root: impl Into<PathBuf>, config: WorkbenchConfig) -> CodeIntelResult<Self> {
        let root = workspace_root.into();
        let mut indexer = WorkspaceIndexer::new(config.index_config.clone());
        if root.exists() {
            indexer.index_directory(&root)?;
        }
        let graph = RepoGraph::build(indexer.outlines());
        let journal = EditJournal::new(config.max_journal_entries);
        Ok(Self {
            workspace_root: root,
            config,
            indexer,
            graph,
            journal,
        })
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn indexer(&self) -> &WorkspaceIndexer {
        &self.indexer
    }

    pub fn graph(&self) -> &RepoGraph {
        &self.graph
    }

    pub fn journal(&self) -> &EditJournal {
        &self.journal
    }

    /// Re-scans the workspace incrementally (re-parsing only files whose SHA-256 changed) and rebuilds [`RepoGraph`].
    pub fn refresh_index(&mut self) -> CodeIntelResult<IndexSummary> {
        let summary = self.indexer.index_directory(&self.workspace_root)?;
        if summary.reparsed_files > 0 || summary.removed_files > 0 {
            self.graph = RepoGraph::build(self.indexer.outlines());
        }
        Ok(summary)
    }

    /// Builds a PageRank-ordered Repository Map dynamically fitted to `query.max_tokens`.
    pub fn build_repo_map(&self, query: &RepoMapQuery) -> RenderedRepoMap {
        let builder = RepoMapBuilder::new(&self.graph, self.config.pagerank_config.clone());
        builder.build_map(query)
    }

    /// Stages `patch_text` purely in memory and computes its semantic diff, blast radius,
    /// impacted test suite plan, and pre-commit quality gate findings without writing to disk.
    pub fn evaluate_patch(
        &self,
        description: &str,
        patch_text: &str,
        dialect: PatchDialect,
    ) -> Result<PatchEvaluationBundle, PatchFailureReason> {
        let mut tx = AtomicEditTransaction::with_config(
            &self.workspace_root,
            description,
            self.config.cascade_config.clone(),
        );
        tx.stage_patch_text(patch_text, dialect)?;
        let preview = tx.dry_run()?;

        // Materialize pre-image and post-image file maps for all touched files to run semantic & gate analyzers.
        let mut before_files: BTreeMap<String, String> = BTreeMap::new();
        let mut after_files: BTreeMap<String, String> = BTreeMap::new();
        let mut edited_paths: Vec<String> = Vec::new();

        for receipt in &preview.receipts {
            edited_paths.push(receipt.file_path.clone());
            let src_full = resolve_confined_path(&self.workspace_root, &receipt.file_path)?;
            let before_text = if src_full.exists() {
                fs::read_to_string(&src_full).unwrap_or_default()
            } else {
                String::new()
            };
            before_files.insert(receipt.file_path.clone(), before_text.clone());

            match &receipt.kind {
                FileEditKind::Delete => {}
                FileEditKind::Create | FileEditKind::Modify | FileEditKind::Rename { .. } => {
                    let post_text = apply_single_file_preview(
                        &self.workspace_root,
                        &self.config.cascade_config,
                        patch_text,
                        dialect,
                        &receipt.file_path,
                    )?;
                    let target_key = match &receipt.kind {
                        FileEditKind::Rename { to_path } => to_path.clone(),
                        _ => receipt.file_path.clone(),
                    };
                    if let Some(t) = post_text {
                        after_files.insert(target_key, t);
                    }
                }
            }
        }

        let semantic_diff = SemanticDiffAnalyzer::default().compare_snapshots(&before_files, &after_files);
        let blast_radius =
            BlastRadiusAnalyzer::default().analyze_semantic_diff(&self.graph, &semantic_diff);
        let test_plan = TestSelector::default().select_tests(
            self.indexer.outlines(),
            &self.graph,
            &edited_paths,
            &blast_radius,
        );
        let quality_gate =
            PreCommitGate::new(self.config.quality_gate_config.clone()).evaluate_files(&after_files);

        Ok(PatchEvaluationBundle {
            transaction_preview: preview,
            semantic_diff,
            blast_radius,
            test_plan,
            quality_gate,
        })
    }

    /// Evaluates `patch_text`, enforces the pre-commit quality gate when `enforce_quality_gate` is true,
    /// commits atomically with journal recording, and refreshes the incremental symbol graph.
    pub fn apply_patch_transactional(
        &mut self,
        description: &str,
        patch_text: &str,
        dialect: PatchDialect,
        enforce_quality_gate: bool,
    ) -> CodeIntelResult<PatchEvaluationBundle> {
        let bundle = self
            .evaluate_patch(description, patch_text, dialect)
            .map_err(|e| CodeIntelError::Patch(e.to_string()))?;

        if enforce_quality_gate && !bundle.quality_gate.passed {
            let summary = bundle
                .quality_gate
                .findings
                .iter()
                .map(|f| format!("{}:{:?} ({})", f.file_path, f.line, f.message))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(CodeIntelError::Workbench(format!(
                "pre-commit quality gate blocked commit ({} blockers): {summary}",
                bundle.quality_gate.blocker_count
            )));
        }

        let mut tx = AtomicEditTransaction::with_config(
            &self.workspace_root,
            description,
            self.config.cascade_config.clone(),
        );
        tx.stage_patch_text(patch_text, dialect)
            .map_err(|e| CodeIntelError::Patch(e.to_string()))?;
        tx.commit(Some(&mut self.journal))
            .map_err(|e| CodeIntelError::Patch(e.to_string()))?;

        self.refresh_index()?;
        Ok(bundle)
    }

    pub fn undo_last_edit(&mut self) -> CodeIntelResult<Option<JournalEntry>> {
        let entry = self
            .journal
            .undo_last(&self.workspace_root)
            .map_err(|e| CodeIntelError::Patch(e.to_string()))?;
        if entry.is_some() {
            self.refresh_index()?;
        }
        Ok(entry)
    }

    pub fn redo_last_edit(&mut self) -> CodeIntelResult<Option<JournalEntry>> {
        let entry = self
            .journal
            .redo_next(&self.workspace_root)
            .map_err(|e| CodeIntelError::Patch(e.to_string()))?;
        if entry.is_some() {
            self.refresh_index()?;
        }
        Ok(entry)
    }

    /// Packs a token-budgeted context prompt combining build diagnostics, focal symbols, and PageRank RepoMap.
    pub fn pack_agent_context(
        &self,
        max_tokens: usize,
        focal_identifiers: HashSet<String>,
        active_files: HashSet<String>,
        build_report: Option<&BuildCheckReport>,
    ) -> PackedAgentContext {
        let mut disk_contents = BTreeMap::new();
        for rel_path in self.indexer.outlines().keys() {
            if let Ok(full) = resolve_confined_path(&self.workspace_root, rel_path)
                && let Ok(text) = fs::read_to_string(full)
            {
                disk_contents.insert(rel_path.clone(), text);
            }
        }

        let mut req = ContextPackRequest::new(max_tokens, &disk_contents);
        req.focal_identifiers = focal_identifiers;
        req.active_files = active_files;
        req.build_report = build_report;

        let packer = ContextPacker::new(self.config.pagerank_config.clone());
        packer.pack(&self.graph, &req)
    }
}

fn apply_single_file_preview(
    workspace_root: &Path,
    cascade_config: &CascadeConfig,
    patch_text: &str,
    dialect: PatchDialect,
    target_rel_path: &str,
) -> Result<Option<String>, PatchFailureReason> {
    let specs = crate::code_intel::patch::parse_patch(patch_text, dialect)?;
    let applier = crate::code_intel::patch::BufferPatchApplier::new(cascade_config.clone());
    let full = resolve_confined_path(workspace_root, target_rel_path)?;
    let mut current = if full.exists() {
        Some(fs::read_to_string(&full).map_err(|e| PatchFailureReason::IoFailure {
            path: target_rel_path.to_string(),
            message: e.to_string(),
        })?)
    } else {
        None
    };

    for spec in specs.into_iter().filter(|s| s.file_path == target_rel_path) {
        let applied = applier.apply_to_buffer(&spec, current.as_deref())?;
        current = applied.new_content;
    }
    Ok(current)
}
