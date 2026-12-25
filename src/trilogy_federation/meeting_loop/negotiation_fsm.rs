//! Stateful Multi-Round Reschedule & Counter-Proposal Negotiation Finite-State Machine.
//!
//! Tracks scheduling negotiations across user approval cards and external `aumn-hub` conversations:
//! `AwaitingUserDecision -> CounterProposedToPeer -> PeerAcceptedSlot -> Confirmed | Declined | Expired`.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::inbox_client::InboxEvent;
use crate::trilogy_federation::inbox_to_cal::{BilingualTemporalParser, RecommendedSlot};

const NEGOTIATION_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS trilogy_negotiation_sessions (
    session_id          TEXT PRIMARY KEY,
    cal_event_id        TEXT NOT NULL,
    cal_event_version   INTEGER NOT NULL,
    event_title         TEXT NOT NULL,
    hub_source          TEXT,
    hub_conversation_id TEXT,
    timezone            TEXT NOT NULL,
    state               TEXT NOT NULL,
    round_number        INTEGER NOT NULL DEFAULT 1,
    offered_slots_json  TEXT NOT NULL,
    chosen_slot_json    TEXT,
    draft_message       TEXT,
    expires_at_ms       INTEGER NOT NULL,
    created_at_ms       INTEGER NOT NULL,
    updated_at_ms       INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_trilogy_neg_conv
    ON trilogy_negotiation_sessions(hub_source, hub_conversation_id, state);
CREATE INDEX IF NOT EXISTS idx_trilogy_neg_event
    ON trilogy_negotiation_sessions(cal_event_id);
";

/// Finite-state machine stages of a scheduling or reschedule negotiation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NegotiationStage {
    AwaitingUserDecision,
    ConfirmedByUser,
    CounterProposedToPeer,
    PeerAcceptedSlot,
    PeerRequestedAnotherRound,
    DeclinedByUser,
    Expired,
}

impl NegotiationStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AwaitingUserDecision => "awaiting_user_decision",
            Self::ConfirmedByUser => "confirmed_by_user",
            Self::CounterProposedToPeer => "counter_proposed_to_peer",
            Self::PeerAcceptedSlot => "peer_accepted_slot",
            Self::PeerRequestedAnotherRound => "peer_requested_another_round",
            Self::DeclinedByUser => "declined_by_user",
            Self::Expired => "expired",
        }
    }

    pub fn from_db(raw: &str) -> Self {
        match raw {
            "confirmed_by_user" => Self::ConfirmedByUser,
            "counter_proposed_to_peer" => Self::CounterProposedToPeer,
            "peer_accepted_slot" => Self::PeerAcceptedSlot,
            "peer_requested_another_round" => Self::PeerRequestedAnotherRound,
            "declined_by_user" => Self::DeclinedByUser,
            "expired" => Self::Expired,
            _ => Self::AwaitingUserDecision,
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::ConfirmedByUser
                | Self::PeerAcceptedSlot
                | Self::DeclinedByUser
                | Self::Expired
        )
    }
}

/// Persisted negotiation session row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NegotiationSession {
    pub session_id: String,
    pub cal_event_id: String,
    pub cal_event_version: i64,
    pub event_title: String,
    pub hub_source: Option<String>,
    pub hub_conversation_id: Option<String>,
    pub timezone: String,
    pub state: NegotiationStage,
    pub round_number: u32,
    pub offered_slots: Vec<RecommendedSlot>,
    pub chosen_slot: Option<RecommendedSlot>,
    pub draft_message: Option<String>,
    pub expires_at_ms: i64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Outcome when evaluating an inbound peer message in `aumn-hub` against an open `CounterProposedToPeer` session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "peer_reply", rename_all = "snake_case")]
pub enum PeerNegotiationReply {
    AcceptedOfferedSlot {
        session_id: String,
        cal_event_id: String,
        accepted_slot: RecommendedSlot,
    },
    ProposedNewCounterTime {
        session_id: String,
        cal_event_id: String,
        new_start_ms: i64,
        new_end_ms: i64,
    },
    DeclinedMeeting {
        session_id: String,
        cal_event_id: String,
    },
    UnrelatedMessage,
}

/// SQLite-backed negotiation FSM manager & bilingual counter-proposal message composer.
#[derive(Clone)]
pub struct NegotiationStateMachine {
    conn: Arc<Mutex<Connection>>,
    max_rounds: u32,
    session_ttl_ms: i64,
}

impl NegotiationStateMachine {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(path.as_ref())?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5_000)?;
        Self::from_connection(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    pub fn from_connection(conn: Connection) -> Result<Self> {
        conn.execute_batch(NEGOTIATION_SCHEMA_SQL)
            .context("init trilogy_negotiation_sessions schema")?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            max_rounds: 4,
            session_ttl_ms: 72 * 3_600_000,
        })
    }

    /// Open a new negotiation session in `AwaitingUserDecision` state.
    #[allow(clippy::too_many_arguments)]
    pub fn start_session(
        &self,
        cal_event_id: &str,
        cal_event_version: i64,
        event_title: &str,
        hub_source: Option<&str>,
        hub_conversation_id: Option<&str>,
        timezone: &str,
        offered_slots: Vec<RecommendedSlot>,
        now_ms: i64,
    ) -> Result<NegotiationSession> {
        let session = NegotiationSession {
            session_id: format!("neg_{}", Uuid::now_v7().simple()),
            cal_event_id: cal_event_id.to_owned(),
            cal_event_version,
            event_title: event_title.to_owned(),
            hub_source: hub_source.map(str::to_owned),
            hub_conversation_id: hub_conversation_id.map(str::to_owned),
            timezone: timezone.to_owned(),
            state: NegotiationStage::AwaitingUserDecision,
            round_number: 1,
            offered_slots,
            chosen_slot: None,
            draft_message: None,
            expires_at_ms: now_ms.saturating_add(self.session_ttl_ms),
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };
        self.save_session(&session)?;
        Ok(session)
    }

    pub fn save_session(&self, s: &NegotiationSession) -> Result<()> {
        let offered_json = serde_json::to_string(&s.offered_slots)?;
        let chosen_json = s.chosen_slot.as_ref().map(serde_json::to_string).transpose()?;
        self.conn.lock().unwrap_or_else(|e| e.into_inner()).execute(
            "INSERT INTO trilogy_negotiation_sessions (
                session_id, cal_event_id, cal_event_version, event_title,
                hub_source, hub_conversation_id, timezone, state, round_number,
                offered_slots_json, chosen_slot_json, draft_message,
                expires_at_ms, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(session_id) DO UPDATE SET
                cal_event_version = excluded.cal_event_version,
                state = excluded.state,
                round_number = excluded.round_number,
                offered_slots_json = excluded.offered_slots_json,
                chosen_slot_json = excluded.chosen_slot_json,
                draft_message = excluded.draft_message,
                expires_at_ms = excluded.expires_at_ms,
                updated_at_ms = excluded.updated_at_ms",
            params![
                s.session_id,
                s.cal_event_id,
                s.cal_event_version,
                s.event_title,
                s.hub_source,
                s.hub_conversation_id,
                s.timezone,
                s.state.as_str(),
                i64::from(s.round_number),
                offered_json,
                chosen_json,
                s.draft_message,
                s.expires_at_ms,
                s.created_at_ms,
                s.updated_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn get_session(&self, session_id: &str) -> Result<Option<NegotiationSession>> {
        self.conn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .query_row(
                "SELECT * FROM trilogy_negotiation_sessions WHERE session_id = ?1",
                [session_id],
                decode_session_row,
            )
            .optional()
            .context("query trilogy_negotiation_sessions")
    }

    /// Transition session when user confirms the current meeting time.
    pub fn mark_confirmed_by_user(
        &self,
        session_id: &str,
        new_cal_version: i64,
        prefer_cjk: bool,
        now_ms: i64,
    ) -> Result<NegotiationSession> {
        let mut s = self
            .get_session(session_id)?
            .with_context(|| format!("negotiation session `{session_id}` not found"))?;
        ensure!(!s.state.is_terminal(), "session `{session_id}` is already terminal");
        s.state = NegotiationStage::ConfirmedByUser;
        s.cal_event_version = new_cal_version;
        s.draft_message = Some(if prefer_cjk {
            format!("已确认会议「{}」，届时准时参加。", s.event_title)
        } else {
            format!("Confirmed `{}` — looking forward to speaking then.", s.event_title)
        });
        s.updated_at_ms = now_ms;
        self.save_session(&s)?;
        Ok(s)
    }

    /// Transition session when user picks one or more counter-proposal slots to send back to peers.
    pub fn transition_to_counter_proposal(
        &self,
        session_id: &str,
        selected_slots: Vec<RecommendedSlot>,
        prefer_cjk: bool,
        now_ms: i64,
    ) -> Result<NegotiationSession> {
        ensure!(!selected_slots.is_empty(), "counter-proposal requires at least 1 slot");
        let mut s = self
            .get_session(session_id)?
            .with_context(|| format!("negotiation session `{session_id}` not found"))?;
        ensure!(!s.state.is_terminal(), "session `{session_id}` is already terminal");
        ensure!(
            s.round_number <= self.max_rounds,
            "negotiation exceeded max rounds ({})",
            self.max_rounds
        );

        let draft = compose_counter_proposal_message(&s.event_title, &selected_slots, prefer_cjk);
        s.state = NegotiationStage::CounterProposedToPeer;
        s.chosen_slot = selected_slots.first().cloned();
        s.offered_slots = selected_slots;
        s.draft_message = Some(draft);
        s.updated_at_ms = now_ms;
        self.save_session(&s)?;
        Ok(s)
    }

    pub fn mark_declined_by_user(
        &self,
        session_id: &str,
        prefer_cjk: bool,
        now_ms: i64,
    ) -> Result<NegotiationSession> {
        let mut s = self
            .get_session(session_id)?
            .with_context(|| format!("negotiation session `{session_id}` not found"))?;
        s.state = NegotiationStage::DeclinedByUser;
        s.draft_message = Some(if prefer_cjk {
            format!("抱歉，当前时间无法参加「{}」，我们先取消或另行异步沟通。", s.event_title)
        } else {
            format!("Sorry, I won't be able to make `{}` — let's coordinate asynchronously.", s.event_title)
        });
        s.updated_at_ms = now_ms;
        self.save_session(&s)?;
        Ok(s)
    }

    /// Inspect an inbound `aumn-hub` message in `(source, conversation_id)` to detect whether
    /// the peer accepted one of our counter-proposed slots (`Option 1`, `Option 2`, or matching timestamp!).
    pub fn evaluate_inbound_peer_reply(
        &self,
        event: &InboxEvent,
        now_ms: i64,
    ) -> Result<PeerNegotiationReply> {
        let Some(cid) = event.conversation_id.as_deref() else {
            return Ok(PeerNegotiationReply::UnrelatedMessage);
        };
        let active = self.find_active_counter_session(&event.source, cid, now_ms)?;
        let Some(mut session) = active else {
            return Ok(PeerNegotiationReply::UnrelatedMessage);
        };

        let body_l = event.body.to_lowercase();
        if ["cancel", "nevermind", "skip this week", "先取消", "算了", "不开了"]
            .iter()
            .any(|k| body_l.contains(k))
        {
            session.state = NegotiationStage::DeclinedByUser;
            session.updated_at_ms = now_ms;
            self.save_session(&session)?;
            return Ok(PeerNegotiationReply::DeclinedMeeting {
                session_id: session.session_id,
                cal_event_id: session.cal_event_id,
            });
        }

        // 1. Check explicit option index selection (`option 1`, `slot 2`, `第一个`, `方案2`, `+1` when 1 slot offered).
        if let Some(chosen_idx) = match_option_ordinal(&event.body, session.offered_slots.len())
            && let Some(slot) = session.offered_slots.get(chosen_idx).cloned()
        {
            session.state = NegotiationStage::PeerAcceptedSlot;
            session.chosen_slot = Some(slot.clone());
            session.updated_at_ms = now_ms;
            self.save_session(&session)?;
            return Ok(PeerNegotiationReply::AcceptedOfferedSlot {
                session_id: session.session_id,
                cal_event_id: session.cal_event_id,
                accepted_slot: slot,
            });
        }

        // 2. Parse temporal mention in peer reply and compare against offered slots (within 10m tolerance)
        //    OR detect a fresh counter-proposal!
        let parser = BilingualTemporalParser::new(&session.timezone);
        let ref_ms = event.occurred_at_ms.unwrap_or(event.received_at_ms);
        if let Some(parsed) = parser.parse_natural(&event.body, ref_ms) {
            if let Some(matching_slot) = session
                .offered_slots
                .iter()
                .find(|s| (s.start_at_ms - parsed.start_at_ms).abs() <= 10 * 60_000)
                .cloned()
            {
                session.state = NegotiationStage::PeerAcceptedSlot;
                session.chosen_slot = Some(matching_slot.clone());
                session.updated_at_ms = now_ms;
                self.save_session(&session)?;
                return Ok(PeerNegotiationReply::AcceptedOfferedSlot {
                    session_id: session.session_id,
                    cal_event_id: session.cal_event_id,
                    accepted_slot: matching_slot,
                });
            }

            if session.round_number >= self.max_rounds {
                bail!(
                    "negotiation `{}` reached max rounds ({})",
                    session.session_id,
                    self.max_rounds
                );
            }
            session.round_number += 1;
            session.state = NegotiationStage::PeerRequestedAnotherRound;
            session.updated_at_ms = now_ms;
            self.save_session(&session)?;
            return Ok(PeerNegotiationReply::ProposedNewCounterTime {
                session_id: session.session_id,
                cal_event_id: session.cal_event_id,
                new_start_ms: parsed.start_at_ms,
                new_end_ms: parsed.end_at_ms,
            });
        }

        Ok(PeerNegotiationReply::UnrelatedMessage)
    }

    fn find_active_counter_session(
        &self,
        source: &str,
        conversation_id: &str,
        now_ms: i64,
    ) -> Result<Option<NegotiationSession>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        guard.execute(
            "UPDATE trilogy_negotiation_sessions SET state = 'expired', updated_at_ms = ?1
             WHERE state NOT IN ('confirmed_by_user', 'peer_accepted_slot', 'declined_by_user', 'expired')
               AND expires_at_ms <= ?1",
            [now_ms],
        )?;
        guard
            .query_row(
                "SELECT * FROM trilogy_negotiation_sessions
                 WHERE hub_source = ?1 AND hub_conversation_id = ?2
                   AND state = 'counter_proposed_to_peer'
                 ORDER BY updated_at_ms DESC LIMIT 1",
                params![source, conversation_id],
                decode_session_row,
            )
            .optional()
            .context("query active counter_proposed_to_peer session")
    }
}

pub fn compose_counter_proposal_message(
    title: &str,
    slots: &[RecommendedSlot],
    prefer_cjk: bool,
) -> String {
    if prefer_cjk {
        let mut msg = format!("关于「{title}」，原定时间有日程冲突，以下时间段均方便，请问哪个合适？\n");
        for (i, s) in slots.iter().enumerate() {
            msg.push_str(&format!("  方案 {}: {}\n", i + 1, s.local_label));
        }
        msg
    } else {
        let mut msg = format!(
            "For `{title}`, I have a conflict at the requested time. Would any of these open slots work?\n"
        );
        for (i, s) in slots.iter().enumerate() {
            msg.push_str(&format!("  Option {}: {}\n", i + 1, s.local_label));
        }
        msg
    }
}

fn match_option_ordinal(text: &str, slot_count: usize) -> Option<usize> {
    if slot_count == 0 {
        return None;
    }
    let lower = text.to_lowercase();
    for idx in 0..slot_count {
        let num = idx + 1;
        if lower.contains(&format!("option {num}"))
            || lower.contains(&format!("slot {num}"))
            || text.contains(&format!("方案{num}"))
            || text.contains(&format!("方案 {num}"))
        {
            return Some(idx);
        }
    }
    if (text.contains("第一个") || lower.contains("first option") || lower.contains("first one")) && slot_count >= 1 {
        return Some(0);
    }
    if (text.contains("第二个") || lower.contains("second option") || lower.contains("second one")) && slot_count >= 2 {
        return Some(1);
    }
    if slot_count == 1
        && ["works for me", "sounds good", "locked in", "+1", "可以", "没问题", "好的"]
            .iter()
            .any(|k| lower.contains(k))
    {
        return Some(0);
    }
    None
}

fn decode_session_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<NegotiationSession> {
    let offered_raw: String = r.get("offered_slots_json")?;
    let chosen_raw: Option<String> = r.get("chosen_slot_json")?;
    let state_raw: String = r.get("state")?;
    Ok(NegotiationSession {
        session_id: r.get("session_id")?,
        cal_event_id: r.get("cal_event_id")?,
        cal_event_version: r.get("cal_event_version")?,
        event_title: r.get("event_title")?,
        hub_source: r.get("hub_source")?,
        hub_conversation_id: r.get("hub_conversation_id")?,
        timezone: r.get("timezone")?,
        state: NegotiationStage::from_db(&state_raw),
        round_number: r.get::<_, i64>("round_number")?.max(1) as u32,
        offered_slots: serde_json::from_str(&offered_raw).unwrap_or_default(),
        chosen_slot: chosen_raw.and_then(|s| serde_json::from_str(&s).ok()),
        draft_message: r.get("draft_message")?,
        expires_at_ms: r.get("expires_at_ms")?,
        created_at_ms: r.get("created_at_ms")?,
        updated_at_ms: r.get("updated_at_ms")?,
    })
}
