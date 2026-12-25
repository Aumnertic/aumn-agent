//! Session Handoff & Cross-Agent Context Transfer Packet Engine.
//!
//! Packages complete, self-contained session handoff artifacts (`SessionHandoffPacket`) when
//! transferring an active coding or research workflow across sessions, model tiers, or subagents,
//! including SHA-256 tamper-evident sealing, prioritized next-action checklists, and lossless
//! [`ArchiveVault`] bundle rehydration.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::context_engine::types::ContextMessage;
use crate::context_engine::{ContextEngineError, Result};

use super::archive_vault::{ArchivePointer, ArchiveVault, ArchivedSpanRecord};
use super::state_extractor::{GoalStatus, StructuredSessionState};
use super::tool_integrity::ToolIntegrityEnforcer;

/// Priority classification for actionable follow-up items inside a handoff packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionUrgency {
    ImmediateBlocker,
    HighPriorityGoal,
    VerificationStep,
    FollowUpCleanup,
}

/// Concrete actionable step derived from active goals and unresolved errors for the receiving agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextActionItem {
    pub urgency: ActionUrgency,
    pub instruction: String,
    pub related_file: Option<String>,
}

/// Portable, integrity-sealed context transfer packet across sessions or swarm peers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionHandoffPacket {
    pub packet_id: String,
    pub source_session_id: String,
    pub target_agent_role: String,
    pub created_unix_ms: u64,
    pub executive_brief: String,
    pub session_state: StructuredSessionState,
    pub consolidated_summary: Option<String>,
    pub prioritized_next_actions: Vec<NextActionItem>,
    pub hot_tail_messages: Vec<ContextMessage>,
    pub archive_manifest: Vec<ArchivePointer>,
    pub portable_archive_bundle: Vec<ArchivedSpanRecord>,
    pub integrity_sha256: String,
}

/// Rehydrated session payload produced by [`HandoffBuilder::rehydrate_packet`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RehydratedHandoffSession {
    pub packet_id: String,
    pub session_summary_block: String,
    pub session_state: StructuredSessionState,
    pub initial_messages: Vec<ContextMessage>,
    pub imported_archive_spans: usize,
}

/// Configuration for building [`SessionHandoffPacket`] artifacts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffConfig {
    /// Number of recent atomic turn spans included verbatim in `hot_tail_messages`.
    pub hot_tail_atomic_spans: usize,
    /// Embed full [`ArchivedSpanRecord`] payloads inline so the receiving agent can recall
    /// arbitrary elided turns without shared filesystem access.
    pub embed_portable_archive_bundle: bool,
}

impl Default for HandoffConfig {
    fn default() -> Self {
        Self {
            hot_tail_atomic_spans: 3,
            embed_portable_archive_bundle: true,
        }
    }
}

/// Builds, seals, verifies, and rehydrates [`SessionHandoffPacket`] artifacts.
#[derive(Debug, Clone, Default)]
pub struct HandoffBuilder {
    config: HandoffConfig,
    integrity: ToolIntegrityEnforcer,
}

impl HandoffBuilder {
    /// Creates a new [`HandoffBuilder`].
    pub fn new(config: HandoffConfig) -> Self {
        Self {
            config,
            integrity: ToolIntegrityEnforcer::new(),
        }
    }

    /// Packages the current session state, hot working tail, and archive vault into a sealed packet.
    #[allow(clippy::too_many_arguments)]
    pub fn build_packet(
        &self,
        source_session_id: impl Into<String>,
        target_agent_role: impl Into<String>,
        executive_brief: impl Into<String>,
        session_state: &StructuredSessionState,
        consolidated_summary: Option<String>,
        active_messages: &[ContextMessage],
        vault: &ArchiveVault,
        created_unix_ms: u64,
    ) -> Result<SessionHandoffPacket> {
        let (healed, _) = self.integrity.repair(active_messages);
        let spans = self.integrity.partition_atomic_spans(&healed);
        let keep_from_span = spans.len().saturating_sub(self.config.hot_tail_atomic_spans);
        let hot_tail_messages = if let Some(first_sp) = spans.get(keep_from_span) {
            healed[first_sp.start_msg_index..].to_vec()
        } else {
            Vec::new()
        };

        let bundle = vault.export_portable_bundle();
        let archive_manifest: Vec<ArchivePointer> =
            bundle.iter().map(|r| r.pointer.clone()).collect();
        let portable_archive_bundle = if self.config.embed_portable_archive_bundle {
            bundle
        } else {
            Vec::new()
        };

        let prioritized_next_actions = synthesize_next_actions(session_state);
        let src_id = source_session_id.into();
        let role = target_agent_role.into();
        let brief = executive_brief.into();

        let seal = compute_packet_seal(
            &src_id,
            &role,
            created_unix_ms,
            &brief,
            session_state,
            consolidated_summary.as_deref(),
            &hot_tail_messages,
            &archive_manifest,
        )?;
        let packet_id = format!("handoff_{}", &seal[..16]);

        Ok(SessionHandoffPacket {
            packet_id,
            source_session_id: src_id,
            target_agent_role: role,
            created_unix_ms,
            executive_brief: brief,
            session_state: session_state.clone(),
            consolidated_summary,
            prioritized_next_actions,
            hot_tail_messages,
            archive_manifest,
            portable_archive_bundle,
            integrity_sha256: seal,
        })
    }

    /// Verifies cryptographic SHA-256 integrity and tool-pair bijection on a [`SessionHandoffPacket`].
    pub fn verify_packet(&self, packet: &SessionHandoffPacket) -> Result<()> {
        let expected_seal = compute_packet_seal(
            &packet.source_session_id,
            &packet.target_agent_role,
            packet.created_unix_ms,
            &packet.executive_brief,
            &packet.session_state,
            packet.consolidated_summary.as_deref(),
            &packet.hot_tail_messages,
            &packet.archive_manifest,
        )?;
        if expected_seal != packet.integrity_sha256 {
            return Err(ContextEngineError::IntegrityViolation {
                details: format!(
                    "handoff packet `{}` failed SHA-256 verification (expected {expected_seal}, got {})",
                    packet.packet_id, packet.integrity_sha256
                ),
            });
        }

        let report = self.integrity.analyze(&packet.hot_tail_messages);
        if !report.is_clean() {
            return Err(ContextEngineError::IntegrityViolation {
                details: format!(
                    "handoff packet `{}` contains unpaired tool blocks in hot_tail_messages",
                    packet.packet_id
                ),
            });
        }
        Ok(())
    }

    /// Verifies `packet`, imports its embedded archive spans into `target_vault`, and renders
    /// a ready-to-compile [`RehydratedHandoffSession`].
    pub fn rehydrate_packet(
        &self,
        packet: SessionHandoffPacket,
        target_vault: &mut ArchiveVault,
    ) -> Result<RehydratedHandoffSession> {
        self.verify_packet(&packet)?;
        let imported = target_vault.import_portable_bundle(packet.portable_archive_bundle)?;

        let mut summary_doc = String::with_capacity(3072);
        summary_doc.push_str(&format!(
            "<session_handoff packet_id=\"{}\" from_session=\"{}\" target_role=\"{}\">\n",
            packet.packet_id, packet.source_session_id, packet.target_agent_role
        ));
        summary_doc.push_str(&format!(
            "  <executive_brief>{}</executive_brief>\n",
            packet.executive_brief
        ));
        summary_doc.push_str(&packet.session_state.render_xml_ledger());

        if !packet.prioritized_next_actions.is_empty() {
            summary_doc.push_str("\n  <prioritized_next_actions>\n");
            for act in &packet.prioritized_next_actions {
                let file_note = act
                    .related_file
                    .as_deref()
                    .map_or_else(String::new, |f| format!(" (file: {f})"));
                summary_doc.push_str(&format!(
                    "    - [{:?}] {}{file_note}\n",
                    act.urgency, act.instruction
                ));
            }
            summary_doc.push_str("  </prioritized_next_actions>\n");
        }

        if let Some(ref prev_sum) = packet.consolidated_summary {
            summary_doc.push_str("  <consolidated_history>\n");
            summary_doc.push_str(prev_sum);
            summary_doc.push_str("\n  </consolidated_history>\n");
        }

        if !packet.archive_manifest.is_empty() {
            summary_doc.push_str("  <recallable_archives>\n");
            for ptr in &packet.archive_manifest {
                summary_doc.push_str("    ");
                summary_doc.push_str(&ptr.render_inline_tag());
                summary_doc.push('\n');
            }
            summary_doc.push_str("  </recallable_archives>\n");
        }
        summary_doc.push_str("</session_handoff>");

        Ok(RehydratedHandoffSession {
            packet_id: packet.packet_id,
            session_summary_block: summary_doc,
            session_state: packet.session_state,
            initial_messages: packet.hot_tail_messages,
            imported_archive_spans: imported,
        })
    }
}

fn synthesize_next_actions(state: &StructuredSessionState) -> Vec<NextActionItem> {
    let mut actions = Vec::new();

    for err in &state.unresolved_errors {
        actions.push(NextActionItem {
            urgency: ActionUrgency::ImmediateBlocker,
            instruction: format!("Resolve active diagnostic: {}", err.diagnostic),
            related_file: err.file_hint.clone(),
        });
    }

    for goal in &state.active_goals {
        if matches!(goal.status, GoalStatus::InProgress | GoalStatus::Pending | GoalStatus::Blocked)
        {
            actions.push(NextActionItem {
                urgency: ActionUrgency::HighPriorityGoal,
                instruction: format!("Complete objective ({:?}): {}", goal.status, goal.description),
                related_file: None,
            });
        }
    }

    let mutated = state.mutated_file_paths();
    if !mutated.is_empty() {
        actions.push(NextActionItem {
            urgency: ActionUrgency::VerificationStep,
            instruction: format!(
                "Verify compilation & unit tests covering {} modified files",
                mutated.len()
            ),
            related_file: mutated.first().cloned(),
        });
    }

    actions.sort_by_key(|a| a.urgency);
    actions
}

#[allow(clippy::too_many_arguments)]
fn compute_packet_seal(
    source_session_id: &str,
    target_agent_role: &str,
    created_unix_ms: u64,
    executive_brief: &str,
    session_state: &StructuredSessionState,
    consolidated_summary: Option<&str>,
    hot_tail_messages: &[ContextMessage],
    archive_manifest: &[ArchivePointer],
) -> Result<String> {
    let mut hasher = Sha256::new();
    hasher.update(source_session_id.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(target_agent_role.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(created_unix_ms.to_le_bytes());
    hasher.update(b"\x1f");
    hasher.update(executive_brief.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(
        serde_json::to_vec(session_state)
            .map_err(|e| ContextEngineError::SerializationError {
                reason: e.to_string(),
            })?
            .as_slice(),
    );
    hasher.update(b"\x1f");
    if let Some(s) = consolidated_summary {
        hasher.update(s.as_bytes());
    }
    hasher.update(b"\x1f");
    hasher.update(
        serde_json::to_vec(hot_tail_messages)
            .map_err(|e| ContextEngineError::SerializationError {
                reason: e.to_string(),
            })?
            .as_slice(),
    );
    hasher.update(b"\x1f");
    hasher.update(
        serde_json::to_vec(archive_manifest)
            .map_err(|e| ContextEngineError::SerializationError {
                reason: e.to_string(),
            })?
            .as_slice(),
    );

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}
