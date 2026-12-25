//! Domain types for the Graphiti-style Bi-Temporal Property Knowledge Graph:
//! `GraphEntity`, `GraphEpisode`, `FactAssertion`, `BiTemporalInterval`, `PropertyValue`,
//! and `CommunitySummary`.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::types::{
    CognitiveMemoryError, ContentDigest, RecallEntryId, SessionId, current_epoch_ms,
};

/// Strongly typed identifier for a Knowledge Graph entity node.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EntityId(pub String);

impl EntityId {
    pub fn generate() -> Self {
        Self(format!("ent_{}", Uuid::now_v7().simple()))
    }

    pub fn from_canonical(kind_tag: &str, canonical_name: &str) -> Self {
        let key = format!(
            "{}:{}",
            kind_tag.trim().to_lowercase(),
            canonical_name.trim().to_lowercase()
        );
        let digest = ContentDigest::compute_str(&key);
        Self(format!("ent_{}", &digest.as_hex()[..20]))
    }

    pub fn from_raw(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EntityId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Strongly typed identifier for an ingested Knowledge Graph episode.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EpisodeId(pub String);

impl EpisodeId {
    pub fn generate() -> Self {
        Self(format!("ep_{}", Uuid::now_v7().simple()))
    }

    pub fn from_raw(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EpisodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Strongly typed identifier for a bi-temporal relational or attribute assertion edge.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FactAssertionId(pub String);

impl FactAssertionId {
    pub fn generate() -> Self {
        Self(format!("fact_{}", Uuid::now_v7().simple()))
    }

    pub fn from_raw(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FactAssertionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Strongly typed identifier for a detected topological community in the Knowledge Graph.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CommunityId(pub String);

impl CommunityId {
    pub fn from_index(level: u8, idx: usize) -> Self {
        Self(format!("comm_l{level}_{idx:04}"))
    }

    pub fn from_raw(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CommunityId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Ontology category of a Knowledge Graph `GraphEntity`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    Person,
    Organization,
    Project,
    SoftwareComponent,
    Location,
    Preference,
    Concept,
    Tool,
    Event,
    Custom(String),
}

impl EntityKind {
    pub fn as_tag(&self) -> &str {
        match self {
            Self::Person => "person",
            Self::Organization => "organization",
            Self::Project => "project",
            Self::SoftwareComponent => "software_component",
            Self::Location => "location",
            Self::Preference => "preference",
            Self::Concept => "concept",
            Self::Tool => "tool",
            Self::Event => "event",
            Self::Custom(s) => s.as_str(),
        }
    }

    pub fn from_tag(tag: &str) -> Self {
        match tag {
            "person" => Self::Person,
            "organization" => Self::Organization,
            "project" => Self::Project,
            "software_component" => Self::SoftwareComponent,
            "location" => Self::Location,
            "preference" => Self::Preference,
            "concept" => Self::Concept,
            "tool" => Self::Tool,
            "event" => Self::Event,
            other => Self::Custom(other.to_owned()),
        }
    }
}

/// Dynamically typed property value attached to graph entities or relational assertions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v", rename_all = "snake_case")]
pub enum PropertyValue {
    Text(String),
    Integer(i64),
    Float(f64),
    Boolean(bool),
    List(Vec<String>),
    Json(serde_json::Value),
}

impl PropertyValue {
    pub fn as_display_string(&self) -> String {
        match self {
            Self::Text(s) => s.clone(),
            Self::Integer(i) => i.to_string(),
            Self::Float(v) => format!("{v:.4}"),
            Self::Boolean(b) => b.to_string(),
            Self::List(items) => items.join(", "),
            Self::Json(val) => val.to_string(),
        }
    }
}

pub type PropertyMap = BTreeMap<String, PropertyValue>;

/// Node in the Graphiti-style Property Knowledge Graph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphEntity {
    pub id: EntityId,
    pub canonical_name: String,
    pub aliases: Vec<String>,
    pub kind: EntityKind,
    pub summary: String,
    pub properties: PropertyMap,
    pub first_seen_ms: i64,
    pub last_seen_ms: i64,
    pub mention_count: u32,
    pub salience: f64,
    pub content_digest: ContentDigest,
}

impl GraphEntity {
    /// Normalizes a raw surface mention for deterministic alias lookup.
    pub fn normalize_mention(name: &str) -> String {
        name.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .to_lowercase()
    }
}

/// Provenance category of a `GraphEpisode` that produced entity/fact assertions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeSourceKind {
    ConversationTurn,
    DocumentSection,
    ToolObservation,
    UserExplicitCorrection,
    SleepReflection,
}

impl EpisodeSourceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ConversationTurn => "conversation_turn",
            Self::DocumentSection => "document_section",
            Self::ToolObservation => "tool_observation",
            Self::UserExplicitCorrection => "user_explicit_correction",
            Self::SleepReflection => "sleep_reflection",
        }
    }

    pub fn from_tag(tag: &str) -> Self {
        match tag {
            "document_section" => Self::DocumentSection,
            "tool_observation" => Self::ToolObservation,
            "user_explicit_correction" => Self::UserExplicitCorrection,
            "sleep_reflection" => Self::SleepReflection,
            _ => Self::ConversationTurn,
        }
    }
}

/// Raw provenance episode linking Knowledge Graph extractions back to episodic Recall turns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphEpisode {
    pub id: EpisodeId,
    pub session_id: Option<SessionId>,
    pub recall_entry_id: Option<RecallEntryId>,
    pub source_kind: EpisodeSourceKind,
    pub raw_text: String,
    /// Real-world event reference timestamp (`t_valid`).
    pub reference_time_ms: i64,
    /// System ingestion transaction timestamp (`t_tx`).
    pub recorded_at_ms: i64,
    pub extracted_entities: Vec<EntityId>,
    pub asserted_facts: Vec<FactAssertionId>,
}

/// Graphiti Bi-Temporal Interval tracking both real-world validity (`[valid_from_ms, valid_until_ms)`)
/// and knowledge-base transaction lifecycle (`[recorded_at_ms, invalidated_at_ms)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BiTemporalInterval {
    pub valid_from_ms: i64,
    pub valid_until_ms: Option<i64>,
    pub recorded_at_ms: i64,
    pub invalidated_at_ms: Option<i64>,
}

impl BiTemporalInterval {
    pub fn active_from(valid_from_ms: i64, recorded_at_ms: i64) -> Self {
        Self {
            valid_from_ms,
            valid_until_ms: None,
            recorded_at_ms,
            invalidated_at_ms: None,
        }
    }

    pub fn validate(&self) -> Result<(), CognitiveMemoryError> {
        if let Some(until) = self.valid_until_ms
            && until < self.valid_from_ms
        {
            return Err(CognitiveMemoryError::InvalidTemporalWindow {
                start_ms: self.valid_from_ms,
                end_ms: until,
            });
        }
        if let Some(inv) = self.invalidated_at_ms
            && inv < self.recorded_at_ms
        {
            return Err(CognitiveMemoryError::InvalidTemporalWindow {
                start_ms: self.recorded_at_ms,
                end_ms: inv,
            });
        }
        Ok(())
    }

    /// True if this assertion has not been superseded or retracted in transaction time.
    pub fn is_transaction_active(&self) -> bool {
        self.invalidated_at_ms.is_none()
    }

    /// True if this assertion is transaction-active AND valid in the real world at `valid_at_ms`.
    pub fn is_currently_valid_at(&self, valid_at_ms: i64) -> bool {
        if !self.is_transaction_active() {
            return false;
        }
        self.contains_valid_time(valid_at_ms)
    }

    /// Checks whether `valid_at_ms` falls within `[valid_from_ms, valid_until_ms)`.
    pub fn contains_valid_time(&self, valid_at_ms: i64) -> bool {
        if valid_at_ms < self.valid_from_ms {
            return false;
        }
        if let Some(until) = self.valid_until_ms
            && valid_at_ms >= until
        {
            return false;
        }
        true
    }

    /// Bi-temporal point-in-time travel predicate:
    /// Returns true iff the fact was valid in the real world at `valid_at_ms` AND was believed
    /// to be active in the database at transaction time `known_as_of_tx_ms`.
    pub fn was_believed_true_at(&self, valid_at_ms: i64, known_as_of_tx_ms: i64) -> bool {
        if known_as_of_tx_ms < self.recorded_at_ms {
            return false;
        }
        if let Some(inv) = self.invalidated_at_ms
            && known_as_of_tx_ms >= inv
        {
            return false;
        }
        self.contains_valid_time(valid_at_ms)
    }
}

/// Truth polarity of a `FactAssertion`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactPolarity {
    Affirmative,
    Negated,
}

impl FactPolarity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Affirmative => "affirmative",
            Self::Negated => "negated",
        }
    }

    pub fn from_tag(tag: &str) -> Self {
        match tag {
            "negated" => Self::Negated,
            _ => Self::Affirmative,
        }
    }
}

/// Cardinality semantics governing automatic temporal invalidation when a new value arrives
/// for `(subject, predicate)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PredicateCardinality {
    /// Single-valued functional predicate (e.g., `lives_in`, `timezone`, `current_employer`):
    /// asserting a new distinct object automatically supersedes and caps `valid_until_ms` on
    /// conflicting active assertions for `(subject, predicate)`.
    FunctionalSingle,
    /// Multi-valued predicate (e.g., `speaks_language`, `uses_tool`, `collaborates_with`):
    /// multiple distinct objects remain simultaneously valid unless explicitly negated/invalidated.
    MultiValued,
}

impl PredicateCardinality {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FunctionalSingle => "functional_single",
            Self::MultiValued => "multi_valued",
        }
    }

    pub fn from_tag(tag: &str) -> Self {
        match tag {
            "functional_single" => Self::FunctionalSingle,
            _ => Self::MultiValued,
        }
    }
}

/// Target object of a `FactAssertion` (either another `GraphEntity` relation or a typed literal).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "target_kind", content = "target_val", rename_all = "snake_case")]
pub enum FactObject {
    Entity(EntityId),
    Literal(PropertyValue),
}

impl FactObject {
    pub fn entity_id(&self) -> Option<&EntityId> {
        match self {
            Self::Entity(id) => Some(id),
            Self::Literal(_) => None,
        }
    }

    pub fn canonical_key(&self) -> String {
        match self {
            Self::Entity(id) => format!("ent:{}", id.as_str()),
            Self::Literal(lit) => format!("lit:{}", lit.as_display_string().trim().to_lowercase()),
        }
    }
}

/// Directed bi-temporal relational or property edge in the Knowledge Graph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FactAssertion {
    pub id: FactAssertionId,
    pub subject_id: EntityId,
    pub predicate: String,
    pub object: FactObject,
    pub polarity: FactPolarity,
    pub cardinality: PredicateCardinality,
    pub confidence: f64,
    pub weight: f64,
    pub temporal: BiTemporalInterval,
    pub provenance_episodes: Vec<EpisodeId>,
    pub supersedes_id: Option<FactAssertionId>,
    pub superseded_by_id: Option<FactAssertionId>,
    pub properties: PropertyMap,
}

/// Input specification for asserting a bi-temporal fact into `BiTemporalKnowledgeGraph`.
#[derive(Debug, Clone)]
pub struct NewFactAssertion {
    pub subject_id: EntityId,
    pub predicate: String,
    pub object: FactObject,
    pub polarity: FactPolarity,
    pub cardinality: PredicateCardinality,
    pub confidence: f64,
    pub weight: f64,
    pub valid_from_ms: i64,
    pub valid_until_ms: Option<i64>,
    pub recorded_at_ms: Option<i64>,
    pub episode_id: Option<EpisodeId>,
    pub properties: PropertyMap,
}

impl NewFactAssertion {
    pub fn relation(
        subject_id: EntityId,
        predicate: impl Into<String>,
        object_entity: EntityId,
        valid_from_ms: i64,
    ) -> Self {
        Self {
            subject_id,
            predicate: predicate.into(),
            object: FactObject::Entity(object_entity),
            polarity: FactPolarity::Affirmative,
            cardinality: PredicateCardinality::MultiValued,
            confidence: 0.85,
            weight: 1.0,
            valid_from_ms,
            valid_until_ms: None,
            recorded_at_ms: None,
            episode_id: None,
            properties: PropertyMap::new(),
        }
    }

    pub fn functional_relation(
        subject_id: EntityId,
        predicate: impl Into<String>,
        object_entity: EntityId,
        valid_from_ms: i64,
    ) -> Self {
        let mut s = Self::relation(subject_id, predicate, object_entity, valid_from_ms);
        s.cardinality = PredicateCardinality::FunctionalSingle;
        s
    }

    pub fn functional_literal(
        subject_id: EntityId,
        predicate: impl Into<String>,
        value: PropertyValue,
        valid_from_ms: i64,
    ) -> Self {
        Self {
            subject_id,
            predicate: predicate.into(),
            object: FactObject::Literal(value),
            polarity: FactPolarity::Affirmative,
            cardinality: PredicateCardinality::FunctionalSingle,
            confidence: 0.85,
            weight: 1.0,
            valid_from_ms,
            valid_until_ms: None,
            recorded_at_ms: None,
            episode_id: None,
            properties: PropertyMap::new(),
        }
    }

    pub fn with_confidence(mut self, confidence: f64) -> Self {
        self.confidence = confidence.clamp(0.0, 1.0);
        self
    }

    pub fn with_weight(mut self, weight: f64) -> Self {
        self.weight = weight.max(0.01);
        self
    }

    pub fn with_polarity(mut self, polarity: FactPolarity) -> Self {
        self.polarity = polarity;
        self
    }

    pub fn with_recorded_at(mut self, recorded_at_ms: i64) -> Self {
        self.recorded_at_ms = Some(recorded_at_ms);
        self
    }

    pub fn with_episode(mut self, episode_id: EpisodeId) -> Self {
        self.episode_id = Some(episode_id);
        self
    }
}

/// Summary descriptor produced by Label Propagation / Louvain community detection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommunitySummary {
    pub id: CommunityId,
    pub level: u8,
    pub member_entities: Vec<EntityId>,
    pub hub_entities: Vec<EntityId>,
    pub dominant_predicates: Vec<String>,
    pub internal_edge_weight: f64,
    pub modularity_contribution: f64,
    pub summary_markdown: String,
    pub generated_at_ms: i64,
}

impl CommunitySummary {
    pub fn new_empty(id: CommunityId, level: u8) -> Self {
        Self {
            id,
            level,
            member_entities: Vec::new(),
            hub_entities: Vec::new(),
            dominant_predicates: Vec::new(),
            internal_edge_weight: 0.0,
            modularity_contribution: 0.0,
            summary_markdown: String::new(),
            generated_at_ms: current_epoch_ms(),
        }
    }
}
