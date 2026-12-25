//! Personal CRM Relationship Cadence, Exponential Warmth Decay & Context Dossier Builder.
//!
//! Models Dunbar-circle relationship tiers with target touchpoint cadences,
//! computes exponential relationship warmth decay and inbound/outbound reciprocity
//! balance across interaction histories, flags drifting key relationships before
//! they go cold, and compiles rich pre-interaction executive context dossiers.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::lifeos::commitment_ledger::{
    CommitmentDirection, CommitmentLedger, CounterpartyReliabilityScore,
};

pub type ContactId = String;

/// Dunbar-inspired relationship tier defining target check-in cadence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum RelationshipTier {
    /// Core leadership / direct reports / daily-weekly partners (~7 day cadence).
    InnerCircle,
    /// Key cross-functional collaborators & customers (~14 day cadence).
    KeyCollaborator,
    /// Mentors, investors, board advisors, strategic peers (~30 day cadence).
    StrategicAdvisor,
    /// Broader professional ecosystem (~60 day cadence).
    ActiveNetwork,
    /// Long-term alumni & acquaintances (~120 day cadence).
    ExtendedKeepInTouch,
}

impl RelationshipTier {
    pub fn default_cadence_days(self) -> f64 {
        match self {
            Self::InnerCircle => 7.0,
            Self::KeyCollaborator => 14.0,
            Self::StrategicAdvisor => 30.0,
            Self::ActiveNetwork => 60.0,
            Self::ExtendedKeepInTouch => 120.0,
        }
    }

    pub fn strategic_weight(self) -> f64 {
        match self {
            Self::InnerCircle => 1.5,
            Self::KeyCollaborator => 1.3,
            Self::StrategicAdvisor => 1.25,
            Self::ActiveNetwork => 0.9,
            Self::ExtendedKeepInTouch => 0.6,
        }
    }
}

/// Modality of a logged relationship touchpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InteractionKind {
    OneOnOneMeeting,
    GroupMeeting,
    DirectMessageOrEmail,
    SharedArtifactCollaboration,
    IntroOrReferral,
}

impl InteractionKind {
    pub fn depth_multiplier(self) -> f64 {
        match self {
            Self::OneOnOneMeeting => 1.00,
            Self::IntroOrReferral => 0.90,
            Self::SharedArtifactCollaboration => 0.75,
            Self::GroupMeeting => 0.55,
            Self::DirectMessageOrEmail => 0.45,
        }
    }
}

/// Logged interaction with a contact.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractionTouchpoint {
    pub interaction_id: String,
    pub contact_id: ContactId,
    pub timestamp_epoch_secs: i64,
    pub kind: InteractionKind,
    /// `true` if initiated by the user; `false` if initiated by the contact.
    pub initiated_by_self: bool,
    pub summary: String,
    pub topics: Vec<String>,
}

/// Master profile record for a person in the Personal CRM.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContactProfile {
    pub contact_id: ContactId,
    pub full_name: String,
    pub organization: Option<String>,
    pub role_title: Option<String>,
    pub timezone_iana: Option<String>,
    pub tier: RelationshipTier,
    /// Optional custom cadence override in days; falls back to `tier.default_cadence_days()`.
    pub custom_cadence_days: Option<f64>,
    pub strategic_tags: BTreeSet<String>,
    pub personal_context_notes: Vec<String>,
}

impl ContactProfile {
    pub fn target_cadence_days(&self) -> f64 {
        self.custom_cadence_days
            .unwrap_or_else(|| self.tier.default_cadence_days())
            .max(1.0)
    }
}

/// Prioritized outreach recommendation when a relationship's warmth decays past target cadence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CadenceOutreachAlert {
    pub contact_id: ContactId,
    pub full_name: String,
    pub tier: RelationshipTier,
    pub days_since_last_touch: f64,
    pub target_cadence_days: f64,
    pub warmth_score: f64,
    pub priority_score: f64,
    pub suggested_opener: String,
}

/// Comprehensive 360-degree executive briefing dossier compiled for a specific contact.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContactContextDossier {
    pub contact: ContactProfile,
    pub warmth_score: f64,
    /// Ratio of user-initiated vs. total interactions (`0.50` = balanced two-way reciprocity).
    pub reciprocity_balance: f64,
    pub days_since_last_interaction: Option<f64>,
    pub cadence_overdue_days: f64,
    pub recent_interactions: Vec<InteractionTouchpoint>,
    pub recurring_topics: Vec<String>,
    pub owed_by_me_items: Vec<String>,
    pub waiting_on_items: Vec<String>,
    pub reliability: CounterpartyReliabilityScore,
    pub talking_points: Vec<String>,
}

/// Personal CRM engine tracking contacts, interaction touchpoints, warmth decay, and dossiers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersonalCrmEngine {
    contacts: BTreeMap<ContactId, ContactProfile>,
    interactions_by_contact: BTreeMap<ContactId, Vec<InteractionTouchpoint>>,
}

impl PersonalCrmEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn contact_count(&self) -> usize {
        self.contacts.len()
    }

    pub fn upsert_contact(&mut self, profile: ContactProfile) {
        self.contacts.insert(profile.contact_id.clone(), profile);
    }

    pub fn get_contact(&self, contact_id: &str) -> Option<&ContactProfile> {
        self.contacts.get(contact_id)
    }

    pub fn contacts(&self) -> &BTreeMap<ContactId, ContactProfile> {
        &self.contacts
    }

    pub fn log_interaction(&mut self, touchpoint: InteractionTouchpoint) {
        let list = self
            .interactions_by_contact
            .entry(touchpoint.contact_id.clone())
            .or_default();
        list.push(touchpoint);
        list.sort_by_key(|t| t.timestamp_epoch_secs);
    }

    pub fn interactions_for(&self, contact_id: &str) -> &[InteractionTouchpoint] {
        self.interactions_by_contact
            .get(contact_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Computes cumulative exponential-decay relationship warmth in `[0.0, 1.0]` at `now_epoch_secs`,
    /// where each touchpoint decays with half-life equal to `contact.target_cadence_days()`.
    pub fn compute_warmth_score(&self, contact_id: &str, now_epoch_secs: i64) -> f64 {
        let Some(contact) = self.contacts.get(contact_id) else {
            return 0.0;
        };
        let history = self.interactions_for(contact_id);
        if history.is_empty() {
            return 0.0;
        }

        let half_life_days = contact.target_cadence_days();
        let mut energy = 0.0;
        for tp in history {
            let age_days = ((now_epoch_secs - tp.timestamp_epoch_secs).max(0) as f64) / 86_400.0;
            let decay = (-std::f64::consts::LN_2 * (age_days / half_life_days)).exp();
            energy += tp.kind.depth_multiplier() * decay;
        }

        // Smooth saturating transform mapping cumulative decayed energy -> [0.0, 1.0)
        (1.0 - (-0.85 * energy).exp()).clamp(0.0, 1.0)
    }

    /// Identifies relationships drifting past target cadence or falling below warmth thresholds.
    pub fn scan_cadence_alerts(&self, now_epoch_secs: i64) -> Vec<CadenceOutreachAlert> {
        let mut alerts = Vec::new();

        for (cid, contact) in &self.contacts {
            let target_days = contact.target_cadence_days();
            let history = self.interactions_for(cid);
            let days_since = history
                .last()
                .map(|last| ((now_epoch_secs - last.timestamp_epoch_secs).max(0) as f64) / 86_400.0)
                .unwrap_or(target_days * 2.0);

            let warmth = self.compute_warmth_score(cid, now_epoch_secs);
            if days_since < target_days && warmth >= 0.35 {
                continue;
            }

            let overdue_ratio = (days_since / target_days).max(1.0);
            let priority = contact.tier.strategic_weight() * overdue_ratio * (1.1 - 0.5 * warmth);

            let last_topic = history
                .last()
                .and_then(|h| h.topics.first().cloned())
                .or_else(|| contact.personal_context_notes.first().cloned())
                .unwrap_or_else(|| "recent priorities".to_string());

            let opener = format!(
                "Reconnect with {} ({:.0}d since last check-in; target {:.0}d) — ask how `{}` progressed.",
                contact.full_name, days_since, target_days, last_topic
            );

            alerts.push(CadenceOutreachAlert {
                contact_id: cid.clone(),
                full_name: contact.full_name.clone(),
                tier: contact.tier,
                days_since_last_touch: days_since,
                target_cadence_days: target_days,
                warmth_score: warmth,
                priority_score: priority,
                suggested_opener: opener,
            });
        }

        alerts.sort_by(|a, b| {
            b.priority_score
                .partial_cmp(&a.priority_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        alerts
    }

    /// Synthesizes a complete 360-degree `ContactContextDossier` joining CRM history and `CommitmentLedger`.
    pub fn build_context_dossier(
        &self,
        contact_id: &str,
        ledger: &CommitmentLedger,
        now_epoch_secs: i64,
    ) -> Option<ContactContextDossier> {
        let contact = self.contacts.get(contact_id)?.clone();
        let history = self.interactions_for(contact_id);
        let warmth = self.compute_warmth_score(contact_id, now_epoch_secs);

        let reciprocity_balance = if history.is_empty() {
            0.50
        } else {
            let self_init = history.iter().filter(|h| h.initiated_by_self).count() as f64;
            self_init / (history.len() as f64)
        };

        let days_since = history
            .last()
            .map(|h| ((now_epoch_secs - h.timestamp_epoch_secs).max(0) as f64) / 86_400.0);
        let cadence_overdue = days_since
            .map(|d| (d - contact.target_cadence_days()).max(0.0))
            .unwrap_or(contact.target_cadence_days());

        // Aggregate recurring topics ordered by frequency
        let mut topic_counts: BTreeMap<String, usize> = BTreeMap::new();
        for tp in history {
            for t in &tp.topics {
                *topic_counts.entry(t.to_lowercase()).or_insert(0) += 1;
            }
        }
        let mut sorted_topics: Vec<(String, usize)> = topic_counts.into_iter().collect();
        sorted_topics.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let recurring_topics: Vec<String> =
            sorted_topics.into_iter().take(5).map(|(t, _)| t).collect();

        let owed_by_me_items: Vec<String> = ledger
            .active_by_direction(CommitmentDirection::OwedByMe, Some(contact_id))
            .into_iter()
            .map(|r| format!("[{:?}] {}", r.status, r.description))
            .collect();

        let waiting_on_items: Vec<String> = ledger
            .active_by_direction(CommitmentDirection::WaitingOn, Some(contact_id))
            .into_iter()
            .map(|r| format!("[{:?}] {}", r.status, r.description))
            .collect();

        let reliability = ledger.counterparty_reliability(contact_id);

        let mut talking_points = Vec::new();
        if !owed_by_me_items.is_empty() {
            talking_points.push(format!(
                "Address {} open deliverable(s) you owe {}: {}",
                owed_by_me_items.len(),
                contact.full_name,
                owed_by_me_items[0]
            ));
        }
        if !waiting_on_items.is_empty() {
            talking_points.push(format!(
                "Review status on {} item(s) waiting on {}: {}",
                waiting_on_items.len(),
                contact.full_name,
                waiting_on_items[0]
            ));
        }
        if let Some(last) = history.last() {
            talking_points.push(format!(
                "Follow up on last touchpoint ({}): {}",
                format!("{:?}", last.kind),
                last.summary
            ));
        }
        for note in contact.personal_context_notes.iter().take(2) {
            talking_points.push(format!("Personal context: {note}"));
        }

        let recent_interactions: Vec<InteractionTouchpoint> =
            history.iter().rev().take(5).cloned().collect();

        Some(ContactContextDossier {
            contact,
            warmth_score: warmth,
            reciprocity_balance,
            days_since_last_interaction: days_since,
            cadence_overdue_days: cadence_overdue,
            recent_interactions,
            recurring_topics,
            owed_by_me_items,
            waiting_on_items,
            reliability,
            talking_points,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ops::lifeos::commitment_ledger::ConversationUtterance;

    #[test]
    fn computes_warmth_decay_flags_drifting_cadence_and_builds_context_dossier() {
        let mut crm = PersonalCrmEngine::new();
        let now = 1_766_700_000;

        crm.upsert_contact(ContactProfile {
            contact_id: "elena".into(),
            full_name: "Elena Rostova".into(),
            organization: Some("Horizon Ventures".into()),
            role_title: Some("Partner".into()),
            timezone_iana: Some("America/New_York".into()),
            tier: RelationshipTier::StrategicAdvisor, // 30d target cadence
            custom_cadence_days: None,
            strategic_tags: ["fundraising".to_string(), "board".to_string()]
                .into_iter()
                .collect(),
            personal_context_notes: vec!["Running Tokyo marathon in March".into()],
        });

        // Last interaction was 45 days ago -> overdue on 30-day advisor cadence!
        crm.log_interaction(InteractionTouchpoint {
            interaction_id: "tp-1".into(),
            contact_id: "elena".into(),
            timestamp_epoch_secs: now - 45 * 86_400,
            kind: InteractionKind::OneOnOneMeeting,
            initiated_by_self: true,
            summary: "Reviewed Series B expansion milestones".into(),
            topics: vec!["Series-B".into(), "ARR-retention".into()],
        });

        let alerts = crm.scan_cadence_alerts(now);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].contact_id, "elena");
        assert!(alerts[0].days_since_last_touch >= 44.9);

        let mut ledger = CommitmentLedger::default();
        ledger.ingest_utterance(&ConversationUtterance {
            message_id: "m-elena".into(),
            channel: "email".into(),
            speaker_id: "me".into(),
            counterparty_id: Some("elena".into()),
            timestamp_epoch_secs: now - 86_400,
            text: "I'll send the updated net dollar retention cohort deck tomorrow.".into(),
            linked_objective_id: None,
        });

        let dossier = crm
            .build_context_dossier("elena", &ledger, now)
            .expect("dossier");
        assert_eq!(dossier.owed_by_me_items.len(), 1);
        assert!(!dossier.talking_points.is_empty());
    }
}
