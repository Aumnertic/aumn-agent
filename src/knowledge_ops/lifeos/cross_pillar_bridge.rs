//! Cross-Pillar KnowledgeOps Bridge: Research -> PKM/FSRS & Incident -> LifeOS/PKM.
//!
//! Connects all four `knowledge_ops` subsystems into a closed learning and
//! operational accountability loop:
//! 1. Distills verified `ExecutiveResearchReport` findings and quantitative tables
//!    into Obsidian YAML-frontmatter literature notes with `[[wikilinks]]` and
//!    spaced-repetition flashcards ready for `SecondBrainEngine` FSRS-5 scheduling.
//! 2. Routes `IncidentInvestigationReport` 5-Whys postmortems and corrective action
//!    items into `SecondBrainEngine` operational runbook notes and `CommitmentLedger`
//!    accountability records linked to reliability `Objective`s.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{
    KnowledgeOpsResult, deterministic_digest_hex,
    incident::{
        IncidentInvestigationReport,
        postmortem::{ActionCategory, PostmortemActionItem},
    },
    lifeos::{
        ExecutiveLifeOsEngine,
        commitment_ledger::{CommitmentDirection, CommitmentId, CommitmentRecord, CommitmentStatus},
    },
    pkm::{SecondBrainEngine, VaultSyncSummary},
    research::report_synthesizer::ExecutiveResearchReport,
};

/// Distilled Obsidian Markdown literature note + embedded FSRS flashcards synthesized from Deep Research.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DistilledLiteratureNote {
    pub suggested_vault_path: String,
    pub title: String,
    pub tags: Vec<String>,
    pub embedded_flashcard_count: usize,
    pub markdown: String,
}

/// Summary of cross-pillar artifacts emitted when closing out an operational incident.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncidentKnowledgeHandoff {
    pub postmortem_vault_path: String,
    pub postmortem_note_markdown: String,
    pub created_commitment_ids: Vec<CommitmentId>,
    pub embedded_sre_flashcards: usize,
}

/// Configuration controlling cross-pillar distillation into PKM and LifeOS.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossPillarBridgeConfig {
    /// Minimum finding posterior confidence required to emit an FSRS flashcard.
    pub min_research_flashcard_confidence: f64,
    /// Maximum flashcards generated per distilled research report to avoid deck flooding.
    pub max_flashcards_per_report: usize,
    /// Default deadline horizon (days) assigned to `P1` incident corrective action commitments.
    pub p1_action_due_days: i64,
    /// Default deadline horizon (days) assigned to `P2` incident corrective action commitments.
    pub p2_action_due_days: i64,
}

impl Default for CrossPillarBridgeConfig {
    fn default() -> Self {
        Self {
            min_research_flashcard_confidence: 0.58,
            max_flashcards_per_report: 8,
            p1_action_due_days: 7,
            p2_action_due_days: 14,
        }
    }
}

/// Closed-loop KnowledgeOps coordinator bridging Research, PKM/FSRS, Incident Autopilot, and LifeOS.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KnowledgeOpsBridge {
    pub config: CrossPillarBridgeConfig,
}

impl KnowledgeOpsBridge {
    pub fn new(config: CrossPillarBridgeConfig) -> Self {
        Self { config }
    }

    /// Converts a verified `ExecutiveResearchReport` into an Obsidian literature note containing
    /// `[[wikilinks]]`, grounded `[n]` bibliography references, and inline ` :: ` FSRS flashcards.
    pub fn distill_research_to_literature_note(
        &self,
        report: &ExecutiveResearchReport,
        topic_tags: &[&str],
    ) -> DistilledLiteratureNote {
        let slug = slugify_identifier(&report.objective, 42);
        let suggested_vault_path = format!("literature/{slug}.md");

        let mut tags: Vec<String> = vec!["research/literature".to_string()];
        for &t in topic_tags {
            let clean = t.trim().trim_start_matches('#').to_lowercase();
            if !clean.is_empty() && !tags.contains(&clean) {
                tags.push(clean);
            }
        }

        let mut md = String::with_capacity(3072);
        let _ = writeln!(md, "---");
        let _ = writeln!(md, "title: \"Literature Brief: {}\"", sanitize_yaml_str(&report.objective));
        let _ = writeln!(md, "type: literature-note");
        let _ = writeln!(md, "confidence: {:.2}", report.overall_confidence);
        let _ = writeln!(md, "tags: [{}]", tags.join(", "));
        let _ = writeln!(md, "---");
        let _ = writeln!(md, "# {}", report.objective);
        let _ = writeln!(md);

        // Collect unique subject entities as [[Wikilinks]] to integrate with VaultGraph
        let mut subjects = Vec::new();
        for f in &report.key_findings {
            let cap = capitalize_subject(&f.subject);
            if !cap.is_empty() && !subjects.contains(&cap) {
                subjects.push(cap);
            }
        }
        if !subjects.is_empty() {
            let linked: Vec<String> = subjects.iter().map(|s| format!("[[{s}]]")).collect();
            let _ = writeln!(md, "Related Concepts: {}", linked.join(" · "));
            let _ = writeln!(md);
        }

        let _ = writeln!(md, "## Verified Findings");
        for f in &report.key_findings {
            let block_id = deterministic_digest_hex(&f.cluster_id, 6);
            let _ = writeln!(
                md,
                "- {} (confidence {:.0}%) ^res-{}",
                f.grounded_statement,
                f.confidence * 100.0,
                block_id
            );
        }
        let _ = writeln!(md);

        // Synthesize high-signal FSRS flashcards from quantitative rows and top corroborated findings
        let mut card_lines = Vec::new();
        for row in &report.quantitative_table {
            if card_lines.len() >= self.config.max_flashcards_per_report {
                break;
            }
            if (row.confidence_pct as f64 / 100.0) < self.config.min_research_flashcard_confidence {
                continue;
            }
            let anchor = deterministic_digest_hex(
                &format!("{}:{}:{}", row.entity, row.metric_label, row.formatted_value),
                8,
            );
            card_lines.push(format!(
                "- What `{}` was measured for [[{}]] in `{}`? :: {} {} <!-- sr:res-q-{anchor} -->",
                row.metric_label,
                capitalize_subject(&row.entity),
                report.objective,
                row.formatted_value,
                row.citations
            ));
        }

        for finding in &report.key_findings {
            if card_lines.len() >= self.config.max_flashcards_per_report {
                break;
            }
            if finding.confidence < self.config.min_research_flashcard_confidence {
                continue;
            }
            let anchor = deterministic_digest_hex(&finding.cluster_id, 8);
            card_lines.push(format!(
                "- Summarize corroborated finding on [[{}]] regarding `{}` :: {} <!-- sr:res-f-{anchor} -->",
                capitalize_subject(&finding.subject),
                report.objective,
                finding.grounded_statement
            ));
        }

        if !card_lines.is_empty() {
            let _ = writeln!(md, "## Spaced-Repetition Flashcards");
            for cl in &card_lines {
                let _ = writeln!(md, "{cl}");
            }
            let _ = writeln!(md);
        }

        let _ = writeln!(md, "## Primary Sources");
        for entry in report.bibliography.entries() {
            let _ = writeln!(
                md,
                "- [{}] {} ({}) — {}",
                entry.index, entry.title, entry.root_domain, entry.url
            );
        }

        DistilledLiteratureNote {
            suggested_vault_path,
            title: report.objective.clone(),
            tags,
            embedded_flashcard_count: card_lines.len(),
            markdown: md,
        }
    }

    /// Distills a research report and immediately indexes it into `second_brain` alongside any existing notes.
    pub fn ingest_research_into_second_brain(
        &self,
        report: &ExecutiveResearchReport,
        topic_tags: &[&str],
        second_brain: &mut SecondBrainEngine,
        now_epoch_days: f64,
    ) -> KnowledgeOpsResult<(DistilledLiteratureNote, VaultSyncSummary)> {
        let distilled = self.distill_research_to_literature_note(report, topic_tags);

        // Preserve existing vault notes while upserting the newly distilled literature note
        let mut owned_files: Vec<(String, String)> = second_brain
            .graph
            .notes()
            .values()
            .filter(|n| n.vault_rel_path != distilled.suggested_vault_path)
            .map(|n| (n.vault_rel_path.clone(), n.raw_markdown.clone()))
            .collect();
        owned_files.push((
            distilled.suggested_vault_path.clone(),
            distilled.markdown.clone(),
        ));

        let borrowed: Vec<(&str, &str)> = owned_files
            .iter()
            .map(|(p, m)| (p.as_str(), m.as_str()))
            .collect();
        let sync = second_brain.sync_markdown_files(&borrowed, now_epoch_days)?;
        Ok((distilled, sync))
    }

    /// Bridges a completed `IncidentInvestigationReport` into:
    /// 1. An Obsidian Second-Brain postmortem & runbook learning note (with SRE flashcards!), and
    /// 2. Concrete `CommitmentRecord` obligations in `lifeos.ledger` linked to `reliability_objective_id`.
    pub fn handoff_incident_to_lifeos_and_pkm(
        &self,
        investigation: &IncidentInvestigationReport,
        self_owned_services: &[&str],
        reliability_objective_id: Option<&str>,
        lifeos: &mut ExecutiveLifeOsEngine,
        now_epoch_secs: i64,
    ) -> IncidentKnowledgeHandoff {
        let pm = &investigation.postmortem;
        let slug = slugify_identifier(&pm.incident_id, 28);
        let vault_path = format!("incidents/{slug}-postmortem.md");

        let mut created_commitment_ids = Vec::new();
        for act in &pm.action_items {
            let cid = self.route_action_to_commitment(
                act,
                self_owned_services,
                reliability_objective_id,
                lifeos,
                now_epoch_secs,
            );
            created_commitment_ids.push(cid);
        }

        // Build Obsidian postmortem note with service [[Wikilinks]] and SRE institutional memory cards
        let mut md = String::with_capacity(pm.markdown.len() + 1024);
        let _ = writeln!(md, "---");
        let _ = writeln!(
            md,
            "title: \"Postmortem {}: {}\"",
            pm.incident_id,
            sanitize_yaml_str(&pm.title)
        );
        let _ = writeln!(md, "type: incident-postmortem");
        let _ = writeln!(md, "severity: \"{}\"", pm.severity_label);
        let _ = writeln!(md, "tags: [devops/incident, sre/postmortem]");
        let _ = writeln!(md, "---");

        let mut sre_cards = 0usize;
        if let Some(ref hyp) = pm.primary_hypothesis {
            let _ = writeln!(
                md,
                "Suspect Service: [[{}]] | Runbook: [[{}]]",
                hyp.suspect_service, hyp.recommended_runbook_tag
            );
            let _ = writeln!(md);
        }

        md.push_str(&pm.markdown);
        let _ = writeln!(md);

        if let Some(ref hyp) = pm.primary_hypothesis {
            let _ = writeln!(md, "## Institutional Memory Flashcards");
            let anchor1 = deterministic_digest_hex(&format!("{}:rc", pm.incident_id), 8);
            let _ = writeln!(
                md,
                "- What root-cause archetype triggered incident `{}` on [[{}]]? :: {:?} (runbook `{}`) <!-- sr:inc-{anchor1} -->",
                pm.incident_id, hyp.suspect_service, hyp.archetype, hyp.recommended_runbook_tag
            );
            sre_cards += 1;

            if let Some(deepest_why) = pm.five_whys.last() {
                let anchor2 = deterministic_digest_hex(&format!("{}:why5", pm.incident_id), 8);
                let _ = writeln!(
                    md,
                    "- What systemic guardrail gap was uncovered by 5-Whys in `{}`? :: {} <!-- sr:inc-{anchor2} -->",
                    pm.incident_id, deepest_why.answer
                );
                sre_cards += 1;
            }
        }

        IncidentKnowledgeHandoff {
            postmortem_vault_path: vault_path,
            postmortem_note_markdown: md,
            created_commitment_ids,
            embedded_sre_flashcards: sre_cards,
        }
    }

    fn route_action_to_commitment(
        &self,
        action: &PostmortemActionItem,
        self_owned_services: &[&str],
        reliability_objective_id: Option<&str>,
        lifeos: &mut ExecutiveLifeOsEngine,
        now_epoch_secs: i64,
    ) -> CommitmentId {
        let is_self_owned = self_owned_services
            .iter()
            .any(|s| s.eq_ignore_ascii_case(&action.owner_service));

        let direction = if is_self_owned {
            CommitmentDirection::OwedByMe
        } else {
            CommitmentDirection::WaitingOn
        };

        let horizon_days = if action.priority == "P1" {
            self.config.p1_action_due_days.max(1)
        } else {
            self.config.p2_action_due_days.max(2)
        };
        let due_secs = now_epoch_secs + horizon_days * 86_400;

        let priority_weight = match (action.priority.as_str(), action.category) {
            ("P1", ActionCategory::Prevent | ActionCategory::Detect) => 1.5,
            ("P1", _) => 1.35,
            _ => 1.1,
        };

        let cid = format!(
            "cmt-inc-{}",
            deterministic_digest_hex(&format!("{}:{}", action.id, action.owner_service), 10)
        );

        let rec = CommitmentRecord {
            commitment_id: cid.clone(),
            direction,
            counterparty_id: action.owner_service.clone(),
            description: format!("[{} {:?}] {}", action.id, action.category, action.description),
            source_channel: "incident_postmortem".to_string(),
            source_message_id: action.id.clone(),
            created_epoch_secs: now_epoch_secs,
            due_epoch_secs: Some(due_secs),
            fulfilled_epoch_secs: None,
            status: CommitmentStatus::Open,
            priority_weight,
            linked_objective_id: reliability_objective_id.map(ToOwned::to_owned),
            nudge_count: 0,
            last_nudge_epoch_secs: None,
        };

        lifeos.ledger.insert_manual(rec)
    }
}

fn slugify_identifier(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if out.len() >= max_chars {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_end_matches('-');
    if trimmed.is_empty() {
        "note".to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_yaml_str(raw: &str) -> String {
    raw.replace('"', "'").replace('\n', " ")
}

fn capitalize_subject(raw: &str) -> String {
    let mut chars = raw.trim().chars();
    match chars.next() {
        None => String::new(),
        Some(f) => f.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use crate::knowledge_ops::{
        incident::{
            IncidentAutopilotConfig, IncidentAutopilotEngine, IncidentInvestigationInput,
            hypothesis_correlator::ServiceDependencyGraph,
            postmortem::LifecycleTimestamps,
            timeseries_detector::{MetricPoint, MetricSeries},
        },
        lifeos::ExecutiveLifeOsConfig,
        pkm::SecondBrainConfig,
        research::{
            DeepResearchEngine, InMemoryCorpusProvider, ResearchSessionConfig,
            credibility::SourceDocument,
        },
    };

    #[test]
    fn bridges_research_to_pkm_flashcards_and_incidents_to_lifeos_commitments() {
        // 1. Research -> PKM + FSRS flashcards
        let provider = InMemoryCorpusProvider::new(vec![
            SourceDocument::new(
                "https://duckdb.org/docs/execution",
                "DuckDB Vectorized Execution Manual",
                "DuckDB processes 2048 tuples per vector batch achieving 94.5% L1 cache hit rate. Out-of-core hash aggregation spills partitions cleanly to NVMe storage.",
            )
            .with_metadata(Some("Raasveldt et al.".into()), Some(20_700), Some("docs".into())),
            SourceDocument::new(
                "https://vldb.org/pvldb/duckdb-study",
                "VLDB Analytical Engine Benchmark",
                "Empirical profiling confirms DuckDB vector batch execution sustains 94.2% L1 cache hit rate across TPC-H queries. Columnar compression reduces memory bandwidth pressure.",
            )
            .with_metadata(Some("Neumann et al.".into()), Some(20_720), Some("paper".into())),
            SourceDocument::new(
                "https://ietf.org/rfc/olap-failure-modes",
                "Columnar Engine Skew Risks",
                "Skewed high-cardinality group keys can increase hash table resize latency during parallel aggregation.",
            )
            .with_metadata(None, Some(20_650), Some("rfc".into())),
        ]);
        let mut rcfg = ResearchSessionConfig::standard();
        rcfg.budget.max_iterations = 2;
        rcfg.budget.max_total_queries = 4;
        let research_out = DeepResearchEngine::new(rcfg)
            .run_session("Evaluate DuckDB vector batch cache hit rate", &provider)
            .unwrap();

        let mut brain = SecondBrainEngine::new(SecondBrainConfig::default(), None).unwrap();
        let bridge = KnowledgeOpsBridge::default();
        let (note, sync) = bridge
            .ingest_research_into_second_brain(
                &research_out.report,
                &["databases/olap"],
                &mut brain,
                20_500.0,
            )
            .unwrap();
        assert_eq!(sync.indexed_notes, 1);
        assert!(note.embedded_flashcard_count >= 1);
        assert!(sync.active_flashcards >= 1);

        // 2. Incident -> LifeOS Commitments + Postmortem Note
        let pts: Vec<MetricPoint> = (0..12)
            .map(|i| MetricPoint {
                timestamp_epoch_secs: 1_000 + i * 60,
                value: if i >= 8 { 95.0 } else { 10.0 },
            })
            .collect();
        let mut icfg = IncidentAutopilotConfig::default();
        icfg.timeseries.seasonal_period_secs = 0;
        let inc_report = IncidentAutopilotEngine::new(icfg)
            .investigate_incident(&IncidentInvestigationInput {
                incident_id: "INC-777".into(),
                title: "DB Lock Spike".into(),
                severity_label: "SEV-2".into(),
                default_log_service: "postgresql".into(),
                raw_log_lines: Vec::new(),
                metric_streams: vec![MetricSeries::new("db_lock_ms", "postgresql", pts)],
                deployments: Vec::new(),
                topology: ServiceDependencyGraph::new(),
                lifecycle: LifecycleTimestamps::default(),
                custom_runbook_params: BTreeMap::new(),
            })
            .unwrap();

        let mut lifeos =
            ExecutiveLifeOsEngine::new(ExecutiveLifeOsConfig::default(), None).unwrap();
        let handoff = bridge.handoff_incident_to_lifeos_and_pkm(
            &inc_report,
            &["postgresql"],
            Some("obj-sre"),
            &mut lifeos,
            2_000,
        );
        assert_eq!(handoff.created_commitment_ids.len(), 3);
        assert!(handoff.embedded_sre_flashcards >= 2);
        assert_eq!(
            lifeos
                .ledger
                .active_by_direction(CommitmentDirection::OwedByMe, Some("postgresql"))
                .len(),
            3
        );
    }
}
