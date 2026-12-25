#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use crate::eval::{EvalCase, EvalExpectation};
    use crate::eval_suite::{
        DeterministicRng, DiffLineEdit, EvalErrorCode, MatrixAxisSpec, MatrixConstraint,
        MatrixSamplingMode, MatrixSpec, SuiteFilter, SuiteFormat, SuiteLoader, TaskDifficulty,
        TemplateEngine, VfsAuditSummary, VfsPermissions, VfsQuota, VirtualFs,
        compute_snapshot_line_patches, expand_suite_trials, render_vfs_tree,
        suite_from_legacy_patrol_cases,
    };
    use crate::inbox_client::InboxEvent;

    const SAMPLE_YAML_SUITE: &str = r##"
schema_version: "1.0"
metadata:
  suite_id: "assistant-core-v1"
  name: "Assistant Core Benchmark"
  version: "1.2.0"
  default_seed: 424242
  base_time_rfc3339: "2026-06-15T09:00:00Z"
  default_timezone: "UTC"
  variables:
    project_name: "Aumn Agent"
matrix:
  mode: cartesian
  axes:
    - name: model
      values: ["tier-fast", "tier-pro"]
    - name: style
      values: ["concise", "detailed"]
  constraints:
    - kind: exclude_when
      when_all:
        model: "tier-fast"
        style: "detailed"
tasks:
  - task_id: "summarize-readme"
    title: "Summarize {{project_name | slug}}"
    difficulty: medium
    tags: ["fs", "summary"]
    trials_per_variant: 2
    turns:
      - role: user
        content: "Summarize README for {{project_name | upper}} in {{style}} style."
    world_seed:
      files:
        - path: "/workspace/README.md"
          content: "# {{project_name}}\nReliable scheduling assistant."
    expected:
      required_substrings:
        - "{{project_name}}"
      world_invariants:
        - kind: file_exists
          path: "/workspace/README.md"
"##;

    #[test]
    fn deterministic_rng_reproducibility_and_sampling() {
        let mut rng_a = DeterministicRng::new(987654321);
        let mut rng_b = DeterministicRng::new(987654321);
        for _ in 0..32 {
            assert_eq!(rng_a.next_u64(), rng_b.next_u64());
        }

        let mut items = vec![1, 2, 3, 4, 5, 6, 7, 8];
        rng_a.shuffle(&mut items);
        let mut items_b = vec![1, 2, 3, 4, 5, 6, 7, 8];
        rng_b.shuffle(&mut items_b);
        assert_eq!(items, items_b);

        let weights = [0.0, 2.5, 7.5];
        for _ in 0..20 {
            let idx = rng_a.sample_weighted_index(&weights).unwrap();
            assert!(idx == 1 || idx == 2);
        }
        let z = rng_a.next_standard_normal();
        assert!(z.is_finite());
    }

    #[test]
    fn template_engine_filters_defaults_and_variable_analysis() {
        let engine = TemplateEngine::new(true);
        let mut vars = BTreeMap::new();
        vars.insert("topic".to_string(), "  Multi-Turn Eval Suite!  ".to_string());

        let rendered = engine
            .render(
                "Slug={{topic | trim | slug}}, Fallback={{missing:-default_val | upper}}",
                &vars,
            )
            .unwrap();
        assert_eq!(rendered, "Slug=multi-turn-eval-suite, Fallback=DEFAULT_VAL");

        let extracted = TemplateEngine::extract_variables(
            "Hello {{user}} from {{org:-aumn}} ({{user | lower}})",
        )
        .unwrap();
        assert_eq!(extracted.get("user"), Some(&false));
        assert_eq!(extracted.get("org"), Some(&true));

        let err = engine.render("Missing {{required_var}}", &vars).unwrap_err();
        assert_eq!(err.code(), EvalErrorCode::TemplateInterpolation);
    }

    #[test]
    fn yaml_suite_loader_fingerprinting_and_matrix_expansion() {
        let loader = SuiteLoader::new();
        let loaded = loader
            .load_str(SAMPLE_YAML_SUITE, Some(SuiteFormat::Yaml))
            .unwrap();
        assert_eq!(loaded.spec.metadata.suite_id, "assistant-core-v1");
        assert_eq!(loaded.fingerprint.task_count, 1);
        assert_eq!(loaded.fingerprint.sha256_hex.len(), 64);

        let available: BTreeSet<String> = [
            "project_name".to_string(),
            "style".to_string(),
            "model".to_string(),
        ]
        .into_iter()
        .collect();
        let missing =
            TemplateEngine::find_unbound_task_variables(&loaded.spec.tasks[0], &available).unwrap();
        assert!(missing.is_empty());

        // 2x2 Cartesian minus 1 excluded combo = 3 variants * 2 trials_per_variant = 6 expanded trials.
        let expanded = expand_suite_trials(&loaded.spec, true).unwrap();
        assert_eq!(expanded.len(), 6);
        assert!(expanded.iter().all(|t| {
            !(t.matrix_bindings.get("model").map(String::as_str) == Some("tier-fast")
                && t.matrix_bindings.get("style").map(String::as_str) == Some("detailed"))
        }));
        assert_eq!(expanded[0].task.title, "Summarize aumn-agent");
        assert!(
            expanded[0].task.turns[0]
                .content
                .contains("AUMN AGENT")
        );
    }

    #[test]
    fn pairwise_covering_array_covers_all_two_way_pairs() {
        let axes = vec![
            MatrixAxisSpec::new("model", ["m1", "m2", "m3"]),
            MatrixAxisSpec::new("temp", ["0.0", "0.3", "0.7"]),
            MatrixAxisSpec::new("tools", ["minimal", "standard", "full"]),
            MatrixAxisSpec::new("persona", ["terse", "polite", "adversarial"]),
        ];
        let matrix = MatrixSpec {
            axes: axes.clone(),
            constraints: Vec::new(),
            mode: MatrixSamplingMode::Pairwise,
            max_combinations: None,
            trials_override: None,
        };
        let variants = matrix.expand_variants(12345).unwrap();
        // Full Cartesian would be 3^4 = 81; pairwise should compress substantially (< 20) while covering all 6 * 9 = 54 pairs!
        assert!(variants.len() < 20, "got {} variants", variants.len());

        for i in 0..axes.len() {
            for j in (i + 1)..axes.len() {
                for vi in &axes[i].values {
                    for vj in &axes[j].values {
                        let covered = variants.iter().any(|var| {
                            var.bindings.get(&axes[i].name) == Some(vi)
                                && var.bindings.get(&axes[j].name) == Some(vj)
                        });
                        assert!(
                            covered,
                            "missing 2-way pair ({}={}, {}={})",
                            axes[i].name, vi, axes[j].name, vj
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn jsonl_loader_filtering_and_legacy_patrol_bridge() {
        let jsonl = r#"
{"suite_metadata":{"suite_id":"jsonl-bench","name":"JSONL Bench"}}
{"task_id":"t1","title":"Easy task","difficulty":"easy","tags":["smoke"],"turns":[{"role":"user","content":"ping"}]}
{"task_id":"t2","title":"Hard task","difficulty":"hard","tags":["deep","calendar"],"turns":[{"role":"user","content":"schedule"}]}
"#;
        let mut filter = SuiteFilter::default();
        filter.min_difficulty = Some(TaskDifficulty::Hard);
        let loaded = SuiteLoader::new()
            .with_filter(filter)
            .load_str(jsonl, None)
            .unwrap();
        assert_eq!(loaded.format, SuiteFormat::Jsonl);
        assert_eq!(loaded.spec.tasks.len(), 1);
        assert_eq!(loaded.spec.tasks[0].task_id, "t2");

        // Verify legacy crate::eval::EvalCase import bridge.
        let legacy_case = EvalCase {
            case_id: "patrol-001".to_string(),
            description: "Urgent flight gate change".to_string(),
            trigger_kind: "heartbeat".to_string(),
            now_rfc3339: "2026-06-15T10:00:00Z".to_string(),
            existing_calendar: Vec::new(),
            dismissed_clues: Vec::new(),
            watch_rules: Vec::new(),
            events: vec![InboxEvent {
                id: 77,
                source: "email".to_string(),
                external_id: None,
                conversation_id: Some("conv-77".to_string()),
                chat_type: "direct".to_string(),
                conversation_title: None,
                conversation_alias: None,
                display_title: None,
                sender_id: Some("airline@carrier.example".to_string()),
                sender_name: Some("Carrier Ops".to_string()),
                title: Some("Gate changed to B14".to_string()),
                body: "Your flight now boards at Gate B14.".to_string(),
                occurred_at_ms: None,
                received_at_ms: 1_781_517_600_000,
                policy: None,
                meta_json: serde_json::json!({}),
            }],
            expected: EvalExpectation {
                should_wake_main: true,
                min_proposals: 0,
                max_proposals: 2,
                expect_urgent_alert: true,
                expect_conflict_update: false,
                required_keywords_in_output: vec!["B14".to_string()],
                should_research: None,
                should_append_update: None,
                should_notify: None,
                latest_notify_at_rfc3339: None,
            },
        };
        let converted = suite_from_legacy_patrol_cases(&[legacy_case], "patrol-imported").unwrap();
        assert_eq!(converted.tasks.len(), 1);
        assert_eq!(converted.tasks[0].world_seed.inbox_messages.len(), 1);
        assert_eq!(
            converted.tasks[0].expected.required_substrings,
            vec!["B14".to_string()]
        );
    }

    #[test]
    fn virtual_fs_symlinks_confinement_quotas_diffs_and_patches() {
        let mut quota = VfsQuota::default();
        quota.max_total_bytes = 256;
        quota.max_symlink_hops = 4;
        let mut vfs = VirtualFs::new(1_000, quota);

        vfs.write_file("src/main.rs", "fn main() {\n    println!(\"v1\");\n}\n", 1_010)
            .unwrap();
        vfs.write_file_with_perms(
            "/etc/policy.toml",
            b"allow_network = false\n",
            VfsPermissions::read_only(),
            1_015,
        )
        .unwrap();
        let baseline = vfs.snapshot();

        // Read-only protection
        let ro_err = vfs
            .write_file("/etc/policy.toml", "allow_network = true\n", 1_020)
            .unwrap_err();
        assert_eq!(ro_err.code(), EvalErrorCode::VfsPermissionDenied);

        // Root traversal confinement
        let esc_err = vfs.read_file("../../../../etc/shadow", 1_025).unwrap_err();
        assert_eq!(esc_err.code(), EvalErrorCode::VfsPermissionDenied);

        // Valid symlink & symlink loop detection
        vfs.create_symlink("/workspace/current_main.rs", "src/main.rs", 1_030)
            .unwrap();
        assert!(
            vfs.read_file("current_main.rs", 1_035)
                .unwrap()
                .contains("v1")
        );

        vfs.create_symlink("/workspace/loop_a", "/workspace/loop_b", 1_040)
            .unwrap();
        vfs.create_symlink("/workspace/loop_b", "/workspace/loop_a", 1_040)
            .unwrap();
        let loop_err = vfs.read_file("/workspace/loop_a", 1_045).unwrap_err();
        assert_eq!(loop_err.code(), EvalErrorCode::VfsSymlinkLoop);

        // Quota enforcement
        let big = "x".repeat(400);
        let quota_err = vfs.write_file("huge.txt", &big, 1_050).unwrap_err();
        assert_eq!(quota_err.code(), EvalErrorCode::VfsQuotaExceeded);

        // Exact replacement, glob, grep, unified LCS diff, tree, and audit summary
        let replaced = vfs.replace_exact("src/main.rs", "v1", "v2", 1_060).unwrap();
        assert_eq!(replaced, 1);

        let globbed = vfs.glob_paths("**/*.rs").unwrap();
        assert!(globbed.contains(&"/workspace/src/main.rs".to_string()));

        let grepped = vfs.grep_files("println!", Some("/workspace")).unwrap();
        assert_eq!(grepped.len(), 1);
        assert_eq!(grepped[0].line_number, 2);

        let patches = compute_snapshot_line_patches(&vfs, &baseline);
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].path, "/workspace/src/main.rs");
        assert_eq!(patches[0].added_lines, 1);
        assert_eq!(patches[0].removed_lines, 1);
        assert!(patches[0].edits.iter().any(|e| matches!(e, DiffLineEdit::Added { line } if line.contains("v2"))));

        let tree = render_vfs_tree(&vfs, "/workspace").unwrap();
        assert!(tree.contains("main.rs"));

        let audit = VfsAuditSummary::from_entries(vfs.audit_log());
        assert!(audit.permission_denials >= 2);
        assert_eq!(audit.quota_violations, 1);

        // Snapshot rollback
        vfs.restore(&baseline, 1_070);
        assert!(vfs.read_file("src/main.rs", 1_075).unwrap().contains("v1"));
    }

    #[test]
    fn matrix_implication_constraint_filters_combinations() {
        let mut if_all = BTreeMap::new();
        if_all.insert("provider".to_string(), "local".to_string());
        let mut then_all = BTreeMap::new();
        then_all.insert("quant".to_string(), "q4".to_string());

        let matrix = MatrixSpec {
            axes: vec![
                MatrixAxisSpec::new("provider", ["cloud", "local"]),
                MatrixAxisSpec::new("quant", ["fp16", "q4"]),
            ],
            constraints: vec![MatrixConstraint::RequireImplication { if_all, then_all }],
            mode: MatrixSamplingMode::Cartesian,
            max_combinations: None,
            trials_override: None,
        };

        let variants = matrix.expand_variants(7).unwrap();
        assert_eq!(variants.len(), 3);
        assert!(!variants.iter().any(|v| {
            v.bindings.get("provider").map(String::as_str) == Some("local")
                && v.bindings.get("quant").map(String::as_str) == Some("fp16")
        }));
    }
}
