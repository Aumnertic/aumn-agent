//! Graph-Augmented Hybrid Retrieval Bridge:
//! 1. Multilingual Entity & Bi-Temporal Fact Triple Extractor (`DeterministicGraphExtractor`)
//!    handling English and CJK relational/preference patterns + negation polarity detection,
//! 2. Bi-directional Synchronizer indexing `RecallMemoryLog`, `BiTemporalKnowledgeGraph` assertions,
//!    and `CommunitySummary` digests into `HybridMemoryRetriever`,
//! 3. Three-channel Graph-Augmented Hybrid Query Engine (`BM25F + INT8 HNSW + Graphiti PPR -> RRF -> MMR`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::filter_ast::{FilterExpr, FilterValue};
use super::graph_analytics::{
    PersonalizedPageRankConfig, PprRetrievalResult, personalized_pagerank_retrieve,
};
use super::graph_types::{
    CommunitySummary, EntityId, EntityKind, EpisodeSourceKind, FactObject,
    FactPolarity, GraphEntity, NewFactAssertion, PredicateCardinality, PropertyMap,
};
use super::hybrid_retriever::{
    HybridMemoryDocument, HybridMemoryRetriever, HybridSearchHit, HybridSearchRequest,
};
use super::recall_log::{RecallEntry, RecallMemoryLog};
use super::temporal_graph::BiTemporalKnowledgeGraph;
use super::types::CognitiveMemoryError;

/// Candidate entity mention extracted from unstructured episodic text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedEntityCandidate {
    pub canonical_name: String,
    pub kind: EntityKind,
}

/// Candidate relational triple extracted from unstructured episodic text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtractedRelationCandidate {
    pub subject_name: String,
    pub subject_kind: EntityKind,
    pub predicate: String,
    pub object_name: String,
    pub object_kind: EntityKind,
    pub polarity: FactPolarity,
    pub cardinality: PredicateCardinality,
    pub confidence: f64,
}

/// Summary of entities and bi-temporal facts extracted and ingested from a single Recall entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeIngestionSummary {
    pub upserted_entity_ids: Vec<EntityId>,
    pub asserted_fact_count: usize,
    pub superseded_fact_count: usize,
}

struct PatternRule {
    marker: &'static str,
    predicate: &'static str,
    subject_kind: EntityKind,
    object_kind: EntityKind,
    cardinality: PredicateCardinality,
    confidence: f64,
}

/// Deterministic pure-Rust multilingual (English + CJK) entity and relation extractor.
#[derive(Debug, Clone, Default)]
pub struct DeterministicGraphExtractor;

impl DeterministicGraphExtractor {
    pub fn new() -> Self {
        Self
    }

    /// Extracts structured entity mentions and relational triples from `text`.
    pub fn extract(
        &self,
        text: &str,
        known_graph: Option<&BiTemporalKnowledgeGraph>,
    ) -> (Vec<ExtractedEntityCandidate>, Vec<ExtractedRelationCandidate>) {
        let mut entities: BTreeMap<String, ExtractedEntityCandidate> = BTreeMap::new();
        let mut relations: Vec<ExtractedRelationCandidate> = Vec::new();

        // 1. Match already-known graph entity canonical names and aliases in text
        if let Some(g) = known_graph {
            let lower = text.to_lowercase();
            for ent in g.list_entities() {
                let mut matched = lower.contains(&ent.canonical_name.to_lowercase());
                if !matched {
                    matched = ent
                        .aliases
                        .iter()
                        .any(|a| !a.is_empty() && lower.contains(&a.to_lowercase()));
                }
                if matched {
                    entities.insert(
                        GraphEntity::normalize_mention(&ent.canonical_name),
                        ExtractedEntityCandidate {
                            canonical_name: ent.canonical_name.clone(),
                            kind: ent.kind.clone(),
                        },
                    );
                }
            }
        }

        // 2. Extract backticked code/component/tool identifiers (`...`)
        let mut rest = text;
        while let Some(open) = rest.find('`') {
            let after_open = &rest[open + 1..];
            if let Some(close) = after_open.find('`') {
                let ident = after_open[..close].trim();
                if (2..=48).contains(&ident.chars().count())
                    && !ident.contains('\n')
                {
                    let norm = GraphEntity::normalize_mention(ident);
                    entities
                        .entry(norm)
                        .or_insert_with(|| ExtractedEntityCandidate {
                            canonical_name: ident.to_owned(),
                            kind: EntityKind::SoftwareComponent,
                        });
                }
                rest = &after_open[close + 1..];
            } else {
                break;
            }
        }

        // 3. Sentence-by-sentence relational pattern matching (English + CJK) with polarity detection
        let rules = relation_rules();
        for raw_clause in split_clauses(text) {
            let clause = raw_clause.trim();
            if clause.is_empty() {
                continue;
            }

            for rule in &rules {
                if let Some((subj_raw, obj_raw, negated)) =
                    match_binary_clause(clause, rule.marker)
                {
                    let subj_clean = clean_entity_phrase(&subj_raw);
                    let obj_clean = clean_entity_phrase(&obj_raw);
                    if subj_clean.is_empty() || obj_clean.is_empty() || subj_clean == obj_clean {
                        continue;
                    }

                    let subj_kind = infer_entity_kind(&subj_clean, &rule.subject_kind);
                    let obj_kind = infer_entity_kind(&obj_clean, &rule.object_kind);

                    entities
                        .entry(GraphEntity::normalize_mention(&subj_clean))
                        .or_insert_with(|| ExtractedEntityCandidate {
                            canonical_name: subj_clean.clone(),
                            kind: subj_kind.clone(),
                        });
                    entities
                        .entry(GraphEntity::normalize_mention(&obj_clean))
                        .or_insert_with(|| ExtractedEntityCandidate {
                            canonical_name: obj_clean.clone(),
                            kind: obj_kind.clone(),
                        });

                    relations.push(ExtractedRelationCandidate {
                        subject_name: subj_clean,
                        subject_kind: subj_kind,
                        predicate: rule.predicate.to_owned(),
                        object_name: obj_clean,
                        object_kind: obj_kind,
                        polarity: if negated {
                            FactPolarity::Negated
                        } else {
                            FactPolarity::Affirmative
                        },
                        cardinality: rule.cardinality,
                        confidence: rule.confidence,
                    });
                    break;
                }
            }
        }

        (entities.into_values().collect(), relations)
    }

    /// Extracts entities and relations from an episodic `RecallEntry` and commits them as a
    /// bi-temporal `GraphEpisode` + `FactAssertion`s inside `graph`.
    pub fn ingest_recall_entry_into_graph(
        &self,
        entry: &RecallEntry,
        graph: &mut BiTemporalKnowledgeGraph,
    ) -> Result<EpisodeIngestionSummary, CognitiveMemoryError> {
        let (ent_candidates, rel_candidates) = self.extract(&entry.content, Some(graph));
        let ep = graph.record_episode(
            Some(entry.session_id.clone()),
            Some(entry.id.clone()),
            EpisodeSourceKind::ConversationTurn,
            entry.content.clone(),
            entry.timestamp_ms,
            Some(entry.timestamp_ms),
        );

        let mut upserted_ids = Vec::new();
        for cand in ent_candidates {
            let ent = graph.upsert_entity(
                &cand.canonical_name,
                cand.kind,
                &[],
                "",
                PropertyMap::new(),
                Some(entry.timestamp_ms),
            )?;
            if !upserted_ids.contains(&ent.id) {
                upserted_ids.push(ent.id);
            }
        }

        let mut asserted_fact_count = 0usize;
        let mut superseded_fact_count = 0usize;
        for rel in rel_candidates {
            let subj = graph.upsert_entity(
                &rel.subject_name,
                rel.subject_kind,
                &[],
                "",
                PropertyMap::new(),
                Some(entry.timestamp_ms),
            )?;
            let obj = graph.upsert_entity(
                &rel.object_name,
                rel.object_kind,
                &[],
                "",
                PropertyMap::new(),
                Some(entry.timestamp_ms),
            )?;
            if !upserted_ids.contains(&subj.id) {
                upserted_ids.push(subj.id.clone());
            }
            if !upserted_ids.contains(&obj.id) {
                upserted_ids.push(obj.id.clone());
            }

            let mut new_fact =
                NewFactAssertion::relation(subj.id, rel.predicate, obj.id, entry.timestamp_ms)
                    .with_polarity(rel.polarity)
                    .with_confidence(rel.confidence)
                    .with_recorded_at(entry.timestamp_ms)
                    .with_episode(ep.id.clone());
            new_fact.cardinality = rel.cardinality;

            let outcome = graph.assert_fact(new_fact)?;
            asserted_fact_count += 1;
            superseded_fact_count += outcome.superseded_fact_ids.len();
        }

        Ok(EpisodeIngestionSummary {
            upserted_entity_ids: upserted_ids,
            asserted_fact_count,
            superseded_fact_count,
        })
    }
}

/// Synchronizes Recall episodes, active Knowledge Graph assertions, and Louvain community cards
/// into `HybridMemoryRetriever` so every memory tier is jointly searchable via BM25F + HNSW + Filter AST.
pub struct GraphHybridSynchronizer;

impl GraphHybridSynchronizer {
    /// Indexes all Recall entries from `recall_log` into `retriever`, tagging each document with
    /// any Knowledge Graph `EntityId`s resolved inside its content.
    pub fn sync_recall_entries(
        recall_log: &RecallMemoryLog,
        graph: Option<&BiTemporalKnowledgeGraph>,
        retriever: &mut HybridMemoryRetriever,
    ) -> Result<usize, CognitiveMemoryError> {
        let entries = recall_log.search_by_date(super::types::TimeWindow::unbounded(), None, usize::MAX / 2);
        let mut count = 0usize;
        for entry in entries {
            let doc_id = format!("recall:{}", entry.id);
            let title = format!("{} turn #{}", entry.role.as_str(), entry.sequence);
            let mut matched_entity_ids = Vec::new();
            let mut matched_entity_names = Vec::new();

            if let Some(g) = graph {
                let lower = entry.content.to_lowercase();
                for ent in g.list_entities() {
                    if lower.contains(&ent.canonical_name.to_lowercase())
                        || ent
                            .aliases
                            .iter()
                            .any(|a| !a.is_empty() && lower.contains(&a.to_lowercase()))
                    {
                        matched_entity_ids.push(ent.id.0.clone());
                        matched_entity_names.push(ent.canonical_name.clone());
                    }
                }
            }

            let mut doc = HybridMemoryDocument::new(
                doc_id,
                "recall_entry",
                title,
                entry.content.clone(),
                entry.timestamp_ms,
            )
            .with_tags(entry.tags.clone())
            .with_entities(matched_entity_ids, &matched_entity_names.join(" "))
            .with_importance(entry.importance);

            doc.metadata = doc
                .metadata
                .with_session(entry.session_id.clone())
                .with_attr("role", FilterValue::Text(entry.role.as_str().to_owned()))
                .with_attr(
                    "residency",
                    FilterValue::Text(entry.residency.as_str().to_owned()),
                )
                .with_attr("sequence", FilterValue::Int(entry.sequence as i64));

            retriever.upsert_document(doc, None)?;
            count += 1;
        }
        Ok(count)
    }

    /// Indexes all transaction-active `FactAssertion`s and `CommunitySummary` digests from `graph`
    /// into `retriever`.
    pub fn sync_knowledge_graph(
        graph: &BiTemporalKnowledgeGraph,
        communities: &[CommunitySummary],
        retriever: &mut HybridMemoryRetriever,
    ) -> Result<usize, CognitiveMemoryError> {
        let mut count = 0usize;
        for fact in graph.list_facts() {
            if !fact.temporal.is_transaction_active() {
                continue;
            }
            let subj_name = graph
                .get_entity(&fact.subject_id)
                .map(|e| e.canonical_name.clone())
                .unwrap_or_else(|| fact.subject_id.0.clone());
            let (obj_name, mut ent_ids) = match &fact.object {
                FactObject::Entity(oid) => {
                    let oname = graph
                        .get_entity(oid)
                        .map(|e| e.canonical_name.clone())
                        .unwrap_or_else(|| oid.0.clone());
                    (oname, vec![fact.subject_id.0.clone(), oid.0.clone()])
                }
                FactObject::Literal(lit) => {
                    (lit.as_display_string(), vec![fact.subject_id.0.clone()])
                }
            };
            ent_ids.dedup();
            let pol_prefix = if fact.polarity == FactPolarity::Negated {
                "NOT "
            } else {
                ""
            };
            let title = format!("{subj_name} {pol_prefix}{} {obj_name}", fact.predicate);
            let body = format!(
                "Knowledge fact: {subj_name} {pol_prefix}{} {obj_name} (confidence {:.2}, valid_from {}).",
                fact.predicate,
                fact.confidence,
                fact.temporal.valid_from_ms
            );
            let ent_names = format!("{subj_name} {obj_name}");
            let mut doc = HybridMemoryDocument::new(
                format!("fact:{}", fact.id),
                "kg_fact",
                title,
                body,
                fact.temporal.valid_from_ms,
            )
            .with_tags(vec![fact.predicate.clone(), "knowledge_graph".to_owned()])
            .with_entities(ent_ids, &ent_names)
            .with_importance(fact.confidence);

            doc.metadata.valid_until_ms = fact.temporal.valid_until_ms;
            doc.metadata = doc
                .metadata
                .with_attr("predicate", FilterValue::Text(fact.predicate.clone()))
                .with_attr("confidence", FilterValue::Float(fact.confidence));

            retriever.upsert_document(doc, None)?;
            count += 1;
        }

        for comm in communities {
            let ent_ids: Vec<String> = comm.member_entities.iter().map(|e| e.0.clone()).collect();
            let hub_names: Vec<String> = comm
                .hub_entities
                .iter()
                .filter_map(|id| graph.get_entity(id).map(|e| e.canonical_name.clone()))
                .collect();
            let doc = HybridMemoryDocument::new(
                format!("community:{}", comm.id),
                "kg_community",
                format!("Community {} ({})", comm.id, hub_names.join(", ")),
                comm.summary_markdown.clone(),
                comm.generated_at_ms,
            )
            .with_tags(comm.dominant_predicates.clone())
            .with_entities(ent_ids, &hub_names.join(" "))
            .with_importance(0.82);

            retriever.upsert_document(doc, None)?;
            count += 1;
        }
        Ok(count)
    }
}

/// Complete response from `execute_graph_augmented_hybrid_query`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphAugmentedHybridResponse {
    pub matched_seed_entities: Vec<EntityId>,
    pub expanded_query: String,
    pub ppr_result: Option<PprRetrievalResult>,
    pub hybrid_hits: Vec<HybridSearchHit>,
}

/// Runs a 3-way Graph-Augmented Hybrid Query:
/// 1) Resolves entity mentions in `query_text` against `graph`,
/// 2) Executes Personalized PageRank from matched seeds to discover multi-hop related entities & facts,
/// 3) Projects PPR entity mass onto all `HybridMemoryRetriever` documents linked to those entities,
/// 4) Augments query terms with top multi-hop hub aliases, and runs `BM25F + HNSW INT8 + PPR -> RRF -> MMR`.
pub fn execute_graph_augmented_hybrid_query(
    query_text: &str,
    filter: FilterExpr,
    graph: &BiTemporalKnowledgeGraph,
    retriever: &HybridMemoryRetriever,
    ppr_config: &PersonalizedPageRankConfig,
    mmr_lambda: f64,
    top_k: usize,
) -> Result<GraphAugmentedHybridResponse, CognitiveMemoryError> {
    let lower_q = query_text.to_lowercase();
    let mut seed_weights: BTreeMap<EntityId, f64> = BTreeMap::new();

    for ent in graph.list_entities() {
        let mut matched = !ent.canonical_name.is_empty()
            && lower_q.contains(&ent.canonical_name.to_lowercase());
        if !matched {
            matched = ent
                .aliases
                .iter()
                .any(|a| !a.is_empty() && lower_q.contains(&a.to_lowercase()));
        }
        if matched {
            seed_weights.insert(ent.id.clone(), (0.5 + ent.salience).max(0.5));
        }
    }

    let matched_seed_entities: Vec<EntityId> = seed_weights.keys().cloned().collect();
    let mut expanded_query = query_text.to_owned();
    let mut doc_graph_scores: Vec<(String, f64)> = Vec::new();
    let mut ppr_out: Option<PprRetrievalResult> = None;

    if !seed_weights.is_empty() {
        let ppr = personalized_pagerank_retrieve(graph, &seed_weights, ppr_config, 16, 24);

        // Append top non-seed multi-hop entity names for pseudo-relevance query expansion
        let mut added_terms = 0usize;
        for ranked_ent in &ppr.ranked_entities {
            if !ranked_ent.is_seed && ranked_ent.ppr_score >= 0.04 && added_terms < 3 {
                expanded_query.push(' ');
                expanded_query.push_str(&ranked_ent.entity.canonical_name);
                added_terms += 1;
            }
        }

        // Project entity PPR scores onto documents referencing those entities
        let ent_score_map: BTreeMap<&str, f64> = ppr
            .ranked_entities
            .iter()
            .map(|r| (r.entity.id.as_str(), r.ppr_score))
            .collect();

        let mut acc_by_doc: BTreeMap<String, f64> = BTreeMap::new();
        for fact_hit in &ppr.ranked_facts {
            let fdoc = format!("fact:{}", fact_hit.fact.id);
            *acc_by_doc.entry(fdoc).or_insert(0.0) += fact_hit.combined_score * 1.25;
        }
        for (ent_id_str, &escore) in &ent_score_map {
            // Check documents via metadata entity links
            let probe_req = HybridSearchRequest::new("", retriever.document_count().max(1))
                .with_filter(FilterExpr::HasEntity {
                    entity_id: (*ent_id_str).to_owned(),
                });
            if let Ok(linked_hits) = retriever.retrieve(&probe_req) {
                for h in linked_hits {
                    *acc_by_doc
                        .entry(h.document.metadata.doc_id)
                        .or_insert(0.0) += escore;
                }
            }
        }
        doc_graph_scores = acc_by_doc.into_iter().collect();
        ppr_out = Some(ppr);
    }

    let request = HybridSearchRequest::new(expanded_query.clone(), top_k)
        .with_filter(filter)
        .with_mmr_lambda(mmr_lambda)
        .with_graph_scores(doc_graph_scores);

    let hybrid_hits = retriever.retrieve(&request)?;
    Ok(GraphAugmentedHybridResponse {
        matched_seed_entities,
        expanded_query,
        ppr_result: ppr_out,
        hybrid_hits,
    })
}

fn split_clauses(text: &str) -> Vec<&str> {
    text.split(['\n', '.', '!', '?', ';', '。', '！', '？', '；'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}

fn relation_rules() -> Vec<PatternRule> {
    vec![
        PatternRule {
            marker: " no longer lives in ",
            predicate: "lives_in",
            subject_kind: EntityKind::Person,
            object_kind: EntityKind::Location,
            cardinality: PredicateCardinality::FunctionalSingle,
            confidence: 0.90,
        },
        PatternRule {
            marker: " lives in ",
            predicate: "lives_in",
            subject_kind: EntityKind::Person,
            object_kind: EntityKind::Location,
            cardinality: PredicateCardinality::FunctionalSingle,
            confidence: 0.88,
        },
        PatternRule {
            marker: " relocated to ",
            predicate: "lives_in",
            subject_kind: EntityKind::Person,
            object_kind: EntityKind::Location,
            cardinality: PredicateCardinality::FunctionalSingle,
            confidence: 0.90,
        },
        PatternRule {
            marker: " works at ",
            predicate: "works_at",
            subject_kind: EntityKind::Person,
            object_kind: EntityKind::Organization,
            cardinality: PredicateCardinality::FunctionalSingle,
            confidence: 0.87,
        },
        PatternRule {
            marker: " prefers ",
            predicate: "prefers",
            subject_kind: EntityKind::Person,
            object_kind: EntityKind::Preference,
            cardinality: PredicateCardinality::MultiValued,
            confidence: 0.86,
        },
        PatternRule {
            marker: " depends on ",
            predicate: "depends_on",
            subject_kind: EntityKind::SoftwareComponent,
            object_kind: EntityKind::SoftwareComponent,
            cardinality: PredicateCardinality::MultiValued,
            confidence: 0.85,
        },
        PatternRule {
            marker: " uses ",
            predicate: "uses",
            subject_kind: EntityKind::Project,
            object_kind: EntityKind::Tool,
            cardinality: PredicateCardinality::MultiValued,
            confidence: 0.82,
        },
        PatternRule {
            marker: "偏好",
            predicate: "prefers",
            subject_kind: EntityKind::Person,
            object_kind: EntityKind::Preference,
            cardinality: PredicateCardinality::MultiValued,
            confidence: 0.86,
        },
        PatternRule {
            marker: "居住在",
            predicate: "lives_in",
            subject_kind: EntityKind::Person,
            object_kind: EntityKind::Location,
            cardinality: PredicateCardinality::FunctionalSingle,
            confidence: 0.88,
        },
        PatternRule {
            marker: "依赖于",
            predicate: "depends_on",
            subject_kind: EntityKind::SoftwareComponent,
            object_kind: EntityKind::SoftwareComponent,
            cardinality: PredicateCardinality::MultiValued,
            confidence: 0.85,
        },
        PatternRule {
            marker: "使用",
            predicate: "uses",
            subject_kind: EntityKind::Project,
            object_kind: EntityKind::Tool,
            cardinality: PredicateCardinality::MultiValued,
            confidence: 0.82,
        },
    ]
}

fn match_binary_clause(clause: &str, marker: &str) -> Option<(String, String, bool)> {
    let lower = clause.to_lowercase();
    let lower_marker = marker.to_lowercase();
    let idx = lower.find(&lower_marker)?;
    let left = clause[..idx].trim();
    let right = clause[idx + marker.len()..].trim();
    if left.is_empty() || right.is_empty() {
        return None;
    }

    let mut negated = lower_marker.contains("no longer");
    let mut clean_left = left.to_owned();
    for neg_suffix in [" does not", " doesn't", " did not", "不再", "不"] {
        if clean_left.to_lowercase().ends_with(neg_suffix) {
            let keep = clean_left.len().saturating_sub(neg_suffix.len());
            clean_left.truncate(keep);
            negated = true;
            break;
        }
    }
    Some((clean_left, right.to_owned(), negated))
}

fn clean_entity_phrase(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | ',' | ':' | '(' | ')'));
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() > 5 {
        return String::new();
    }
    if trimmed.chars().count() > 42 {
        return String::new();
    }
    trimmed.to_owned()
}

fn infer_entity_kind(name: &str, default_kind: &EntityKind) -> EntityKind {
    if name.contains("::") || name.ends_with(".rs") || name.contains('_') {
        return EntityKind::SoftwareComponent;
    }
    default_kind.clone()
}
