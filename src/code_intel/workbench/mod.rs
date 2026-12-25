//! SWE-agent Codebase Workbench.
//!
//! Combines isolated Git worktree experimentation, AST/outline-aware semantic diffing,
//! transitive symbol blast-radius & impact-driven test selection, pure-Rust 3-way `diff3`
//! merge conflict analysis, token-aware pre-commit quality gating, diagnostic repair-loop
//! convergence tracking, and token-budgeted context window packing.

pub mod blast_radius;
pub mod context_packer;
pub mod impact_selector;
pub mod merge_three_way;
pub mod quality_gate;
pub mod repair_loop;
pub mod semantic_diff;
pub mod session;
pub mod worktree_runner;

pub use blast_radius::{BlastRadiusAnalyzer, BlastRadiusReport, ImpactSeverity, ImpactedSymbol};
pub use context_packer::{
    ContextPackRequest, ContextPacker, ContextSectionKind, PackedAgentContext,
    PackedContextSection,
};
pub use impact_selector::{
    SelectedTestTarget, TestSelectionPlan, TestSelectionReason, TestSelector, is_test_file_path,
    is_test_symbol,
};
pub use merge_three_way::{
    ConflictCategory, MergeChunk, MergeConflictRegion, ThreeWayMergeConfig, ThreeWayMergeOutcome,
    ThreeWayMerger,
};
pub use quality_gate::{
    GateFinding, GateRuleId, GateSeverity, PreCommitGate, QualityGateConfig, QualityGateReport,
};
pub use repair_loop::{
    DiagnosticRepairPlanner, LoopHealthStatus, RepairIterationRecord, RepairTarget,
};
pub use semantic_diff::{
    ImportDelta, SemanticDiffAnalyzer, SemanticDiffReport, SemanticSymbolDelta, SymbolChangeKind,
};
pub use session::{CodebaseWorkbench, PatchEvaluationBundle, WorkbenchConfig};
pub use worktree_runner::{
    CommandRunOutcome, DiffStatSummary, ExperimentReport, ExperimentSpec, ShellCheckCmd,
    WorktreeExperimentRunner, run_bounded_command,
};

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};
    use std::time::Duration;

    use super::*;
    use crate::code_intel::lsp::parse_cargo_output;
    use crate::code_intel::patch::PatchDialect;

    #[test]
    fn test_semantic_diff_rename_and_breaking_signature_detection() {
        let mut before = BTreeMap::new();
        before.insert(
            "src/auth.rs".to_string(),
            "pub fn verify_token(tok: &str) -> bool {\n    tok.starts_with(\"ok_\") && tok.len() > 8\n}\n"
                .to_string(),
        );

        let mut after = BTreeMap::new();
        after.insert(
            "src/auth_v2.rs".to_string(),
            "pub fn validate_bearer_token(tok: &str) -> bool {\n    tok.starts_with(\"ok_\") && tok.len() > 8\n}\n"
                .to_string(),
        );

        let report = SemanticDiffAnalyzer::default().compare_snapshots(&before, &after);
        assert_eq!(report.symbol_deltas.len(), 1);
        assert_eq!(report.breaking_changes_count, 1);
        assert!(matches!(
            &report.symbol_deltas[0].change,
            SymbolChangeKind::RenamedOrMoved {
                old_qualified_name,
                old_file_path,
                ..
            } if old_qualified_name == "verify_token" && old_file_path == "src/auth.rs"
        ));
    }

    #[test]
    fn test_three_way_merge_additive_imports_and_symbol_conflict_classification() {
        let base = "\
use crate::a::Alpha;

pub fn compute(x: i32) -> i32 {
    x + 1
}
";
        let ours = "\
use crate::a::Alpha;
use crate::b::Beta;

pub fn compute(x: i32) -> i32 {
    x + 10
}
";
        let theirs = "\
use crate::a::Alpha;
use crate::c::Gamma;

pub fn compute(x: i32) -> i32 {
    x * 2
}
";
        let merger = ThreeWayMerger::default();
        let outcome = merger.merge_files("src/calc.rs", base, ours, theirs);
        // Import divergence should be cleanly auto-merged while `compute` body conflict is reported!
        assert_eq!(outcome.auto_resolved_imports, 1);
        assert_eq!(outcome.conflict_count, 1);
        assert!(outcome.merged_text.contains("use crate::b::Beta;"));
        assert!(outcome.merged_text.contains("use crate::c::Gamma;"));

        let conflict = outcome
            .chunks
            .iter()
            .find_map(|c| match c {
                MergeChunk::Conflict(r) => Some(r),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            conflict.category,
            ConflictCategory::OverlappingSymbolEdit {
                symbol_qualified_name: "compute".to_string()
            }
        );
    }

    #[test]
    fn test_pre_commit_gate_ignores_string_literals_and_catches_real_hazards() {
        let mut files = BTreeMap::new();
        // `todo!()` inside a string literal and `{` inside a raw string must NOT trigger false alarms.
        files.insert(
            "src/clean.rs".to_string(),
            "pub fn msg() -> &'static str {\n    \"mentioning todo!() and { in string is safe\"\n}\n"
                .to_string(),
        );
        let gate = PreCommitGate::default();
        let clean_rep = gate.evaluate_files(&files);
        assert!(clean_rep.passed);
        assert_eq!(clean_rep.findings.len(), 0);

        // Real unbalanced brace + hardcoded GitHub token + Python breakpoint must trigger blockers.
        let fake_tok = format!("ghp_{}", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4");
        files.insert(
            "src/bad.py".to_string(),
            format!("TOKEN = \"{fake_tok}\"\ndef run(:\n    breakpoint()\n"),
        );
        let bad_rep = gate.evaluate_files(&files);
        assert!(!bad_rep.passed);
        assert!(
            bad_rep
                .findings
                .iter()
                .any(|f| f.rule == GateRuleId::HardcodedSecretSuspect)
        );
        assert!(
            bad_rep
                .findings
                .iter()
                .any(|f| f.rule == GateRuleId::UnbalancedDelimiters)
        );
        assert!(
            bad_rep
                .findings
                .iter()
                .any(|f| f.rule == GateRuleId::DebugPrintOrBreakpoint)
        );
    }

    #[test]
    fn test_workbench_end_to_end_blast_radius_test_selection_autofix_and_context_pack() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();

        std::fs::write(
            root.join("src/store.rs"),
            "pub fn fetch_record(id: u64) -> String {\n    format!(\"rec-{id}\")\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/handler.rs"),
            "use crate::store::fetch_record;\npub fn handle_get(id: u64) -> String {\n    fetch_record(id)\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("tests/handler_test.rs"),
            "use crate::handler::handle_get;\n#[test]\nfn test_handle_get_ok() {\n    let _ = handle_get(1);\n}\n",
        )
        .unwrap();

        let mut wb = CodebaseWorkbench::open(root, WorkbenchConfig::default()).unwrap();

        let patch = "\
src/store.rs
<<<<<<< SEARCH
pub fn fetch_record(id: u64) -> String {
    format!(\"rec-{id}\")
}
=======
pub fn fetch_record(id: u64, include_meta: bool) -> String {
    format!(\"rec-{id}-{include_meta}\")
}
>>>>>>> REPLACE
";
        let bundle = wb
            .apply_patch_transactional("expand fetch_record signature", patch, PatchDialect::Auto, true)
            .unwrap();

        assert_eq!(bundle.semantic_diff.breaking_changes_count, 1);
        assert!(
            bundle
                .blast_radius
                .directly_impacted
                .iter()
                .any(|s| s.qualified_name == "handle_get")
        );
        assert!(
            bundle
                .test_plan
                .targets
                .iter()
                .any(|t| t.test_symbol.as_deref() == Some("test_handle_get_ok"))
        );

        // Verify repair planner machine-applicable autofix synthesis and loop oscillation tracking.
        let cargo_json = r#"{"reason":"compiler-message","message":{"message":"this function takes 2 arguments","code":{"code":"E0061"},"level":"error","spans":[{"file_name":"src/handler.rs","line_start":3,"line_end":3,"column_start":5,"column_end":21,"is_primary":true}],"children":[{"message":"supply boolean flag","level":"help","spans":[{"file_name":"src/handler.rs","line_start":3,"line_end":3,"column_start":5,"column_end":21,"suggested_replacement":"fetch_record(id, false)","suggestion_applicability":"MachineApplicable"}]}]}}"#;
        let check_rep = parse_cargo_output(cargo_json);

        let mut planner = DiagnosticRepairPlanner::new();
        let targets = planner.build_repair_targets(&check_rep, wb.graph());
        assert_eq!(targets[0].enclosing_symbol.as_deref(), Some("handle_get"));
        assert!(targets[0].has_machine_applicable_fix);

        let mut files_map = BTreeMap::new();
        files_map.insert(
            "src/handler.rs".to_string(),
            std::fs::read_to_string(root.join("src/handler.rs")).unwrap(),
        );
        let autofix_specs = planner.synthesize_machine_applicable_patches(&check_rep, &files_map);
        assert_eq!(autofix_specs.len(), 1);
        assert_eq!(
            autofix_specs[0].blocks[0].replace_lines,
            vec!["    fetch_record(id, false)".to_string()]
        );

        assert_eq!(
            planner.record_iteration_and_assess("diff-a", &check_rep),
            LoopHealthStatus::MakingProgress
        );
        assert_eq!(
            planner.record_iteration_and_assess("diff-a", &check_rep),
            LoopHealthStatus::OscillatingPatchCycle {
                previous_iteration: 1
            }
        );

        let mut focal = HashSet::new();
        focal.insert("fetch_record".to_string());
        let packed = wb.pack_agent_context(350, focal, HashSet::new(), Some(&check_rep));
        assert!(packed.total_estimated_tokens <= 350);
        assert!(!packed.sections.is_empty());

        wb.undo_last_edit().unwrap();
        assert!(
            !std::fs::read_to_string(root.join("src/store.rs"))
                .unwrap()
                .contains("include_meta")
        );
    }

    #[tokio::test]
    async fn test_isolated_git_worktree_experiment_tournament() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let scratch = tmp.path().join("wt_scratch");
        std::fs::create_dir_all(&repo).unwrap();

        run_bounded_command(&repo, "git", &["init".to_string()], &[], Duration::from_secs(10))
            .await
            .unwrap();
        run_bounded_command(
            &repo,
            "git",
            &["config".to_string(), "user.email".to_string(), "bot@aumn.local".to_string()],
            &[],
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        run_bounded_command(
            &repo,
            "git",
            &["config".to_string(), "user.name".to_string(), "AumnBot".to_string()],
            &[],
            Duration::from_secs(5),
        )
        .await
        .unwrap();

        std::fs::write(repo.join("calc.py"), "def answer():\n    return 0\n").unwrap();
        run_bounded_command(&repo, "git", &["add".to_string(), ".".to_string()], &[], Duration::from_secs(5))
            .await
            .unwrap();
        run_bounded_command(
            &repo,
            "git",
            &["commit".to_string(), "-m".to_string(), "init".to_string()],
            &[],
            Duration::from_secs(10),
        )
        .await
        .unwrap();

        let bad_cand = ExperimentSpec::new("bad-fix", "HEAD")
            .with_patch(
                "calc.py\n<<<<<<< SEARCH\n    return 0\n=======\n    return 99\n>>>>>>> REPLACE\n",
                PatchDialect::SearchReplace,
            )
            .with_command(ShellCheckCmd::new(
                "python3",
                ["-c", "import calc; assert calc.answer() == 42"],
            ));

        let good_cand = ExperimentSpec::new("good-fix", "HEAD")
            .with_patch(
                "calc.py\n<<<<<<< SEARCH\n    return 0\n=======\n    return 42\n>>>>>>> REPLACE\n",
                PatchDialect::SearchReplace,
            )
            .with_command(ShellCheckCmd::new(
                "python3",
                ["-c", "import calc; assert calc.answer() == 42"],
            ));

        let runner = WorktreeExperimentRunner::new(&repo, &scratch);
        let results = runner
            .run_tournament(&[bad_cand, good_cand], true)
            .await
            .unwrap();

        assert_eq!(results[0].label, "good-fix");
        assert!(results[0].all_checks_passed);
        assert!(!results[1].all_checks_passed);
        // Primary repo file must remain completely untouched after isolated worktree tournament!
        assert_eq!(
            std::fs::read_to_string(repo.join("calc.py")).unwrap(),
            "def answer():\n    return 0\n"
        );
    }
}
