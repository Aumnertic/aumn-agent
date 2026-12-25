//! Executive Assistant & Personal LifeOS Intelligence Engine.
//!
//! Integrates conversational commitment tracking ("owed-by-me" / "waiting-on"
//! ledger), Dunbar-tier Personal CRM warmth & context dossiers, calendar-aware
//! meeting briefings & post-meeting action routing, WSJF circadian focus block
//! planning, and weekly/monthly OKR alignment reviews.

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::KnowledgeOpsResult;

pub mod commitment_ledger;
pub mod cross_pillar_bridge;
pub mod focus_planner;
pub mod meeting_intelligence;
pub mod okr_synthesizer;
pub mod persistence;
pub mod personal_crm;

use commitment_ledger::{
    CommitmentFollowUpNudge, CommitmentId, CommitmentLedger, CommitmentLedgerConfig,
    ConversationUtterance,
};
use focus_planner::{DailyFocusPlan, DailyFocusPlanner, FocusPlannerConfig, FocusTaskCandidate};
use meeting_intelligence::{
    CalendarMeetingEvent, MeetingIntelligenceEngine, PostMeetingOutcome, PreMeetingBriefing,
    ScheduleHealthReport,
};
use okr_synthesizer::{ExecutiveOkrReview, KrCheckIn, Objective, OkrReviewSynthesizer};
use persistence::LifeOsSqliteStore;
use personal_crm::{
    CadenceOutreachAlert, ContactContextDossier, ContactProfile, InteractionKind,
    InteractionTouchpoint, PersonalCrmEngine,
};

/// Unified configuration for `ExecutiveLifeOsEngine`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecutiveLifeOsConfig {
    pub ledger: CommitmentLedgerConfig,
    pub focus: FocusPlannerConfig,
}

/// Consolidated daily Chief-of-Staff morning briefing snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MorningExecutiveRadar {
    pub timestamp_epoch_secs: i64,
    pub schedule_health: ScheduleHealthReport,
    pub focus_plan: DailyFocusPlan,
    pub commitment_nudges: Vec<CommitmentFollowUpNudge>,
    pub relationship_cadence_alerts: Vec<CadenceOutreachAlert>,
    pub upcoming_meeting_briefs: Vec<PreMeetingBriefing>,
}

/// End-to-end Personal LifeOS & Executive Chief-of-Staff orchestrator.
pub struct ExecutiveLifeOsEngine {
    pub ledger: CommitmentLedger,
    pub crm: PersonalCrmEngine,
    pub meetings: MeetingIntelligenceEngine,
    pub okrs: OkrReviewSynthesizer,
    pub focus_planner: DailyFocusPlanner,
    store: Option<LifeOsSqliteStore>,
}

impl ExecutiveLifeOsEngine {
    pub fn new(
        config: ExecutiveLifeOsConfig,
        store: Option<LifeOsSqliteStore>,
    ) -> KnowledgeOpsResult<Self> {
        let self_id = config.ledger.self_speaker_id.clone();
        let mut ledger = CommitmentLedger::new(config.ledger);
        let mut crm = PersonalCrmEngine::new();
        let mut okrs = OkrReviewSynthesizer::new();

        if let Some(ref s) = store {
            for c in s.load_contacts()? {
                crm.upsert_contact(c);
            }
            for tp in s.load_interactions()? {
                crm.log_interaction(tp);
            }
            for rec in s.load_commitments()? {
                ledger.insert_manual(rec);
            }
            for obj in s.load_objectives()? {
                okrs.upsert_objective(obj);
            }
        }

        Ok(Self {
            ledger,
            crm,
            meetings: MeetingIntelligenceEngine::new(self_id),
            okrs,
            focus_planner: DailyFocusPlanner::new(config.focus),
            store,
        })
    }

    pub fn register_contact(&mut self, profile: ContactProfile) -> KnowledgeOpsResult<()> {
        if let Some(ref s) = self.store {
            s.upsert_contact(&profile)?;
        }
        self.crm.upsert_contact(profile);
        Ok(())
    }

    pub fn register_objective(&mut self, objective: Objective) -> KnowledgeOpsResult<()> {
        if let Some(ref s) = self.store {
            s.upsert_objective(&objective)?;
        }
        self.okrs.upsert_objective(objective);
        Ok(())
    }

    pub fn record_okr_checkin(
        &mut self,
        objective_id: &str,
        kr_id: &str,
        checkin: KrCheckIn,
    ) -> KnowledgeOpsResult<f64> {
        let progress = self.okrs.record_kr_checkin(objective_id, kr_id, checkin)?;
        if let Some(ref s) = self.store
            && let Some(obj) = self.okrs.objectives().get(objective_id)
        {
            s.upsert_objective(obj)?;
        }
        Ok(progress)
    }

    /// Ingests an email/chat utterance, updates `CommitmentLedger`, logs a CRM touchpoint
    /// if the counterparty is a known contact, and persists changes to SQLite.
    pub fn ingest_message(
        &mut self,
        utterance: &ConversationUtterance,
    ) -> KnowledgeOpsResult<Vec<CommitmentId>> {
        let added = self.ledger.ingest_utterance(utterance);
        if let Some(ref s) = self.store {
            for cid in &added {
                if let Some(rec) = self.ledger.get(cid) {
                    s.upsert_commitment(rec)?;
                }
            }
        }

        let self_id = &self.ledger.config.self_speaker_id;
        let initiated_by_self = utterance.speaker_id.eq_ignore_ascii_case(self_id);
        let other_party = if initiated_by_self {
            utterance.counterparty_id.as_deref()
        } else {
            Some(utterance.speaker_id.as_str())
        };

        if let Some(cid) = other_party
            && self.crm.get_contact(cid).is_some()
        {
            let tp = InteractionTouchpoint {
                interaction_id: format!("msg-{}", utterance.message_id),
                contact_id: cid.to_string(),
                timestamp_epoch_secs: utterance.timestamp_epoch_secs,
                kind: InteractionKind::DirectMessageOrEmail,
                initiated_by_self,
                summary: utterance.text.chars().take(110).collect(),
                topics: Vec::new(),
            };
            if let Some(ref s) = self.store {
                s.upsert_interaction(&tp)?;
            }
            self.crm.log_interaction(tp);
        }

        Ok(added)
    }

    pub fn contact_dossier(&self, contact_id: &str, now_epoch_secs: i64) -> Option<ContactContextDossier> {
        self.crm.build_context_dossier(contact_id, &self.ledger, now_epoch_secs)
    }

    /// Processes a post-meeting transcript, routing commitments and persisting CRM touchpoints.
    pub fn ingest_meeting_transcript(
        &mut self,
        meeting: &CalendarMeetingEvent,
        transcript: &str,
    ) -> KnowledgeOpsResult<PostMeetingOutcome> {
        let outcome = self.meetings.process_post_meeting_transcript(
            meeting,
            transcript,
            &mut self.crm,
            &mut self.ledger,
        );
        if let Some(ref s) = self.store {
            for cid in &outcome.created_commitment_ids {
                if let Some(rec) = self.ledger.get(cid) {
                    s.upsert_commitment(rec)?;
                }
            }
            for attendee in &meeting.attendee_ids {
                for tp in self.crm.interactions_for(attendee) {
                    s.upsert_interaction(tp)?;
                }
            }
        }
        Ok(outcome)
    }

    /// Compiles the daily Chief-of-Staff morning radar: calendar health, WSJF focus schedule,
    /// overdue commitment nudges, drifting CRM alerts, and pre-meeting briefing packs.
    pub fn build_morning_radar(
        &mut self,
        workday_start_secs: i64,
        workday_end_secs: i64,
        todays_meetings: &[CalendarMeetingEvent],
        extra_tasks: &[FocusTaskCandidate],
    ) -> MorningExecutiveRadar {
        let schedule_health = self.meetings.analyze_schedule_health(
            todays_meetings,
            workday_start_secs,
            workday_end_secs,
        );
        let commitment_nudges = self.ledger.generate_followup_nudges(workday_start_secs);
        let relationship_cadence_alerts = self.crm.scan_cadence_alerts(workday_start_secs);

        let mut all_candidates = self
            .focus_planner
            .candidates_from_commitments(&self.ledger, 45);
        all_candidates.extend_from_slice(extra_tasks);

        let focus_plan = self.focus_planner.build_daily_plan(
            workday_start_secs,
            workday_end_secs,
            todays_meetings,
            &all_candidates,
        );

        let upcoming_meeting_briefs: Vec<PreMeetingBriefing> = todays_meetings
            .iter()
            .map(|m| {
                self.meetings
                    .prepare_pre_meeting_brief(m, &self.crm, &self.ledger, workday_start_secs)
            })
            .collect();

        MorningExecutiveRadar {
            timestamp_epoch_secs: workday_start_secs,
            schedule_health,
            focus_plan,
            commitment_nudges,
            relationship_cadence_alerts,
            upcoming_meeting_briefs,
        }
    }

    /// Synthesizes and optionally persists a Weekly or Monthly Executive OKR Review.
    pub fn generate_okr_review(
        &self,
        review_id: &str,
        cadence_label: &str,
        meetings: &[CalendarMeetingEvent],
        now_epoch_secs: i64,
    ) -> KnowledgeOpsResult<ExecutiveOkrReview> {
        let review =
            self.okrs
                .synthesize_review(cadence_label, meetings, &self.ledger, now_epoch_secs);
        if let Some(ref s) = self.store {
            s.save_okr_review(review_id, &review)?;
        }
        Ok(review)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use okr_synthesizer::{KeyResult, KrMetricPolarity};
    use personal_crm::RelationshipTier;

    #[test]
    fn end_to_end_lifeos_chief_of_staff_radar_and_okr_review_workflow() {
        let store = LifeOsSqliteStore::open_in_memory().unwrap();
        let mut engine =
            ExecutiveLifeOsEngine::new(ExecutiveLifeOsConfig::default(), Some(store)).unwrap();

        let t0 = 1_766_900_000;
        engine
            .register_contact(ContactProfile {
                contact_id: "priya".into(),
                full_name: "Priya Nair".into(),
                organization: Some("Acme Cloud".into()),
                role_title: Some("CTO".into()),
                timezone_iana: None,
                tier: RelationshipTier::KeyCollaborator,
                custom_cadence_days: None,
                strategic_tags: BTreeSet::new(),
                personal_context_notes: vec!["Co-designing enterprise SSO".into()],
            })
            .unwrap();

        engine
            .register_objective(Objective {
                objective_id: "obj-ent".into(),
                title: "Ship Enterprise Security Suite".into(),
                horizon_label: "Q1".into(),
                strategic_weight: 2.0,
                period_start_epoch_secs: t0 - 15 * 86_400,
                period_end_epoch_secs: t0 + 75 * 86_400,
                key_results: vec![KeyResult {
                    kr_id: "kr-sso".into(),
                    title: "Onboard 10 enterprise SSO tenants".into(),
                    unit: "tenants".into(),
                    polarity: KrMetricPolarity::HigherIsBetter,
                    start_value: 0.0,
                    target_value: 10.0,
                    current_value: 3.0,
                    weight: 1.0,
                    check_ins: Vec::new(),
                }],
            })
            .unwrap();

        engine
            .ingest_message(&ConversationUtterance {
                message_id: "msg-1".into(),
                channel: "email".into(),
                speaker_id: "me".into(),
                counterparty_id: Some("priya".into()),
                timestamp_epoch_secs: t0 - 3_600,
                text: "I'll send the SAML metadata specification by EOD.".into(),
                linked_objective_id: Some("obj-ent".into()),
            })
            .unwrap();

        let mtg = CalendarMeetingEvent {
            meeting_id: "mtg-sso".into(),
            title: "SSO Design Review".into(),
            start_epoch_secs: t0 + 4 * 3_600,
            end_epoch_secs: t0 + 5 * 3_600,
            attendee_ids: vec!["me".into(), "priya".into()],
            explicit_agenda: vec!["Validate SAML assertions".into()],
            linked_objective_id: Some("obj-ent".into()),
            is_optional: false,
        };

        let radar = engine.build_morning_radar(t0, t0 + 8 * 3_600, std::slice::from_ref(&mtg), &[]);
        assert_eq!(radar.focus_plan.scheduled_blocks.len(), 1);
        assert_eq!(radar.upcoming_meeting_briefs.len(), 1);

        let okr_rev = engine
            .generate_okr_review("rev-w1", "Weekly", &[mtg], t0)
            .unwrap();
        assert!(okr_rev.portfolio_completion_score >= 0.29);
    }
}
