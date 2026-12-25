//! Google Agent2Agent (A2A) `AgentCard` (`/.well-known/agent.json`), capability/skill
//! advertisement, security scheme descriptors, MIME negotiation, and discovery directory.

use std::collections::{BTreeMap, HashMap};

use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::a2a_swarm::error::{A2aError, A2aResult, epoch_ms_now};

/// Canonical well-known discovery endpoint path per the Google A2A specification.
pub const WELL_KNOWN_AGENT_CARD_PATH: &str = "/.well-known/agent.json";

/// Alternate well-known alias supported by A2A v0.2+ servers.
pub const WELL_KNOWN_AGENT_CARD_ALT_PATH: &str = "/.well-known/agent-card.json";

/// Default protocol version advertised by A2A agents in this runtime.
pub const DEFAULT_A2A_PROTOCOL_VERSION: &str = "0.2.5";

/// Organization or service operator metadata advertised inside an [`AgentCard`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProvider {
    /// Human-readable organization or team name.
    pub organization: String,
    /// Canonical homepage or documentation URL for the provider.
    pub url: String,
}

impl AgentProvider {
    /// Creates a new provider descriptor.
    pub fn new(organization: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            organization: organization.into(),
            url: url.into(),
        }
    }
}

/// Optional protocol extension advertised by an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentExtension {
    /// Globally unique URI identifying the extension specification.
    pub uri: String,
    /// Human-readable summary of what the extension adds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// If true, clients MUST understand this extension to interact with the agent.
    #[serde(default)]
    pub required: bool,
    /// Extension-specific configuration parameters.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, serde_json::Value>,
}

/// Transport and protocol feature flags supported by an A2A agent.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    /// Whether the agent supports Server-Sent Events (`tasks/sendSubscribe` / `message/stream`).
    #[serde(default)]
    pub streaming: bool,
    /// Whether the agent can push task updates to client-registered HTTPS/HTTP webhooks.
    #[serde(default)]
    pub push_notifications: bool,
    /// Whether the agent records and exposes `stateTransitionHistory` on tasks.
    #[serde(default)]
    pub state_transition_history: bool,
    /// Optional extension specs implemented by the agent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<AgentExtension>,
}

impl AgentCapabilities {
    /// Enables all standard A2A capabilities (streaming, push notifications, state history).
    pub fn full() -> Self {
        Self {
            streaming: true,
            push_notifications: true,
            state_transition_history: true,
            extensions: Vec::new(),
        }
    }
}

/// Concrete capability or domain skill advertised by an [`AgentCard`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSkill {
    /// Stable machine-readable identifier unique within the card (e.g., `"code-review"`).
    pub id: String,
    /// Display title of the skill.
    pub name: String,
    /// Detailed explanation helping orchestrators and LLMs decide when to delegate to this skill.
    pub description: String,
    /// Categorization keywords for discovery filtering and capability routing.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Representative user prompts or utterance examples demonstrating the skill.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub examples: Vec<String>,
    /// Skill-specific accepted MIME types overriding the card's `default_input_modes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_modes: Option<Vec<String>>,
    /// Skill-specific emitted MIME types overriding the card's `default_output_modes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_modes: Option<Vec<String>>,
}

impl AgentSkill {
    /// Starts constructing an [`AgentSkill`] with required fields.
    pub fn builder(
        id: impl Into<String>,
        name: impl Into<String>,
        description: impl Into<String>,
    ) -> AgentSkillBuilder {
        AgentSkillBuilder {
            skill: Self {
                id: id.into(),
                name: name.into(),
                description: description.into(),
                tags: Vec::new(),
                examples: Vec::new(),
                input_modes: None,
                output_modes: None,
            },
        }
    }

    /// Checks whether this skill matches a case-insensitive tag or keyword query.
    pub fn matches_tag(&self, tag: &str) -> bool {
        let needle = tag.trim();
        if needle.is_empty() {
            return true;
        }
        self.id.eq_ignore_ascii_case(needle)
            || self.tags.iter().any(|t| t.eq_ignore_ascii_case(needle))
    }
}

/// Fluent builder for [`AgentSkill`].
#[derive(Debug, Clone)]
pub struct AgentSkillBuilder {
    skill: AgentSkill,
}

impl AgentSkillBuilder {
    /// Appends searchable skill tags.
    pub fn tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.skill.tags.extend(tags.into_iter().map(Into::into));
        self
    }

    /// Appends example invocations.
    pub fn examples<I, S>(mut self, examples: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.skill
            .examples
            .extend(examples.into_iter().map(Into::into));
        self
    }

    /// Overrides accepted input MIME modes for this skill.
    pub fn input_modes<I, S>(mut self, modes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.skill.input_modes = Some(modes.into_iter().map(Into::into).collect());
        self
    }

    /// Overrides produced output MIME modes for this skill.
    pub fn output_modes<I, S>(mut self, modes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.skill.output_modes = Some(modes.into_iter().map(Into::into).collect());
        self
    }

    /// Finishes building the [`AgentSkill`].
    pub fn build(self) -> AgentSkill {
        self.skill
    }
}

/// Location where an API key credential is expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiKeyLocation {
    /// HTTP request header (e.g., `X-API-Key`).
    Header,
    /// URL query string parameter.
    Query,
    /// HTTP `Cookie` header entry.
    Cookie,
}

/// OAuth 2.0 authorization code flow metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthorizationCodeOAuthFlow {
    /// Authorization endpoint URL.
    pub authorization_url: String,
    /// Token exchange endpoint URL.
    pub token_url: String,
    /// Optional token refresh endpoint URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_url: Option<String>,
    /// Map of scope name to human-readable description.
    #[serde(default)]
    pub scopes: BTreeMap<String, String>,
}

/// OAuth 2.0 machine-to-machine client credentials flow metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientCredentialsOAuthFlow {
    /// Token issuance endpoint URL.
    pub token_url: String,
    /// Optional refresh endpoint URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_url: Option<String>,
    /// Map of scope name to human-readable description.
    #[serde(default)]
    pub scopes: BTreeMap<String, String>,
}

/// Supported OAuth 2.0 grant flows advertised inside [`SecurityScheme::OAuth2`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthFlows {
    /// Interactive user delegation via OAuth 2.0 Authorization Code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization_code: Option<AuthorizationCodeOAuthFlow>,
    /// Service-to-service delegation via OAuth 2.0 Client Credentials.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_credentials: Option<ClientCredentialsOAuthFlow>,
}

/// OpenAPI 3.1 / Google A2A compatible security scheme descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SecurityScheme {
    /// Static or rotated API key passed in header, query, or cookie.
    #[serde(rename = "apiKey", rename_all = "camelCase")]
    ApiKey {
        /// Parameter or header name (e.g., `"X-A2A-Key"`).
        name: String,
        /// Transport location (`header`, `query`, `cookie`).
        #[serde(rename = "in")]
        location: ApiKeyLocation,
        /// Optional developer notes.
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    /// HTTP `Authorization` scheme (`bearer` or `basic`).
    #[serde(rename = "http", rename_all = "camelCase")]
    Http {
        /// RFC 9110 authentication scheme name (`"bearer"`, `"basic"`).
        scheme: String,
        /// Optional token format hint (e.g., `"JWT"`).
        #[serde(skip_serializing_if = "Option::is_none")]
        bearer_format: Option<String>,
        /// Optional developer notes.
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    /// OAuth 2.0 security scheme with explicit flow endpoints and scopes.
    #[serde(rename = "oauth2", rename_all = "camelCase")]
    OAuth2 {
        /// Supported grant flows.
        flows: OAuthFlows,
        /// Optional developer notes.
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    /// OpenID Connect discovery URL security scheme.
    #[serde(rename = "openIdConnect", rename_all = "camelCase")]
    OpenIdConnect {
        /// OIDC `/.well-known/openid-configuration` endpoint URL.
        open_id_connect_url: String,
        /// Optional developer notes.
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    /// Mutual TLS client certificate authentication.
    #[serde(rename = "mutualTLS", rename_all = "camelCase")]
    MutualTls {
        /// Optional certificate authority or SAN policy description.
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
}

impl SecurityScheme {
    /// Convenience constructor for HTTP Bearer JWT authentication.
    pub fn bearer_jwt(description: Option<String>) -> Self {
        Self::Http {
            scheme: "bearer".to_owned(),
            bearer_format: Some("JWT".to_owned()),
            description,
        }
    }

    /// Convenience constructor for a header-carried API key.
    pub fn api_key_header(header_name: impl Into<String>) -> Self {
        Self::ApiKey {
            name: header_name.into(),
            location: ApiKeyLocation::Header,
            description: None,
        }
    }
}

/// Alternate transport binding endpoint advertised by an agent (JSONRPC, HTTP+JSON, gRPC).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInterface {
    /// Endpoint URL for this transport binding.
    pub url: String,
    /// Binding identifier (`"JSONRPC"`, `"HTTP+JSON"`, `"GRPC"`).
    pub transport: String,
}

/// Google A2A `AgentCard` served from `/.well-known/agent.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCard {
    /// Human-readable agent name.
    pub name: String,
    /// Concise summary of the agent's purpose and domain expertise.
    pub description: String,
    /// Primary JSON-RPC endpoint URL where A2A requests are sent.
    pub url: String,
    /// Semantic version of the agent implementation.
    pub version: String,
    /// Advertised A2A protocol specification version (defaults to `"0.2.5"`).
    #[serde(default = "default_protocol_version")]
    pub protocol_version: String,
    /// Optional operator / organization metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<AgentProvider>,
    /// Optional developer documentation URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub documentation_url: Option<String>,
    /// Optional icon URL for UI dashboards.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon_url: Option<String>,
    /// Protocol capabilities supported by this agent.
    #[serde(default)]
    pub capabilities: AgentCapabilities,
    /// Named security schemes keyed by scheme identifier.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub security_schemes: BTreeMap<String, SecurityScheme>,
    /// Disjunctive list of security requirement maps (each entry maps scheme ID -> required scopes).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub security: Vec<BTreeMap<String, Vec<String>>>,
    /// Default input MIME types accepted across all skills (e.g., `["text/plain", "application/json"]`).
    #[serde(default = "default_mime_modes")]
    pub default_input_modes: Vec<String>,
    /// Default output MIME types produced across all skills.
    #[serde(default = "default_mime_modes")]
    pub default_output_modes: Vec<String>,
    /// Concrete skills exposed by the agent.
    #[serde(default)]
    pub skills: Vec<AgentSkill>,
    /// Whether callers can invoke `agent/authenticatedExtendedCard` after authenticating.
    #[serde(default)]
    pub supports_authenticated_extended_card: bool,
    /// Optional additional transport interfaces.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_interfaces: Vec<AgentInterface>,
}

fn default_protocol_version() -> String {
    DEFAULT_A2A_PROTOCOL_VERSION.to_owned()
}

fn default_mime_modes() -> Vec<String> {
    vec!["text/plain".to_owned(), "application/json".to_owned()]
}

impl AgentCard {
    /// Starts building an [`AgentCard`] with required identity fields.
    pub fn builder(
        name: impl Into<String>,
        description: impl Into<String>,
        url: impl Into<String>,
        version: impl Into<String>,
    ) -> AgentCardBuilder {
        AgentCardBuilder {
            card: Self {
                name: name.into(),
                description: description.into(),
                url: url.into(),
                version: version.into(),
                protocol_version: default_protocol_version(),
                provider: None,
                documentation_url: None,
                icon_url: None,
                capabilities: AgentCapabilities::default(),
                security_schemes: BTreeMap::new(),
                security: Vec::new(),
                default_input_modes: default_mime_modes(),
                default_output_modes: default_mime_modes(),
                skills: Vec::new(),
                supports_authenticated_extended_card: false,
                additional_interfaces: Vec::new(),
            },
        }
    }

    /// Validates structural and semantic invariants of the [`AgentCard`].
    pub fn validate(&self) -> A2aResult<()> {
        if self.name.trim().is_empty() {
            return Err(A2aError::InvalidAgentCard(
                "agent card `name` must not be empty".to_owned(),
            ));
        }
        if self.version.trim().is_empty() {
            return Err(A2aError::InvalidAgentCard(
                "agent card `version` must not be empty".to_owned(),
            ));
        }
        let parsed = Url::parse(&self.url).map_err(|err| {
            A2aError::InvalidAgentCard(format!("invalid primary endpoint url `{}`: {err}", self.url))
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(A2aError::InvalidAgentCard(format!(
                "unsupported URL scheme `{}` in agent card",
                parsed.scheme()
            )));
        }
        if self.default_input_modes.is_empty() || self.default_output_modes.is_empty() {
            return Err(A2aError::InvalidAgentCard(
                "defaultInputModes and defaultOutputModes must each list at least one MIME type"
                    .to_owned(),
            ));
        }

        let mut seen_skills = std::collections::HashSet::with_capacity(self.skills.len());
        for skill in &self.skills {
            if skill.id.trim().is_empty() || skill.name.trim().is_empty() {
                return Err(A2aError::InvalidAgentCard(
                    "every skill must have a non-empty `id` and `name`".to_owned(),
                ));
            }
            if !seen_skills.insert(skill.id.as_str()) {
                return Err(A2aError::InvalidAgentCard(format!(
                    "duplicate skill id `{}` in agent card",
                    skill.id
                )));
            }
        }

        for req_group in &self.security {
            for scheme_id in req_group.keys() {
                if !self.security_schemes.contains_key(scheme_id) {
                    return Err(A2aError::InvalidAgentCard(format!(
                        "security requirement references undeclared scheme `{scheme_id}`"
                    )));
                }
            }
        }

        Ok(())
    }

    /// Returns the effective input MIME modes for a specific skill (or card defaults).
    pub fn effective_input_modes<'a>(&'a self, skill_id: Option<&str>) -> &'a [String] {
        if let Some(id) = skill_id
            && let Some(skill) = self.skills.iter().find(|s| s.id == id)
            && let Some(modes) = &skill.input_modes
        {
            return modes.as_slice();
        }
        &self.default_input_modes
    }

    /// Returns the effective output MIME modes for a specific skill (or card defaults).
    pub fn effective_output_modes<'a>(&'a self, skill_id: Option<&str>) -> &'a [String] {
        if let Some(id) = skill_id
            && let Some(skill) = self.skills.iter().find(|s| s.id == id)
            && let Some(modes) = &skill.output_modes
        {
            return modes.as_slice();
        }
        &self.default_output_modes
    }

    /// Checks whether a given input MIME type is accepted by the agent (or optional skill).
    pub fn accepts_input_mime(&self, mime: &str, skill_id: Option<&str>) -> bool {
        mime_matches_any(mime, self.effective_input_modes(skill_id))
    }

    /// Negotiates mutually supported output MIME types between client `accepted_output_modes`
    /// and the agent's advertised output modes.
    pub fn negotiate_output_modes(
        &self,
        client_accepted: &[String],
        skill_id: Option<&str>,
    ) -> A2aResult<Vec<String>> {
        let advertised = self.effective_output_modes(skill_id);
        if client_accepted.is_empty() {
            return Ok(advertised.to_vec());
        }
        let matched: Vec<String> = client_accepted
            .iter()
            .filter(|wanted| mime_matches_any(wanted, advertised))
            .cloned()
            .collect();
        if matched.is_empty() {
            return Err(A2aError::ContentTypeNotSupported {
                mime_type: client_accepted.join(", "),
            });
        }
        Ok(matched)
    }

    /// Finds all skills matching at least one tag or ID in `required_tags`.
    pub fn matching_skills(&self, required_tags: &[String]) -> Vec<&AgentSkill> {
        if required_tags.is_empty() {
            return self.skills.iter().collect();
        }
        self.skills
            .iter()
            .filter(|skill| required_tags.iter().all(|tag| skill.matches_tag(tag)))
            .collect()
    }
}

/// Checks MIME compatibility supporting wildcard subtypes (`text/*`, `*/*`) and stripping `; charset=...`.
pub fn mime_matches_any(candidate: &str, allowed: &[String]) -> bool {
    let base_candidate = candidate
        .split(';')
        .next()
        .unwrap_or(candidate)
        .trim()
        .to_ascii_lowercase();
    let (cand_type, cand_sub) = base_candidate.split_once('/').unwrap_or((&base_candidate, ""));

    for pattern in allowed {
        let base_pat = pattern
            .split(';')
            .next()
            .unwrap_or(pattern)
            .trim()
            .to_ascii_lowercase();
        if base_pat == "*/*" || base_pat == base_candidate {
            return true;
        }
        if let Some((pat_type, pat_sub)) = base_pat.split_once('/')
            && pat_type == cand_type
            && (pat_sub == "*" || cand_sub == "*")
        {
            return true;
        }
    }
    false
}

/// Fluent builder for validated [`AgentCard`] instances.
#[derive(Debug, Clone)]
pub struct AgentCardBuilder {
    card: AgentCard,
}

impl AgentCardBuilder {
    /// Sets the provider metadata.
    pub fn provider(mut self, organization: impl Into<String>, url: impl Into<String>) -> Self {
        self.card.provider = Some(AgentProvider::new(organization, url));
        self
    }

    /// Sets the protocol capability flags.
    pub fn capabilities(mut self, capabilities: AgentCapabilities) -> Self {
        self.card.capabilities = capabilities;
        self
    }

    /// Sets default accepted input MIME types.
    pub fn default_input_modes<I, S>(mut self, modes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.card.default_input_modes = modes.into_iter().map(Into::into).collect();
        self
    }

    /// Sets default emitted output MIME types.
    pub fn default_output_modes<I, S>(mut self, modes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.card.default_output_modes = modes.into_iter().map(Into::into).collect();
        self
    }

    /// Appends a single [`AgentSkill`].
    pub fn skill(mut self, skill: AgentSkill) -> Self {
        self.card.skills.push(skill);
        self
    }

    /// Registers a named [`SecurityScheme`] and optionally makes it required with `scopes`.
    pub fn security_scheme(
        mut self,
        scheme_id: impl Into<String>,
        scheme: SecurityScheme,
        required_scopes: Option<Vec<String>>,
    ) -> Self {
        let id = scheme_id.into();
        self.card.security_schemes.insert(id.clone(), scheme);
        if let Some(scopes) = required_scopes {
            let mut req = BTreeMap::new();
            req.insert(id, scopes);
            self.card.security.push(req);
        }
        self
    }

    /// Advertises support for `agent/authenticatedExtendedCard`.
    pub fn authenticated_extended_card(mut self, enabled: bool) -> Self {
        self.card.supports_authenticated_extended_card = enabled;
        self
    }

    /// Appends an alternate transport interface.
    pub fn additional_interface(
        mut self,
        url: impl Into<String>,
        transport: impl Into<String>,
    ) -> Self {
        self.card.additional_interfaces.push(AgentInterface {
            url: url.into(),
            transport: transport.into(),
        });
        self
    }

    /// Validates and builds the [`AgentCard`].
    pub fn build(self) -> A2aResult<AgentCard> {
        self.card.validate()?;
        Ok(self.card)
    }
}

/// Cached entry in an [`AgentCardDirectory`].
#[derive(Debug, Clone)]
struct CachedCardEntry {
    card: AgentCard,
    expires_at_ms: i64,
}

/// In-memory TTL discovery cache and capability directory of peer [`AgentCard`]s.
#[derive(Debug, Clone)]
pub struct AgentCardDirectory {
    ttl_ms: i64,
    entries: HashMap<String, CachedCardEntry>,
}

impl AgentCardDirectory {
    /// Creates a new directory with the specified cache TTL in milliseconds.
    pub fn new(ttl_ms: i64) -> Self {
        Self {
            ttl_ms: ttl_ms.max(1_000),
            entries: HashMap::new(),
        }
    }

    /// Registers or refreshes a validated [`AgentCard`] keyed by its primary URL.
    pub fn upsert(&mut self, card: AgentCard) -> A2aResult<()> {
        self.upsert_at(card, epoch_ms_now())
    }

    /// Registers a validated [`AgentCard`] with an explicit timestamp (useful for deterministic tests).
    pub fn upsert_at(&mut self, card: AgentCard, now_ms: i64) -> A2aResult<()> {
        card.validate()?;
        let key = normalize_endpoint_key(&card.url);
        self.entries.insert(
            key,
            CachedCardEntry {
                card,
                expires_at_ms: now_ms.saturating_add(self.ttl_ms),
            },
        );
        Ok(())
    }

    /// Retrieves a non-expired [`AgentCard`] by base endpoint URL.
    pub fn get(&self, url: &str) -> Option<&AgentCard> {
        self.get_at(url, epoch_ms_now())
    }

    /// Retrieves a non-expired [`AgentCard`] at an explicit reference timestamp.
    pub fn get_at(&self, url: &str, now_ms: i64) -> Option<&AgentCard> {
        let key = normalize_endpoint_key(url);
        self.entries
            .get(&key)
            .filter(|entry| entry.expires_at_ms > now_ms)
            .map(|entry| &entry.card)
    }

    /// Evicts expired cards and returns the count removed.
    pub fn purge_expired(&mut self, now_ms: i64) -> usize {
        let before = self.entries.len();
        self.entries.retain(|_, v| v.expires_at_ms > now_ms);
        before - self.entries.len()
    }

    /// Searches all active cards for agents advertising skills matching every tag in `required_tags`,
    /// optionally filtering for streaming support.
    pub fn find_by_capabilities(
        &self,
        required_tags: &[String],
        require_streaming: bool,
        now_ms: i64,
    ) -> Vec<&AgentCard> {
        self.entries
            .values()
            .filter(|entry| entry.expires_at_ms > now_ms)
            .map(|entry| &entry.card)
            .filter(|card| !require_streaming || card.capabilities.streaming)
            .filter(|card| !card.matching_skills(required_tags).is_empty())
            .collect()
    }
}

fn normalize_endpoint_key(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}
