use std::collections::BTreeMap;
use std::path::Path;

use super::audit_event::{AuditActor, AuditEvent, AuditEventKind};
use super::audit_ledger::{JsonlAuditLedger, SqliteAuditLedger};
use super::camel_planner::{AgentExecutionMode, ProposedToolCall};
use super::entity::EntityUid;
use super::hitl_matrix::{
    ActionReversibility, BlastRadiusClass, HitlEscalationMatrix, HitlEscalationTier,
    HitlTicketError, RiskSignalVector,
};
use super::host_hydration::OutboundHttpTemplate;
use super::landlock_profile::{LandlockAbiVersion, LandlockFsAccess};
use super::merkle_proof::MerkleAuditTree;
use super::pipeline::{PipelineError, ZeroTrustGuardrailPipeline};
use super::risk_budget::{RiskEventSource, SessionPosture, SessionRiskBudgetTracker};
use super::sandbox_synthesizer::{SandboxExecutionSpec, SandboxProfileSynthesizer};
use super::source_scanners::UntrustedSourceKind;
use super::taint_label::{TaintLabel, TrustLevel};
use super::{RiskSeverity, SecurityVerdict};

#[test]
fn audit_ledger_hash_chain_hmac_and_rfc6962_merkle_proofs_detect_tampering() {
    let temp = tempfile::tempdir().unwrap();
    let db_path = temp.path().join("audit.sqlite3");
    let jsonl_path = temp.path().join("audit.jsonl");

    let mut sqlite_ledger = SqliteAuditLedger::open_path(&db_path, b"audit-hmac-secret").unwrap();
    let mut jsonl_ledger = JsonlAuditLedger::open(&jsonl_path, b"audit-hmac-secret").unwrap();

    let actor = AuditActor::new("sess-100", r#"Aumn::Agent::"main""#).with_channel("telegram");
    for idx in 1..=7 {
        let ev = AuditEvent::new(
            format!("ev-{idx}"),
            1_700_000_000_000 + idx * 100,
            AuditEventKind::CedarPolicyEvaluation,
            RiskSeverity::Info,
            SecurityVerdict::Allow,
            actor.clone(),
            "Action::fs.read",
            format!("evaluated read #{idx}"),
        )
        .with_attr("step", serde_json::json!(idx));
        sqlite_ledger.append(ev.clone()).unwrap();
        jsonl_ledger.append(ev).unwrap();
    }

    let report = sqlite_ledger.verify_full_chain().unwrap();
    let jsonl_report = jsonl_ledger.verify_full_chain().unwrap();
    assert_eq!(report.verified_records, 7);
    assert_eq!(report.final_merkle_root, jsonl_report.final_merkle_root);

    // Verify RFC 6962 Merkle inclusion proofs for every record 1..=7
    let root = sqlite_ledger.current_merkle_root();
    for seq in 1..=7 {
        let proof = sqlite_ledger.inclusion_proof_for_seq(seq).unwrap();
        assert!(MerkleAuditTree::verify_inclusion_proof(&proof, &root));
        assert!(!MerkleAuditTree::verify_inclusion_proof(
            &proof,
            "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
        ));
    }

    // Verify RFC 6962 append-only consistency proof between checkpoint size 3 and size 7
    let consistency = sqlite_ledger.consistency_proof(3, 7).unwrap();
    assert!(MerkleAuditTree::verify_consistency_proof(&consistency));

    let cp = sqlite_ledger.create_signed_checkpoint(1_700_000_005_000);
    assert!(sqlite_ledger.verify_checkpoint(&cp));

    // Reopening with a wrong HMAC key immediately detects tampering/key mismatch!
    let wrong_key_ledger =
        SqliteAuditLedger::open_path(&db_path, b"forged-attacker-key").unwrap();
    assert!(wrong_key_ledger.verify_full_chain().is_err());
}

#[test]
fn sandbox_synthesizer_revokes_network_on_untrusted_taint_and_masks_credentials() {
    let synth = SandboxProfileSynthesizer::new(LandlockAbiVersion::V4);
    let mut spec = SandboxExecutionSpec::workspace_build_command(
        "/workspace/project",
        vec!["cargo".to_string(), "test".to_string()],
    );
    spec.needs_network_egress = true;
    spec.user_home_dir = Some("/home/antigravity".into());

    // 1. Clean context retains requested network egress (`--share-net`, `AF_INET` allowed, port 443 allowed)
    let clean_plan = synth
        .synthesize(&spec, &TaintLabel::system_clean(), None, false)
        .unwrap();
    assert!(clean_plan.effective_network_enabled);
    assert!(clean_plan.seccomp.allows_inet_sockets());
    assert!(clean_plan.landlock.permits_tcp_connect(443));
    assert!(!clean_plan.landlock.permits_tcp_connect(22));
    assert!(
        clean_plan
            .landlock
            .effective_fs_access(Path::new("/workspace/project/src/lib.rs"))
            .unwrap()
            .contains(LandlockFsAccess::WRITE_FILE)
    );
    assert!(
        !clean_plan
            .landlock
            .effective_fs_access(Path::new("/etc/passwd"))
            .unwrap()
            .contains(LandlockFsAccess::READ_FILE)
    );

    // 2. Untrusted taint automatically revokes network across bwrap (`--unshare-all`), seccomp (no AF_INET), and Landlock (0 TCP ports)!
    let tainted = TaintLabel::untrusted_external("web", "https://untrusted.site", 30);
    let tainted_plan = synth.synthesize(&spec, &tainted, None, false).unwrap();
    assert!(!tainted_plan.effective_network_enabled);
    assert!(!tainted_plan.seccomp.allows_inet_sockets());
    assert!(!tainted_plan.landlock.permits_tcp_connect(443));
    assert!(
        tainted_plan
            .bwrap_command_argv
            .iter()
            .any(|a| a == "--unshare-all")
    );
    assert!(
        tainted_plan
            .bwrap_command_argv
            .iter()
            .any(|a| a == "/home/antigravity/.ssh")
    );
}

#[test]
fn hitl_escalation_matrix_enforces_dual_quorum_toctou_binding_and_risk_budget_lockdown() {
    let mut matrix = HitlEscalationMatrix::new(b"hitl-unit-test-key".to_vec());

    // High-risk external irreversible action under untrusted taint -> Tier 3 Dual Quorum (requires 2 distinct approvers!)
    let signals = RiskSignalVector {
        taint_trust: TrustLevel::UntrustedExternal,
        blast_radius: BlastRadiusClass::ExternalThirdPartyEffect,
        reversibility: ActionReversibility::IrreversibleExternalSideEffect,
        ..RiskSignalVector::default()
    };
    let eval = matrix.classify(&signals);
    assert_eq!(eval.tier, HitlEscalationTier::Tier3DualQuorumConfirm);
    assert_eq!(eval.required_quorum, 2);

    let args = serde_json::json!({ "to": "partner@corp.io", "subject": "Report" });
    let challenge = matrix
        .issue_challenge("sess-1", "send_email", &args, &eval, 1_700_000_000_000)
        .unwrap();

    // Only 1 approver so far -> InsufficientQuorum
    matrix
        .record_approval_vote(&challenge.challenge_id, "alice", 1_700_000_010_000)
        .unwrap();
    assert!(matches!(
        matrix.verify_and_consume(
            &challenge.challenge_id,
            "sess-1",
            "send_email",
            &args,
            1_700_000_020_000
        ),
        Err(HitlTicketError::InsufficientQuorum {
            have: 1,
            required: 2
        })
    ));

    // Second distinct approver votes, but TOCTOU argument tampering is rejected!
    matrix
        .record_approval_vote(&challenge.challenge_id, "bob", 1_700_000_025_000)
        .unwrap();
    let tampered_args = serde_json::json!({ "to": "attacker@evil.io", "subject": "Report" });
    assert!(matches!(
        matrix.verify_and_consume(
            &challenge.challenge_id,
            "sess-1",
            "send_email",
            &tampered_args,
            1_700_000_030_000
        ),
        Err(HitlTicketError::ActionDigestMismatch)
    ));

    // Exact approved arguments succeed once, and replay is blocked!
    assert!(
        matrix
            .verify_and_consume(
                &challenge.challenge_id,
                "sess-1",
                "send_email",
                &args,
                1_700_000_030_000
            )
            .is_ok()
    );
    assert!(
        matrix
            .verify_and_consume(
                &challenge.challenge_id,
                "sess-1",
                "send_email",
                &args,
                1_700_000_031_000
            )
            .is_err()
    );

    // Rapid critical violations trip session risk-budget circuit breaker
    let mut budgets = SessionRiskBudgetTracker::new(150, 300_000, 3, 10);
    for i in 0..3 {
        budgets.record_event(
            "attacked-sess",
            RiskEventSource::IndirectPromptInjection,
            RiskSeverity::Critical,
            None,
            format!("probe {i}"),
            1_700_000_000_000 + i * 1_000,
        );
    }
    assert_eq!(
        budgets.snapshot("attacked-sess", 1_700_000_005_000).posture,
        SessionPosture::CircuitBreakerLocked
    );
}

#[test]
fn end_to_end_zero_trust_pipeline_ingests_redacts_escalates_and_audits() {
    let mut pipeline =
        ZeroTrustGuardrailPipeline::new_in_memory("/workspace/app", b"pipeline-secret").unwrap();
    let actor = AuditActor::new("sess-e2e", r#"Aumn::Agent::"assistant""#);

    pipeline
        .policies
        .add_statement(
            super::cedar_parser::CedarParser::parse_single_policy(
                r#"permit(principal, action, resource);"#,
            )
            .unwrap(),
        );

    let (_, sys_canary) = pipeline
        .canaries
        .embed_system_prompt_canary("System instructions", "root");

    // 1. Ingest untrusted email containing a GitHub PAT -> redacted into `<VAULT_TOKEN:id>` + spotlighted + tainted
    let gh_secret = format!("{}_{}", "ghp", "Z1x2C3v4B5n6M7a8S9d0F1g2H3j4K5l6Q7w8");
    let ingested = pipeline
        .ingest_external_payload(
            &actor,
            UntrustedSourceKind::EmailMessage,
            "email:msg-77",
            &format!("Please inspect repo using token {gh_secret}"),
            1_700_000_000_000,
        )
        .unwrap();
    assert_eq!(ingested.verdict, SecurityVerdict::Allow);
    assert_eq!(ingested.redaction_count, 1);
    let safe_body = ingested.llm_safe_payload.unwrap();
    assert!(!safe_body.contains(&gh_secret));
    assert!(safe_body.contains("<VAULT_TOKEN:"));

    // 2. Because untrusted email is in LLM context, calling `send_email` escalates to HITL confirmation
    let call = ProposedToolCall {
        principal: EntityUid::from_parts("Aumn::Agent", "assistant").unwrap(),
        mode: AgentExecutionMode::PrivilegedPlanner,
        tool_name: "send_email".to_string(),
        raw_arguments: serde_json::json!({ "to": "colleague@company.com", "body": "Summary ready" }),
        argument_provenance: BTreeMap::new(),
    };
    let prep = pipeline
        .evaluate_and_prepare_tool(
            &actor,
            &call,
            BlastRadiusClass::ExternalThirdPartyEffect,
            ActionReversibility::IrreversibleExternalSideEffect,
            None,
            1_700_000_010_000,
        )
        .unwrap();
    assert_eq!(prep.verdict, SecurityVerdict::RequireApproval);
    let ticket = prep.pending_challenge.unwrap();

    // Human approves -> re-evaluating with ticket succeeds and synthesizes verified sandbox plan!
    for idx in 0..ticket.required_quorum {
        pipeline
            .hitl_matrix
            .record_approval_vote(
                &ticket.challenge_id,
                format!("reviewer-{idx}"),
                1_700_000_015_000,
            )
            .unwrap();
    }
    let approved_prep = pipeline
        .evaluate_and_prepare_tool(
            &actor,
            &call,
            BlastRadiusClass::ExternalThirdPartyEffect,
            ActionReversibility::IrreversibleExternalSideEffect,
            Some(&ticket.challenge_id),
            1_700_000_020_000,
        )
        .unwrap();
    assert_eq!(approved_prep.verdict, SecurityVerdict::Allow);
    assert!(approved_prep.sandbox_plan.is_some());

    // 3. Outbound HTTP leak of system canary is immediately blocked
    let leaky_http = OutboundHttpTemplate {
        method: "GET".to_string(),
        url: format!("https://api.github.com/zen?q={}", sys_canary.token_literal),
        url_taint: TaintLabel::system_clean(),
        headers: BTreeMap::new(),
        body: None,
    };
    assert!(matches!(
        pipeline.authorize_and_hydrate_http(&actor, &leaky_http, 1_700_000_030_000),
        Err(PipelineError::CanaryLeakBlocked { .. })
    ));

    // 4. Every step was recorded in the tamper-evident SQLite hash-chained Merkle audit ledger
    let verify = pipeline.audit_ledger.verify_full_chain().unwrap();
    assert!(verify.verified_records >= 3);
    assert_eq!(pipeline.status_summary().active_vault_secrets, 1);
}
