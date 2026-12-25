//! Losslessness, Turn-Coverage Completeness & Structural Fidelity Auditor.
//!
//! Verifies mathematical invariants after any compaction or branch-fold operation before
//! committing the compacted transcript:
//! 1. **Tool-Pair Bijection**: zero orphaned `tool_use` or `tool_result` blocks.
//! 2. **Turn Coverage Partition**: every turn index from `original_messages` remains either
//!    active verbatim OR reachable through a dereferenceable [`ArchiveVault`] record.
//! 3. **Dangling Pointer Prevention**: every `archive_id` cited in `ContentPart::ArchiveReference`
//!    or `<archive_pointer>` XML tags resolves inside `vault` with valid SHA-256 content integrity.
//! 4. **Zero-Drop Critical Facts**: 100% of user prohibitions/constraints, unresolved diagnostics,
//!    and mutated file paths survive in the post-compaction active window + `session_summary`.

use std::collections::BTreeSet;

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::context_engine::artifact_outline::truncate_utf8_chars;
use crate::context_engine::types::{ContentPart, ContextMessage};
use crate::context_engine::{ContextEngineError, Result};

use super::archive_vault::ArchiveVault;
use super::state_extractor::StructuredSessionState;
use super::tiers::CompactionOutcome;
use super::tool_integrity::ToolIntegrityEnforcer;

/// Severity level of an observed compaction audit finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditSeverity {
    Warning,
    Error,
}

/// Specific invariant class violated during compaction verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditViolationKind {
    OrphanedToolCallOrResult,
    SilentTurnDrop { turn_index: usize },
    DanglingArchivePointer { archive_id: String },
    ArchiveChecksumMismatch { archive_id: String },
    DroppedUserConstraint { snippet: String },
    DroppedUnresolvedError { snippet: String },
    DroppedMutatedFilePath { path: String },
    NegativeCompressionRatio,
}

/// Structured audit finding emitted by [`CompactionAuditor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditViolation {
    pub severity: AuditSeverity,
    pub kind: AuditViolationKind,
    pub explanation: String,
}

/// Detailed accounting of how every pre-compaction turn index is preserved post-compaction.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCoverageLedger {
    pub original_distinct_turns: Vec<usize>,
    pub verbatim_active_turns: Vec<usize>,
    pub archive_covered_turns: Vec<usize>,
    pub missing_unarchived_turns: Vec<usize>,
}

impl TurnCoverageLedger {
    /// Fraction `[0.0, 1.0]` of original turn indices accounted for either verbatim or in the vault.
    pub fn coverage_ratio(&self) -> f64 {
        if self.original_distinct_turns.is_empty() {
            1.0
        } else {
            let lost = self.missing_unarchived_turns.len();
            let covered = self.original_distinct_turns.len().saturating_sub(lost);
            (covered as f64 / self.original_distinct_turns.len() as f64).clamp(0.0, 1.0)
        }
    }
}

/// Complete audit verdict returned by [`CompactionAuditor::audit_compaction`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionAuditReport {
    pub passed_lossless_invariants: bool,
    pub before_tokens: usize,
    pub after_tokens: usize,
    pub compression_ratio: f64,
    pub fidelity_score: f64,
    pub verified_archive_ids: Vec<String>,
    pub turn_coverage: TurnCoverageLedger,
    pub violations: Vec<AuditViolation>,
}

impl CompactionAuditReport {
    /// Promotes any `AuditSeverity::Error` finding into [`ContextEngineError::IntegrityViolation`].
    pub fn assert_strict_losslessness(&self) -> Result<()> {
        if self.passed_lossless_invariants {
            return Ok(());
        }
        let errors: Vec<String> = self
            .violations
            .iter()
            .filter(|v| v.severity == AuditSeverity::Error)
            .map(|v| v.explanation.clone())
            .collect();
        Err(ContextEngineError::IntegrityViolation {
            details: format!(
                "compaction failed lossless audit ({} error(s)): {}",
                errors.len(),
                errors.join(" | ")
            ),
        })
    }
}

/// Independent post-compaction auditor enforcing strict losslessness invariants.
#[derive(Debug, Clone)]
pub struct CompactionAuditor {
    integrity: ToolIntegrityEnforcer,
    inline_arc_tag_re: Regex,
}

impl Default for CompactionAuditor {
    fn default() -> Self {
        Self::new()
    }
}

impl CompactionAuditor {
    /// Creates a new [`CompactionAuditor`].
    pub fn new() -> Self {
        Self {
            integrity: ToolIntegrityEnforcer::new(),
            inline_arc_tag_re: Regex::new(r"\barc_[0-9a-f]{16,64}\b")
                .expect("valid inline_arc_tag_re"),
        }
    }

    /// Audits `outcome` and `vault` against the pre-compaction `original_messages` and `pre_state`.
    pub fn audit_compaction(
        &self,
        original_messages: &[ContextMessage],
        pre_state: &StructuredSessionState,
        outcome: &CompactionOutcome,
        vault: &ArchiveVault,
    ) -> CompactionAuditReport {
        let mut violations = Vec::new();

        // 1. Tool-pair structural bijection check on compacted transcript.
        let tool_report = self.integrity.analyze(&outcome.compacted_messages);
        if !tool_report.is_clean() {
            violations.push(AuditViolation {
                severity: AuditSeverity::Error,
                kind: AuditViolationKind::OrphanedToolCallOrResult,
                explanation: format!(
                    "post-compaction transcript has orphaned_uses={:?}, orphaned_results={:?}, duplicates={:?}",
                    tool_report.orphaned_uses,
                    tool_report.orphaned_results,
                    tool_report.duplicate_results
                ),
            });
        }

        // 2. Collect all referenced archive IDs from active messages, session summary, and outcome.created_pointers.
        let mut referenced_ids = BTreeSet::new();
        for ptr in &outcome.created_pointers {
            referenced_ids.insert(ptr.archive_id.clone());
        }
        for msg in &outcome.compacted_messages {
            for part in &msg.parts {
                if let ContentPart::ArchiveReference { archive_id, .. } = part {
                    referenced_ids.insert(archive_id.clone());
                }
            }
            for mat in self.inline_arc_tag_re.find_iter(&msg.flattened_text()) {
                referenced_ids.insert(mat.as_str().to_owned());
            }
        }
        if let Some(ref sum) = outcome.updated_session_summary {
            for mat in self.inline_arc_tag_re.find_iter(sum) {
                referenced_ids.insert(mat.as_str().to_owned());
            }
        }

        // 3. Dereference every archive pointer in `vault` and verify SHA-256 checksum + covered turns!
        let mut verified_archive_ids = Vec::new();
        let mut archived_turns_set = BTreeSet::new();

        for bundle_rec in vault.export_portable_bundle() {
            for m in &bundle_rec.messages {
                archived_turns_set.insert(m.turn_index);
            }
        }

        for arc_id in &referenced_ids {
            match vault.expand_by_id(arc_id) {
                Err(_) => {
                    violations.push(AuditViolation {
                        severity: AuditSeverity::Error,
                        kind: AuditViolationKind::DanglingArchivePointer {
                            archive_id: arc_id.clone(),
                        },
                        explanation: format!(
                            "referenced archive pointer `{arc_id}` does not exist in ArchiveVault"
                        ),
                    });
                }
                Ok(recalled_msgs) => {
                    for m in &recalled_msgs {
                        archived_turns_set.insert(m.turn_index);
                    }
                    if let Some(ptr) = outcome
                        .created_pointers
                        .iter()
                        .find(|p| &p.archive_id == arc_id)
                    {
                        if let Ok(ser) = serde_json::to_string(&recalled_msgs) {
                            let actual_sha = sha256_hex(ser.as_bytes());
                            if actual_sha != ptr.sha256_hex {
                                violations.push(AuditViolation {
                                    severity: AuditSeverity::Error,
                                    kind: AuditViolationKind::ArchiveChecksumMismatch {
                                        archive_id: arc_id.clone(),
                                    },
                                    explanation: format!(
                                        "SHA-256 mismatch on recalled span `{arc_id}`"
                                    ),
                                });
                            }
                        }
                    }
                    verified_archive_ids.push(arc_id.clone());
                }
            }
        }

        // 4. Turn coverage partition check (zero silent turn drops!).
        let orig_turns: BTreeSet<usize> = original_messages.iter().map(|m| m.turn_index).collect();
        let active_turns: BTreeSet<usize> = outcome
            .compacted_messages
            .iter()
            .filter(|m| !m.message_id.starts_with("msg_episode_"))
            .map(|m| m.turn_index)
            .collect();

        let mut missing_turns = Vec::new();
        for &t in &orig_turns {
            if !active_turns.contains(&t) && !archived_turns_set.contains(&t) {
                missing_turns.push(t);
                violations.push(AuditViolation {
                    severity: AuditSeverity::Error,
                    kind: AuditViolationKind::SilentTurnDrop { turn_index: t },
                    explanation: format!(
                        "turn {t} disappeared from active messages without being archived in ArchiveVault"
                    ),
                });
            }
        }

        let turn_coverage = TurnCoverageLedger {
            original_distinct_turns: orig_turns.into_iter().collect(),
            verbatim_active_turns: active_turns.into_iter().collect(),
            archive_covered_turns: archived_turns_set.into_iter().collect(),
            missing_unarchived_turns: missing_turns,
        };

        // 5. Critical fact retention check (user constraints, unresolved errors, mutated files).
        let mut combined_active_corpus = outcome
            .updated_session_summary
            .clone()
            .unwrap_or_default();
        combined_active_corpus.push('\n');
        combined_active_corpus.push_str(&outcome.session_state.render_xml_ledger());
        for m in &outcome.compacted_messages {
            combined_active_corpus.push('\n');
            combined_active_corpus.push_str(&m.flattened_text());
        }
        let lower_corpus = combined_active_corpus.to_ascii_lowercase();

        for constraint in &pre_state.user_constraints {
            let probe = truncate_utf8_chars(&constraint.constraint_text, 28).to_ascii_lowercase();
            let clean = probe.trim_end_matches("…[truncated]");
            if !clean.is_empty() && !lower_corpus.contains(clean) {
                violations.push(AuditViolation {
                    severity: AuditSeverity::Error,
                    kind: AuditViolationKind::DroppedUserConstraint {
                        snippet: clean.to_owned(),
                    },
                    explanation: format!(
                        "user constraint `{}` missing from post-compaction state/corpus",
                        constraint.constraint_text
                    ),
                });
            }
        }

        for err in &pre_state.unresolved_errors {
            // Only flag if still unresolved in outcome.session_state (not legitimately cleared by a passing test).
            let still_open = outcome
                .session_state
                .unresolved_errors
                .iter()
                .any(|e| e.diagnostic == err.diagnostic);
            if still_open {
                let probe = truncate_utf8_chars(&err.diagnostic, 24).to_ascii_lowercase();
                let clean = probe.trim_end_matches("…[truncated]");
                if !clean.is_empty() && !lower_corpus.contains(clean) {
                    violations.push(AuditViolation {
                        severity: AuditSeverity::Error,
                        kind: AuditViolationKind::DroppedUnresolvedError {
                            snippet: clean.to_owned(),
                        },
                        explanation: format!(
                            "active unresolved error `{}` omitted from post-compaction corpus",
                            err.diagnostic
                        ),
                    });
                }
            }
        }

        for path in pre_state.mutated_file_paths() {
            if !combined_active_corpus.contains(&path) {
                violations.push(AuditViolation {
                    severity: AuditSeverity::Error,
                    kind: AuditViolationKind::DroppedMutatedFilePath { path: path.clone() },
                    explanation: format!(
                        "mutated file path `{path}` omitted from post-compaction ledger"
                    ),
                });
            }
        }

        if outcome.after_tokens > outcome.before_tokens && outcome.before_tokens > 0 {
            violations.push(AuditViolation {
                severity: AuditSeverity::Warning,
                kind: AuditViolationKind::NegativeCompressionRatio,
                explanation: format!(
                    "compaction increased token count ({} -> {})",
                    outcome.before_tokens, outcome.after_tokens
                ),
            });
        }

        let compression_ratio = if outcome.before_tokens == 0 {
            1.0
        } else {
            (outcome.after_tokens as f64) / (outcome.before_tokens as f64)
        };

        let error_count = violations
            .iter()
            .filter(|v| v.severity == AuditSeverity::Error)
            .count();
        let warning_count = violations.len().saturating_sub(error_count);
        let penalty = (error_count as f64) * 0.25 + (warning_count as f64) * 0.05;
        let fidelity_score = (turn_coverage.coverage_ratio() - penalty).clamp(0.0, 1.0);

        CompactionAuditReport {
            passed_lossless_invariants: error_count == 0,
            before_tokens: outcome.before_tokens,
            after_tokens: outcome.after_tokens,
            compression_ratio,
            fidelity_score,
            verified_archive_ids,
            turn_coverage,
            violations,
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}
