//! Unified `HierarchicalCognitiveMemory` Runtime Facade & Letta/MemGPT/Graphiti Structured
//! JSON-Schema Agent Tool Dispatcher (`core_memory_append`, `core_memory_replace`,
//! `core_memory_rethink`, `conversation_search`, `conversation_search_by_date`,
//! `archival_hybrid_search`, `knowledge_graph_assert`, `knowledge_graph_query_as_of`,
//! `knowledge_graph_multi_hop`, `page_in_context`, `trigger_sleep_consolidation`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::VirtualContextMemoryOs;
use super::core_blocks::CorePromptFormat;
use super::ebbinghaus_salience::ReinforcementSignal;
use super::filter_ast::FilterExpr;
use super::graph_analytics::PersonalizedPageRankConfig;
use super::graph_hybrid_bridge::execute_graph_augmented_hybrid_query;
use super::graph_types::{
    EntityKind, FactObject, FactPolarity, NewFactAssertion, PredicateCardinality, PropertyMap,
    PropertyValue,
};
use super::hybrid_retriever::{HybridMemoryDocument, HybridMemoryRetriever};
use super::provenance_io::{
    CitationStyle, CognitiveMemoryBundle, ProvenanceCitationFormatter,
};
use super::sleep_consolidator::{SleepCycleConfig, SleepCycleConsolidator, SleepCycleReport};
use super::sqlite_graph_store::CachedKnowledgeGraphStore;
use super::types::{
    CognitiveMemoryConfig, CognitiveMemoryError, PageId, Revision, SessionId, TimeWindow,
    current_epoch_ms, parse_timestamp_ms,
};

/// OpenAI / MCP-compatible tool schema descriptor for LLM function-calling integration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters_json_schema: Value,
}

/// Incoming structured tool invocation dispatched against `HierarchicalCognitiveMemory`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryToolInvocation {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: Value,
}

/// Structured result payload returned from `HierarchicalCognitiveMemory::dispatch_tool`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryToolExecutionResult {
    pub call_id: String,
    pub tool_name: String,
    pub succeeded: bool,
    pub output_text: String,
    pub structured_data: Value,
    pub citations_formatted: Option<String>,
}

/// Grounded multi-tier context package assembled for an incoming user turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroundedTurnContext {
    pub compiled_os_prompt: String,
    pub retrieved_hybrid_snippets: Vec<String>,
    pub multi_hop_graph_facts: Vec<String>,
    pub provenance_citations: String,
}

/// Top-level facade uniting all four layers of Track 02:
/// 1. MemGPT-style `VirtualContextMemoryOs` (Core Memory self-editing, Recall log, Pressure monitor, Paging),
/// 2. Graphiti-style `CachedKnowledgeGraphStore` (Bi-Temporal entities/episodes/facts, PPR, Louvain),
/// 3. Pure-Rust `HybridMemoryRetriever` (BM25F + Jieba CJK + char n-grams + INT8 HNSW + RRF + MMR + Filter AST),
/// 4. `SleepCycleConsolidator` (Reflection synthesizer, AGM belief revision, Ebbinghaus decay, Preference drift).
pub struct HierarchicalCognitiveMemory {
    pub os: VirtualContextMemoryOs,
    pub graph_store: CachedKnowledgeGraphStore,
    pub hybrid_retriever: HybridMemoryRetriever,
    pub consolidator: SleepCycleConsolidator,
}

impl HierarchicalCognitiveMemory {
    /// Initializes an in-memory `HierarchicalCognitiveMemory` stack ready for agentic execution.
    pub fn new_in_memory(
        config: CognitiveMemoryConfig,
        persona_seed: &str,
        human_seed: &str,
        project_seed: &str,
        vector_dim: usize,
    ) -> Result<Self, CognitiveMemoryError> {
        let os = VirtualContextMemoryOs::with_memgpt_defaults(
            config,
            persona_seed,
            human_seed,
            project_seed,
        )?;
        let graph_store = CachedKnowledgeGraphStore::open_in_memory()?;
        let hybrid_retriever = HybridMemoryRetriever::with_defaults("cognitive_hybrid", vector_dim)?;
        let consolidator = SleepCycleConsolidator::new(SleepCycleConfig::default());
        Ok(Self {
            os,
            graph_store,
            hybrid_retriever,
            consolidator,
        })
    }

    /// Runs a full 6-phase Sleep-Cycle Memory Consolidation pass across all owned memory subsystems
    /// and flushes Knowledge Graph mutations to SQLite.
    pub fn run_sleep_consolidation(
        &mut self,
        now_ms: Option<i64>,
    ) -> Result<SleepCycleReport, CognitiveMemoryError> {
        let report = self.consolidator.run_sleep_cycle(
            &mut self.os,
            self.graph_store.graph_mut(),
            &mut self.hybrid_retriever,
            now_ms,
        )?;
        self.graph_store.flush_all()?;
        self.graph_store
            .save_communities(&report.community_report.communities)?;
        Ok(report)
    }

    /// Exports a cryptographically signed `CognitiveMemoryBundle` covering all active tiers.
    pub fn export_bundle(
        &self,
        label: impl Into<String>,
    ) -> Result<CognitiveMemoryBundle, CognitiveMemoryError> {
        let communities = self.graph_store.load_communities().unwrap_or_default();
        CognitiveMemoryBundle::export_snapshot(
            label,
            &self.os.core_bank,
            &self.os.recall_log,
            self.graph_store.graph(),
            &communities,
            &self.consolidator.reflection_synthesizer,
            &self.consolidator.salience_engine,
        )
    }

    /// Assembles a grounded prompt context for `user_query` combining compiled Core/Summary/Recall
    /// Virtual Context OS sections, Graph-Augmented Hybrid Retrieval (BM25F + INT8 HNSW + PPR),
    /// automatic Ebbinghaus spaced-repetition reinforcement on retrieved memories, and formatted
    /// provenance citations.
    pub fn build_grounded_turn_context(
        &mut self,
        user_query: &str,
        filter: FilterExpr,
        top_k: usize,
        citation_style: CitationStyle,
    ) -> Result<GroundedTurnContext, CognitiveMemoryError> {
        let compiled_win = self.os.compile_context_window(CorePromptFormat::LettaXml);
        let aug = execute_graph_augmented_hybrid_query(
            user_query,
            filter,
            self.graph_store.graph(),
            &self.hybrid_retriever,
            &PersonalizedPageRankConfig::default(),
            0.70,
            top_k.max(1),
        )?;

        let now = current_epoch_ms();
        let mut snippets = Vec::new();
        let mut chains = Vec::new();

        for hit in &aug.hybrid_hits {
            let doc_id = &hit.document.metadata.doc_id;
            let _ = self.consolidator.salience_engine.reinforce(
                doc_id,
                ReinforcementSignal::ActiveRetrieval,
                now,
            );
            snippets.push(format!(
                "[{} | mmr={:.3}] {}: {}",
                doc_id, hit.mmr_score, hit.document.lexical.title, hit.document.lexical.body
            ));

            if let Some(raw_rec_id) = doc_id.strip_prefix("recall:") {
                let rid = super::types::RecallEntryId::from_raw(raw_rec_id);
                if let Some(ch) = ProvenanceCitationFormatter::resolve_recall_lineage(
                    chains.len() + 1,
                    &rid,
                    &self.os.recall_log,
                ) {
                    chains.push(ch);
                }
            } else if let Some(raw_fact_id) = doc_id.strip_prefix("fact:") {
                let fid = super::graph_types::FactAssertionId::from_raw(raw_fact_id);
                if let Some(ch) = ProvenanceCitationFormatter::resolve_fact_lineage(
                    chains.len() + 1,
                    &fid,
                    self.graph_store.graph(),
                    &self.os.recall_log,
                ) {
                    chains.push(ch);
                }
            }
        }

        let mut multi_hop_graph_facts = Vec::new();
        if let Some(ppr) = &aug.ppr_result {
            for rf in ppr.ranked_facts.iter().take(top_k.max(1)) {
                if let Some(ch) = ProvenanceCitationFormatter::resolve_fact_lineage(
                    chains.len() + 1,
                    &rf.fact.id,
                    self.graph_store.graph(),
                    &self.os.recall_log,
                ) {
                    multi_hop_graph_facts
                        .push(format!("{} (score {:.3})", ch.summary_claim, rf.combined_score));
                    if !chains.iter().any(|existing| existing.primary_id == ch.primary_id) {
                        chains.push(ch);
                    }
                }
            }
        }

        let provenance_citations =
            ProvenanceCitationFormatter::format_citations(&chains, citation_style);

        Ok(GroundedTurnContext {
            compiled_os_prompt: compiled_win.full_prompt,
            retrieved_hybrid_snippets: snippets,
            multi_hop_graph_facts,
            provenance_citations,
        })
    }

    /// Returns JSON-Schema tool definitions for all 10 Letta/MemGPT/Graphiti self-memory tools.
    pub fn tool_definitions() -> Vec<MemoryToolDefinition> {
        vec![
            MemoryToolDefinition {
                name: "core_memory_append".to_owned(),
                description: "Append a concise new fact or note to a pinned Core Memory block (persona, human, project, scratchpad).".to_owned(),
                parameters_json_schema: json!({
                    "type": "object",
                    "required": ["label", "addition"],
                    "properties": {
                        "label": { "type": "string", "description": "Target Core Memory block label." },
                        "addition": { "type": "string", "description": "Line(s) to append." },
                        "expected_revision": { "type": "integer", "description": "Optional optimistic revision guard." }
                    }
                }),
            },
            MemoryToolDefinition {
                name: "core_memory_replace".to_owned(),
                description: "Replace an exact unique substring inside a pinned Core Memory block.".to_owned(),
                parameters_json_schema: json!({
                    "type": "object",
                    "required": ["label", "old_content", "new_content"],
                    "properties": {
                        "label": { "type": "string" },
                        "old_content": { "type": "string" },
                        "new_content": { "type": "string" },
                        "expected_revision": { "type": "integer" }
                    }
                }),
            },
            MemoryToolDefinition {
                name: "core_memory_rethink".to_owned(),
                description: "Synthesize and rewrite an entire Core Memory block to consolidate redundant entries and reclaim token headroom.".to_owned(),
                parameters_json_schema: json!({
                    "type": "object",
                    "required": ["label", "synthesized_content", "rationale"],
                    "properties": {
                        "label": { "type": "string" },
                        "synthesized_content": { "type": "string" },
                        "rationale": { "type": "string" }
                    }
                }),
            },
            MemoryToolDefinition {
                name: "conversation_search".to_owned(),
                description: "Search episodic Recall Memory across both resident and evicted conversation turns (supports English and CJK).".to_owned(),
                parameters_json_schema: json!({
                    "type": "object",
                    "required": ["query"],
                    "properties": {
                        "query": { "type": "string" },
                        "limit": { "type": "integer", "default": 5 }
                    }
                }),
            },
            MemoryToolDefinition {
                name: "conversation_search_by_date".to_owned(),
                description: "Retrieve episodic Recall turns within an RFC3339 or epoch-ms time interval.".to_owned(),
                parameters_json_schema: json!({
                    "type": "object",
                    "required": ["start_time", "end_time"],
                    "properties": {
                        "start_time": { "type": "string" },
                        "end_time": { "type": "string" },
                        "session_id": { "type": "string" },
                        "limit": { "type": "integer", "default": 10 }
                    }
                }),
            },
            MemoryToolDefinition {
                name: "archival_hybrid_search".to_owned(),
                description: "Execute 3-way Graph-Augmented Hybrid Retrieval (BM25F + INT8 HNSW + Graphiti PPR -> RRF -> MMR) with optional Filter DSL.".to_owned(),
                parameters_json_schema: json!({
                    "type": "object",
                    "required": ["query"],
                    "properties": {
                        "query": { "type": "string" },
                        "filter_dsl": { "type": "string" },
                        "mmr_lambda": { "type": "number", "default": 0.7 },
                        "top_k": { "type": "integer", "default": 5 }
                    }
                }),
            },
            MemoryToolDefinition {
                name: "knowledge_graph_assert".to_owned(),
                description: "Assert a bi-temporal entity relation or functional property into the Graphiti Knowledge Graph.".to_owned(),
                parameters_json_schema: json!({
                    "type": "object",
                    "required": ["subject", "predicate", "object"],
                    "properties": {
                        "subject": { "type": "string" },
                        "subject_kind": { "type": "string", "default": "concept" },
                        "predicate": { "type": "string" },
                        "object": { "type": "string" },
                        "object_is_entity": { "type": "boolean", "default": true },
                        "object_kind": { "type": "string", "default": "concept" },
                        "functional_single": { "type": "boolean", "default": false },
                        "negated": { "type": "boolean", "default": false },
                        "valid_from_ms": { "type": "integer" }
                    }
                }),
            },
            MemoryToolDefinition {
                name: "knowledge_graph_query_as_of".to_owned(),
                description: "Bi-temporal time-travel query: inspect facts about an entity valid at valid_at_ms and known as of recorded_tx_ms.".to_owned(),
                parameters_json_schema: json!({
                    "type": "object",
                    "required": ["entity_mention", "valid_at_ms", "known_as_of_tx_ms"],
                    "properties": {
                        "entity_mention": { "type": "string" },
                        "valid_at_ms": { "type": "integer" },
                        "known_as_of_tx_ms": { "type": "integer" }
                    }
                }),
            },
            MemoryToolDefinition {
                name: "page_in_virtual_context".to_owned(),
                description: "Fault an evicted Virtual Page back into active working Recall memory.".to_owned(),
                parameters_json_schema: json!({
                    "type": "object",
                    "required": ["page_id"],
                    "properties": {
                        "page_id": { "type": "string" }
                    }
                }),
            },
            MemoryToolDefinition {
                name: "trigger_sleep_consolidation".to_owned(),
                description: "Run an offline Sleep-Cycle consolidation pass (reflection synthesis, AGM belief revision, Ebbinghaus decay, preference calibration).".to_owned(),
                parameters_json_schema: json!({
                    "type": "object",
                    "properties": {
                        "now_ms": { "type": "integer" }
                    }
                }),
            },
        ]
    }

    /// Dispatches a `MemoryToolInvocation` safely against the hierarchical memory subsystems.
    pub fn dispatch_tool(&mut self, call: MemoryToolInvocation) -> MemoryToolExecutionResult {
        match self.dispatch_tool_inner(&call) {
            Ok((text, data, citations)) => MemoryToolExecutionResult {
                call_id: call.call_id,
                tool_name: call.tool_name,
                succeeded: true,
                output_text: text,
                structured_data: data,
                citations_formatted: citations,
            },
            Err(err) => MemoryToolExecutionResult {
                call_id: call.call_id,
                tool_name: call.tool_name,
                succeeded: false,
                output_text: format!("Memory tool error: {err}"),
                structured_data: json!({ "error": err.to_string() }),
                citations_formatted: None,
            },
        }
    }

    fn dispatch_tool_inner(
        &mut self,
        call: &MemoryToolInvocation,
    ) -> Result<(String, Value, Option<String>), CognitiveMemoryError> {
        let args = &call.arguments;
        match call.tool_name.as_str() {
            "core_memory_append" => {
                let label = req_str(args, "label")?;
                let addition = req_str(args, "addition")?;
                let exp_rev = args.get("expected_revision").and_then(Value::as_u64).map(Revision);
                let out = self.os.core_memory_append(label, addition, exp_rev)?;
                Ok((
                    format!(
                        "Appended to '{}' -> {} ({}/{} chars, {}/{} tokens).",
                        out.block_id, out.new_revision, out.char_count, out.char_limit, out.token_count, out.token_limit
                    ),
                    serde_json::to_value(&out)?,
                    None,
                ))
            }
            "core_memory_replace" => {
                let label = req_str(args, "label")?;
                let old_c = req_str(args, "old_content")?;
                let new_c = req_str(args, "new_content")?;
                let exp_rev = args.get("expected_revision").and_then(Value::as_u64).map(Revision);
                let out = self.os.core_memory_replace(label, old_c, new_c, exp_rev)?;
                Ok((
                    format!("Replaced content in '{}' -> {}.", out.block_id, out.new_revision),
                    serde_json::to_value(&out)?,
                    None,
                ))
            }
            "core_memory_rethink" => {
                let label = req_str(args, "label")?;
                let synth = req_str(args, "synthesized_content")?;
                let rationale = req_str(args, "rationale")?;
                let out = self.os.core_memory_rethink(label, synth, rationale, None)?;
                Ok((
                    format!("Consolidated block '{}' -> {}.", out.block_id, out.new_revision),
                    serde_json::to_value(&out)?,
                    None,
                ))
            }
            "conversation_search" => {
                let query = req_str(args, "query")?;
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(5) as usize;
                let hits = self.os.conversation_search(query, limit);
                let now = current_epoch_ms();
                let mut chains = Vec::new();
                for h in &hits {
                    let _ = self.consolidator.salience_engine.reinforce(
                        &format!("recall:{}", h.entry.id),
                        ReinforcementSignal::ActiveRetrieval,
                        now,
                    );
                    if let Some(ch) = ProvenanceCitationFormatter::resolve_recall_lineage(
                        chains.len() + 1,
                        &h.entry.id,
                        &self.os.recall_log,
                    ) {
                        chains.push(ch);
                    }
                }
                let summary = format!("Found {} Recall turn(s) matching '{}'.", hits.len(), query);
                let cites = ProvenanceCitationFormatter::format_citations(
                    &chains,
                    CitationStyle::InlineBracket,
                );
                Ok((
                    summary,
                    serde_json::to_value(&hits)?,
                    (!cites.is_empty()).then_some(cites),
                ))
            }
            "conversation_search_by_date" => {
                let s_ms = parse_timestamp_ms(req_str(args, "start_time")?)?;
                let e_ms = parse_timestamp_ms(req_str(args, "end_time")?)?;
                let win = TimeWindow::between(s_ms, e_ms)?;
                let sess = args
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(SessionId::new)
                    .transpose()?;
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize;
                let entries: Vec<_> = self
                    .os
                    .recall_log
                    .search_by_date(win, sess.as_ref(), limit)
                    .into_iter()
                    .cloned()
                    .collect();
                Ok((
                    format!("Retrieved {} turn(s) in date window.", entries.len()),
                    serde_json::to_value(&entries)?,
                    None,
                ))
            }
            "archival_hybrid_search" => {
                let query = req_str(args, "query")?;
                let filter = match args.get("filter_dsl").and_then(Value::as_str) {
                    Some(dsl) if !dsl.trim().is_empty() => FilterExpr::parse_dsl(dsl)?,
                    _ => FilterExpr::AlwaysTrue,
                };
                let lambda = args
                    .get("mmr_lambda")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.70);
                let top_k = args.get("top_k").and_then(Value::as_u64).unwrap_or(5) as usize;
                let resp = execute_graph_augmented_hybrid_query(
                    query,
                    filter,
                    self.graph_store.graph(),
                    &self.hybrid_retriever,
                    &PersonalizedPageRankConfig::default(),
                    lambda,
                    top_k,
                )?;
                Ok((
                    format!(
                        "Hybrid retrieval returned {} diversified hit(s) ({} KG seed entities).",
                        resp.hybrid_hits.len(),
                        resp.matched_seed_entities.len()
                    ),
                    serde_json::to_value(&resp)?,
                    None,
                ))
            }
            "knowledge_graph_assert" => {
                let subj_name = req_str(args, "subject")?;
                let subj_kind = EntityKind::from_tag(
                    args.get("subject_kind")
                        .and_then(Value::as_str)
                        .unwrap_or("concept"),
                );
                let pred = req_str(args, "predicate")?;
                let obj_raw = req_str(args, "object")?;
                let obj_is_ent = args
                    .get("object_is_entity")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let functional = args
                    .get("functional_single")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let negated = args
                    .get("negated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let valid_from = args
                    .get("valid_from_ms")
                    .and_then(Value::as_i64)
                    .unwrap_or_else(current_epoch_ms);

                let subj = self.graph_store.upsert_entity(
                    subj_name,
                    subj_kind,
                    &[],
                    "",
                    PropertyMap::new(),
                    Some(valid_from),
                )?;

                let obj = if obj_is_ent {
                    let obj_kind = EntityKind::from_tag(
                        args.get("object_kind")
                            .and_then(Value::as_str)
                            .unwrap_or("concept"),
                    );
                    let ent = self.graph_store.upsert_entity(
                        obj_raw,
                        obj_kind,
                        &[],
                        "",
                        PropertyMap::new(),
                        Some(valid_from),
                    )?;
                    FactObject::Entity(ent.id)
                } else {
                    FactObject::Literal(PropertyValue::Text(obj_raw.to_owned()))
                };

                let mut nf = NewFactAssertion {
                    subject_id: subj.id.clone(),
                    predicate: pred.to_owned(),
                    object: obj,
                    polarity: if negated {
                        FactPolarity::Negated
                    } else {
                        FactPolarity::Affirmative
                    },
                    cardinality: if functional {
                        PredicateCardinality::FunctionalSingle
                    } else {
                        PredicateCardinality::MultiValued
                    },
                    confidence: 0.90,
                    weight: 1.0,
                    valid_from_ms: valid_from,
                    valid_until_ms: None,
                    recorded_at_ms: Some(current_epoch_ms()),
                    episode_id: None,
                    properties: BTreeMap::new(),
                };
                nf.confidence = 0.92;
                let out = self.graph_store.assert_fact(nf)?;

                let doc = HybridMemoryDocument::new(
                    format!("fact:{}", out.assertion.id),
                    "kg_fact",
                    format!("{subj_name} {} {obj_raw}", out.assertion.predicate),
                    format!("Asserted KG fact: {subj_name} {} {obj_raw}", out.assertion.predicate),
                    valid_from,
                )
                .with_entities(vec![subj.id.0], subj_name);
                self.hybrid_retriever.upsert_document(doc, None)?;

                Ok((
                    format!(
                        "Asserted fact '{}' (superseded {} prior assertion(s)).",
                        out.assertion.id,
                        out.superseded_fact_ids.len()
                    ),
                    serde_json::to_value(&out)?,
                    None,
                ))
            }
            "knowledge_graph_query_as_of" => {
                let mention = req_str(args, "entity_mention")?;
                let valid_ms = req_i64(args, "valid_at_ms")?;
                let tx_ms = req_i64(args, "known_as_of_tx_ms")?;
                let Some(ent) = self.graph_store.graph().resolve_entity_by_mention(mention).cloned()
                else {
                    return Ok((
                        format!("No entity matching '{mention}' found in Knowledge Graph."),
                        json!([]),
                        None,
                    ));
                };
                let facts = self.graph_store.query_facts_bitemporal_sql(
                    Some(&ent.id),
                    valid_ms,
                    tx_ms,
                )?;
                Ok((
                    format!(
                        "Entity '{}' had {} valid assertion(s) at valid_ms={valid_ms}, tx_ms={tx_ms}.",
                        ent.canonical_name,
                        facts.len()
                    ),
                    serde_json::to_value(&facts)?,
                    None,
                ))
            }
            "page_in_virtual_context" => {
                let pid = PageId::from_raw(req_str(args, "page_id")?);
                let res = self.os.page_in_virtual_page(&pid)?;
                Ok((
                    format!(
                        "Paged in '{}' ({} entries, {} tokens).",
                        res.page_id,
                        res.restored_entry_ids.len(),
                        res.restored_tokens
                    ),
                    serde_json::to_value(&res)?,
                    None,
                ))
            }
            "trigger_sleep_consolidation" => {
                let now_opt = args.get("now_ms").and_then(Value::as_i64);
                let rep = self.run_sleep_consolidation(now_opt)?;
                Ok((
                    format!(
                        "Sleep cycle consolidated {} episodes, synthesized {} reflection(s), resolved {} contradiction(s).",
                        rep.episodes_extracted_to_kg,
                        rep.synthesized_reflections.len(),
                        rep.belief_revision.audit_records.len()
                    ),
                    serde_json::to_value(&rep)?,
                    None,
                ))
            }
            unknown => Err(CognitiveMemoryError::Validation(format!(
                "unknown cognitive memory tool '{unknown}'"
            ))),
        }
    }
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, CognitiveMemoryError> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| {
        CognitiveMemoryError::Validation(format!("missing required string parameter '{key}'"))
    })
}

fn req_i64(args: &Value, key: &str) -> Result<i64, CognitiveMemoryError> {
    args.get(key).and_then(Value::as_i64).ok_or_else(|| {
        CognitiveMemoryError::Validation(format!("missing required integer parameter '{key}'"))
    })
}
