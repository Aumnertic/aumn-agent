//! Graphiti-style Bi-Temporal Property Knowledge Graph engine with entity resolution,
//! functional & negation temporal fact invalidation, superseding lineage chains,
//! bi-temporal point-in-time `as_of` queries, and multi-hop ego-subgraph extraction.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use super::graph_types::{
    BiTemporalInterval, EntityId, EntityKind, EpisodeId, EpisodeSourceKind, FactAssertion,
    FactAssertionId, FactObject, FactPolarity, GraphEntity, GraphEpisode, NewFactAssertion,
    PredicateCardinality, PropertyMap,
};
use super::types::{
    CognitiveMemoryError, ContentDigest, RecallEntryId, SessionId, current_epoch_ms,
};

/// Outcome returned when asserting a fact into `BiTemporalKnowledgeGraph`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FactUpsertOutcome {
    pub assertion: FactAssertion,
    /// True if an existing identical active assertion was reinforced rather than duplicated.
    pub reinforced_existing: bool,
    /// IDs of prior active assertions automatically invalidated/superseded by this assertion.
    pub superseded_fact_ids: Vec<FactAssertionId>,
}

/// Induced subgraph slice returned by multi-hop traversal or temporal snapshot queries.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SubgraphView {
    pub entities: Vec<GraphEntity>,
    pub facts: Vec<FactAssertion>,
}

/// High-speed in-memory Bi-Temporal Property Knowledge Graph with secondary adjacency and alias indexes.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BiTemporalKnowledgeGraph {
    entities: BTreeMap<EntityId, GraphEntity>,
    alias_to_entity: BTreeMap<String, EntityId>,
    episodes: BTreeMap<EpisodeId, GraphEpisode>,
    facts: BTreeMap<FactAssertionId, FactAssertion>,
    outgoing_by_subject: BTreeMap<EntityId, BTreeSet<FactAssertionId>>,
    incoming_by_object: BTreeMap<EntityId, BTreeSet<FactAssertionId>>,
    facts_by_predicate: BTreeMap<String, BTreeSet<FactAssertionId>>,
}

impl BiTemporalKnowledgeGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn entity_count(&self) -> usize {
        self.entities.len()
    }

    pub fn episode_count(&self) -> usize {
        self.episodes.len()
    }

    pub fn fact_count(&self) -> usize {
        self.facts.len()
    }

    pub fn active_fact_count(&self) -> usize {
        self.facts
            .values()
            .filter(|f| f.temporal.is_transaction_active())
            .count()
    }

    pub fn get_entity(&self, id: &EntityId) -> Option<&GraphEntity> {
        self.entities.get(id)
    }

    pub fn list_entities(&self) -> Vec<&GraphEntity> {
        self.entities.values().collect()
    }

    pub fn get_episode(&self, id: &EpisodeId) -> Option<&GraphEpisode> {
        self.episodes.get(id)
    }

    pub fn list_episodes(&self) -> Vec<&GraphEpisode> {
        self.episodes.values().collect()
    }

    pub fn get_fact(&self, id: &FactAssertionId) -> Option<&FactAssertion> {
        self.facts.get(id)
    }

    pub fn list_facts(&self) -> Vec<&FactAssertion> {
        self.facts.values().collect()
    }

    /// Resolves a surface mention or alias to an existing `GraphEntity` if registered.
    pub fn resolve_entity_by_mention(&self, mention: &str) -> Option<&GraphEntity> {
        let norm = GraphEntity::normalize_mention(mention);
        if norm.is_empty() {
            return None;
        }
        let id = self.alias_to_entity.get(&norm)?;
        self.entities.get(id)
    }

    /// Registers or merges an entity node, deduplicating against canonical names and aliases.
    pub fn upsert_entity(
        &mut self,
        canonical_name: &str,
        kind: EntityKind,
        aliases: &[String],
        summary: &str,
        properties: PropertyMap,
        seen_at_ms: Option<i64>,
    ) -> Result<GraphEntity, CognitiveMemoryError> {
        let clean_name = canonical_name.trim();
        if clean_name.is_empty() {
            return Err(CognitiveMemoryError::Validation(
                "entity canonical_name must not be empty".to_owned(),
            ));
        }
        let now = seen_at_ms.unwrap_or_else(current_epoch_ms);
        let norm_primary = GraphEntity::normalize_mention(clean_name);

        let existing_id = self
            .alias_to_entity
            .get(&norm_primary)
            .cloned()
            .or_else(|| {
                aliases.iter().find_map(|a| {
                    let na = GraphEntity::normalize_mention(a);
                    self.alias_to_entity.get(&na).cloned()
                })
            });

        if let Some(ent_id) = existing_id
            && let Some(entity) = self.entities.get_mut(&ent_id)
        {
            entity.last_seen_ms = entity.last_seen_ms.max(now);
            entity.first_seen_ms = entity.first_seen_ms.min(now);
            entity.mention_count = entity.mention_count.saturating_add(1);
            entity.salience = (entity.salience + 0.08).min(1.0);
            if !summary.trim().is_empty() && summary.len() > entity.summary.len() {
                entity.summary = summary.trim().to_owned();
            }
            for (k, v) in properties {
                entity.properties.insert(k, v);
            }
            let mut all_new_aliases = vec![clean_name.to_owned()];
            all_new_aliases.extend(aliases.iter().cloned());
            for alias in all_new_aliases {
                let norm = GraphEntity::normalize_mention(&alias);
                if !norm.is_empty() {
                    self.alias_to_entity.insert(norm.clone(), ent_id.clone());
                    if !entity
                        .aliases
                        .iter()
                        .any(|existing| GraphEntity::normalize_mention(existing) == norm)
                        && GraphEntity::normalize_mention(&entity.canonical_name) != norm
                    {
                        entity.aliases.push(alias.trim().to_owned());
                    }
                }
            }
            entity.content_digest =
                ContentDigest::compute_parts(&[entity.id.as_str(), &entity.canonical_name, &entity.summary]);
            return Ok(entity.clone());
        }

        let id = EntityId::from_canonical(kind.as_tag(), clean_name);
        let mut dedup_aliases = Vec::new();
        self.alias_to_entity.insert(norm_primary.clone(), id.clone());
        for alias in aliases {
            let norm = GraphEntity::normalize_mention(alias);
            if !norm.is_empty() && norm != norm_primary {
                self.alias_to_entity.insert(norm.clone(), id.clone());
                if !dedup_aliases
                    .iter()
                    .any(|a: &String| GraphEntity::normalize_mention(a) == norm)
                {
                    dedup_aliases.push(alias.trim().to_owned());
                }
            }
        }

        let clean_summary = summary.trim().to_owned();
        let digest = ContentDigest::compute_parts(&[id.as_str(), clean_name, &clean_summary]);
        let entity = GraphEntity {
            id: id.clone(),
            canonical_name: clean_name.to_owned(),
            aliases: dedup_aliases,
            kind,
            summary: clean_summary,
            properties,
            first_seen_ms: now,
            last_seen_ms: now,
            mention_count: 1,
            salience: 0.50,
            content_digest: digest,
        };
        self.entities.insert(id, entity.clone());
        Ok(entity)
    }

    /// Restores a complete `GraphEntity` (e.g. from SQLite) and indexes all its aliases.
    pub fn restore_entity(&mut self, entity: GraphEntity) {
        let norm = GraphEntity::normalize_mention(&entity.canonical_name);
        if !norm.is_empty() {
            self.alias_to_entity.insert(norm, entity.id.clone());
        }
        for alias in &entity.aliases {
            let na = GraphEntity::normalize_mention(alias);
            if !na.is_empty() {
                self.alias_to_entity.insert(na, entity.id.clone());
            }
        }
        self.entities.insert(entity.id.clone(), entity);
    }

    /// Records a provenance `GraphEpisode` into the Knowledge Graph.
    pub fn record_episode(
        &mut self,
        session_id: Option<SessionId>,
        recall_entry_id: Option<RecallEntryId>,
        source_kind: EpisodeSourceKind,
        raw_text: impl Into<String>,
        reference_time_ms: i64,
        recorded_at_ms: Option<i64>,
    ) -> GraphEpisode {
        let id = EpisodeId::generate();
        let tx_ms = recorded_at_ms.unwrap_or_else(current_epoch_ms);
        let ep = GraphEpisode {
            id: id.clone(),
            session_id,
            recall_entry_id,
            source_kind,
            raw_text: raw_text.into(),
            reference_time_ms,
            recorded_at_ms: tx_ms,
            extracted_entities: Vec::new(),
            asserted_facts: Vec::new(),
        };
        self.episodes.insert(id, ep.clone());
        ep
    }

    pub fn restore_episode(&mut self, episode: GraphEpisode) {
        self.episodes.insert(episode.id.clone(), episode);
    }

    /// Asserts a bi-temporal fact edge, performing automatic deduplication, functional predicate
    /// superseding, and polarity-contradiction temporal invalidation.
    pub fn assert_fact(
        &mut self,
        input: NewFactAssertion,
    ) -> Result<FactUpsertOutcome, CognitiveMemoryError> {
        if !self.entities.contains_key(&input.subject_id) {
            return Err(CognitiveMemoryError::Validation(format!(
                "fact subject entity '{}' does not exist",
                input.subject_id
            )));
        }
        if let FactObject::Entity(obj_id) = &input.object
            && !self.entities.contains_key(obj_id)
        {
            return Err(CognitiveMemoryError::Validation(format!(
                "fact object entity '{}' does not exist",
                obj_id
            )));
        }

        let norm_pred = normalize_predicate(&input.predicate);
        if norm_pred.is_empty() {
            return Err(CognitiveMemoryError::Validation(
                "fact predicate must not be empty".to_owned(),
            ));
        }

        let recorded_at_ms = input.recorded_at_ms.unwrap_or_else(current_epoch_ms);
        let temporal = BiTemporalInterval {
            valid_from_ms: input.valid_from_ms,
            valid_until_ms: input.valid_until_ms,
            recorded_at_ms,
            invalidated_at_ms: None,
        };
        temporal.validate()?;

        let new_obj_key = input.object.canonical_key();
        let existing_outgoing: Vec<FactAssertionId> = self
            .outgoing_by_subject
            .get(&input.subject_id)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();

        // 1. Check for identical active assertion -> reinforce confidence & append provenance
        for fid in &existing_outgoing {
            if let Some(existing) = self.facts.get_mut(fid)
                && existing.temporal.is_transaction_active()
                && existing.predicate == norm_pred
                && existing.object.canonical_key() == new_obj_key
                && existing.polarity == input.polarity
            {
                existing.confidence =
                    1.0 - (1.0 - existing.confidence) * (1.0 - input.confidence * 0.5);
                existing.weight = (existing.weight + input.weight * 0.35).min(10.0);
                if let Some(ep_id) = &input.episode_id
                    && !existing.provenance_episodes.contains(ep_id)
                {
                    existing.provenance_episodes.push(ep_id.clone());
                }
                for (k, v) in input.properties {
                    existing.properties.insert(k, v);
                }
                let updated = existing.clone();
                if let Some(ep_id) = &input.episode_id
                    && let Some(ep) = self.episodes.get_mut(ep_id)
                    && !ep.asserted_facts.contains(&updated.id)
                {
                    ep.asserted_facts.push(updated.id.clone());
                }
                return Ok(FactUpsertOutcome {
                    assertion: updated,
                    reinforced_existing: true,
                    superseded_fact_ids: Vec::new(),
                });
            }
        }

        // 2. Identify active conflicting assertions to temporally supersede:
        //    - Same (subject, predicate, object) with opposite FactPolarity, OR
        //    - FunctionalSingle predicate with a different object whose validity overlaps `valid_from_ms`.
        let mut to_supersede = Vec::new();
        for fid in &existing_outgoing {
            if let Some(existing) = self.facts.get(fid) {
                if !existing.temporal.is_transaction_active() || existing.predicate != norm_pred {
                    continue;
                }
                let same_object = existing.object.canonical_key() == new_obj_key;
                let opposite_polarity = same_object && existing.polarity != input.polarity;
                let functional_conflict = !same_object
                    && (input.cardinality == PredicateCardinality::FunctionalSingle
                        || existing.cardinality == PredicateCardinality::FunctionalSingle)
                    && existing.polarity == FactPolarity::Affirmative
                    && input.polarity == FactPolarity::Affirmative
                    && existing
                        .temporal
                        .valid_until_ms
                        .is_none_or(|until| until > input.valid_from_ms);

                if opposite_polarity || functional_conflict {
                    to_supersede.push(fid.clone());
                }
            }
        }

        let new_id = FactAssertionId::generate();
        let mut superseded_fact_ids = Vec::new();
        let primary_prior = to_supersede.first().cloned();

        for old_id in to_supersede {
            if let Some(old_fact) = self.facts.get_mut(&old_id) {
                let capped_valid_until = input.valid_from_ms.max(old_fact.temporal.valid_from_ms);
                if old_fact.temporal.valid_until_ms.is_none()
                    || old_fact.temporal.valid_until_ms > Some(capped_valid_until)
                {
                    old_fact.temporal.valid_until_ms = Some(capped_valid_until);
                }
                old_fact.temporal.invalidated_at_ms =
                    Some(recorded_at_ms.max(old_fact.temporal.recorded_at_ms));
                old_fact.superseded_by_id = Some(new_id.clone());
                superseded_fact_ids.push(old_id);
            }
        }

        let mut provenance = Vec::new();
        if let Some(ep_id) = input.episode_id.clone() {
            provenance.push(ep_id.clone());
            if let Some(ep) = self.episodes.get_mut(&ep_id) {
                if !ep.extracted_entities.contains(&input.subject_id) {
                    ep.extracted_entities.push(input.subject_id.clone());
                }
                if let FactObject::Entity(obj_ent) = &input.object
                    && !ep.extracted_entities.contains(obj_ent)
                {
                    ep.extracted_entities.push(obj_ent.clone());
                }
                ep.asserted_facts.push(new_id.clone());
            }
        }

        let assertion = FactAssertion {
            id: new_id.clone(),
            subject_id: input.subject_id,
            predicate: norm_pred,
            object: input.object,
            polarity: input.polarity,
            cardinality: input.cardinality,
            confidence: input.confidence.clamp(0.0, 1.0),
            weight: input.weight.max(0.01),
            temporal,
            provenance_episodes: provenance,
            supersedes_id: primary_prior,
            superseded_by_id: None,
            properties: input.properties,
        };

        self.index_fact(assertion.clone());
        Ok(FactUpsertOutcome {
            assertion,
            reinforced_existing: false,
            superseded_fact_ids,
        })
    }

    /// Restores a persisted `FactAssertion` and populates adjacency indexes.
    pub fn restore_fact(&mut self, fact: FactAssertion) {
        self.index_fact(fact);
    }

    fn index_fact(&mut self, fact: FactAssertion) {
        let fid = fact.id.clone();
        self.outgoing_by_subject
            .entry(fact.subject_id.clone())
            .or_default()
            .insert(fid.clone());
        if let FactObject::Entity(obj_id) = &fact.object {
            self.incoming_by_object
                .entry(obj_id.clone())
                .or_default()
                .insert(fid.clone());
        }
        self.facts_by_predicate
            .entry(fact.predicate.clone())
            .or_default()
            .insert(fid.clone());
        self.facts.insert(fid, fact);
    }

    /// Explicitly invalidates an active fact assertion at `valid_until_ms` and `invalidated_at_ms`.
    pub fn invalidate_fact(
        &mut self,
        fact_id: &FactAssertionId,
        valid_until_ms: i64,
        invalidated_at_ms: Option<i64>,
    ) -> Result<FactAssertion, CognitiveMemoryError> {
        let fact = self
            .facts
            .get_mut(fact_id)
            .ok_or_else(|| CognitiveMemoryError::Validation(format!("fact '{fact_id}' not found")))?;
        let tx_ms = invalidated_at_ms.unwrap_or_else(current_epoch_ms);
        fact.temporal.valid_until_ms = Some(valid_until_ms.max(fact.temporal.valid_from_ms));
        fact.temporal.invalidated_at_ms = Some(tx_ms.max(fact.temporal.recorded_at_ms));
        Ok(fact.clone())
    }

    /// Returns all incident facts (outgoing + incoming) for `entity_id`, optionally restricted to
    /// transaction-active assertions.
    pub fn incident_facts(&self, entity_id: &EntityId, active_only: bool) -> Vec<&FactAssertion> {
        let mut ids = BTreeSet::new();
        if let Some(out) = self.outgoing_by_subject.get(entity_id) {
            ids.extend(out.iter().cloned());
        }
        if let Some(inc) = self.incoming_by_object.get(entity_id) {
            ids.extend(inc.iter().cloned());
        }
        ids.into_iter()
            .filter_map(|id| self.facts.get(&id))
            .filter(|f| !active_only || f.temporal.is_transaction_active())
            .collect()
    }

    /// Outgoing facts from `subject_id`, optionally filtered by normalized `predicate`.
    pub fn outgoing_facts(
        &self,
        subject_id: &EntityId,
        predicate_filter: Option<&str>,
        active_only: bool,
    ) -> Vec<&FactAssertion> {
        let norm_filter = predicate_filter.map(normalize_predicate);
        let Some(ids) = self.outgoing_by_subject.get(subject_id) else {
            return Vec::new();
        };
        ids.iter()
            .filter_map(|id| self.facts.get(id))
            .filter(|f| !active_only || f.temporal.is_transaction_active())
            .filter(|f| {
                norm_filter
                    .as_deref()
                    .is_none_or(|target| f.predicate == target)
            })
            .collect()
    }

    /// Bi-temporal point-in-time query: returns all facts incident on `entity_id` that were
    /// valid in the real world at `valid_at_ms` AND believed active at transaction time `known_as_of_tx_ms`.
    pub fn query_entity_as_of(
        &self,
        entity_id: &EntityId,
        valid_at_ms: i64,
        known_as_of_tx_ms: i64,
    ) -> Vec<&FactAssertion> {
        self.incident_facts(entity_id, false)
            .into_iter()
            .filter(|f| f.temporal.was_believed_true_at(valid_at_ms, known_as_of_tx_ms))
            .collect()
    }

    /// Reconstructs the chronological superseding chain (`oldest -> ... -> newest`) containing `fact_id`.
    pub fn fact_superseding_lineage(&self, fact_id: &FactAssertionId) -> Vec<&FactAssertion> {
        let Some(start) = self.facts.get(fact_id) else {
            return Vec::new();
        };
        let mut visited = BTreeSet::new();
        let mut head = start;
        visited.insert(head.id.clone());
        while let Some(prev_id) = &head.supersedes_id {
            if visited.contains(prev_id) {
                break;
            }
            if let Some(prev) = self.facts.get(prev_id) {
                visited.insert(prev.id.clone());
                head = prev;
            } else {
                break;
            }
        }

        let mut chain = vec![head];
        let mut walk_visited = BTreeSet::new();
        walk_visited.insert(head.id.clone());
        let mut cursor = head;
        while let Some(next_id) = &cursor.superseded_by_id {
            if walk_visited.contains(next_id) {
                break;
            }
            if let Some(next) = self.facts.get(next_id) {
                walk_visited.insert(next.id.clone());
                chain.push(next);
                cursor = next;
            } else {
                break;
            }
        }
        chain
    }

    /// Extracts an induced `k`-hop ego-subgraph around `seeds`, optionally evaluated at a
    /// bi-temporal `(valid_at_ms, known_as_of_tx_ms)` coordinate.
    pub fn extract_ego_subgraph(
        &self,
        seeds: &[EntityId],
        max_hops: usize,
        bitemporal_as_of: Option<(i64, i64)>,
    ) -> SubgraphView {
        let mut visited_entities = BTreeSet::new();
        let mut collected_facts = BTreeSet::new();
        let mut queue: VecDeque<(EntityId, usize)> = VecDeque::new();

        for seed in seeds {
            if self.entities.contains_key(seed) && visited_entities.insert(seed.clone()) {
                queue.push_back((seed.clone(), 0));
            }
        }

        while let Some((curr_ent, depth)) = queue.pop_front() {
            let candidates = match bitemporal_as_of {
                Some((v_ms, tx_ms)) => self.query_entity_as_of(&curr_ent, v_ms, tx_ms),
                None => self.incident_facts(&curr_ent, true),
            };

            for fact in candidates {
                if depth < max_hops {
                    collected_facts.insert(fact.id.clone());
                    let mut neighbors = vec![fact.subject_id.clone()];
                    if let FactObject::Entity(obj_ent) = &fact.object {
                        neighbors.push(obj_ent.clone());
                    }
                    for nb in neighbors {
                        if visited_entities.insert(nb.clone()) {
                            queue.push_back((nb, depth + 1));
                        }
                    }
                } else if fact
                    .object
                    .entity_id()
                    .is_none_or(|obj| visited_entities.contains(obj))
                    && visited_entities.contains(&fact.subject_id)
                {
                    collected_facts.insert(fact.id.clone());
                }
            }
        }

        let entities = visited_entities
            .into_iter()
            .filter_map(|id| self.entities.get(&id).cloned())
            .collect();
        let facts = collected_facts
            .into_iter()
            .filter_map(|id| self.facts.get(&id).cloned())
            .collect();
        SubgraphView { entities, facts }
    }

    /// Merges `duplicate_id` into `primary_id`, rewriting all incident fact assertions and aliases.
    pub fn merge_entities(
        &mut self,
        primary_id: &EntityId,
        duplicate_id: &EntityId,
    ) -> Result<GraphEntity, CognitiveMemoryError> {
        if primary_id == duplicate_id {
            return self
                .entities
                .get(primary_id)
                .cloned()
                .ok_or_else(|| CognitiveMemoryError::Validation("entity not found".to_owned()));
        }
        let dup = self
            .entities
            .remove(duplicate_id)
            .ok_or_else(|| CognitiveMemoryError::Validation(format!("duplicate entity '{duplicate_id}' not found")))?;
        if !self.entities.contains_key(primary_id) {
            self.entities.insert(duplicate_id.clone(), dup);
            return Err(CognitiveMemoryError::Validation(format!(
                "primary entity '{primary_id}' not found"
            )));
        }

        // Redirect alias table
        for (_, target) in self.alias_to_entity.iter_mut() {
            if target == duplicate_id {
                *target = primary_id.clone();
            }
        }

        // Redirect outgoing and incoming facts
        if let Some(out_ids) = self.outgoing_by_subject.remove(duplicate_id) {
            for fid in out_ids {
                if let Some(f) = self.facts.get_mut(&fid) {
                    f.subject_id = primary_id.clone();
                }
                self.outgoing_by_subject
                    .entry(primary_id.clone())
                    .or_default()
                    .insert(fid);
            }
        }
        if let Some(in_ids) = self.incoming_by_object.remove(duplicate_id) {
            for fid in in_ids {
                if let Some(f) = self.facts.get_mut(&fid)
                    && matches!(&f.object, FactObject::Entity(eid) if eid == duplicate_id)
                {
                    f.object = FactObject::Entity(primary_id.clone());
                }
                self.incoming_by_object
                    .entry(primary_id.clone())
                    .or_default()
                    .insert(fid);
            }
        }

        let primary = self.entities.get_mut(primary_id).unwrap();
        primary.first_seen_ms = primary.first_seen_ms.min(dup.first_seen_ms);
        primary.last_seen_ms = primary.last_seen_ms.max(dup.last_seen_ms);
        primary.mention_count = primary.mention_count.saturating_add(dup.mention_count);
        primary.salience = primary.salience.max(dup.salience);
        if !primary.aliases.contains(&dup.canonical_name) {
            primary.aliases.push(dup.canonical_name);
        }
        for a in dup.aliases {
            if !primary.aliases.contains(&a) {
                primary.aliases.push(a);
            }
        }
        for (k, v) in dup.properties {
            primary.properties.entry(k).or_insert(v);
        }
        Ok(primary.clone())
    }
}

pub fn normalize_predicate(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|ch| {
            if ch.is_whitespace() || ch == '-' {
                '_'
            } else {
                ch.to_ascii_lowercase()
            }
        })
        .collect::<String>()
        .split('_')
        .filter(|seg| !seg.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}
