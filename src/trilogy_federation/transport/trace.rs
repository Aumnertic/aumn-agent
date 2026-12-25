//! Causal Trace-ID Correlation, Hybrid Logical Clocks, and Cross-Service Provenance Lineage
//! across the Aumnertic Trilogy (`aumn-agent` <-> `aumn-hub` <-> `aumn-cal`).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::str::FromStr;
use std::sync::Mutex;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const HEADER_TRACEPARENT: &str = "traceparent";
pub const HEADER_TRACESTATE: &str = "tracestate";
pub const HEADER_TRACE_ID: &str = "x-aumn-trace-id";
pub const HEADER_SPAN_ID: &str = "x-aumn-span-id";
pub const HEADER_PARENT_SPAN_ID: &str = "x-aumn-parent-span-id";
pub const HEADER_ORIGIN_SERVICE: &str = "x-aumn-origin-service";
pub const HEADER_CAUSAL_HOPS: &str = "x-aumn-causal-hops";
pub const HEADER_HLC: &str = "x-aumn-hlc";
pub const HEADER_ENTITY_REF: &str = "x-aumn-entity-ref";
pub const MAX_CAUSAL_HOPS: usize = 8;

/// Canonical identifier for each member of the Aumnertic Trilogy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrilogyServiceId {
    AumnAgent,
    AumnHub,
    AumnCal,
}

impl TrilogyServiceId {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AumnAgent => "aumn-agent",
            Self::AumnHub => "aumn-hub",
            Self::AumnCal => "aumn-cal",
        }
    }

    pub const fn node_ordinal(self) -> u16 {
        match self {
            Self::AumnAgent => 1,
            Self::AumnHub => 2,
            Self::AumnCal => 3,
        }
    }

    pub const fn short_tag(self) -> &'static str {
        match self {
            Self::AumnAgent => "agent",
            Self::AumnHub => "hub",
            Self::AumnCal => "cal",
        }
    }
}

impl fmt::Display for TrilogyServiceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TrilogyServiceId {
    type Err = anyhow::Error;
    fn from_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "aumn-agent" | "agent" | "aumn_agent" => Ok(Self::AumnAgent),
            "aumn-hub" | "hub" | "aumn_hub" => Ok(Self::AumnHub),
            "aumn-cal" | "cal" | "aumn_cal" => Ok(Self::AumnCal),
            other => bail!("unrecognized trilogy service identifier `{other}`"),
        }
    }
}

/// Domain kind of a federated entity across `aumn-hub`, `aumn-cal`, and `aumn-agent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrilogyEntityKind {
    HubMessage,
    HubConversation,
    CalEvent,
    CalTodo,
    CalGoal,
    CalWakeup,
    AgentTracking,
    AgentProposalCluster,
    AgentNegotiation,
    AgentBriefing,
}

impl TrilogyEntityKind {
    pub const fn service(self) -> TrilogyServiceId {
        match self {
            Self::HubMessage | Self::HubConversation => TrilogyServiceId::AumnHub,
            Self::CalEvent | Self::CalTodo | Self::CalGoal | Self::CalWakeup => TrilogyServiceId::AumnCal,
            _ => TrilogyServiceId::AumnAgent,
        }
    }

    pub const fn segment(self) -> &'static str {
        match self {
            Self::HubMessage => "inbox",
            Self::HubConversation => "conversation",
            Self::CalEvent => "event",
            Self::CalTodo => "todo",
            Self::CalGoal => "goal",
            Self::CalWakeup => "wakeup",
            Self::AgentTracking => "tracking",
            Self::AgentProposalCluster => "proposal",
            Self::AgentNegotiation => "negotiation",
            Self::AgentBriefing => "briefing",
        }
    }
}

/// Normalized cross-service URI addressing any entity in the Trilogy (`aumn-hub:1024`, `aumn-cal:event:e1`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TrilogyEntityUri {
    pub kind: TrilogyEntityKind,
    pub local_id: String,
}

impl TrilogyEntityUri {
    pub fn new(kind: TrilogyEntityKind, local_id: impl Into<String>) -> Result<Self> {
        let id = local_id.into();
        let trimmed = id.trim();
        ensure!(!trimmed.is_empty(), "TrilogyEntityUri local_id cannot be empty");
        Ok(Self { kind, local_id: trimmed.to_owned() })
    }

    pub fn hub_message(event_id: i64) -> Self {
        Self { kind: TrilogyEntityKind::HubMessage, local_id: event_id.to_string() }
    }

    pub fn hub_conversation(source: &str, conversation_id: &str) -> Self {
        Self {
            kind: TrilogyEntityKind::HubConversation,
            local_id: format!("{}:{}", source.trim(), conversation_id.trim()),
        }
    }

    pub fn cal_event(id: impl Into<String>) -> Self {
        Self { kind: TrilogyEntityKind::CalEvent, local_id: id.into() }
    }

    pub fn cal_todo(id: impl Into<String>) -> Self {
        Self { kind: TrilogyEntityKind::CalTodo, local_id: id.into() }
    }

    pub fn cal_goal(id: impl Into<String>) -> Self {
        Self { kind: TrilogyEntityKind::CalGoal, local_id: id.into() }
    }

    pub fn cal_wakeup(id: impl Into<String>) -> Self {
        Self { kind: TrilogyEntityKind::CalWakeup, local_id: id.into() }
    }

    pub fn agent_tracking(id: impl Into<String>) -> Self {
        Self { kind: TrilogyEntityKind::AgentTracking, local_id: id.into() }
    }

    pub fn agent_proposal(id: impl Into<String>) -> Self {
        Self { kind: TrilogyEntityKind::AgentProposalCluster, local_id: id.into() }
    }

    pub fn agent_negotiation(id: impl Into<String>) -> Self {
        Self { kind: TrilogyEntityKind::AgentNegotiation, local_id: id.into() }
    }

    pub fn to_wire_ref(&self) -> String {
        if self.kind == TrilogyEntityKind::HubMessage {
            format!("aumn-hub:{}", self.local_id)
        } else {
            format!("{}:{}:{}", self.kind.service().as_str(), self.kind.segment(), self.local_id)
        }
    }

    pub fn hub_message_id(&self) -> Option<i64> {
        (self.kind == TrilogyEntityKind::HubMessage).then(|| self.local_id.parse::<i64>().ok()).flatten()
    }
}

impl fmt::Display for TrilogyEntityUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_wire_ref())
    }
}

impl FromStr for TrilogyEntityUri {
    type Err = anyhow::Error;
    fn from_str(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        ensure!(!trimmed.is_empty(), "empty TrilogyEntityUri");
        if let Some(rest) = trimmed.strip_prefix("aumn-hub:") {
            if let Some(id_part) = rest.strip_prefix("inbox:") {
                return Self::new(TrilogyEntityKind::HubMessage, id_part);
            }
            if let Some(conv_part) = rest.strip_prefix("conversation:") {
                return Self::new(TrilogyEntityKind::HubConversation, conv_part);
            }
            return Self::new(TrilogyEntityKind::HubMessage, rest);
        }
        for (prefix, kind) in [
            ("event:", TrilogyEntityKind::CalEvent),
            ("todo:", TrilogyEntityKind::CalTodo),
            ("goal:", TrilogyEntityKind::CalGoal),
            ("tracking:", TrilogyEntityKind::AgentTracking),
        ] {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                return Self::new(kind, rest);
            }
        }
        let mut parts = trimmed.splitn(3, ':');
        let svc = parts.next().context("missing service prefix")?.parse::<TrilogyServiceId>()?;
        let seg = parts.next().context("missing entity segment")?;
        let local_id = parts.next().context("missing entity local_id")?;
        let kind = match (svc, seg) {
            (TrilogyServiceId::AumnHub, "inbox" | "message") => TrilogyEntityKind::HubMessage,
            (TrilogyServiceId::AumnHub, "conversation") => TrilogyEntityKind::HubConversation,
            (TrilogyServiceId::AumnCal, "event") => TrilogyEntityKind::CalEvent,
            (TrilogyServiceId::AumnCal, "todo") => TrilogyEntityKind::CalTodo,
            (TrilogyServiceId::AumnCal, "goal") => TrilogyEntityKind::CalGoal,
            (TrilogyServiceId::AumnCal, "wakeup") => TrilogyEntityKind::CalWakeup,
            (TrilogyServiceId::AumnAgent, "tracking") => TrilogyEntityKind::AgentTracking,
            (TrilogyServiceId::AumnAgent, "proposal") => TrilogyEntityKind::AgentProposalCluster,
            (TrilogyServiceId::AumnAgent, "negotiation") => TrilogyEntityKind::AgentNegotiation,
            (TrilogyServiceId::AumnAgent, "briefing") => TrilogyEntityKind::AgentBriefing,
            _ => bail!("unsupported entity segment `{seg}` for service `{svc}`"),
        };
        Self::new(kind, local_id)
    }
}

/// Hybrid Logical Clock (HLC) timestamp guaranteeing strict causal monotonicity across 3 services.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct HlcTimestamp {
    pub wall_ms: i64,
    pub logical: u32,
    pub node_id: u16,
}

impl HlcTimestamp {
    pub const fn new(wall_ms: i64, logical: u32, node_id: u16) -> Self {
        Self { wall_ms, logical, node_id }
    }

    pub fn encode(self) -> String {
        format!("{}:{}:{}", self.wall_ms, self.logical, self.node_id)
    }

    pub fn decode(raw: &str) -> Result<Self> {
        let mut parts = raw.trim().split(':');
        let wall_ms: i64 = parts.next().context("HLC missing wall_ms")?.parse()?;
        let logical: u32 = parts.next().context("HLC missing logical")?.parse()?;
        let node_id: u16 = parts.next().context("HLC missing node_id")?.parse()?;
        ensure!(parts.next().is_none(), "unexpected trailing segments in HLC `{raw}`");
        Ok(Self { wall_ms, logical, node_id })
    }
}

impl fmt::Display for HlcTimestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.wall_ms, self.logical, self.node_id)
    }
}

/// Thread-safe Hybrid Logical Clock generator bound to a Trilogy service node.
pub struct HybridLogicalClock {
    node_id: u16,
    max_drift_ms: i64,
    state: Mutex<HlcTimestamp>,
}

impl HybridLogicalClock {
    pub fn new(service: TrilogyServiceId, initial_wall_ms: i64) -> Self {
        let node_id = service.node_ordinal();
        Self {
            node_id,
            max_drift_ms: 300_000,
            state: Mutex::new(HlcTimestamp::new(initial_wall_ms.max(0), 0, node_id)),
        }
    }

    pub fn with_max_drift_ms(mut self, max_drift_ms: i64) -> Self {
        self.max_drift_ms = max_drift_ms.max(1_000);
        self
    }

    pub fn tick(&self, physical_now_ms: i64) -> HlcTimestamp {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = physical_now_ms.max(0);
        if now > guard.wall_ms {
            guard.wall_ms = now;
            guard.logical = 0;
        } else {
            guard.logical = guard.logical.saturating_add(1);
        }
        guard.node_id = self.node_id;
        *guard
    }

    pub fn witness(&self, remote: HlcTimestamp, physical_now_ms: i64) -> Result<HlcTimestamp> {
        let now = physical_now_ms.max(0);
        ensure!(
            remote.wall_ms.saturating_sub(now) <= self.max_drift_ms,
            "remote HLC wall_ms {} exceeds physical clock {} by >{}ms",
            remote.wall_ms,
            now,
            self.max_drift_ms
        );
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let max_wall = now.max(guard.wall_ms).max(remote.wall_ms);
        let next_logical = if max_wall == guard.wall_ms && max_wall == remote.wall_ms {
            guard.logical.max(remote.logical).saturating_add(1)
        } else if max_wall == guard.wall_ms {
            guard.logical.saturating_add(1)
        } else if max_wall == remote.wall_ms {
            remote.logical.saturating_add(1)
        } else {
            0
        };
        *guard = HlcTimestamp::new(max_wall, next_logical, self.node_id);
        Ok(*guard)
    }

    pub fn current(&self) -> HlcTimestamp {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// One hop in the cross-service causal traversal chain (`service@operation`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CausalHop {
    pub service: TrilogyServiceId,
    pub operation: String,
}

impl CausalHop {
    pub fn new(service: TrilogyServiceId, operation: impl Into<String>) -> Self {
        let clean: String = operation
            .into()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') { c } else { '_' })
            .take(48)
            .collect();
        Self { service, operation: if clean.is_empty() { "op".to_owned() } else { clean } }
    }

    pub fn encode(&self) -> String {
        format!("{}@{}", self.service.short_tag(), self.operation)
    }

    pub fn decode(token: &str) -> Result<Self> {
        let (svc_raw, op_raw) = token.trim().split_once('@').with_context(|| format!("invalid hop `{token}`"))?;
        Ok(Self::new(svc_raw.parse::<TrilogyServiceId>()?, op_raw))
    }
}

/// Distributed trace & causal correlation context propagated across all Trilogy calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CausalTraceContext {
    pub trace_id: String,
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub origin_service: TrilogyServiceId,
    pub hops: Vec<CausalHop>,
    pub hlc: HlcTimestamp,
    pub subject_entity: Option<TrilogyEntityUri>,
    pub sampled: bool,
    pub baggage: BTreeMap<String, String>,
}

impl CausalTraceContext {
    pub fn new_root(
        origin_service: TrilogyServiceId,
        operation: &str,
        hlc: HlcTimestamp,
        subject_entity: Option<TrilogyEntityUri>,
    ) -> Self {
        let trace_id = hex_encode(Uuid::now_v7().as_bytes());
        let span_id = generate_span_id_hex(&trace_id, 0);
        Self {
            trace_id,
            span_id,
            parent_span_id: None,
            origin_service,
            hops: vec![CausalHop::new(origin_service, operation)],
            hlc,
            subject_entity,
            sampled: true,
            baggage: BTreeMap::new(),
        }
    }

    pub fn deterministic_root(
        origin_service: TrilogyServiceId,
        operation: &str,
        seed: &str,
        hlc: HlcTimestamp,
        subject_entity: Option<TrilogyEntityUri>,
    ) -> Self {
        let digest = Sha256::digest(format!("trilogy-trace:{origin_service}:{seed}").as_bytes());
        let mut trace_id = hex_encode(&digest[..16]);
        if trace_id.bytes().all(|b| b == b'0') {
            trace_id.replace_range(31..32, "1");
        }
        let mut span_id = hex_encode(&digest[16..24]);
        if span_id.bytes().all(|b| b == b'0') {
            span_id.replace_range(15..16, "1");
        }
        Self {
            trace_id,
            span_id,
            parent_span_id: None,
            origin_service,
            hops: vec![CausalHop::new(origin_service, operation)],
            hlc,
            subject_entity,
            sampled: true,
            baggage: BTreeMap::new(),
        }
    }

    pub fn child_span(
        &self,
        actor_service: TrilogyServiceId,
        operation: &str,
        next_hlc: HlcTimestamp,
    ) -> Result<Self> {
        ensure!(
            self.hops.len() < MAX_CAUSAL_HOPS,
            "causal hop limit ({MAX_CAUSAL_HOPS}) exceeded for trace `{}`",
            self.trace_id
        );
        let candidate = CausalHop::new(actor_service, operation);
        let repeats = self.hops.iter().filter(|h| **h == candidate).count();
        ensure!(repeats < 2, "causal echo loop detected for hop `{}`", candidate.encode());

        let mut hops = self.hops.clone();
        hops.push(candidate);
        let span_id = generate_span_id_hex(&self.trace_id, (hops.len() as u64) ^ u64::from(next_hlc.logical));
        Ok(Self {
            trace_id: self.trace_id.clone(),
            span_id,
            parent_span_id: Some(self.span_id.clone()),
            origin_service: self.origin_service,
            hops,
            hlc: next_hlc,
            subject_entity: self.subject_entity.clone(),
            sampled: self.sampled,
            baggage: self.baggage.clone(),
        })
    }

    pub fn with_entity(mut self, entity: TrilogyEntityUri) -> Self {
        self.subject_entity = Some(entity);
        self
    }

    pub fn with_baggage(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        let k: String = key.into().chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')).take(32).collect();
        let v: String = value.into().chars().filter(|c| !matches!(c, ',' | '=' | '\r' | '\n')).take(96).collect();
        if !k.is_empty() && !v.is_empty() {
            self.baggage.insert(k, v);
        }
        self
    }

    pub fn to_traceparent(&self) -> String {
        format!("00-{}-{}-{}", self.trace_id, self.span_id, if self.sampled { "01" } else { "00" })
    }

    pub fn to_tracestate(&self) -> String {
        let mut entries = vec![format!("aumn={}", self.origin_service.short_tag())];
        for (k, v) in &self.baggage {
            entries.push(format!("aumn_{k}={v}"));
        }
        entries.join(",")
    }

    pub fn to_wire_headers(&self) -> Vec<(String, String)> {
        let hops_csv = self.hops.iter().map(CausalHop::encode).collect::<Vec<_>>().join(",");
        let mut headers = vec![
            (HEADER_TRACEPARENT.to_owned(), self.to_traceparent()),
            (HEADER_TRACESTATE.to_owned(), self.to_tracestate()),
            (HEADER_TRACE_ID.to_owned(), self.trace_id.clone()),
            (HEADER_SPAN_ID.to_owned(), self.span_id.clone()),
            (HEADER_ORIGIN_SERVICE.to_owned(), self.origin_service.as_str().to_owned()),
            (HEADER_CAUSAL_HOPS.to_owned(), hops_csv),
            (HEADER_HLC.to_owned(), self.hlc.encode()),
        ];
        if let Some(parent) = &self.parent_span_id {
            headers.push((HEADER_PARENT_SPAN_ID.to_owned(), parent.clone()));
        }
        if let Some(entity) = &self.subject_entity {
            headers.push((HEADER_ENTITY_REF.to_owned(), entity.to_wire_ref()));
        }
        headers
    }

    pub fn from_wire_headers<'a, I>(
        headers: I,
        default_origin: TrilogyServiceId,
        fallback_now_ms: i64,
    ) -> Result<Self>
    where
        I: IntoIterator<Item = (&'a str, &'a str)>,
    {
        let mut map = HashMap::<String, String>::new();
        for (k, v) in headers {
            map.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
        let (tp_trace, tp_span, tp_sampled) = match map.get(HEADER_TRACEPARENT) {
            Some(tp) => parse_w3c_traceparent(tp)?,
            None => (None, None, true),
        };
        let trace_id = match tp_trace.or_else(|| map.get(HEADER_TRACE_ID).cloned()) {
            Some(id) => validate_hex_id(&id, 32, "trace_id")?,
            None => hex_encode(Uuid::now_v7().as_bytes()),
        };
        let span_id = match tp_span.or_else(|| map.get(HEADER_SPAN_ID).cloned()) {
            Some(id) => validate_hex_id(&id, 16, "span_id")?,
            None => generate_span_id_hex(&trace_id, 1),
        };
        let parent_span_id = match map.get(HEADER_PARENT_SPAN_ID) {
            Some(pid) if !pid.is_empty() => Some(validate_hex_id(pid, 16, "parent_span_id")?),
            _ => None,
        };
        let origin_service = match map.get(HEADER_ORIGIN_SERVICE) {
            Some(raw) if !raw.is_empty() => raw.parse::<TrilogyServiceId>()?,
            _ => default_origin,
        };
        let hops = match map.get(HEADER_CAUSAL_HOPS) {
            Some(csv) if !csv.is_empty() => csv
                .split(',')
                .filter(|s| !s.trim().is_empty())
                .map(CausalHop::decode)
                .collect::<Result<Vec<_>>>()?,
            _ => vec![CausalHop::new(origin_service, "ingress")],
        };
        ensure!(hops.len() <= MAX_CAUSAL_HOPS, "incoming header exceeds MAX_CAUSAL_HOPS");
        let hlc = match map.get(HEADER_HLC) {
            Some(raw) if !raw.is_empty() => HlcTimestamp::decode(raw)?,
            _ => HlcTimestamp::new(fallback_now_ms.max(0), 0, origin_service.node_ordinal()),
        };
        let subject_entity = match map.get(HEADER_ENTITY_REF) {
            Some(raw) if !raw.is_empty() => Some(raw.parse::<TrilogyEntityUri>()?),
            _ => None,
        };
        let mut baggage = BTreeMap::new();
        if let Some(ts) = map.get(HEADER_TRACESTATE) {
            for pair in ts.split(',') {
                if let Some((k, v)) = pair.trim().split_once('=')
                    && let Some(stripped) = k.trim().strip_prefix("aumn_")
                    && !stripped.is_empty()
                {
                    baggage.insert(stripped.to_owned(), v.trim().to_owned());
                }
            }
        }
        Ok(Self {
            trace_id,
            span_id,
            parent_span_id,
            origin_service,
            hops,
            hlc,
            subject_entity,
            sampled: tp_sampled,
            baggage,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceLink {
    pub trace_id: String,
    pub from_entity: TrilogyEntityUri,
    pub to_entity: TrilogyEntityUri,
    pub relation: String,
    pub actor_service: TrilogyServiceId,
    pub hlc: HlcTimestamp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntityLineageGraph {
    pub root: TrilogyEntityUri,
    pub upstream_entities: Vec<TrilogyEntityUri>,
    pub downstream_entities: Vec<TrilogyEntityUri>,
    pub trace_ids: Vec<String>,
    pub edges: Vec<ProvenanceLink>,
}

/// Bounded in-memory provenance DAG & self-mutation echo filter.
pub struct CausalLineageLedger {
    capacity: usize,
    inner: Mutex<LineageInner>,
}

#[derive(Default)]
struct LineageInner {
    links: VecDeque<ProvenanceLink>,
    forward_adj: HashMap<TrilogyEntityUri, BTreeSet<TrilogyEntityUri>>,
    reverse_adj: HashMap<TrilogyEntityUri, BTreeSet<TrilogyEntityUri>>,
    entity_traces: HashMap<TrilogyEntityUri, VecDeque<String>>,
    self_echo_tokens: HashMap<(TrilogyEntityUri, String), i64>,
}

impl CausalLineageLedger {
    pub fn new(capacity: usize) -> Self {
        Self { capacity: capacity.clamp(64, 65_536), inner: Mutex::new(LineageInner::default()) }
    }

    pub fn record_link(&self, link: ProvenanceLink) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.links.len() >= self.capacity && let Some(evicted) = guard.links.pop_front() {
            if let Some(ch) = guard.forward_adj.get_mut(&evicted.from_entity) {
                ch.remove(&evicted.to_entity);
                if ch.is_empty() {
                    guard.forward_adj.remove(&evicted.from_entity);
                }
            }
            if let Some(pa) = guard.reverse_adj.get_mut(&evicted.to_entity) {
                pa.remove(&evicted.from_entity);
                if pa.is_empty() {
                    guard.reverse_adj.remove(&evicted.to_entity);
                }
            }
        }
        guard.forward_adj.entry(link.from_entity.clone()).or_default().insert(link.to_entity.clone());
        guard.reverse_adj.entry(link.to_entity.clone()).or_default().insert(link.from_entity.clone());
        for entity in [&link.from_entity, &link.to_entity] {
            let bucket = guard.entity_traces.entry(entity.clone()).or_default();
            if !bucket.iter().any(|t| t == &link.trace_id) {
                if bucket.len() >= 16 {
                    bucket.pop_front();
                }
                bucket.push_back(link.trace_id.clone());
            }
        }
        guard.links.push_back(link);
    }

    pub fn register_self_mutation(
        &self,
        entity: TrilogyEntityUri,
        fingerprint: impl Into<String>,
        now_ms: i64,
        ttl_ms: i64,
    ) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.self_echo_tokens.retain(|_, exp| *exp > now_ms);
        guard.self_echo_tokens.insert((entity, fingerprint.into()), now_ms.saturating_add(ttl_ms.clamp(1_000, 3_600_000)));
    }

    pub fn is_self_echo(&self, entity: &TrilogyEntityUri, fingerprint: &str, now_ms: i64) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let key = (entity.clone(), fingerprint.to_owned());
        if let Some(&expiry) = guard.self_echo_tokens.get(&key) {
            if expiry > now_ms {
                return true;
            }
            guard.self_echo_tokens.remove(&key);
        }
        false
    }

    pub fn inspect_lineage(&self, root: &TrilogyEntityUri, max_depth: usize) -> EntityLineageGraph {
        let depth_cap = max_depth.clamp(1, 8);
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let upstream = bfs_neighbors(&guard.reverse_adj, root, depth_cap);
        let downstream = bfs_neighbors(&guard.forward_adj, root, depth_cap);

        let mut involved = BTreeSet::from([root.clone()]);
        involved.extend(upstream.iter().cloned());
        involved.extend(downstream.iter().cloned());

        let edges = guard
            .links
            .iter()
            .filter(|l| involved.contains(&l.from_entity) && involved.contains(&l.to_entity))
            .cloned()
            .collect();
        let trace_ids = guard.entity_traces.get(root).map(|q| q.iter().cloned().collect()).unwrap_or_default();

        EntityLineageGraph {
            root: root.clone(),
            upstream_entities: upstream.into_iter().collect(),
            downstream_entities: downstream.into_iter().collect(),
            trace_ids,
            edges,
        }
    }

    pub fn link_count(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).links.len()
    }
}

fn bfs_neighbors(
    adj: &HashMap<TrilogyEntityUri, BTreeSet<TrilogyEntityUri>>,
    root: &TrilogyEntityUri,
    max_depth: usize,
) -> BTreeSet<TrilogyEntityUri> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::from([(root.clone(), 0usize)]);
    while let Some((curr, d)) = queue.pop_front() {
        if d >= max_depth {
            continue;
        }
        if let Some(neighbors) = adj.get(&curr) {
            for n in neighbors {
                if n != root && visited.insert(n.clone()) {
                    queue.push_back((n.clone(), d + 1));
                }
            }
        }
    }
    visited
}

fn parse_w3c_traceparent(raw: &str) -> Result<(Option<String>, Option<String>, bool)> {
    let parts: Vec<&str> = raw.trim().split('-').collect();
    ensure!(parts.len() == 4 && parts[0].len() == 2, "invalid W3C traceparent");
    let trace_id = validate_hex_id(parts[1], 32, "traceparent.trace_id")?;
    let span_id = validate_hex_id(parts[2], 16, "traceparent.span_id")?;
    let flags = u8::from_str_radix(parts[3], 16).context("invalid traceparent flags")?;
    Ok((Some(trace_id), Some(span_id), (flags & 0x01) != 0))
}

fn validate_hex_id(raw: &str, expected_len: usize, label: &str) -> Result<String> {
    let norm = raw.trim().to_ascii_lowercase();
    ensure!(norm.len() == expected_len && norm.bytes().all(|b| b.is_ascii_hexdigit()), "{label} invalid hex");
    ensure!(!norm.bytes().all(|b| b == b'0'), "{label} must not be all zeros");
    Ok(norm)
}

fn generate_span_id_hex(trace_id: &str, salt: u64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(trace_id.as_bytes());
    hasher.update(Uuid::now_v7().as_bytes());
    hasher.update(salt.to_le_bytes());
    let mut hex = hex_encode(&hasher.finalize()[..8]);
    if hex.bytes().all(|b| b == b'0') {
        hex.replace_range(15..16, "1");
    }
    hex
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}
