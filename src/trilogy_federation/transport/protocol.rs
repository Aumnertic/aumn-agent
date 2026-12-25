//! Trilogy Wire Protocol Envelopes, Constant-Time HMAC-SHA256 Webhook Signatures,
//! and Bidirectional Schema & Capability Negotiation for `aumn-agent` <-> `aumn-cal` <-> `aumn-hub`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::str::FromStr;
use std::sync::Mutex;

use anyhow::{Context, Result, bail, ensure};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::Sha256;

use super::trace::{CausalTraceContext, TrilogyServiceId};
use crate::cal_client::{
    CalGoal, CalReminder, CalTodo, CalTrackedItem, CalTrackedUpdate, CalendarEvent,
};
use crate::inbox_client::{ConsumerCursor, ConversationRecord, InboxEvent};

type HmacSha256 = Hmac<Sha256>;

pub const HEADER_SIGNATURE_256: &str = "x-aumn-signature-256";
pub const HEADER_TIMESTAMP_MS: &str = "x-aumn-timestamp";
pub const HEADER_IDEMPOTENCY_KEY: &str = "idempotency-key";
pub const HEADER_PROTOCOL_VERSION: &str = "x-aumn-protocol-version";
pub const HEADER_CAPABILITIES: &str = "x-aumn-capabilities";

pub const CURRENT_TRILOGY_VERSION: TrilogyProtocolVersion =
    TrilogyProtocolVersion { major: 1, minor: 2, patch: 0 };
pub const MIN_COMPATIBLE_VERSION: TrilogyProtocolVersion =
    TrilogyProtocolVersion { major: 1, minor: 0, patch: 0 };

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TrilogyProtocolVersion {
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
}

impl TrilogyProtocolVersion {
    pub const fn new(major: u16, minor: u16, patch: u16) -> Self {
        Self { major, minor, patch }
    }

    pub const fn is_compatible_with(self, remote: Self) -> bool {
        self.major == remote.major
    }
}

impl fmt::Display for TrilogyProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl FromStr for TrilogyProtocolVersion {
    type Err = anyhow::Error;
    fn from_str(raw: &str) -> Result<Self> {
        let clean = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
        let mut parts = clean.split('.');
        let major: u16 = parts.next().context("missing major")?.parse()?;
        let minor: u16 = parts.next().context("missing minor")?.parse()?;
        let patch: u16 = match parts.next() {
            Some(p) => p.parse()?,
            None => 0,
        };
        ensure!(parts.next().is_none(), "extra segments in version `{raw}`");
        Ok(Self { major, minor, patch })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrilogyCapability {
    UdsTransport,
    SseChangeStream,
    IncrementalDeltaSync,
    BatchBridgeCommands,
    SignedWakeupWebhooks,
    CausalTraceHeaders,
    ConsumerCursorLease,
    ConversationPolicyGate,
    FreeSlotWhatIfPlanner,
    ExecutiveBriefingV1,
}

impl TrilogyCapability {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UdsTransport => "uds_transport",
            Self::SseChangeStream => "sse_change_stream",
            Self::IncrementalDeltaSync => "incremental_delta_sync",
            Self::BatchBridgeCommands => "batch_bridge_commands",
            Self::SignedWakeupWebhooks => "signed_wakeup_webhooks",
            Self::CausalTraceHeaders => "causal_trace_headers",
            Self::ConsumerCursorLease => "consumer_cursor_lease",
            Self::ConversationPolicyGate => "conversation_policy_gate",
            Self::FreeSlotWhatIfPlanner => "free_slot_what_if_planner",
            Self::ExecutiveBriefingV1 => "executive_briefing_v1",
        }
    }

    pub fn all_agent_capabilities() -> BTreeSet<Self> {
        BTreeSet::from([
            Self::UdsTransport,
            Self::SseChangeStream,
            Self::IncrementalDeltaSync,
            Self::BatchBridgeCommands,
            Self::SignedWakeupWebhooks,
            Self::CausalTraceHeaders,
            Self::ConsumerCursorLease,
            Self::ConversationPolicyGate,
            Self::FreeSlotWhatIfPlanner,
            Self::ExecutiveBriefingV1,
        ])
    }

    pub fn baseline_cal_capabilities() -> BTreeSet<Self> {
        BTreeSet::from([
            Self::UdsTransport,
            Self::SseChangeStream,
            Self::IncrementalDeltaSync,
            Self::FreeSlotWhatIfPlanner,
        ])
    }

    pub fn baseline_hub_capabilities() -> BTreeSet<Self> {
        BTreeSet::from([
            Self::UdsTransport,
            Self::IncrementalDeltaSync,
            Self::ConsumerCursorLease,
            Self::ConversationPolicyGate,
        ])
    }
}

impl FromStr for TrilogyCapability {
    type Err = anyhow::Error;
    fn from_str(raw: &str) -> Result<Self> {
        match raw.trim() {
            "uds_transport" => Ok(Self::UdsTransport),
            "sse_change_stream" => Ok(Self::SseChangeStream),
            "incremental_delta_sync" => Ok(Self::IncrementalDeltaSync),
            "batch_bridge_commands" => Ok(Self::BatchBridgeCommands),
            "signed_wakeup_webhooks" => Ok(Self::SignedWakeupWebhooks),
            "causal_trace_headers" => Ok(Self::CausalTraceHeaders),
            "consumer_cursor_lease" => Ok(Self::ConsumerCursorLease),
            "conversation_policy_gate" => Ok(Self::ConversationPolicyGate),
            "free_slot_what_if_planner" => Ok(Self::FreeSlotWhatIfPlanner),
            "executive_briefing_v1" => Ok(Self::ExecutiveBriefingV1),
            other => bail!("unknown trilogy capability `{other}`"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerHandshakeManifest {
    pub service: TrilogyServiceId,
    pub protocol_version: TrilogyProtocolVersion,
    pub capabilities: BTreeSet<TrilogyCapability>,
    #[serde(default)]
    pub latest_cursor: Option<i64>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NegotiatedPeerProfile {
    pub peer: TrilogyServiceId,
    pub effective_version: TrilogyProtocolVersion,
    pub active_capabilities: BTreeSet<TrilogyCapability>,
    pub use_sse_stream: bool,
    pub use_batch_bridge_commands: bool,
    pub send_causal_headers: bool,
    pub downgrade_notes: Vec<String>,
    pub negotiated_at_ms: i64,
}

pub struct SchemaNegotiator {
    local_version: TrilogyProtocolVersion,
    local_capabilities: BTreeSet<TrilogyCapability>,
    profiles: Mutex<BTreeMap<TrilogyServiceId, NegotiatedPeerProfile>>,
}

impl Default for SchemaNegotiator {
    fn default() -> Self {
        Self::new(CURRENT_TRILOGY_VERSION, TrilogyCapability::all_agent_capabilities())
    }
}

impl SchemaNegotiator {
    pub fn new(local_version: TrilogyProtocolVersion, local_capabilities: BTreeSet<TrilogyCapability>) -> Self {
        Self { local_version, local_capabilities, profiles: Mutex::new(BTreeMap::new()) }
    }

    pub fn local_headers(&self) -> Vec<(String, String)> {
        let caps_csv = self.local_capabilities.iter().map(|c| c.as_str()).collect::<Vec<_>>().join(",");
        vec![
            (HEADER_PROTOCOL_VERSION.to_owned(), self.local_version.to_string()),
            (HEADER_CAPABILITIES.to_owned(), caps_csv),
        ]
    }

    pub fn negotiate(&self, manifest: &PeerHandshakeManifest, now_ms: i64) -> Result<NegotiatedPeerProfile> {
        ensure!(
            self.local_version.is_compatible_with(manifest.protocol_version)
                && manifest.protocol_version >= MIN_COMPATIBLE_VERSION,
            "incompatible protocol version from {}: remote={} vs local={}",
            manifest.service,
            manifest.protocol_version,
            self.local_version
        );
        let effective_version = self.local_version.min(manifest.protocol_version);
        let active_capabilities: BTreeSet<TrilogyCapability> =
            self.local_capabilities.intersection(&manifest.capabilities).copied().collect();

        let mut downgrade_notes = Vec::new();
        let use_sse_stream = active_capabilities.contains(&TrilogyCapability::SseChangeStream);
        if !use_sse_stream {
            downgrade_notes.push(format!("{} lacks `sse_change_stream`; degrading to polling", manifest.service));
        }
        let use_batch_bridge_commands = active_capabilities.contains(&TrilogyCapability::BatchBridgeCommands);
        if manifest.service == TrilogyServiceId::AumnCal && !use_batch_bridge_commands {
            downgrade_notes.push("aumn-cal lacks `batch_bridge_commands`; using individual transitions".to_owned());
        }

        let profile = NegotiatedPeerProfile {
            peer: manifest.service,
            effective_version,
            active_capabilities,
            use_sse_stream,
            use_batch_bridge_commands,
            send_causal_headers: true,
            downgrade_notes,
            negotiated_at_ms: now_ms,
        };
        self.profiles.lock().unwrap_or_else(|e| e.into_inner()).insert(manifest.service, profile.clone());
        Ok(profile)
    }

    pub fn negotiate_from_healthz(
        &self,
        peer: TrilogyServiceId,
        health_json: &Value,
        response_headers: &[(&str, &str)],
        now_ms: i64,
    ) -> Result<NegotiatedPeerProfile> {
        let mut header_ver: Option<TrilogyProtocolVersion> = None;
        let mut caps = match peer {
            TrilogyServiceId::AumnCal => TrilogyCapability::baseline_cal_capabilities(),
            TrilogyServiceId::AumnHub => TrilogyCapability::baseline_hub_capabilities(),
            TrilogyServiceId::AumnAgent => TrilogyCapability::all_agent_capabilities(),
        };
        for &(k, v) in response_headers {
            if k.eq_ignore_ascii_case(HEADER_PROTOCOL_VERSION) && let Ok(ver) = v.parse() {
                header_ver = Some(ver);
            } else if k.eq_ignore_ascii_case(HEADER_CAPABILITIES) {
                for tok in v.split(',') {
                    if let Ok(cap) = tok.trim().parse() {
                        caps.insert(cap);
                    }
                }
            }
        }
        if let Some(s) = health_json.get("protocol_version").and_then(Value::as_str)
            && let Ok(ver) = s.parse()
        {
            header_ver = Some(ver);
        }
        if let Some(arr) = health_json.get("capabilities").and_then(Value::as_array) {
            for item in arr.iter().filter_map(Value::as_str) {
                if let Ok(cap) = item.parse() {
                    caps.insert(cap);
                }
            }
        }
        let latest_cursor = health_json
            .get("latest_event_id")
            .and_then(Value::as_i64)
            .or_else(|| health_json.get("cursor_ms").and_then(Value::as_i64));

        self.negotiate(
            &PeerHandshakeManifest {
                service: peer,
                protocol_version: header_ver.unwrap_or(MIN_COMPATIBLE_VERSION),
                capabilities: caps,
                latest_cursor,
                metadata: BTreeMap::new(),
            },
            now_ms,
        )
    }

    pub fn cached_profile(&self, peer: TrilogyServiceId) -> Option<NegotiatedPeerProfile> {
        self.profiles.lock().unwrap_or_else(|e| e.into_inner()).get(&peer).cloned()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeupSeverity {
    Info,
    Notice,
    Urgent,
    Critical,
}

impl WakeupSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Notice => "notice",
            Self::Urgent => "urgent",
            Self::Critical => "critical",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeupTriggerKind {
    MorningBriefing,
    EveningBriefing,
    DeadlineWatchdog,
    ScheduleConflict,
    StalledTracking,
    GoalPaceAlert,
    HubTemporalProposal,
    PreMeetingDossier,
    PostMeetingFollowup,
    SlaEscalation,
    DriftDetected,
}

impl WakeupTriggerKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MorningBriefing => "morning_briefing",
            Self::EveningBriefing => "evening_briefing",
            Self::DeadlineWatchdog => "deadline_watchdog",
            Self::ScheduleConflict => "schedule_conflict",
            Self::StalledTracking => "stalled_tracking",
            Self::GoalPaceAlert => "goal_pace_alert",
            Self::HubTemporalProposal => "hub_temporal_proposal",
            Self::PreMeetingDossier => "pre_meeting_dossier",
            Self::PostMeetingFollowup => "post_meeting_followup",
            Self::SlaEscalation => "sla_escalation",
            Self::DriftDetected => "drift_detected",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentWakeupEnvelope {
    pub wakeup_id: String,
    pub dedup_key: String,
    pub source_service: String,
    pub trigger_kind: WakeupTriggerKind,
    pub severity: WakeupSeverity,
    pub headline: String,
    pub markdown_summary: String,
    #[serde(default)]
    pub entity_refs: Vec<String>,
    #[serde(default)]
    pub payload: Value,
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_context: Option<CausalTraceContext>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CalBridgeCommand {
    ConfirmProposal {
        #[serde(skip_serializing_if = "Option::is_none")]
        target_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        source_ref: Option<String>,
        #[serde(default)]
        patch: Map<String, Value>,
    },
    DismissProposal {
        #[serde(skip_serializing_if = "Option::is_none")]
        target_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        source_ref: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    CompleteTodo {
        #[serde(skip_serializing_if = "Option::is_none")]
        target_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        source_ref: Option<String>,
    },
    ResolveWakeup {
        wakeup_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        snooze_mins: Option<u32>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalCommandBatchRequest {
    pub commands: Vec<CalBridgeCommand>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalCommandReceipt {
    pub index: usize,
    pub ok: bool,
    #[serde(default)]
    pub entity_kind: Option<String>,
    #[serde(default)]
    pub entity_id: Option<String>,
    #[serde(default)]
    pub new_status: Option<String>,
    #[serde(default)]
    pub detail: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CalCommandBatchResponse {
    pub succeeded: usize,
    pub failed: usize,
    #[serde(default)]
    pub receipts: Vec<CalCommandReceipt>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CalSyncDelta {
    pub cursor_ms: i64,
    #[serde(default)]
    pub events: Vec<CalendarEvent>,
    #[serde(default)]
    pub todos: Vec<CalTodo>,
    #[serde(default)]
    pub goals: Vec<CalGoal>,
    #[serde(default)]
    pub tracked_items: Vec<CalTrackedItem>,
    #[serde(default)]
    pub tracked_updates: Vec<CalTrackedUpdate>,
    #[serde(default)]
    pub recurrence_overrides: BTreeMap<String, Vec<CalRecurrenceOverride>>,
}

impl CalSyncDelta {
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
            && self.todos.is_empty()
            && self.goals.is_empty()
            && self.tracked_items.is_empty()
            && self.tracked_updates.is_empty()
    }

    pub fn total_changed_entities(&self) -> usize {
        self.events.len() + self.todos.len() + self.goals.len() + self.tracked_items.len() + self.tracked_updates.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalRecurrenceOverride {
    pub original_at_ms: i64,
    #[serde(default)]
    pub event_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalFreeSlot {
    pub start_at_ms: i64,
    pub end_at_ms: i64,
}

impl CalFreeSlot {
    pub const fn duration_ms(self) -> i64 {
        self.end_at_ms.saturating_sub(self.start_at_ms)
    }
    pub const fn duration_mins(self) -> i64 {
        self.duration_ms() / 60_000
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalFreeSlotsResponse {
    #[serde(default)]
    pub basis: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub min_mins: u32,
    #[serde(default)]
    pub timezone: String,
    #[serde(default)]
    pub slots: Vec<CalFreeSlot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalWorkdayEntry {
    pub date: String,
    pub name: String,
    #[serde(default)]
    pub off_day: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalWorkdaysResponse {
    #[serde(default)]
    pub days: Vec<CalWorkdayEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HubEventPage {
    #[serde(default)]
    pub events: Vec<InboxEvent>,
    #[serde(default, alias = "next_after_id")]
    pub next_cursor: i64,
    #[serde(default)]
    pub latest_event_id: i64,
    #[serde(default)]
    pub has_more: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubSourceBacklog {
    pub source: String,
    pub unread_count: i64,
    pub oldest_event_id: i64,
    pub oldest_received_at_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubConsumerBacklog {
    pub consumer_id: String,
    #[serde(default, alias = "acked_event_id")]
    pub last_event_id: i64,
    #[serde(default)]
    pub latest_event_id: i64,
    #[serde(default, alias = "pending_count")]
    pub unread_count: i64,
    #[serde(default)]
    pub oldest_event_id: Option<i64>,
    #[serde(default)]
    pub oldest_received_at_ms: Option<i64>,
    #[serde(default)]
    pub by_source: Vec<HubSourceBacklog>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UnifiedTrilogyEvent {
    HubBreakGlassMessage {
        event: Box<InboxEvent>,
        trace: CausalTraceContext,
    },
    HubMessageBatch {
        events: Vec<InboxEvent>,
        cursor_through: i64,
        has_more: bool,
        trace: CausalTraceContext,
    },
    HubConversationChanged {
        conversation: ConversationRecord,
        trace: CausalTraceContext,
    },
    CalEntityDelta {
        delta: Box<CalSyncDelta>,
        previous_cursor_ms: i64,
        echo_filtered_count: usize,
        trace: CausalTraceContext,
    },
    CalDueReminders {
        reminders: Vec<CalReminder>,
        trace: CausalTraceContext,
    },
    ProactiveWakeup {
        envelope: Box<AgentWakeupEnvelope>,
        trace: CausalTraceContext,
    },
    PeerHealthTransition {
        peer: TrilogyServiceId,
        reachable: bool,
        transport_lane: String,
        detail: String,
        at_ms: i64,
    },
    HubCursorCommitted {
        cursor: ConsumerCursor,
        at_ms: i64,
    },
}

/// Compute HMAC-SHA256 signature `sha256=<64-lowercase-hex>` over `{timestamp_ms}.{body}`,
/// bit-compatible with `aumn-cal::agent_bridge::contracts::compute_bridge_signature`.
pub fn compute_trilogy_hmac_signature(secret: &str, timestamp_ms: i64, body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC-SHA256 key");
    mac.update(timestamp_ms.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    let tag = mac.finalize().into_bytes();
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256=");
    for b in tag {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn verify_trilogy_hmac_signature(
    secret: &str,
    timestamp_ms: i64,
    now_ms: i64,
    max_skew_ms: i64,
    body: &[u8],
    provided_signature: &str,
) -> bool {
    if secret.is_empty() || (now_ms.saturating_sub(timestamp_ms)).abs() > max_skew_ms.max(0) {
        return false;
    }
    let expected = compute_trilogy_hmac_signature(secret, timestamp_ms, body);
    let prov = provided_signature.trim().as_bytes();
    let mut diff: u8 = u8::from(expected.len() != prov.len());
    for idx in 0..expected.len() {
        diff |= expected.as_bytes()[idx] ^ prov.get(idx).copied().unwrap_or(0).to_ascii_lowercase();
    }
    diff == 0
}

pub struct WebhookReplayVerifier {
    secret: String,
    max_skew_ms: i64,
    capacity: usize,
    seen: Mutex<VecDeque<(String, i64)>>,
}

impl WebhookReplayVerifier {
    pub fn new(secret: impl Into<String>, max_skew_ms: i64, capacity: usize) -> Self {
        Self {
            secret: secret.into(),
            max_skew_ms: max_skew_ms.clamp(1_000, 3_600_000),
            capacity: capacity.clamp(64, 16_384),
            seen: Mutex::new(VecDeque::new()),
        }
    }

    pub fn sign_payload(&self, timestamp_ms: i64, body: &[u8]) -> Vec<(String, String)> {
        vec![
            (HEADER_TIMESTAMP_MS.to_owned(), timestamp_ms.to_string()),
            (HEADER_SIGNATURE_256.to_owned(), compute_trilogy_hmac_signature(&self.secret, timestamp_ms, body)),
        ]
    }

    pub fn verify_and_record(&self, timestamp_header: &str, signature_header: &str, body: &[u8], now_ms: i64) -> Result<()> {
        let ts_ms: i64 = timestamp_header.trim().parse().context("invalid x-aumn-timestamp")?;
        ensure!(
            verify_trilogy_hmac_signature(&self.secret, ts_ms, now_ms, self.max_skew_ms, body, signature_header),
            "HMAC-SHA256 webhook signature verification failed or timestamp outside skew window"
        );
        let norm_sig = signature_header.trim().to_ascii_lowercase();
        let cutoff = now_ms.saturating_sub(self.max_skew_ms);
        let mut guard = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        while guard.front().is_some_and(|(_, seen_ts)| *seen_ts < cutoff) {
            guard.pop_front();
        }
        ensure!(!guard.iter().any(|(sig, _)| sig == &norm_sig), "replayed webhook signature rejected");
        if guard.len() >= self.capacity {
            guard.pop_front();
        }
        guard.push_back((norm_sig, ts_ms));
        Ok(())
    }
}

pub fn build_trilogy_provenance_marker(
    trace: &CausalTraceContext,
    hub_event_id: Option<i64>,
    cal_entity_id: Option<&str>,
    agent_tracking_id: Option<&str>,
) -> Value {
    json!({
        "trilogy_protocol": CURRENT_TRILOGY_VERSION.to_string(),
        "trace_id": trace.trace_id,
        "span_id": trace.span_id,
        "hlc": trace.hlc.encode(),
        "origin_service": trace.origin_service.as_str(),
        "hub_event_id": hub_event_id,
        "cal_entity_id": cal_entity_id,
        "agent_tracking_id": agent_tracking_id,
    })
}
