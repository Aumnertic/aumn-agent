//! Durable SQLite persistence + write-through in-memory cache synchronization for the
//! Graphiti-style Bi-Temporal Property Knowledge Graph (`cm_kg_entities`, `cm_kg_entity_aliases`,
//! `cm_kg_episodes`, `cm_kg_facts`, `cm_kg_communities`).

use rusqlite::{Connection, TransactionBehavior, params};

use super::graph_types::{
    BiTemporalInterval, CommunityId, CommunitySummary, EntityId, EntityKind, EpisodeId,
    EpisodeSourceKind, FactAssertion, FactAssertionId, FactPolarity, GraphEntity,
    GraphEpisode, NewFactAssertion, PredicateCardinality, PropertyMap,
};
use super::temporal_graph::{BiTemporalKnowledgeGraph, FactUpsertOutcome};
use super::types::{CognitiveMemoryError, ContentDigest, RecallEntryId, SessionId};

const KG_SCHEMA_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS cm_kg_entities (
    entity_id       TEXT PRIMARY KEY,
    canonical_name  TEXT NOT NULL,
    aliases_json    TEXT NOT NULL,
    kind_tag        TEXT NOT NULL,
    summary         TEXT NOT NULL,
    properties_json TEXT NOT NULL,
    first_seen_ms   INTEGER NOT NULL,
    last_seen_ms    INTEGER NOT NULL,
    mention_count   INTEGER NOT NULL,
    salience        REAL NOT NULL,
    content_digest  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cm_kg_ent_kind ON cm_kg_entities(kind_tag);

CREATE TABLE IF NOT EXISTS cm_kg_entity_aliases (
    normalized_alias TEXT PRIMARY KEY,
    entity_id        TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS cm_kg_episodes (
    episode_id          TEXT PRIMARY KEY,
    session_id          TEXT,
    recall_entry_id     TEXT,
    source_kind         TEXT NOT NULL,
    raw_text            TEXT NOT NULL,
    reference_time_ms   INTEGER NOT NULL,
    recorded_at_ms      INTEGER NOT NULL,
    entities_json       TEXT NOT NULL,
    facts_json          TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cm_kg_ep_time ON cm_kg_episodes(reference_time_ms, recorded_at_ms);

CREATE TABLE IF NOT EXISTS cm_kg_facts (
    fact_id             TEXT PRIMARY KEY,
    subject_id          TEXT NOT NULL,
    predicate           TEXT NOT NULL,
    object_entity_id    TEXT,
    object_json         TEXT NOT NULL,
    polarity            TEXT NOT NULL,
    cardinality         TEXT NOT NULL,
    confidence          REAL NOT NULL,
    weight              REAL NOT NULL,
    valid_from_ms       INTEGER NOT NULL,
    valid_until_ms      INTEGER,
    recorded_at_ms      INTEGER NOT NULL,
    invalidated_at_ms   INTEGER,
    provenance_json     TEXT NOT NULL,
    supersedes_id       TEXT,
    superseded_by_id    TEXT,
    properties_json     TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cm_kg_facts_subj ON cm_kg_facts(subject_id, predicate);
CREATE INDEX IF NOT EXISTS idx_cm_kg_facts_obj ON cm_kg_facts(object_entity_id, predicate);
CREATE INDEX IF NOT EXISTS idx_cm_kg_facts_valid ON cm_kg_facts(valid_from_ms, valid_until_ms);
CREATE INDEX IF NOT EXISTS idx_cm_kg_facts_tx ON cm_kg_facts(recorded_at_ms, invalidated_at_ms);

CREATE TABLE IF NOT EXISTS cm_kg_communities (
    community_id        TEXT PRIMARY KEY,
    level               INTEGER NOT NULL,
    members_json        TEXT NOT NULL,
    hubs_json           TEXT NOT NULL,
    predicates_json     TEXT NOT NULL,
    internal_weight     REAL NOT NULL,
    modularity_q        REAL NOT NULL,
    summary_markdown    TEXT NOT NULL,
    generated_at_ms     INTEGER NOT NULL
);
"#;

/// Write-through Knowledge Graph repository pairing an in-memory `BiTemporalKnowledgeGraph`
/// cache with a durable SQLite database connection.
pub struct CachedKnowledgeGraphStore {
    conn: Connection,
    cache: BiTemporalKnowledgeGraph,
}

impl CachedKnowledgeGraphStore {
    /// Opens an in-memory SQLite database backed by an initialized `BiTemporalKnowledgeGraph`.
    pub fn open_in_memory() -> Result<Self, CognitiveMemoryError> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn)
    }

    /// Initializes the KG tables on `conn` and hydrates the in-memory cache from existing rows.
    pub fn from_connection(conn: Connection) -> Result<Self, CognitiveMemoryError> {
        conn.execute_batch(KG_SCHEMA_DDL)?;
        let cache = load_graph_from_conn(&conn)?;
        Ok(Self { conn, cache })
    }

    pub fn graph(&self) -> &BiTemporalKnowledgeGraph {
        &self.cache
    }

    pub fn graph_mut(&mut self) -> &mut BiTemporalKnowledgeGraph {
        &mut self.cache
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Write-through entity upsert updating both the in-memory graph cache and SQLite tables.
    pub fn upsert_entity(
        &mut self,
        canonical_name: &str,
        kind: EntityKind,
        aliases: &[String],
        summary: &str,
        properties: PropertyMap,
        seen_at_ms: Option<i64>,
    ) -> Result<GraphEntity, CognitiveMemoryError> {
        let entity = self.cache.upsert_entity(
            canonical_name,
            kind,
            aliases,
            summary,
            properties,
            seen_at_ms,
        )?;
        persist_entity_row(&self.conn, &entity)?;
        Ok(entity)
    }

    /// Write-through episode recording into both in-memory cache and SQLite.
    pub fn record_episode(
        &mut self,
        session_id: Option<SessionId>,
        recall_entry_id: Option<RecallEntryId>,
        source_kind: EpisodeSourceKind,
        raw_text: impl Into<String>,
        reference_time_ms: i64,
        recorded_at_ms: Option<i64>,
    ) -> Result<GraphEpisode, CognitiveMemoryError> {
        let ep = self.cache.record_episode(
            session_id,
            recall_entry_id,
            source_kind,
            raw_text,
            reference_time_ms,
            recorded_at_ms,
        );
        persist_episode_row(&self.conn, &ep)?;
        Ok(ep)
    }

    /// Write-through bi-temporal fact assertion: atomically persists the new/reinforced fact,
    /// any superseded prior facts (with updated `valid_until_ms` / `invalidated_at_ms`),
    /// and any updated episode links inside a single SQLite transaction.
    pub fn assert_fact(
        &mut self,
        input: NewFactAssertion,
    ) -> Result<FactUpsertOutcome, CognitiveMemoryError> {
        let ep_id = input.episode_id.clone();
        let outcome = self.cache.assert_fact(input)?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        persist_fact_row(&tx, &outcome.assertion)?;
        for sup_id in &outcome.superseded_fact_ids {
            if let Some(sup_fact) = self.cache.get_fact(sup_id) {
                persist_fact_row(&tx, sup_fact)?;
            }
        }
        if let Some(eid) = &ep_id
            && let Some(ep) = self.cache.get_episode(eid)
        {
            persist_episode_row(&tx, ep)?;
        }
        tx.commit()?;
        Ok(outcome)
    }

    /// Write-through explicit fact invalidation.
    pub fn invalidate_fact(
        &mut self,
        fact_id: &FactAssertionId,
        valid_until_ms: i64,
        invalidated_at_ms: Option<i64>,
    ) -> Result<FactAssertion, CognitiveMemoryError> {
        let updated = self
            .cache
            .invalidate_fact(fact_id, valid_until_ms, invalidated_at_ms)?;
        persist_fact_row(&self.conn, &updated)?;
        Ok(updated)
    }

    /// Flushes the entire in-memory `BiTemporalKnowledgeGraph` to SQLite atomically.
    pub fn flush_all(&mut self) -> Result<(), CognitiveMemoryError> {
        persist_full_graph(&mut self.conn, &self.cache)
    }

    /// Persists detected `CommunitySummary` records into `cm_kg_communities`.
    pub fn save_communities(
        &mut self,
        communities: &[CommunitySummary],
    ) -> Result<(), CognitiveMemoryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM cm_kg_communities", [])?;
        for c in communities {
            let members_json = serde_json::to_string(&c.member_entities)?;
            let hubs_json = serde_json::to_string(&c.hub_entities)?;
            let preds_json = serde_json::to_string(&c.dominant_predicates)?;
            tx.execute(
                r#"
                INSERT INTO cm_kg_communities (
                    community_id, level, members_json, hubs_json, predicates_json,
                    internal_weight, modularity_q, summary_markdown, generated_at_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                "#,
                params![
                    c.id.as_str(),
                    i32::from(c.level),
                    members_json,
                    hubs_json,
                    preds_json,
                    c.internal_edge_weight,
                    c.modularity_contribution,
                    c.summary_markdown,
                    c.generated_at_ms,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Loads persisted `CommunitySummary` records from `cm_kg_communities`.
    pub fn load_communities(&self) -> Result<Vec<CommunitySummary>, CognitiveMemoryError> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT community_id, level, members_json, hubs_json, predicates_json,
                   internal_weight, modularity_q, summary_markdown, generated_at_ms
            FROM cm_kg_communities
            ORDER BY community_id ASC
            "#,
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i32>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, f64>(5)?,
                row.get::<_, f64>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, i64>(8)?,
            ))
        })?;

        let mut out = Vec::new();
        for item in rows {
            let (cid, lvl, mem_j, hub_j, pred_j, iw, q, md, ts) = item?;
            out.push(CommunitySummary {
                id: CommunityId::from_raw(cid),
                level: lvl.clamp(0, 16) as u8,
                member_entities: serde_json::from_str(&mem_j)?,
                hub_entities: serde_json::from_str(&hub_j)?,
                dominant_predicates: serde_json::from_str(&pred_j)?,
                internal_edge_weight: iw,
                modularity_contribution: q,
                summary_markdown: md,
                generated_at_ms: ts,
            });
        }
        Ok(out)
    }

    /// Executes a SQL-pushed-down bi-temporal query returning facts valid at `valid_at_ms`
    /// and believed active at transaction time `known_as_of_tx_ms`.
    pub fn query_facts_bitemporal_sql(
        &self,
        subject_filter: Option<&EntityId>,
        valid_at_ms: i64,
        known_as_of_tx_ms: i64,
    ) -> Result<Vec<FactAssertion>, CognitiveMemoryError> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT fact_id, subject_id, predicate, object_json, polarity, cardinality,
                   confidence, weight, valid_from_ms, valid_until_ms, recorded_at_ms,
                   invalidated_at_ms, provenance_json, supersedes_id, superseded_by_id,
                   properties_json
            FROM cm_kg_facts
            WHERE (?1 IS NULL OR subject_id = ?1 OR object_entity_id = ?1)
              AND valid_from_ms <= ?2
              AND (valid_until_ms IS NULL OR valid_until_ms > ?2)
              AND recorded_at_ms <= ?3
              AND (invalidated_at_ms IS NULL OR invalidated_at_ms > ?3)
            ORDER BY valid_from_ms ASC, fact_id ASC
            "#,
        )?;
        let subj_param = subject_filter.map(|s| s.as_str());
        let rows = stmt.query_map(params![subj_param, valid_at_ms, known_as_of_tx_ms], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, f64>(6)?,
                row.get::<_, f64>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, Option<i64>>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, Option<i64>>(11)?,
                row.get::<_, String>(12)?,
                row.get::<_, Option<String>>(13)?,
                row.get::<_, Option<String>>(14)?,
                row.get::<_, String>(15)?,
            ))
        })?;

        let mut facts = Vec::new();
        for item in rows {
            let (
                fid,
                sid,
                pred,
                obj_j,
                pol,
                card,
                conf,
                w,
                vf,
                vu,
                rec,
                inv,
                prov_j,
                sup,
                sup_by,
                prop_j,
            ) = item?;
            facts.push(FactAssertion {
                id: FactAssertionId::from_raw(fid),
                subject_id: EntityId::from_raw(sid),
                predicate: pred,
                object: serde_json::from_str(&obj_j)?,
                polarity: FactPolarity::from_tag(&pol),
                cardinality: PredicateCardinality::from_tag(&card),
                confidence: conf,
                weight: w,
                temporal: BiTemporalInterval {
                    valid_from_ms: vf,
                    valid_until_ms: vu,
                    recorded_at_ms: rec,
                    invalidated_at_ms: inv,
                },
                provenance_episodes: serde_json::from_str(&prov_j)?,
                supersedes_id: sup.map(FactAssertionId::from_raw),
                superseded_by_id: sup_by.map(FactAssertionId::from_raw),
                properties: serde_json::from_str(&prop_j)?,
            });
        }
        Ok(facts)
    }
}

/// Ensures Knowledge Graph SQLite tables exist on any shared `rusqlite::Connection` and persists `graph`.
pub fn persist_full_graph(
    conn: &mut Connection,
    graph: &BiTemporalKnowledgeGraph,
) -> Result<(), CognitiveMemoryError> {
    conn.execute_batch(KG_SCHEMA_DDL)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute("DELETE FROM cm_kg_entity_aliases", [])?;
    tx.execute("DELETE FROM cm_kg_entities", [])?;
    tx.execute("DELETE FROM cm_kg_episodes", [])?;
    tx.execute("DELETE FROM cm_kg_facts", [])?;

    for ent in graph.list_entities() {
        persist_entity_row(&tx, ent)?;
    }
    for ep in graph.list_episodes() {
        persist_episode_row(&tx, ep)?;
    }
    for fact in graph.list_facts() {
        persist_fact_row(&tx, fact)?;
    }
    tx.commit()?;
    Ok(())
}

/// Hydrates a complete `BiTemporalKnowledgeGraph` from an existing SQLite connection.
pub fn load_graph_from_conn(
    conn: &Connection,
) -> Result<BiTemporalKnowledgeGraph, CognitiveMemoryError> {
    conn.execute_batch(KG_SCHEMA_DDL)?;
    let mut graph = BiTemporalKnowledgeGraph::new();

    {
        let mut stmt = conn.prepare(
            r#"
            SELECT entity_id, canonical_name, aliases_json, kind_tag, summary,
                   properties_json, first_seen_ms, last_seen_ms, mention_count,
                   salience, content_digest
            FROM cm_kg_entities
            "#,
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, u32>(8)?,
                row.get::<_, f64>(9)?,
                row.get::<_, String>(10)?,
            ))
        })?;
        for item in rows {
            let (eid, name, aliases_j, kind_tag, summary, props_j, fs, ls, mc, sal, dig) = item?;
            graph.restore_entity(GraphEntity {
                id: EntityId::from_raw(eid),
                canonical_name: name,
                aliases: serde_json::from_str(&aliases_j)?,
                kind: EntityKind::from_tag(&kind_tag),
                summary,
                properties: serde_json::from_str(&props_j)?,
                first_seen_ms: fs,
                last_seen_ms: ls,
                mention_count: mc,
                salience: sal,
                content_digest: ContentDigest::from_hex_unchecked(dig),
            });
        }
    }

    {
        let mut stmt = conn.prepare(
            r#"
            SELECT episode_id, session_id, recall_entry_id, source_kind, raw_text,
                   reference_time_ms, recorded_at_ms, entities_json, facts_json
            FROM cm_kg_episodes
            "#,
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
            ))
        })?;
        for item in rows {
            let (epid, sid, reid, sk, raw, ref_ms, rec_ms, ents_j, facts_j) = item?;
            graph.restore_episode(GraphEpisode {
                id: EpisodeId::from_raw(epid),
                session_id: sid.map(SessionId),
                recall_entry_id: reid.map(RecallEntryId::from_raw),
                source_kind: EpisodeSourceKind::from_tag(&sk),
                raw_text: raw,
                reference_time_ms: ref_ms,
                recorded_at_ms: rec_ms,
                extracted_entities: serde_json::from_str(&ents_j)?,
                asserted_facts: serde_json::from_str(&facts_j)?,
            });
        }
    }

    {
        let mut stmt = conn.prepare(
            r#"
            SELECT fact_id, subject_id, predicate, object_json, polarity, cardinality,
                   confidence, weight, valid_from_ms, valid_until_ms, recorded_at_ms,
                   invalidated_at_ms, provenance_json, supersedes_id, superseded_by_id,
                   properties_json
            FROM cm_kg_facts
            "#,
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, f64>(6)?,
                row.get::<_, f64>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, Option<i64>>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, Option<i64>>(11)?,
                row.get::<_, String>(12)?,
                row.get::<_, Option<String>>(13)?,
                row.get::<_, Option<String>>(14)?,
                row.get::<_, String>(15)?,
            ))
        })?;
        for item in rows {
            let (
                fid,
                sid,
                pred,
                obj_j,
                pol,
                card,
                conf,
                w,
                vf,
                vu,
                rec,
                inv,
                prov_j,
                sup,
                sup_by,
                prop_j,
            ) = item?;
            graph.restore_fact(FactAssertion {
                id: FactAssertionId::from_raw(fid),
                subject_id: EntityId::from_raw(sid),
                predicate: pred,
                object: serde_json::from_str(&obj_j)?,
                polarity: FactPolarity::from_tag(&pol),
                cardinality: PredicateCardinality::from_tag(&card),
                confidence: conf,
                weight: w,
                temporal: BiTemporalInterval {
                    valid_from_ms: vf,
                    valid_until_ms: vu,
                    recorded_at_ms: rec,
                    invalidated_at_ms: inv,
                },
                provenance_episodes: serde_json::from_str(&prov_j)?,
                supersedes_id: sup.map(FactAssertionId::from_raw),
                superseded_by_id: sup_by.map(FactAssertionId::from_raw),
                properties: serde_json::from_str(&prop_j)?,
            });
        }
    }

    Ok(graph)
}

fn persist_entity_row(conn: &Connection, entity: &GraphEntity) -> Result<(), CognitiveMemoryError> {
    let aliases_json = serde_json::to_string(&entity.aliases)?;
    let props_json = serde_json::to_string(&entity.properties)?;
    conn.execute(
        r#"
        INSERT OR REPLACE INTO cm_kg_entities (
            entity_id, canonical_name, aliases_json, kind_tag, summary,
            properties_json, first_seen_ms, last_seen_ms, mention_count,
            salience, content_digest
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
        "#,
        params![
            entity.id.as_str(),
            entity.canonical_name,
            aliases_json,
            entity.kind.as_tag(),
            entity.summary,
            props_json,
            entity.first_seen_ms,
            entity.last_seen_ms,
            entity.mention_count,
            entity.salience,
            entity.content_digest.as_hex(),
        ],
    )?;

    let norm_primary = GraphEntity::normalize_mention(&entity.canonical_name);
    if !norm_primary.is_empty() {
        conn.execute(
            "INSERT OR REPLACE INTO cm_kg_entity_aliases (normalized_alias, entity_id) VALUES (?1, ?2)",
            params![norm_primary, entity.id.as_str()],
        )?;
    }
    for alias in &entity.aliases {
        let na = GraphEntity::normalize_mention(alias);
        if !na.is_empty() {
            conn.execute(
                "INSERT OR REPLACE INTO cm_kg_entity_aliases (normalized_alias, entity_id) VALUES (?1, ?2)",
                params![na, entity.id.as_str()],
            )?;
        }
    }
    Ok(())
}

fn persist_episode_row(conn: &Connection, ep: &GraphEpisode) -> Result<(), CognitiveMemoryError> {
    let ents_json = serde_json::to_string(&ep.extracted_entities)?;
    let facts_json = serde_json::to_string(&ep.asserted_facts)?;
    conn.execute(
        r#"
        INSERT OR REPLACE INTO cm_kg_episodes (
            episode_id, session_id, recall_entry_id, source_kind, raw_text,
            reference_time_ms, recorded_at_ms, entities_json, facts_json
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
        "#,
        params![
            ep.id.as_str(),
            ep.session_id.as_ref().map(|s| s.as_str()),
            ep.recall_entry_id.as_ref().map(|r| r.as_str()),
            ep.source_kind.as_str(),
            ep.raw_text,
            ep.reference_time_ms,
            ep.recorded_at_ms,
            ents_json,
            facts_json,
        ],
    )?;
    Ok(())
}

fn persist_fact_row(conn: &Connection, fact: &FactAssertion) -> Result<(), CognitiveMemoryError> {
    let obj_ent_id = fact.object.entity_id().map(|e| e.as_str());
    let obj_json = serde_json::to_string(&fact.object)?;
    let prov_json = serde_json::to_string(&fact.provenance_episodes)?;
    let props_json = serde_json::to_string(&fact.properties)?;
    conn.execute(
        r#"
        INSERT OR REPLACE INTO cm_kg_facts (
            fact_id, subject_id, predicate, object_entity_id, object_json, polarity,
            cardinality, confidence, weight, valid_from_ms, valid_until_ms,
            recorded_at_ms, invalidated_at_ms, provenance_json, supersedes_id,
            superseded_by_id, properties_json
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
        "#,
        params![
            fact.id.as_str(),
            fact.subject_id.as_str(),
            fact.predicate,
            obj_ent_id,
            obj_json,
            fact.polarity.as_str(),
            fact.cardinality.as_str(),
            fact.confidence,
            fact.weight,
            fact.temporal.valid_from_ms,
            fact.temporal.valid_until_ms,
            fact.temporal.recorded_at_ms,
            fact.temporal.invalidated_at_ms,
            prov_json,
            fact.supersedes_id.as_ref().map(|s| s.as_str()),
            fact.superseded_by_id.as_ref().map(|s| s.as_str()),
            props_json,
        ],
    )?;
    Ok(())
}
