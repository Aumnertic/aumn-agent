//! Conversation Commitment, Promise & Deadline Ledger ("Owed-By-Me" vs. "Waiting-On").
//!
//! Extracts outbound personal promises (`OwedByMe`) and inbound counterparty
//! obligations (`WaitingOn`) from emails, chat threads, and meeting transcripts,
//! resolves relative and ISO deadline expressions against utterance timestamps,
//! tracks lifecycle transitions (`Open`, `AtRisk`, `Overdue`, `Fulfilled`),
//! computes per-person fulfillment reliability, and drafts polite follow-up nudges.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{KnowledgeOpsError, KnowledgeOpsResult, deterministic_digest_hex};

pub type CommitmentId = String;

/// Directionality of an extracted interpersonal obligation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum CommitmentDirection {
    /// Promise made by the user/executive to a counterparty.
    OwedByMe,
    /// Deliverable promised by a counterparty that the user is waiting on.
    WaitingOn,
}

/// Lifecycle state of a tracked commitment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommitmentStatus {
    Open,
    AtRisk,
    Overdue,
    Fulfilled,
    Cancelled,
}

/// Raw conversational turn from email, Slack/Telegram, or meeting transcript.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationUtterance {
    pub message_id: String,
    pub channel: String,
    pub speaker_id: String,
    pub counterparty_id: Option<String>,
    pub timestamp_epoch_secs: i64,
    pub text: String,
    pub linked_objective_id: Option<String>,
}

/// Structured obligation entry stored in the commitment ledger.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitmentRecord {
    pub commitment_id: CommitmentId,
    pub direction: CommitmentDirection,
    /// Counterparty person identifier (who we owe, or who we are waiting on).
    pub counterparty_id: String,
    pub description: String,
    pub source_channel: String,
    pub source_message_id: String,
    pub created_epoch_secs: i64,
    pub due_epoch_secs: Option<i64>,
    pub fulfilled_epoch_secs: Option<i64>,
    pub status: CommitmentStatus,
    pub priority_weight: f64,
    pub linked_objective_id: Option<String>,
    pub nudge_count: u32,
    pub last_nudge_epoch_secs: Option<i64>,
}

/// Automated follow-up reminder or escalation draft for a `WaitingOn` or `OwedByMe` item.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitmentFollowUpNudge {
    pub commitment_id: CommitmentId,
    pub counterparty_id: String,
    pub direction: CommitmentDirection,
    pub hours_past_due: f64,
    pub urgency_score: f64,
    pub suggested_message: String,
}

/// Reliability scorecard summarizing historical promise fulfillment with a counterparty.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CounterpartyReliabilityScore {
    pub counterparty_id: String,
    pub total_waiting_on: usize,
    pub fulfilled_on_time: usize,
    pub fulfilled_late: usize,
    pub currently_overdue: usize,
    /// Empirical reliability ratio in `[0.0, 1.0]`.
    pub reliability_index: f64,
}

/// Configuration for commitment extraction, risk windows, and nudge cooldowns.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitmentLedgerConfig {
    /// Canonical user/self speaker identifier (e.g. `"me"` or executive handle).
    pub self_speaker_id: String,
    /// Hours before deadline within which an unfulfilled item transitions to `AtRisk`.
    pub at_risk_window_hours: f64,
    /// Minimum hours between consecutive follow-up nudges on the same commitment.
    pub min_nudge_cooldown_hours: f64,
    /// Default fallback deadline horizon (in hours) when an explicit commitment has no time phrase.
    pub default_implicit_due_hours: Option<f64>,
}

impl Default for CommitmentLedgerConfig {
    fn default() -> Self {
        Self {
            self_speaker_id: "me".to_string(),
            at_risk_window_hours: 24.0,
            min_nudge_cooldown_hours: 48.0,
            default_implicit_due_hours: Some(72.0),
        }
    }
}

/// Stateful ledger managing `OwedByMe` and `WaitingOn` commitments.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitmentLedger {
    pub config: CommitmentLedgerConfig,
    records: BTreeMap<CommitmentId, CommitmentRecord>,
}

impl Default for CommitmentLedger {
    fn default() -> Self {
        Self::new(CommitmentLedgerConfig::default())
    }
}

impl CommitmentLedger {
    pub fn new(config: CommitmentLedgerConfig) -> Self {
        Self {
            config,
            records: BTreeMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&CommitmentRecord> {
        self.records.get(id)
    }

    pub fn all_records(&self) -> Vec<&CommitmentRecord> {
        self.records.values().collect()
    }

    pub fn insert_manual(&mut self, record: CommitmentRecord) -> CommitmentId {
        let id = record.commitment_id.clone();
        self.records.insert(id.clone(), record);
        id
    }

    /// Scans a `ConversationUtterance`, extracts any speech-act commitments, and registers them.
    pub fn ingest_utterance(&mut self, utterance: &ConversationUtterance) -> Vec<CommitmentId> {
        let speaker_is_self = utterance
            .speaker_id
            .eq_ignore_ascii_case(&self.config.self_speaker_id);

        let mut added_ids = Vec::new();
        for raw_sent in split_utterance_clauses(&utterance.text) {
            let Some((direction, counterparty, action_desc)) = detect_commitment_clause(
                raw_sent,
                speaker_is_self,
                &utterance.speaker_id,
                utterance.counterparty_id.as_deref(),
            ) else {
                continue;
            };

            let explicit_due =
                resolve_relative_deadline_secs(raw_sent, utterance.timestamp_epoch_secs);
            let due_epoch_secs = explicit_due.or_else(|| {
                self.config
                    .default_implicit_due_hours
                    .map(|hrs| utterance.timestamp_epoch_secs + (hrs * 3_600.0) as i64)
            });

            let priority = infer_commitment_priority(raw_sent);
            let cid = format!(
                "cmt-{}",
                deterministic_digest_hex(
                    &format!("{}:{direction:?}:{counterparty}:{action_desc}", utterance.message_id),
                    10,
                )
            );

            if !self.records.contains_key(&cid) {
                self.records.insert(
                    cid.clone(),
                    CommitmentRecord {
                        commitment_id: cid.clone(),
                        direction,
                        counterparty_id: counterparty,
                        description: action_desc,
                        source_channel: utterance.channel.clone(),
                        source_message_id: utterance.message_id.clone(),
                        created_epoch_secs: utterance.timestamp_epoch_secs,
                        due_epoch_secs,
                        fulfilled_epoch_secs: None,
                        status: CommitmentStatus::Open,
                        priority_weight: priority,
                        linked_objective_id: utterance.linked_objective_id.clone(),
                        nudge_count: 0,
                        last_nudge_epoch_secs: None,
                    },
                );
                added_ids.push(cid);
            }
        }

        added_ids
    }

    /// Recomputes `Open` / `AtRisk` / `Overdue` statuses across all active records at `now_epoch_secs`.
    pub fn refresh_statuses(&mut self, now_epoch_secs: i64) {
        let risk_secs = (self.config.at_risk_window_hours * 3_600.0) as i64;
        for rec in self.records.values_mut() {
            if matches!(
                rec.status,
                CommitmentStatus::Fulfilled | CommitmentStatus::Cancelled
            ) {
                continue;
            }
            if let Some(due) = rec.due_epoch_secs {
                if now_epoch_secs > due {
                    rec.status = CommitmentStatus::Overdue;
                } else if due - now_epoch_secs <= risk_secs {
                    rec.status = CommitmentStatus::AtRisk;
                } else {
                    rec.status = CommitmentStatus::Open;
                }
            }
        }
    }

    pub fn mark_fulfilled(
        &mut self,
        commitment_id: &str,
        fulfilled_epoch_secs: i64,
    ) -> KnowledgeOpsResult<()> {
        let rec = self
            .records
            .get_mut(commitment_id)
            .ok_or_else(|| KnowledgeOpsError::NotFound {
                kind: "CommitmentRecord",
                id: commitment_id.to_string(),
            })?;
        rec.status = CommitmentStatus::Fulfilled;
        rec.fulfilled_epoch_secs = Some(fulfilled_epoch_secs);
        Ok(())
    }

    pub fn record_nudge_sent(
        &mut self,
        commitment_id: &str,
        sent_epoch_secs: i64,
    ) -> KnowledgeOpsResult<()> {
        let rec = self
            .records
            .get_mut(commitment_id)
            .ok_or_else(|| KnowledgeOpsError::NotFound {
                kind: "CommitmentRecord",
                id: commitment_id.to_string(),
            })?;
        rec.nudge_count += 1;
        rec.last_nudge_epoch_secs = Some(sent_epoch_secs);
        Ok(())
    }

    /// Queries active commitments filtered by direction (`OwedByMe` or `WaitingOn`) and optional counterparty.
    pub fn active_by_direction(
        &self,
        direction: CommitmentDirection,
        counterparty_filter: Option<&str>,
    ) -> Vec<&CommitmentRecord> {
        let mut list: Vec<&CommitmentRecord> = self
            .records
            .values()
            .filter(|r| {
                r.direction == direction
                    && !matches!(
                        r.status,
                        CommitmentStatus::Fulfilled | CommitmentStatus::Cancelled
                    )
                    && counterparty_filter
                        .is_none_or(|cp| r.counterparty_id.eq_ignore_ascii_case(cp))
            })
            .collect();

        list.sort_by(|a, b| {
            a.due_epoch_secs
                .unwrap_or(i64::MAX)
                .cmp(&b.due_epoch_secs.unwrap_or(i64::MAX))
                .then_with(|| {
                    b.priority_weight
                        .partial_cmp(&a.priority_weight)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });
        list
    }

    /// Synthesizes prioritized follow-up nudges for `AtRisk` and `Overdue` commitments respecting cooldowns.
    pub fn generate_followup_nudges(&mut self, now_epoch_secs: i64) -> Vec<CommitmentFollowUpNudge> {
        self.refresh_statuses(now_epoch_secs);
        let cooldown_secs = (self.config.min_nudge_cooldown_hours * 3_600.0) as i64;
        let mut nudges = Vec::new();

        for rec in self.records.values() {
            if !matches!(rec.status, CommitmentStatus::Overdue | CommitmentStatus::AtRisk) {
                continue;
            }
            if let Some(last_nudge) = rec.last_nudge_epoch_secs
                && now_epoch_secs - last_nudge < cooldown_secs
            {
                continue;
            }

            let due = rec.due_epoch_secs.unwrap_or(now_epoch_secs);
            let hours_past = (now_epoch_secs - due) as f64 / 3_600.0;
            let urgency = rec.priority_weight * (1.0 + (hours_past.max(-12.0) + 12.0) / 24.0);

            let suggested_message = match (rec.direction, rec.status) {
                (CommitmentDirection::WaitingOn, CommitmentStatus::Overdue) => {
                    if rec.nudge_count == 0 {
                        format!(
                            "Hi {}, quick check-in on `{}` — do you have an updated ETA so we can keep downstream plans aligned?",
                            rec.counterparty_id, rec.description
                        )
                    } else {
                        format!(
                            "Hi {}, following up on `{}` ({:.0}h past target). Please let me know if anything is blocking delivery.",
                            rec.counterparty_id,
                            rec.description,
                            hours_past.max(1.0)
                        )
                    }
                }
                (CommitmentDirection::WaitingOn, _) => format!(
                    "Hi {}, friendly heads-up that `{}` comes up soon — let me know if everything is on track.",
                    rec.counterparty_id, rec.description
                ),
                (CommitmentDirection::OwedByMe, CommitmentStatus::Overdue) => format!(
                    "[Self-Alert -> {}] Proactively send status update or deliver `{}` ({:.0}h overdue).",
                    rec.counterparty_id,
                    rec.description,
                    hours_past.max(1.0)
                ),
                (CommitmentDirection::OwedByMe, _) => format!(
                    "[Self-Reminder -> {}] Complete `{}` before upcoming deadline.",
                    rec.counterparty_id, rec.description
                ),
            };

            nudges.push(CommitmentFollowUpNudge {
                commitment_id: rec.commitment_id.clone(),
                counterparty_id: rec.counterparty_id.clone(),
                direction: rec.direction,
                hours_past_due: hours_past,
                urgency_score: urgency,
                suggested_message,
            });
        }

        nudges.sort_by(|a, b| {
            b.urgency_score
                .partial_cmp(&a.urgency_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        nudges
    }

    /// Computes counterparty reliability from historical `WaitingOn` commitments.
    pub fn counterparty_reliability(&self, counterparty_id: &str) -> CounterpartyReliabilityScore {
        let relevant: Vec<&CommitmentRecord> = self
            .records
            .values()
            .filter(|r| {
                r.direction == CommitmentDirection::WaitingOn
                    && r.counterparty_id.eq_ignore_ascii_case(counterparty_id)
                    && r.status != CommitmentStatus::Cancelled
            })
            .collect();

        let total = relevant.len();
        if total == 0 {
            return CounterpartyReliabilityScore {
                counterparty_id: counterparty_id.to_string(),
                total_waiting_on: 0,
                fulfilled_on_time: 0,
                fulfilled_late: 0,
                currently_overdue: 0,
                reliability_index: 0.85, // neutral Bayesian prior
            };
        }

        let mut on_time = 0usize;
        let mut late = 0usize;
        let mut overdue = 0usize;

        for r in &relevant {
            match r.status {
                CommitmentStatus::Fulfilled => {
                    let is_on_time = match (r.fulfilled_epoch_secs, r.due_epoch_secs) {
                        (Some(f), Some(d)) => f <= d + 3_600,
                        _ => true,
                    };
                    if is_on_time {
                        on_time += 1;
                    } else {
                        late += 1;
                    }
                }
                CommitmentStatus::Overdue => overdue += 1,
                _ => {}
            }
        }

        // Laplace-smoothed reliability index weighting on-time=1.0, late=0.55, overdue=0.0
        let settled = (on_time + late + overdue) as f64;
        let score = ((on_time as f64) + 0.55 * (late as f64) + 1.7) / (settled + 2.0);

        CounterpartyReliabilityScore {
            counterparty_id: counterparty_id.to_string(),
            total_waiting_on: total,
            fulfilled_on_time: on_time,
            fulfilled_late: late,
            currently_overdue: overdue,
            reliability_index: score.clamp(0.05, 0.99),
        }
    }
}

fn split_utterance_clauses(text: &str) -> Vec<&str> {
    text.split(['\n', '.', '!', ';'])
        .map(str::trim)
        .filter(|s| s.split_whitespace().count() >= 4)
        .collect()
}

fn detect_commitment_clause(
    clause: &str,
    speaker_is_self: bool,
    speaker_id: &str,
    counterparty_hint: Option<&str>,
) -> Option<(CommitmentDirection, String, String)> {
    let lower = clause.to_lowercase();

    let first_person_pledges = [
        "i'll ",
        "i will ",
        "let me ",
        "i promise to ",
        "i am going to ",
        "action on me to ",
        "i can send ",
        "i'll share ",
        "i will deliver ",
    ];

    if first_person_pledges.iter().any(|p| lower.contains(p)) {
        if speaker_is_self {
            let cp = counterparty_hint.unwrap_or("stakeholder").to_string();
            return Some((CommitmentDirection::OwedByMe, cp, clean_action_summary(clause)));
        } else {
            return Some((
                CommitmentDirection::WaitingOn,
                speaker_id.to_string(),
                clean_action_summary(clause),
            ));
        }
    }

    // Explicit `waiting on <Name> to/for ...`
    if let Some(pos) = lower.find("waiting on ") {
        let after = clause[pos + 11..].trim();
        let owner = after
            .split_whitespace()
            .next()
            .unwrap_or("counterparty")
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-');
        if !owner.is_empty() {
            return Some((
                CommitmentDirection::WaitingOn,
                owner.to_string(),
                clean_action_summary(after),
            ));
        }
    }

    // Explicit `ACTION: @owner <task>` or `@owner will <task>`
    if let Some(at_pos) = clause.find('@') {
        let after_at = &clause[at_pos + 1..];
        let handle = after_at
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-');
        if !handle.is_empty()
            && (lower.contains("action") || lower.contains(" will ") || lower.contains(" to "))
        {
            let dir = if handle.eq_ignore_ascii_case("me") || (speaker_is_self && counterparty_hint.is_none() && handle == speaker_id) {
                CommitmentDirection::OwedByMe
            } else {
                CommitmentDirection::WaitingOn
            };
            return Some((dir, handle.to_string(), clean_action_summary(clause)));
        }
    }

    None
}

fn clean_action_summary(raw: &str) -> String {
    raw.trim()
        .trim_start_matches(['-', '*', ' '])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn infer_commitment_priority(clause: &str) -> f64 {
    let lower = clause.to_lowercase();
    if lower.contains("urgent")
        || lower.contains("blocker")
        || lower.contains("asap")
        || lower.contains("board")
        || lower.contains("p0")
    {
        1.5
    } else if lower.contains("eod") || lower.contains("today") || lower.contains("tomorrow") {
        1.2
    } else {
        1.0
    }
}

/// Resolves relative deadline expressions (`"by EOD"`, `"tomorrow"`, `"in N hours/days"`,
/// `"next week"`, or explicit `YYYY-MM-DD`) relative to `anchor_epoch_secs`.
pub fn resolve_relative_deadline_secs(clause: &str, anchor_epoch_secs: i64) -> Option<i64> {
    let lower = clause.to_lowercase();

    // 1. Explicit ISO date `YYYY-MM-DD` (defaults to 17:00 UTC end-of-business-day)
    for tok in clause.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ')' | '(')) {
        let clean = tok.trim_end_matches('.');
        if clean.len() == 10
            && clean.as_bytes().get(4) == Some(&b'-')
            && clean.as_bytes().get(7) == Some(&b'-')
        {
            let iso = format!("{clean}T17:00:00Z");
            if let Ok(ts) = iso.parse::<jiff::Timestamp>() {
                return Some(ts.as_second());
            }
        }
    }

    if lower.contains("by eod") || lower.contains("end of day") || lower.contains("tonight") {
        return Some(anchor_epoch_secs + 8 * 3_600);
    }
    if lower.contains("tomorrow") {
        return Some(anchor_epoch_secs + 24 * 3_600);
    }
    if lower.contains("next week") || lower.contains("end of week") || lower.contains("by eow") {
        return Some(anchor_epoch_secs + 5 * 86_400);
    }

    // `"in N hours"` / `"within N hours"` / `"in N days"`
    let words: Vec<&str> = lower.split_whitespace().collect();
    for i in 0..words.len().saturating_sub(2) {
        if matches!(words[i], "in" | "within")
            && let Ok(num) = words[i + 1].parse::<f64>()
        {
            let unit = words[i + 2].trim_matches(|c: char| !c.is_alphabetic());
            if unit.starts_with("hour") || unit == "hrs" || unit == "hr" {
                return Some(anchor_epoch_secs + (num * 3_600.0) as i64);
            }
            if unit.starts_with("day") {
                return Some(anchor_epoch_secs + (num * 86_400.0) as i64);
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_owed_by_me_and_waiting_on_promises_and_generates_overdue_nudges() {
        let mut ledger = CommitmentLedger::default();
        let t0 = 1_766_650_000;

        // 1. Outbound promise by "me" to Alice due tomorrow
        let u1 = ConversationUtterance {
            message_id: "m1".into(),
            channel: "email".into(),
            speaker_id: "me".into(),
            counterparty_id: Some("alice".into()),
            timestamp_epoch_secs: t0,
            text: "Thanks Alice. I'll send the Q1 infrastructure budget spreadsheet tomorrow.".into(),
            linked_objective_id: Some("obj-fin".into()),
        };
        // 2. Inbound promise by Bob to "me" within 12 hours
        let u2 = ConversationUtterance {
            message_id: "m2".into(),
            channel: "slack".into(),
            speaker_id: "bob".into(),
            counterparty_id: Some("me".into()),
            timestamp_epoch_secs: t0,
            text: "I will deliver the SOC2 penetration test remediation diff within 12 hours.".into(),
            linked_objective_id: Some("obj-sec".into()),
        };

        assert_eq!(ledger.ingest_utterance(&u1).len(), 1);
        assert_eq!(ledger.ingest_utterance(&u2).len(), 1);

        assert_eq!(
            ledger.active_by_direction(CommitmentDirection::OwedByMe, Some("alice")).len(),
            1
        );
        assert_eq!(
            ledger.active_by_direction(CommitmentDirection::WaitingOn, Some("bob")).len(),
            1
        );

        // Advance 30 hours: both commitments are now Overdue!
        let nudges = ledger.generate_followup_nudges(t0 + 30 * 3_600);
        assert_eq!(nudges.len(), 2);
        assert!(nudges.iter().any(|n| n.counterparty_id == "bob" && n.hours_past_due > 15.0));
    }
}
