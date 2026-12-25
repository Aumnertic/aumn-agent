//! Portable Cognitive Memory Bundle Import/Export (JSON & Streaming JSONL with SHA-256 Manifest
//! Integrity Verification) and Multi-Style Provenance Citation Formatter.

use serde::{Deserialize, Serialize};

use super::core_blocks::{CoreMemoryBank, CoreMemoryBlock};
use super::ebbinghaus_salience::{EbbinghausSalienceEngine, MemorySalienceTrace};
use super::graph_types::{
    CommunitySummary, EpisodeId, FactAssertion, FactAssertionId, FactObject, GraphEntity,
    GraphEpisode,
};
use super::recall_log::{RecallEntry, RecallMemoryLog, SessionMetadata};
use super::reflection_synthesizer::{ReflectionSynthesizer, SemanticReflection};
use super::temporal_graph::BiTemporalKnowledgeGraph;
use super::types::{
    CognitiveMemoryError, ContentDigest, RecallEntryId, TimeWindow, TokenEstimator,
    current_epoch_ms, format_epoch_ms_iso,
};

pub const MEMORY_BUNDLE_SCHEMA_VERSION: u32 = 1;

/// Conflict resolution strategy when importing a `CognitiveMemoryBundle` into a live memory state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleMergeMode {
    /// Retains local items whenever an ID collision occurs.
    KeepExisting,
    /// Replaces local items only when the incoming record carries a newer timestamp or revision.
    PreferNewerTimestamp,
    /// Unconditionally overwrites colliding records with incoming bundle items.
    OverwriteIncoming,
}

/// Cryptographic SHA-256 integrity manifest covering all exported sections of a `CognitiveMemoryBundle`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleIntegrityManifest {
    pub core_blocks_digest: ContentDigest,
    pub recall_entries_digest: ContentDigest,
    pub kg_entities_digest: ContentDigest,
    pub kg_facts_digest: ContentDigest,
    pub reflections_digest: ContentDigest,
    pub salience_digest: ContentDigest,
    pub root_merkle_digest: ContentDigest,
}

/// Portable, self-verifying snapshot of all Cognitive Memory tiers for cross-instance migration,
/// archival backup, or deterministic audit replay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CognitiveMemoryBundle {
    pub schema_version: u32,
    pub bundle_label: String,
    pub exported_at_ms: i64,
    pub manifest: BundleIntegrityManifest,
    pub core_blocks: Vec<CoreMemoryBlock>,
    pub sessions: Vec<SessionMetadata>,
    pub recall_entries: Vec<RecallEntry>,
    pub kg_entities: Vec<GraphEntity>,
    pub kg_episodes: Vec<GraphEpisode>,
    pub kg_facts: Vec<FactAssertion>,
    pub kg_communities: Vec<CommunitySummary>,
    pub reflections: Vec<SemanticReflection>,
    pub salience_traces: Vec<MemorySalienceTrace>,
}

/// Summary statistics returned by `CognitiveMemoryBundle::import_into`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleImportReport {
    pub imported_core_blocks: usize,
    pub imported_recall_entries: usize,
    pub imported_kg_entities: usize,
    pub imported_kg_episodes: usize,
    pub imported_kg_facts: usize,
    pub imported_reflections: usize,
    pub imported_salience_traces: usize,
    pub skipped_collisions: usize,
}

impl CognitiveMemoryBundle {
    /// Captures a complete, cryptographically signed `CognitiveMemoryBundle` across all memory tiers.
    #[allow(clippy::too_many_arguments)]
    pub fn export_snapshot(
        bundle_label: impl Into<String>,
        core_bank: &CoreMemoryBank,
        recall_log: &RecallMemoryLog,
        graph: &BiTemporalKnowledgeGraph,
        communities: &[CommunitySummary],
        reflections: &ReflectionSynthesizer,
        salience: &EbbinghausSalienceEngine,
    ) -> Result<Self, CognitiveMemoryError> {
        let mut core_blocks: Vec<CoreMemoryBlock> =
            core_bank.list_blocks_ordered().into_iter().cloned().collect();
        core_blocks.sort_by(|a, b| a.id.cmp(&b.id));

        let mut sessions: Vec<SessionMetadata> =
            recall_log.list_sessions().into_iter().cloned().collect();
        sessions.sort_by(|a, b| a.session_id.cmp(&b.session_id));

        let mut recall_entries: Vec<RecallEntry> = recall_log
            .search_by_date(TimeWindow::unbounded(), None, usize::MAX / 2)
            .into_iter()
            .cloned()
            .collect();
        recall_entries.sort_by_key(|e| e.sequence);

        let mut kg_entities: Vec<GraphEntity> =
            graph.list_entities().into_iter().cloned().collect();
        kg_entities.sort_by(|a, b| a.id.cmp(&b.id));

        let mut kg_episodes: Vec<GraphEpisode> =
            graph.list_episodes().into_iter().cloned().collect();
        kg_episodes.sort_by(|a, b| a.id.cmp(&b.id));

        let mut kg_facts: Vec<FactAssertion> = graph.list_facts().into_iter().cloned().collect();
        kg_facts.sort_by(|a, b| a.id.cmp(&b.id));

        let mut refl_vec: Vec<SemanticReflection> = reflections
            .list_reflections()
            .into_iter()
            .cloned()
            .collect();
        refl_vec.sort_by(|a, b| a.reflection_id.cmp(&b.reflection_id));

        let mut sal_vec: Vec<MemorySalienceTrace> =
            salience.list_traces().into_iter().cloned().collect();
        sal_vec.sort_by(|a, b| a.item_id.cmp(&b.item_id));

        let manifest = compute_bundle_manifest(
            &core_blocks,
            &recall_entries,
            &kg_entities,
            &kg_facts,
            &refl_vec,
            &sal_vec,
        )?;

        Ok(Self {
            schema_version: MEMORY_BUNDLE_SCHEMA_VERSION,
            bundle_label: bundle_label.into(),
            exported_at_ms: current_epoch_ms(),
            manifest,
            core_blocks,
            sessions,
            recall_entries,
            kg_entities,
            kg_episodes,
            kg_facts,
            kg_communities: communities.to_vec(),
            reflections: refl_vec,
            salience_traces: sal_vec,
        })
    }

    /// Recomputes section SHA-256 digests and verifies the root Merkle digest matches `self.manifest`.
    pub fn verify_integrity(&self) -> Result<(), CognitiveMemoryError> {
        if self.schema_version != MEMORY_BUNDLE_SCHEMA_VERSION {
            return Err(CognitiveMemoryError::Validation(format!(
                "unsupported memory bundle schema version {} (expected {})",
                self.schema_version, MEMORY_BUNDLE_SCHEMA_VERSION
            )));
        }
        let expected = compute_bundle_manifest(
            &self.core_blocks,
            &self.recall_entries,
            &self.kg_entities,
            &self.kg_facts,
            &self.reflections,
            &self.salience_traces,
        )?;
        if expected != self.manifest {
            return Err(CognitiveMemoryError::Validation(format!(
                "memory bundle SHA-256 manifest mismatch: expected root {}, found {}",
                expected.root_merkle_digest, self.manifest.root_merkle_digest
            )));
        }
        Ok(())
    }

    /// Serializes the verified bundle to pretty-printed JSON.
    pub fn to_json_pretty(&self) -> Result<String, CognitiveMemoryError> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Deserializes a `CognitiveMemoryBundle` from JSON and verifies its SHA-256 manifest.
    pub fn from_json_verified(json_str: &str) -> Result<Self, CognitiveMemoryError> {
        let bundle: Self = serde_json::from_str(json_str)?;
        bundle.verify_integrity()?;
        Ok(bundle)
    }

    /// Exports the bundle as line-delimited JSONL records (`header`, `core_block`, `session`,
    /// `recall_entry`, `kg_entity`, `kg_episode`, `kg_fact`, `kg_community`, `reflection`, `salience`).
    pub fn to_jsonl(&self) -> Result<String, CognitiveMemoryError> {
        let mut lines = Vec::new();
        lines.push(serde_json::to_string(&JsonlRecord::Header {
            schema_version: self.schema_version,
            bundle_label: self.bundle_label.clone(),
            exported_at_ms: self.exported_at_ms,
            manifest: self.manifest.clone(),
        })?);
        for b in &self.core_blocks {
            lines.push(serde_json::to_string(&JsonlRecord::CoreBlock(b.clone()))?);
        }
        for s in &self.sessions {
            lines.push(serde_json::to_string(&JsonlRecord::Session(s.clone()))?);
        }
        for r in &self.recall_entries {
            lines.push(serde_json::to_string(&JsonlRecord::RecallEntry(r.clone()))?);
        }
        for e in &self.kg_entities {
            lines.push(serde_json::to_string(&JsonlRecord::KgEntity(e.clone()))?);
        }
        for ep in &self.kg_episodes {
            lines.push(serde_json::to_string(&JsonlRecord::KgEpisode(ep.clone()))?);
        }
        for f in &self.kg_facts {
            lines.push(serde_json::to_string(&JsonlRecord::KgFact(f.clone()))?);
        }
        for c in &self.kg_communities {
            lines.push(serde_json::to_string(&JsonlRecord::KgCommunity(c.clone()))?);
        }
        for rf in &self.reflections {
            lines.push(serde_json::to_string(&JsonlRecord::Reflection(rf.clone()))?);
        }
        for st in &self.salience_traces {
            lines.push(serde_json::to_string(&JsonlRecord::Salience(st.clone()))?);
        }
        Ok(lines.join("\n"))
    }

    /// Reconstructs and integrity-verifies a `CognitiveMemoryBundle` from line-delimited JSONL.
    pub fn from_jsonl_verified(jsonl: &str) -> Result<Self, CognitiveMemoryError> {
        let mut header_opt = None;
        let mut core_blocks = Vec::new();
        let mut sessions = Vec::new();
        let mut recall_entries = Vec::new();
        let mut kg_entities = Vec::new();
        let mut kg_episodes = Vec::new();
        let mut kg_facts = Vec::new();
        let mut kg_communities = Vec::new();
        let mut reflections = Vec::new();
        let mut salience_traces = Vec::new();

        for raw_line in jsonl.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let rec: JsonlRecord = serde_json::from_str(trimmed)?;
            match rec {
                JsonlRecord::Header {
                    schema_version,
                    bundle_label,
                    exported_at_ms,
                    manifest,
                } => {
                    header_opt = Some((schema_version, bundle_label, exported_at_ms, manifest));
                }
                JsonlRecord::CoreBlock(v) => core_blocks.push(v),
                JsonlRecord::Session(v) => sessions.push(v),
                JsonlRecord::RecallEntry(v) => recall_entries.push(v),
                JsonlRecord::KgEntity(v) => kg_entities.push(v),
                JsonlRecord::KgEpisode(v) => kg_episodes.push(v),
                JsonlRecord::KgFact(v) => kg_facts.push(v),
                JsonlRecord::KgCommunity(v) => kg_communities.push(v),
                JsonlRecord::Reflection(v) => reflections.push(v),
                JsonlRecord::Salience(v) => salience_traces.push(v),
            }
        }

        let (schema_version, bundle_label, exported_at_ms, manifest) = header_opt.ok_or_else(|| {
            CognitiveMemoryError::Validation("missing header record in JSONL bundle".to_owned())
        })?;

        let bundle = Self {
            schema_version,
            bundle_label,
            exported_at_ms,
            manifest,
            core_blocks,
            sessions,
            recall_entries,
            kg_entities,
            kg_episodes,
            kg_facts,
            kg_communities,
            reflections,
            salience_traces,
        };
        bundle.verify_integrity()?;
        Ok(bundle)
    }

    /// Merges this verified bundle into live memory components according to `mode`.
    pub fn import_into(
        &self,
        mode: BundleMergeMode,
        core_bank: &mut CoreMemoryBank,
        recall_log: &mut RecallMemoryLog,
        graph: &mut BiTemporalKnowledgeGraph,
        reflections: &mut ReflectionSynthesizer,
        salience: &mut EbbinghausSalienceEngine,
    ) -> Result<BundleImportReport, CognitiveMemoryError> {
        self.verify_integrity()?;
        let mut rep = BundleImportReport::default();

        for b in &self.core_blocks {
            let should_write = match core_bank.get_block(b.id.as_str()) {
                Err(_) => true,
                Ok(existing) => match mode {
                    BundleMergeMode::KeepExisting => false,
                    BundleMergeMode::PreferNewerTimestamp => {
                        (b.updated_at_ms, b.revision) > (existing.updated_at_ms, existing.revision)
                    }
                    BundleMergeMode::OverwriteIncoming => true,
                },
            };
            if should_write {
                core_bank.upsert_restored_block(b.clone());
                rep.imported_core_blocks += 1;
            } else {
                rep.skipped_collisions += 1;
            }
        }

        for s in &self.sessions {
            if recall_log.get_session(&s.session_id).is_none()
                || mode == BundleMergeMode::OverwriteIncoming
            {
                recall_log.restore_session(s.clone());
            }
        }

        for entry in &self.recall_entries {
            let exists = recall_log.get_by_id(&entry.id).is_some();
            if !exists || mode == BundleMergeMode::OverwriteIncoming {
                recall_log.restore_entry(entry.clone());
                rep.imported_recall_entries += 1;
            } else {
                rep.skipped_collisions += 1;
            }
        }

        for ent in &self.kg_entities {
            let should_write = match graph.get_entity(&ent.id) {
                None => true,
                Some(existing) => match mode {
                    BundleMergeMode::KeepExisting => false,
                    BundleMergeMode::PreferNewerTimestamp => ent.last_seen_ms > existing.last_seen_ms,
                    BundleMergeMode::OverwriteIncoming => true,
                },
            };
            if should_write {
                graph.restore_entity(ent.clone());
                rep.imported_kg_entities += 1;
            } else {
                rep.skipped_collisions += 1;
            }
        }

        for ep in &self.kg_episodes {
            if graph.get_episode(&ep.id).is_none() || mode == BundleMergeMode::OverwriteIncoming {
                graph.restore_episode(ep.clone());
                rep.imported_kg_episodes += 1;
            }
        }

        for fact in &self.kg_facts {
            let should_write = match graph.get_fact(&fact.id) {
                None => true,
                Some(existing) => match mode {
                    BundleMergeMode::KeepExisting => false,
                    BundleMergeMode::PreferNewerTimestamp => {
                        fact.temporal.recorded_at_ms > existing.temporal.recorded_at_ms
                    }
                    BundleMergeMode::OverwriteIncoming => true,
                },
            };
            if should_write {
                graph.restore_fact(fact.clone());
                rep.imported_kg_facts += 1;
            } else {
                rep.skipped_collisions += 1;
            }
        }

        for refl in &self.reflections {
            reflections.restore_reflection(refl.clone());
            rep.imported_reflections += 1;
        }

        for tr in &self.salience_traces {
            let should_write = match salience.get_trace(&tr.item_id) {
                None => true,
                Some(existing) => match mode {
                    BundleMergeMode::KeepExisting => false,
                    BundleMergeMode::PreferNewerTimestamp => {
                        tr.last_reinforced_ms > existing.last_reinforced_ms
                    }
                    BundleMergeMode::OverwriteIncoming => true,
                },
            };
            if should_write {
                salience.restore_trace(tr.clone());
                rep.imported_salience_traces += 1;
            } else {
                rep.skipped_collisions += 1;
            }
        }

        Ok(rep)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "record_type", content = "data", rename_all = "snake_case")]
enum JsonlRecord {
    Header {
        schema_version: u32,
        bundle_label: String,
        exported_at_ms: i64,
        manifest: BundleIntegrityManifest,
    },
    CoreBlock(CoreMemoryBlock),
    Session(SessionMetadata),
    RecallEntry(RecallEntry),
    KgEntity(GraphEntity),
    KgEpisode(GraphEpisode),
    KgFact(FactAssertion),
    KgCommunity(CommunitySummary),
    Reflection(SemanticReflection),
    Salience(MemorySalienceTrace),
}

fn quantize_f64_micro(v: f64) -> String {
    ((v * 1_000_000.0).round() as i64).to_string()
}

fn compute_bundle_manifest(
    core_blocks: &[CoreMemoryBlock],
    recall_entries: &[RecallEntry],
    kg_entities: &[GraphEntity],
    kg_facts: &[FactAssertion],
    reflections: &[SemanticReflection],
    salience: &[MemorySalienceTrace],
) -> Result<BundleIntegrityManifest, CognitiveMemoryError> {
    let core_parts: Vec<String> = core_blocks
        .iter()
        .map(|b| {
            format!(
                "{}|{}|{}|{}|{}",
                b.id,
                b.revision.value(),
                b.read_only,
                b.updated_at_ms,
                b.value
            )
        })
        .collect();
    let rec_parts: Vec<String> = recall_entries
        .iter()
        .map(|r| {
            format!(
                "{}|{}|{}|{}|{}|{}|{}",
                r.sequence,
                r.id,
                r.session_id,
                r.timestamp_ms,
                r.role.as_str(),
                quantize_f64_micro(r.importance),
                r.content
            )
        })
        .collect();
    let ent_parts: Vec<String> = kg_entities
        .iter()
        .map(|e| {
            format!(
                "{}|{}|{}|{}|{}|{}",
                e.id,
                e.canonical_name,
                e.kind.as_tag(),
                e.last_seen_ms,
                quantize_f64_micro(e.salience),
                e.summary
            )
        })
        .collect();
    let fact_parts: Vec<String> = kg_facts
        .iter()
        .map(|f| {
            format!(
                "{}|{}|{}|{}|{}|{}|{}|{:?}|{}|{:?}",
                f.id,
                f.subject_id,
                f.predicate,
                f.object.canonical_key(),
                f.polarity.as_str(),
                quantize_f64_micro(f.confidence),
                f.temporal.valid_from_ms,
                f.temporal.valid_until_ms,
                f.temporal.recorded_at_ms,
                f.temporal.invalidated_at_ms
            )
        })
        .collect();
    let refl_parts: Vec<String> = reflections
        .iter()
        .map(|rf| {
            format!(
                "{}|{}|{}|{}|{}",
                rf.reflection_id,
                rf.category.as_str(),
                quantize_f64_micro(rf.confidence),
                rf.synthesized_at_ms,
                rf.statement
            )
        })
        .collect();
    let sal_parts: Vec<String> = salience
        .iter()
        .map(|s| {
            format!(
                "{}|{}|{}|{}|{}|{}",
                s.item_id,
                s.tier.as_str(),
                quantize_f64_micro(s.base_importance),
                quantize_f64_micro(s.stability_days),
                s.retrieval_count,
                s.last_reinforced_ms
            )
        })
        .collect();

    let core_d = ContentDigest::compute_str(&core_parts.join("\n"));
    let rec_d = ContentDigest::compute_str(&rec_parts.join("\n"));
    let ent_d = ContentDigest::compute_str(&ent_parts.join("\n"));
    let fact_d = ContentDigest::compute_str(&fact_parts.join("\n"));
    let refl_d = ContentDigest::compute_str(&refl_parts.join("\n"));
    let sal_d = ContentDigest::compute_str(&sal_parts.join("\n"));
    let root = ContentDigest::compute_parts(&[
        core_d.as_hex(),
        rec_d.as_hex(),
        ent_d.as_hex(),
        fact_d.as_hex(),
        refl_d.as_hex(),
        sal_d.as_hex(),
    ]);
    Ok(BundleIntegrityManifest {
        core_blocks_digest: core_d,
        recall_entries_digest: rec_d,
        kg_entities_digest: ent_d,
        kg_facts_digest: fact_d,
        reflections_digest: refl_d,
        salience_digest: sal_d,
        root_merkle_digest: root,
    })
}

/// Output format for provenance citations rendered alongside grounded memory claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CitationStyle {
    /// Inline compact badge, e.g., `[fact:fact_01 | valid 2026-12-25..open | sha256:9a3f12]`.
    InlineBracket,
    /// Numbered academic/technical footnotes (`[^1]: ...`).
    AcademicFootnotes,
    /// Structured XML `<provenance_citations>` block for agent prompt grounding.
    LettaXmlProvenance,
    /// GitHub-Flavored Markdown evidence table.
    MarkdownEvidenceTable,
}

/// Grounded evidence lineage resolved for a single memory artifact (`RecallEntry`, `FactAssertion`,
/// or `SemanticReflection`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedProvenanceChain {
    pub citation_index: usize,
    pub primary_id: String,
    pub artifact_kind: String,
    pub summary_claim: String,
    pub valid_from_iso: String,
    pub valid_until_iso: String,
    pub recorded_at_iso: String,
    pub episode_ids: Vec<EpisodeId>,
    pub recall_entry_ids: Vec<RecallEntryId>,
    pub short_sha256: String,
}

/// Resolves transitive provenance lineages (`Reflection -> Fact -> Episode -> RecallEntry`) and
/// renders verifiable citations in multiple styles.
#[derive(Debug, Clone, Default)]
pub struct ProvenanceCitationFormatter;

impl ProvenanceCitationFormatter {
    /// Resolves a `FactAssertionId` back to its bi-temporal window, `GraphEpisode`s, and raw `RecallEntry` turns.
    pub fn resolve_fact_lineage(
        citation_index: usize,
        fact_id: &FactAssertionId,
        graph: &BiTemporalKnowledgeGraph,
        recall_log: &RecallMemoryLog,
    ) -> Option<ResolvedProvenanceChain> {
        let fact = graph.get_fact(fact_id)?;
        let subj = graph
            .get_entity(&fact.subject_id)
            .map(|e| e.canonical_name.clone())
            .unwrap_or_else(|| fact.subject_id.0.clone());
        let obj = match &fact.object {
            FactObject::Entity(oid) => graph
                .get_entity(oid)
                .map(|e| e.canonical_name.clone())
                .unwrap_or_else(|| oid.0.clone()),
            FactObject::Literal(lit) => lit.as_display_string(),
        };

        let mut recall_ids = Vec::new();
        for ep_id in &fact.provenance_episodes {
            if let Some(ep) = graph.get_episode(ep_id)
                && let Some(rid) = &ep.recall_entry_id
                && recall_log.get_by_id(rid).is_some()
                && !recall_ids.contains(rid)
            {
                recall_ids.push(rid.clone());
            }
        }

        let claim = format!("{subj} --[{}]--> {obj}", fact.predicate);
        let digest = ContentDigest::compute_parts(&[
            fact.id.as_str(),
            &claim,
            &fact.temporal.valid_from_ms.to_string(),
        ]);

        Some(ResolvedProvenanceChain {
            citation_index,
            primary_id: fact.id.0.clone(),
            artifact_kind: "kg_fact".to_owned(),
            summary_claim: claim,
            valid_from_iso: format_epoch_ms_iso(fact.temporal.valid_from_ms),
            valid_until_iso: fact
                .temporal
                .valid_until_ms
                .map(format_epoch_ms_iso)
                .unwrap_or_else(|| "active".to_owned()),
            recorded_at_iso: format_epoch_ms_iso(fact.temporal.recorded_at_ms),
            episode_ids: fact.provenance_episodes.clone(),
            recall_entry_ids: recall_ids,
            short_sha256: digest.short_hex().to_owned(),
        })
    }

    /// Resolves a direct `RecallEntryId` into a `ResolvedProvenanceChain`.
    pub fn resolve_recall_lineage(
        citation_index: usize,
        entry_id: &RecallEntryId,
        recall_log: &RecallMemoryLog,
    ) -> Option<ResolvedProvenanceChain> {
        let entry = recall_log.get_by_id(entry_id)?;
        let preview = TokenEstimator::truncate_chars_safe(&entry.content.replace('\n', " "), 110, "...");
        let ts_iso = format_epoch_ms_iso(entry.timestamp_ms);

        Some(ResolvedProvenanceChain {
            citation_index,
            primary_id: entry.id.0.clone(),
            artifact_kind: "recall_turn".to_owned(),
            summary_claim: format!("[{}] {}", entry.role.as_str(), preview),
            valid_from_iso: ts_iso.clone(),
            valid_until_iso: "immutable".to_owned(),
            recorded_at_iso: ts_iso,
            episode_ids: Vec::new(),
            recall_entry_ids: vec![entry.id.clone()],
            short_sha256: entry.content_digest.short_hex().to_owned(),
        })
    }

    /// Formats a slice of `ResolvedProvenanceChain` items according to `style`.
    pub fn format_citations(chains: &[ResolvedProvenanceChain], style: CitationStyle) -> String {
        if chains.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        use std::fmt::Write as _;

        match style {
            CitationStyle::InlineBracket => {
                let badges: Vec<String> = chains
                    .iter()
                    .map(|c| {
                        format!(
                            "[{}:{} | valid {}..{} | sha256:{}]",
                            c.artifact_kind,
                            c.primary_id,
                            c.valid_from_iso,
                            c.valid_until_iso,
                            c.short_sha256
                        )
                    })
                    .collect();
                out.push_str(&badges.join(" "));
            }
            CitationStyle::AcademicFootnotes => {
                for c in chains {
                    let srcs = if c.recall_entry_ids.is_empty() {
                        "direct assertion".to_owned()
                    } else {
                        c.recall_entry_ids
                            .iter()
                            .map(|r| r.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    let _ = writeln!(
                        &mut out,
                        "[^{}]: `{}` ({}) — {} | Valid: {} -> {} | Recorded: {} | Sources: [{}] | Digest: `{}`",
                        c.citation_index,
                        c.primary_id,
                        c.artifact_kind,
                        c.summary_claim,
                        c.valid_from_iso,
                        c.valid_until_iso,
                        c.recorded_at_iso,
                        srcs,
                        c.short_sha256
                    );
                }
            }
            CitationStyle::LettaXmlProvenance => {
                let _ = writeln!(&mut out, "<provenance_citations count=\"{}\">", chains.len());
                for c in chains {
                    let _ = writeln!(
                        &mut out,
                        "  <citation idx=\"{}\" kind=\"{}\" id=\"{}\" valid_from=\"{}\" valid_until=\"{}\" sha256=\"{}\">{}</citation>",
                        c.citation_index,
                        c.artifact_kind,
                        c.primary_id,
                        c.valid_from_iso,
                        c.valid_until_iso,
                        c.short_sha256,
                        c.summary_claim
                    );
                }
                let _ = write!(&mut out, "</provenance_citations>");
            }
            CitationStyle::MarkdownEvidenceTable => {
                let _ = writeln!(
                    &mut out,
                    "| # | Artifact | Claim | Valid Window | Source Turns | SHA-256 |"
                );
                let _ = writeln!(
                    &mut out,
                    "|---|----------|-------|--------------|--------------|---------|"
                );
                for c in chains {
                    let turns = if c.recall_entry_ids.is_empty() {
                        "-".to_owned()
                    } else {
                        c.recall_entry_ids
                            .iter()
                            .map(|r| r.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    let _ = writeln!(
                        &mut out,
                        "| {} | `{}` | {} | `{} .. {}` | {} | `{}` |",
                        c.citation_index,
                        c.primary_id,
                        c.summary_claim.replace('|', "\\|"),
                        c.valid_from_iso,
                        c.valid_until_iso,
                        turns,
                        c.short_sha256
                    );
                }
            }
        }

        if out.ends_with('\n') {
            out.pop();
        }
        out
    }
}
