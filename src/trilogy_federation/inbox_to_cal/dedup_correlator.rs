//! Smart Multi-Message Thread & Cross-Channel Proposal Deduplicator (`ProposalDraftCorrelator`).
//!
//! Solves multi-turn chat fragmentation: when 4 messages in a Slack/Feishu/Telegram thread negotiate
//! one meeting ("Let's sync tomorrow at 2pm" -> "Actually can we move to 3:30pm?" -> "Zoom link: ..."
//! -> "+1 works for me"), correlates them onto a single [`DraftProposalCluster`] via:
//! 1. Exact RFC 5545 `ics_uid` identity
//! 2. Active `(source, conversation_id)` thread negotiation window (`thread_coalesce_window_ms`)
//! 3. Bilingual Jieba + ASCII 64-bit SimHash Hamming distance + Jaccard token similarity + participant overlap
//! 4. User-dismissed topic tombstone suppression so dismissed threads do not re-spawn proposals!

use std::collections::BTreeSet;
use std::sync::OnceLock;

use jieba_rs::Jieba;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::intent_extractor::{CompiledIntentKind, ExtractedHubIntent};

fn shared_jieba() -> &'static Jieba {
    static JIEBA: OnceLock<Jieba> = OnceLock::new();
    JIEBA.get_or_init(Jieba::new)
}

/// Lifecycle state of a correlated draft cluster stored in SQLite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterLifecycleState {
    DraftTentative,
    Confirmed,
    Cancelled,
    DismissedTombstone,
}

impl ClusterLifecycleState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DraftTentative => "draft_tentative",
            Self::Confirmed => "confirmed",
            Self::Cancelled => "cancelled",
            Self::DismissedTombstone => "dismissed_tombstone",
        }
    }

    pub fn from_db(raw: &str) -> Self {
        match raw {
            "confirmed" => Self::Confirmed,
            "cancelled" => Self::Cancelled,
            "dismissed_tombstone" => Self::DismissedTombstone,
            _ => Self::DraftTentative,
        }
    }
}

/// Persisted snapshot of an active meeting/todo/tracker draft cluster across multiple `aumn-hub` messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DraftProposalCluster {
    pub cluster_id: String,
    pub entity_flavor: String, // "event" | "todo" | "tracker"
    pub source: String,
    pub conversation_id: Option<String>,
    pub ics_uid: Option<String>,
    pub title: String,
    pub title_simhash: u64,
    pub description: String,
    pub location: Option<String>,
    pub conference_url: Option<String>,
    pub start_at_ms: i64,
    pub end_at_ms: i64,
    pub all_day: bool,
    pub timezone: String,
    pub priority: i64,
    pub confidence: f64,
    pub peer_confirmations: u32,
    pub participants: Vec<String>,
    pub source_hub_ids: Vec<i64>,
    pub cal_entity_id: Option<String>,
    pub cal_entity_version: Option<i64>,
    pub agent_tracking_id: Option<String>,
    pub state: ClusterLifecycleState,
    pub first_message_at_ms: i64,
    pub last_message_at_ms: i64,
}

/// Action instructed by [`ProposalDraftCorrelator::correlate`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum CorrelationDecision {
    /// Start a brand-new proposal cluster and create a new tentative entity in `aumn-cal`.
    CreateNewCluster {
        cluster_id: String,
        title_simhash: u64,
    },
    /// Merge this message into an existing cluster (`PATCH` time/location/description on `aumn-cal`).
    UpdateExistingCluster {
        cluster_id: String,
        matched_reason: String,
        time_shifted: bool,
        location_enriched: bool,
        new_confidence: f64,
    },
    /// Cancel an existing cluster and transition its mapped `aumn-cal` event to `cancelled`.
    CancelExistingCluster {
        cluster_id: String,
        matched_reason: String,
    },
    /// Suppress because the topic matches a user-dismissed tombstone or orphan confirmation vote.
    SuppressNoOp {
        reason: String,
    },
}

/// Tuning knobs for [`ProposalDraftCorrelator`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DedupCorrelatorConfig {
    /// Maximum gap between messages in the same `(source, conversation_id)` thread to auto-correlate
    /// reschedules, conference URLs, and `+1` votes onto the active meeting draft (default: 18 hours).
    pub thread_coalesce_window_ms: i64,
    /// Maximum SimHash Hamming distance (`0..=64`) considered near-duplicate across channels (default: `12`).
    pub max_simhash_hamming_distance: u32,
    /// Minimum Jaccard token overlap (`0.0..=1.0`) for cross-thread topic correlation (default: `0.42`).
    pub min_jaccard_similarity: f64,
    /// Maximum start-time distance for cross-channel duplicate invite merging (default: 4 hours).
    pub cross_channel_time_proximity_ms: i64,
}

impl Default for DedupCorrelatorConfig {
    fn default() -> Self {
        Self {
            thread_coalesce_window_ms: 18 * 3_600_000,
            max_simhash_hamming_distance: 12,
            min_jaccard_similarity: 0.42,
            cross_channel_time_proximity_ms: 4 * 3_600_000,
        }
    }
}

/// Stateless correlation engine matching an [`ExtractedHubIntent`] against active clusters & tombstones.
#[derive(Debug, Clone, Default)]
pub struct ProposalDraftCorrelator {
    cfg: DedupCorrelatorConfig,
}

impl ProposalDraftCorrelator {
    pub fn new(cfg: DedupCorrelatorConfig) -> Self {
        Self { cfg }
    }

    pub fn config(&self) -> &DedupCorrelatorConfig {
        &self.cfg
    }

    /// Correlate an actionable [`ExtractedHubIntent`] against active/tombstoned clusters.
    pub fn correlate(
        &self,
        intent: &ExtractedHubIntent,
        message_ts_ms: i64,
        candidates: &[DraftProposalCluster],
        dismissed_simhashes: &[u64],
    ) -> CorrelationDecision {
        if !intent.kind.is_actionable() {
            return CorrelationDecision::SuppressNoOp {
                reason: "non-actionable informational message".to_owned(),
            };
        }

        let target_flavor = match intent.kind {
            CompiledIntentKind::ActionDeadlineTodo => "todo",
            CompiledIntentKind::WaitingOnCommitment => "tracker",
            _ => "event",
        };

        let title_hash = compute_bilingual_simhash(&intent.synthesized_title);

        // 0. Check explicit user-dismissed topic tombstones first!
        if dismissed_simhashes
            .iter()
            .any(|&tomb| hamming_distance_u64(tomb, title_hash) <= 6)
        {
            return CorrelationDecision::SuppressNoOp {
                reason: "suppressed by user-dismissed topic tombstone".to_owned(),
            };
        }

        let incoming_uid = intent
            .ics_invite
            .as_ref()
            .and_then(|i| i.uid.as_deref())
            .filter(|u| !u.is_empty());

        // 1. Exact RFC 5545 `ics_uid` match across any channel (e.g. Email + Slack Calendar bot).
        if let Some(uid) = incoming_uid
            && let Some(existing) = candidates
                .iter()
                .find(|c| c.ics_uid.as_deref() == Some(uid))
        {
            return self.decide_against_match(intent, existing, "exact_ics_uid");
        }

        // 2. Same `(source, conversation_id)` active thread negotiation window!
        if target_flavor == "event"
            && let Some(cid) = intent.conversation_id.as_deref()
        {
            let thread_match = candidates
                .iter()
                .filter(|c| {
                    c.entity_flavor == "event"
                        && c.source == intent.source
                        && c.conversation_id.as_deref() == Some(cid)
                        && (message_ts_ms.saturating_sub(c.last_message_at_ms)).abs()
                            <= self.cfg.thread_coalesce_window_ms
                })
                .max_by_key(|c| c.last_message_at_ms);

            if let Some(existing) = thread_match {
                if existing.state == ClusterLifecycleState::DismissedTombstone {
                    return CorrelationDecision::SuppressNoOp {
                        reason: format!("thread cluster `{}` was dismissed", existing.cluster_id),
                    };
                }
                // If it's a reschedule, cancel, confirmation vote, conference URL drop, or overlapping topic:
                let topic_sim = bilingual_jaccard_similarity(&existing.title, &intent.synthesized_title);
                let is_followup_turn = matches!(
                    intent.kind,
                    CompiledIntentKind::MeetingReschedule
                        | CompiledIntentKind::MeetingCancellation
                        | CompiledIntentKind::PeerConfirmationVote
                ) || (intent.temporal.is_none() && intent.conference_url.is_some())
                    || topic_sim >= 0.22
                    || hamming_distance_u64(existing.title_simhash, title_hash)
                        <= self.cfg.max_simhash_hamming_distance;

                if is_followup_turn {
                    return self.decide_against_match(intent, existing, "same_thread_negotiation");
                }
            }
        }

        // 3. Cross-channel / multi-message semantic & temporal similarity match (e.g., same meeting
        //    mentioned in Email AND DingTalk, or same deadline todo repeated twice).
        let mut best_semantic: Option<(&DraftProposalCluster, f64)> = None;
        for cand in candidates.iter().filter(|c| c.entity_flavor == target_flavor) {
            let ham = hamming_distance_u64(cand.title_simhash, title_hash);
            let jacc = bilingual_jaccard_similarity(&cand.title, &intent.synthesized_title);
            let part_overlap = participant_overlap_ratio(&cand.participants, &intent.participants);

            let time_close = match &intent.temporal {
                Some(t) => {
                    (t.start_at_ms.saturating_sub(cand.start_at_ms)).abs()
                        <= self.cfg.cross_channel_time_proximity_ms
                }
                None => false,
            };

            let semantic_hit = (ham <= self.cfg.max_simhash_hamming_distance || jacc >= self.cfg.min_jaccard_similarity)
                && (time_close || part_overlap >= 0.5 || intent.kind == CompiledIntentKind::MeetingReschedule);

            if semantic_hit {
                let score = jacc * 0.6 + part_overlap * 0.25 + if time_close { 0.15 } else { 0.0 };
                if best_semantic.is_none_or(|(_, prev)| score > prev) {
                    best_semantic = Some((cand, score));
                }
            }
        }

        if let Some((existing, _)) = best_semantic {
            if existing.state == ClusterLifecycleState::DismissedTombstone {
                return CorrelationDecision::SuppressNoOp {
                    reason: format!("matched dismissed cluster `{}`", existing.cluster_id),
                };
            }
            return self.decide_against_match(intent, existing, "cross_message_semantic_dedup");
        }

        // 4. Standalone `+1` / cancellation / dateless URL without any matching active draft -> ignore!
        if matches!(
            intent.kind,
            CompiledIntentKind::PeerConfirmationVote | CompiledIntentKind::MeetingCancellation
        ) || (intent.temporal.is_none() && target_flavor == "event")
        {
            return CorrelationDecision::SuppressNoOp {
                reason: "follow-up signal without an active draft proposal in context".to_owned(),
            };
        }

        let seed = format!(
            "{}:{}:{}:{}",
            target_flavor,
            intent.source,
            intent.conversation_id.as_deref().unwrap_or("direct"),
            intent.hub_event_id
        );
        let digest = format!("{:x}", Sha256::digest(seed.as_bytes()));
        CorrelationDecision::CreateNewCluster {
            cluster_id: format!("clst_{}", &digest[..20]),
            title_simhash: title_hash,
        }
    }

    fn decide_against_match(
        &self,
        intent: &ExtractedHubIntent,
        existing: &DraftProposalCluster,
        reason: &str,
    ) -> CorrelationDecision {
        if intent.kind == CompiledIntentKind::MeetingCancellation {
            return CorrelationDecision::CancelExistingCluster {
                cluster_id: existing.cluster_id.clone(),
                matched_reason: reason.to_owned(),
            };
        }

        let time_shifted = intent
            .temporal
            .as_ref()
            .is_some_and(|t| t.start_at_ms != existing.start_at_ms || t.end_at_ms != existing.end_at_ms);

        let incoming_loc = intent
            .conference_url
            .as_deref()
            .or(intent.physical_location.as_deref());
        let location_enriched = incoming_loc.is_some()
            && incoming_loc != existing.conference_url.as_deref()
            && incoming_loc != existing.location.as_deref();

        let boost = if intent.kind == CompiledIntentKind::PeerConfirmationVote {
            0.06
        } else {
            0.03
        };
        let new_confidence = (existing.confidence.max(intent.confidence) + boost).min(0.99);

        CorrelationDecision::UpdateExistingCluster {
            cluster_id: existing.cluster_id.clone(),
            matched_reason: reason.to_owned(),
            time_shifted,
            location_enriched,
            new_confidence,
        }
    }

    /// Apply an incoming [`ExtractedHubIntent`] patch onto a mutable [`DraftProposalCluster`].
    pub fn apply_merge_into_cluster(
        cluster: &mut DraftProposalCluster,
        intent: &ExtractedHubIntent,
        message_ts_ms: i64,
        new_confidence: f64,
    ) {
        if !cluster.source_hub_ids.contains(&intent.hub_event_id) {
            cluster.source_hub_ids.push(intent.hub_event_id);
        }
        if let Some(t) = &intent.temporal {
            cluster.start_at_ms = t.start_at_ms;
            cluster.end_at_ms = t.end_at_ms;
            cluster.all_day = t.all_day;
            cluster.timezone.clone_from(&t.timezone);
        }
        if let Some(url) = &intent.conference_url {
            cluster.conference_url = Some(url.clone());
            if cluster.location.is_none() {
                cluster.location = Some(url.clone());
            }
        }
        if let Some(room) = &intent.physical_location {
            cluster.location = Some(room.clone());
        }
        if intent.kind == CompiledIntentKind::PeerConfirmationVote {
            cluster.peer_confirmations = cluster.peer_confirmations.saturating_add(1);
        }
        for p in &intent.participants {
            if !cluster.participants.iter().any(|existing| existing.eq_ignore_ascii_case(p)) {
                cluster.participants.push(p.clone());
            }
        }
        if !intent.summary_notes.is_empty() && cluster.description.len() < 1_600 {
            cluster.description.push('\n');
            cluster.description.push_str(&intent.summary_notes);
        }
        cluster.priority = cluster.priority.min(intent.priority);
        cluster.confidence = new_confidence;
        cluster.last_message_at_ms = cluster.last_message_at_ms.max(message_ts_ms);
    }
}

/// Tokenize bilingual English + Chinese text using `jieba-rs` while stripping stopwords/punctuation.
pub fn tokenize_bilingual_topic(text: &str) -> BTreeSet<String> {
    const STOPWORDS: &[&str] = &[
        "the", "a", "an", "to", "at", "on", "in", "for", "of", "and", "or", "with", "let", "lets",
        "sync", "meeting", "call", "re", "fwd", "我们", "一下", "的", "了", "在", "和", "会议", "开会",
    ];
    let mut out = BTreeSet::new();
    for raw in shared_jieba().cut_for_search(text, true) {
        let tok = raw.word.trim().to_lowercase();
        if tok.chars().count() < 2 && !tok.chars().next().is_some_and(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c)) {
            continue;
        }
        if tok.chars().all(|c| !c.is_alphanumeric()) || STOPWORDS.contains(&tok.as_str()) {
            continue;
        }
        out.insert(tok);
    }
    out
}

/// Compute a 64-bit Charikar SimHash fingerprint over bilingual topic tokens.
pub fn compute_bilingual_simhash(text: &str) -> u64 {
    let tokens = tokenize_bilingual_topic(text);
    if tokens.is_empty() {
        return 0;
    }
    let mut weights = [0i32; 64];
    for tok in tokens {
        let digest = Sha256::digest(tok.as_bytes());
        let mut h_bytes = [0u8; 8];
        h_bytes.copy_from_slice(&digest[..8]);
        let h = u64::from_le_bytes(h_bytes);
        let w = (tok.chars().count().min(6)) as i32;
        for (bit, slot) in weights.iter_mut().enumerate() {
            if ((h >> bit) & 1) == 1 {
                *slot += w;
            } else {
                *slot -= w;
            }
        }
    }
    let mut fingerprint = 0u64;
    for (bit, &score) in weights.iter().enumerate() {
        if score > 0 {
            fingerprint |= 1u64 << bit;
        }
    }
    fingerprint
}

pub const fn hamming_distance_u64(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

pub fn bilingual_jaccard_similarity(a: &str, b: &str) -> f64 {
    let set_a = tokenize_bilingual_topic(a);
    let set_b = tokenize_bilingual_topic(b);
    if set_a.is_empty() && set_b.is_empty() {
        return 1.0;
    }
    let inter = set_a.intersection(&set_b).count();
    let union = set_a.union(&set_b).count();
    if union == 0 { 0.0 } else { inter as f64 / union as f64 }
}

fn participant_overlap_ratio(a: &[String], b: &[String]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let norm_a: BTreeSet<String> = a.iter().map(|s| s.to_lowercase()).collect();
    let norm_b: BTreeSet<String> = b.iter().map(|s| s.to_lowercase()).collect();
    let inter = norm_a.intersection(&norm_b).count();
    let denom = norm_a.len().min(norm_b.len());
    if denom == 0 { 0.0 } else { inter as f64 / denom as f64 }
}
