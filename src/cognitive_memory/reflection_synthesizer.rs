//! Episodic-to-Semantic Reflection Synthesizer (Generative Agents / Letta Sleep-Time Compute):
//! Clusters related episodic `RecallEntry` turns by TF-IDF + entity co-occurrence, synthesizes
//! higher-order semantic insights, promotes reflections into `BiTemporalKnowledgeGraph`, and
//! generates targeted Core Memory block consolidation proposals.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::graph_types::{
    EntityId, EntityKind, EpisodeId, EpisodeSourceKind, FactAssertionId, NewFactAssertion,
    PropertyMap, PropertyValue,
};
use super::recall_log::{RecallEntry, RecallRole};
use super::temporal_graph::BiTemporalKnowledgeGraph;
use super::types::{
    CognitiveMemoryError, ContentDigest, RecallEntryId, TimeWindow, TokenEstimator,
    current_epoch_ms, tokenize_multilingual,
};

/// Domain taxonomy of a synthesized episodic-to-semantic reflection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReflectionCategory {
    ArchitecturalPrinciple,
    UserWorkflowHabit,
    TroubleshootingLesson,
    CommunicationPreference,
    DomainThemeSynthesis,
}

impl ReflectionCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ArchitecturalPrinciple => "architectural_principle",
            Self::UserWorkflowHabit => "user_workflow_habit",
            Self::TroubleshootingLesson => "troubleshooting_lesson",
            Self::CommunicationPreference => "communication_preference",
            Self::DomainThemeSynthesis => "domain_theme_synthesis",
        }
    }

    pub fn target_core_block_label(self) -> &'static str {
        match self {
            Self::ArchitecturalPrinciple | Self::TroubleshootingLesson | Self::DomainThemeSynthesis => {
                "project"
            }
            Self::UserWorkflowHabit | Self::CommunicationPreference => "human",
        }
    }
}

/// Higher-order semantic reflection distilled from a coherent cluster of episodic Recall turns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticReflection {
    pub reflection_id: String,
    pub category: ReflectionCategory,
    pub theme_keywords: Vec<String>,
    pub statement: String,
    pub confidence: f64,
    pub salience: f64,
    pub supporting_entry_ids: Vec<RecallEntryId>,
    pub linked_entity_ids: Vec<EntityId>,
    pub graph_episode_id: Option<EpisodeId>,
    pub graph_fact_id: Option<FactAssertionId>,
    pub time_window: TimeWindow,
    pub content_digest: ContentDigest,
    pub synthesized_at_ms: i64,
}

/// Proposed Core Memory block addition distilled from high-confidence reflections.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoreInsightProposal {
    pub target_block_label: String,
    pub insight_line: String,
    pub source_reflection_id: String,
    pub confidence: f64,
}

/// Configuration controlling episodic topic clustering and reflection synthesis thresholds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReflectionSynthesizerConfig {
    /// Minimum number of supporting episodic entries required to form a semantic reflection.
    pub min_cluster_size: usize,
    /// Minimum TF-IDF + entity Jaccard affinity `[0.0, 1.0]` to join an episodic cluster.
    pub cluster_similarity_threshold: f64,
    /// Maximum tokens allowed in a single synthesized reflection statement.
    pub max_statement_tokens: usize,
    /// Minimum reflection confidence required before proposing a Core Memory block update.
    pub core_proposal_min_confidence: f64,
    /// Maximum reflections emitted per sleep cycle.
    pub max_reflections_per_cycle: usize,
}

impl Default for ReflectionSynthesizerConfig {
    fn default() -> Self {
        Self {
            min_cluster_size: 2,
            cluster_similarity_threshold: 0.22,
            max_statement_tokens: 96,
            core_proposal_min_confidence: 0.72,
            max_reflections_per_cycle: 12,
        }
    }
}

#[derive(Debug, Clone)]
struct EpisodeFeatureVec {
    entry: RecallEntry,
    tfidf: BTreeMap<String, f64>,
    norm: f64,
    matched_entities: BTreeSet<EntityId>,
}

/// Stateful Episodic-to-Semantic Reflection Synthesizer tracking already-consolidated Recall entries
/// and persisted reflections.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReflectionSynthesizer {
    config: ReflectionSynthesizerConfig,
    consolidated_entries: BTreeSet<RecallEntryId>,
    reflections: BTreeMap<String, SemanticReflection>,
}

impl Default for ReflectionSynthesizer {
    fn default() -> Self {
        Self::new(ReflectionSynthesizerConfig::default())
    }
}

impl ReflectionSynthesizer {
    pub fn new(config: ReflectionSynthesizerConfig) -> Self {
        Self {
            config,
            consolidated_entries: BTreeSet::new(),
            reflections: BTreeMap::new(),
        }
    }

    pub fn config(&self) -> &ReflectionSynthesizerConfig {
        &self.config
    }

    pub fn reflection_count(&self) -> usize {
        self.reflections.len()
    }

    pub fn list_reflections(&self) -> Vec<&SemanticReflection> {
        let mut list: Vec<&SemanticReflection> = self.reflections.values().collect();
        list.sort_by(|a, b| {
            b.salience
                .total_cmp(&a.salience)
                .then_with(|| a.reflection_id.cmp(&b.reflection_id))
        });
        list
    }

    pub fn restore_reflection(&mut self, reflection: SemanticReflection) {
        for eid in &reflection.supporting_entry_ids {
            self.consolidated_entries.insert(eid.clone());
        }
        self.reflections
            .insert(reflection.reflection_id.clone(), reflection);
    }

    /// Clusters unconsolidated `entries`, synthesizes higher-order `SemanticReflection` insights,
    /// materializes them into `graph`, and emits `CoreInsightProposal` recommendations.
    pub fn synthesize_from_episodes(
        &mut self,
        entries: &[&RecallEntry],
        graph: &mut BiTemporalKnowledgeGraph,
        now_ms: Option<i64>,
    ) -> Result<(Vec<SemanticReflection>, Vec<CoreInsightProposal>), CognitiveMemoryError> {
        let ts_now = now_ms.unwrap_or_else(current_epoch_ms);
        let eligible: Vec<&RecallEntry> = entries
            .iter()
            .copied()
            .filter(|e| {
                !self.consolidated_entries.contains(&e.id)
                    && !matches!(e.role, RecallRole::Heartbeat)
                    && !e.content.trim().is_empty()
            })
            .collect();

        if eligible.len() < self.config.min_cluster_size {
            return Ok((Vec::new(), Vec::new()));
        }

        let feature_vecs = build_episode_features(&eligible, graph);
        let clusters = self.greedy_agglomerative_clusters(&feature_vecs);

        let mut new_reflections = Vec::new();
        let mut proposals = Vec::new();

        for cluster_indices in clusters
            .into_iter()
            .take(self.config.max_reflections_per_cycle)
        {
            if cluster_indices.len() < self.config.min_cluster_size {
                continue;
            }
            let members: Vec<&EpisodeFeatureVec> =
                cluster_indices.iter().map(|&i| &feature_vecs[i]).collect();

            let reflection = self.build_reflection_for_cluster(&members, graph, ts_now)?;
            for eid in &reflection.supporting_entry_ids {
                self.consolidated_entries.insert(eid.clone());
            }

            if reflection.confidence >= self.config.core_proposal_min_confidence {
                proposals.push(CoreInsightProposal {
                    target_block_label: reflection.category.target_core_block_label().to_owned(),
                    insight_line: format!(
                        "[Reflection:{}] {}",
                        reflection.category.as_str(),
                        reflection.statement
                    ),
                    source_reflection_id: reflection.reflection_id.clone(),
                    confidence: reflection.confidence,
                });
            }

            self.reflections
                .insert(reflection.reflection_id.clone(), reflection.clone());
            new_reflections.push(reflection);
        }

        Ok((new_reflections, proposals))
    }

    fn greedy_agglomerative_clusters(&self, items: &[EpisodeFeatureVec]) -> Vec<Vec<usize>> {
        let n = items.len();
        let mut assigned = vec![false; n];
        let mut clusters: Vec<Vec<usize>> = Vec::new();

        // Seed clusters by highest-importance unconsolidated episodes first
        let mut seed_order: Vec<usize> = (0..n).collect();
        seed_order.sort_by(|&a, &b| {
            items[b]
                .entry
                .importance
                .total_cmp(&items[a].entry.importance)
                .then_with(|| items[a].entry.sequence.cmp(&items[b].entry.sequence))
        });

        for seed_idx in seed_order {
            if assigned[seed_idx] {
                continue;
            }
            let mut group = vec![seed_idx];
            assigned[seed_idx] = true;

            for cand_idx in 0..n {
                if assigned[cand_idx] {
                    continue;
                }
                // Average affinity against current cluster members
                let mean_sim: f64 = group
                    .iter()
                    .map(|&m_idx| episode_affinity(&items[m_idx], &items[cand_idx]))
                    .sum::<f64>()
                    / (group.len() as f64);

                if mean_sim >= self.config.cluster_similarity_threshold {
                    assigned[cand_idx] = true;
                    group.push(cand_idx);
                }
            }

            if group.len() >= self.config.min_cluster_size {
                group.sort_by_key(|&idx| items[idx].entry.sequence);
                clusters.push(group);
            } else {
                // Release singleton so later consolidation passes with future turns can still cluster it
                assigned[seed_idx] = false;
            }
        }
        clusters
    }

    fn build_reflection_for_cluster(
        &self,
        members: &[&EpisodeFeatureVec],
        graph: &mut BiTemporalKnowledgeGraph,
        ts_now: i64,
    ) -> Result<SemanticReflection, CognitiveMemoryError> {
        let mut aggregate_tfidf: BTreeMap<String, f64> = BTreeMap::new();
        let mut union_entities: BTreeSet<EntityId> = BTreeSet::new();
        let mut combined_corpus = String::new();
        let mut min_ts = i64::MAX;
        let mut max_ts = i64::MIN;
        let mut sum_imp = 0.0_f64;

        for m in members {
            for (term, &w) in &m.tfidf {
                if term.chars().count() >= 2 && !is_reflection_stopword(term) {
                    *aggregate_tfidf.entry(term.clone()).or_insert(0.0) += w;
                }
            }
            union_entities.extend(m.matched_entities.iter().cloned());
            combined_corpus.push_str(&m.entry.content);
            combined_corpus.push('\n');
            min_ts = min_ts.min(m.entry.timestamp_ms);
            max_ts = max_ts.max(m.entry.timestamp_ms);
            sum_imp += m.entry.importance;
        }

        let mut kw_vec: Vec<(String, f64)> = aggregate_tfidf.into_iter().collect();
        kw_vec.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let theme_keywords: Vec<String> = kw_vec.into_iter().take(6).map(|(k, _)| k).collect();

        let category = classify_reflection_category(&combined_corpus);

        // Select the single most central representative sentence across the cluster
        let best_member = members
            .iter()
            .max_by(|a, b| {
                let ca = keyword_coverage(&a.tfidf, &theme_keywords) + 0.35 * a.entry.importance;
                let cb = keyword_coverage(&b.tfidf, &theme_keywords) + 0.35 * b.entry.importance;
                ca.total_cmp(&cb)
            })
            .copied()
            .unwrap_or(members[0]);

        let entity_names: Vec<String> = union_entities
            .iter()
            .filter_map(|id| graph.get_entity(id).map(|e| e.canonical_name.clone()))
            .take(4)
            .collect();

        let core_excerpt = TokenEstimator::truncate_chars_safe(
            best_member.entry.content.trim(),
            160,
            "...",
        )
        .replace('\n', " ");

        let raw_statement = if !entity_names.is_empty() {
            format!(
                "Across {} episodes involving [{}] (themes: {}): {}",
                members.len(),
                entity_names.join(", "),
                theme_keywords.join(", "),
                core_excerpt
            )
        } else {
            format!(
                "Recurring {} across {} episodes (themes: {}): {}",
                category.as_str(),
                members.len(),
                theme_keywords.join(", "),
                core_excerpt
            )
        };
        let statement = TokenEstimator::truncate_to_token_budget(
            &raw_statement,
            self.config.max_statement_tokens,
        );

        let mean_imp = sum_imp / (members.len() as f64);
        let support_bonus = ((members.len() as f64 - 1.0) * 0.12).min(0.32);
        let confidence = (0.58 + 0.25 * mean_imp + support_bonus).clamp(0.0, 0.98);
        let salience = (0.62 * confidence + 0.38 * mean_imp).clamp(0.0, 1.0);

        let reflection_id = format!("refl_{}", Uuid::now_v7().simple());
        let supporting_entry_ids: Vec<RecallEntryId> =
            members.iter().map(|m| m.entry.id.clone()).collect();
        let linked_entity_ids: Vec<EntityId> = union_entities.into_iter().collect();

        // Materialize into BiTemporalKnowledgeGraph as a SleepReflection episode + semantic concept node
        let ep = graph.record_episode(
            best_member.entry.session_id.clone().into(),
            Some(best_member.entry.id.clone()),
            EpisodeSourceKind::SleepReflection,
            statement.clone(),
            max_ts,
            Some(ts_now),
        );

        let theme_title = if theme_keywords.is_empty() {
            format!("Reflection {}", &reflection_id[..12])
        } else {
            format!("Theme: {}", theme_keywords.iter().take(3).cloned().collect::<Vec<_>>().join("/"))
        };
        let concept_entity = graph.upsert_entity(
            &theme_title,
            EntityKind::Concept,
            &[],
            &statement,
            PropertyMap::new(),
            Some(ts_now),
        )?;

        let fact_out = if let Some(first_ent) = linked_entity_ids.first() {
            graph.assert_fact(
                NewFactAssertion::relation(
                    first_ent.clone(),
                    "exhibits_reflection_theme",
                    concept_entity.id.clone(),
                    min_ts,
                )
                .with_confidence(confidence)
                .with_recorded_at(ts_now)
                .with_episode(ep.id.clone()),
            )?
        } else {
            graph.assert_fact(
                NewFactAssertion::functional_literal(
                    concept_entity.id.clone(),
                    "synthesized_insight",
                    PropertyValue::Text(statement.clone()),
                    min_ts,
                )
                .with_confidence(confidence)
                .with_recorded_at(ts_now)
                .with_episode(ep.id.clone()),
            )?
        };

        let digest = ContentDigest::compute_str(&statement);
        Ok(SemanticReflection {
            reflection_id,
            category,
            theme_keywords,
            statement,
            confidence,
            salience,
            supporting_entry_ids,
            linked_entity_ids,
            graph_episode_id: Some(ep.id),
            graph_fact_id: Some(fact_out.assertion.id),
            time_window: TimeWindow {
                start_ms: Some(min_ts),
                end_ms: Some(max_ts),
            },
            content_digest: digest,
            synthesized_at_ms: ts_now,
        })
    }
}

fn build_episode_features(
    entries: &[&RecallEntry],
    graph: &BiTemporalKnowledgeGraph,
) -> Vec<EpisodeFeatureVec> {
    let n = entries.len().max(1) as f64;
    let mut raw_tfs: Vec<BTreeMap<String, usize>> = Vec::with_capacity(entries.len());
    let mut df: BTreeMap<String, usize> = BTreeMap::new();

    for e in entries {
        let mut tf = BTreeMap::new();
        for tok in tokenize_multilingual(&e.content) {
            if tok.chars().count() >= 2 && !is_reflection_stopword(&tok) {
                *tf.entry(tok).or_insert(0) += 1;
            }
        }
        for t in &e.tags {
            let clean = t.trim().to_lowercase();
            if !clean.is_empty() {
                *tf.entry(clean).or_insert(0) += 2;
            }
        }
        for unique in tf.keys() {
            *df.entry(unique.clone()).or_insert(0) += 1;
        }
        raw_tfs.push(tf);
    }

    let known_entities = graph.list_entities();
    entries
        .iter()
        .zip(raw_tfs)
        .map(|(&entry, tf_map)| {
            let mut tfidf = BTreeMap::new();
            let mut sq = 0.0_f64;
            for (term, tf) in tf_map {
                let d = *df.get(&term).unwrap_or(&1) as f64;
                let idf = ((n + 1.0) / (d + 0.5)).ln() + 1.0;
                let w = (1.0 + (tf as f64).ln()) * idf;
                sq += w * w;
                tfidf.insert(term, w);
            }

            let lower = entry.content.to_lowercase();
            let mut matched_entities = BTreeSet::new();
            for ent in &known_entities {
                if lower.contains(&ent.canonical_name.to_lowercase())
                    || ent
                        .aliases
                        .iter()
                        .any(|a| !a.is_empty() && lower.contains(&a.to_lowercase()))
                {
                    matched_entities.insert(ent.id.clone());
                }
            }

            EpisodeFeatureVec {
                entry: entry.clone(),
                tfidf,
                norm: sq.sqrt().max(1e-9),
                matched_entities,
            }
        })
        .collect()
}

fn episode_affinity(a: &EpisodeFeatureVec, b: &EpisodeFeatureVec) -> f64 {
    let (smaller, larger) = if a.tfidf.len() <= b.tfidf.len() {
        (&a.tfidf, &b.tfidf)
    } else {
        (&b.tfidf, &a.tfidf)
    };
    let mut dot = 0.0_f64;
    for (term, &wa) in smaller {
        if let Some(&wb) = larger.get(term) {
            dot += wa * wb;
        }
    }
    let cosine = (dot / (a.norm * b.norm)).clamp(0.0, 1.0);

    let ent_jaccard = if a.matched_entities.is_empty() || b.matched_entities.is_empty() {
        0.0
    } else {
        let inter = a.matched_entities.intersection(&b.matched_entities).count();
        let union = a.matched_entities.union(&b.matched_entities).count();
        inter as f64 / (union.max(1) as f64)
    };

    if ent_jaccard > 0.0 {
        (0.65 * cosine + 0.35 * ent_jaccard).clamp(0.0, 1.0)
    } else {
        cosine
    }
}

fn keyword_coverage(tfidf: &BTreeMap<String, f64>, keywords: &[String]) -> f64 {
    keywords
        .iter()
        .filter_map(|kw| tfidf.get(kw))
        .sum::<f64>()
}

fn classify_reflection_category(corpus: &str) -> ReflectionCategory {
    let lower = corpus.to_lowercase();
    if ["bug", "error", "panic", "fix", "timeout", "deadlock", "修复", "报错"]
        .iter()
        .any(|k| lower.contains(k))
    {
        ReflectionCategory::TroubleshootingLesson
    } else if ["concise", "verbose", "tone", "style", "markdown", "简洁", "风格", "中文"]
        .iter()
        .any(|k| lower.contains(k))
    {
        ReflectionCategory::CommunicationPreference
    } else if ["prefer", "workflow", "habit", "editor", "always", "偏好", "习惯"]
        .iter()
        .any(|k| lower.contains(k))
    {
        ReflectionCategory::UserWorkflowHabit
    } else if ["architecture", "sqlite", "schema", "graph", "index", "design", "架构", "索引"]
        .iter()
        .any(|k| lower.contains(k))
    {
        ReflectionCategory::ArchitecturalPrinciple
    } else {
        ReflectionCategory::DomainThemeSynthesis
    }
}

fn is_reflection_stopword(w: &str) -> bool {
    matches!(
        w,
        "the"
            | "and"
            | "for"
            | "with"
            | "that"
            | "this"
            | "from"
            | "have"
            | "has"
            | "will"
            | "into"
            | "should"
            | "would"
            | "could"
            | "我们"
            | "一个"
            | "可以"
            | "需要"
    )
}
