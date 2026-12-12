use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::cal_client::CalendarEvent;

pub(crate) fn escape_context_data(data: &str) -> String {
    data.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub(crate) fn wrap_untrusted_background_data(data: &str) -> String {
    let escaped = escape_context_data(data);
    format!("<untrusted_background_data>\n{escaped}\n</untrusted_background_data>")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BriefingKind {
    Morning,
    Evening,
}

impl BriefingKind {
    pub(crate) fn last_delivered_key(self) -> &'static str {
        match self {
            Self::Morning => "scheduler.last_morning_date",
            Self::Evening => "scheduler.last_evening_date",
        }
    }

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Morning => "🌤 今日早报",
            Self::Evening => "🌙 今日日结",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SubagentOutcome {
    Completed {
        summary: String,
        #[serde(default)]
        created_proposals: Vec<CalendarEvent>,
    },
    Failed {
        error: String,
    },
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UrgentAlertItem {
    pub inbox_event_id: i64,
    #[serde(default)]
    pub conversation_title: Option<String>,
    #[serde(default)]
    pub sender_name: Option<String>,
    pub reason: String,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictUpdateItem {
    pub existing_event_id: String,
    pub existing_title: String,
    pub proposed_change: String,
    #[serde(default)]
    pub source_inbox_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_start_at_rfc3339: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_end_at_rfc3339: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cancel_event: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatrolEscalationPayload {
    pub summary_for_main: String,
    pub urgent_alerts: Vec<UrgentAlertItem>,
    pub created_tentative_events: Vec<CalendarEvent>,
    pub conflicts_or_updates: Vec<ConflictUpdateItem>,
}

/// Serialized event stream consumed exclusively by the single `MainAgent` loop,
/// guaranteeing strictly ordered conversation state with zero concurrency races.
#[derive(Debug, Clone)]
pub enum MainEvent {
    UserChat {
        channel: String,
        chat_id: String,
        user_id: String,
        text: String,
        /// Durable `inbound_updates.update_id` marked `'done'` ONLY after reply is sent.
        inbound_update_id: Option<i64>,
    },
    SubagentCompleted {
        delivery_id: Option<String>,
        task_id: String,
        role: String,
        title: String,
        origin_chat_id: Option<String>,
        outcome: SubagentOutcome,
    },
    PatrolEscalation {
        delivery_id: Option<String>,
        run_id: String,
        trigger_kind: String,
        payload: PatrolEscalationPayload,
    },
    OutboxReady {
        delivery_id: String,
    },
    CalReminderDue {
        reminder: crate::cal_client::CalReminder,
    },
    ReminderDue {
        event: Box<CalendarEvent>,
        trigger_at_ms: i64,
        lead_minutes: i64,
    },
}

#[derive(Clone)]
pub struct MailboxSender {
    tx: mpsc::Sender<MainEvent>,
}

impl MailboxSender {
    pub async fn send(&self, event: MainEvent) -> anyhow::Result<()> {
        self.tx
            .send(event)
            .await
            .map_err(|_| anyhow::anyhow!("MainMailbox receiver has been dropped"))
    }

    pub fn try_send(&self, event: MainEvent) -> anyhow::Result<()> {
        self.tx
            .try_send(event)
            .map_err(|e| anyhow::anyhow!("MainMailbox try_send failed: {e}"))
    }
}

pub struct MainMailbox {
    rx: mpsc::Receiver<MainEvent>,
}

impl MainMailbox {
    pub(crate) fn capacity(&self) -> usize {
        self.rx.max_capacity()
    }

    pub fn channel(buffer: usize) -> (MailboxSender, Self) {
        let (tx, rx) = mpsc::channel(buffer);
        (MailboxSender { tx }, Self { rx })
    }

    pub async fn recv(&mut self) -> Option<MainEvent> {
        self.rx.recv().await
    }

    pub fn try_recv(&mut self) -> std::result::Result<MainEvent, mpsc::error::TryRecvError> {
        self.rx.try_recv()
    }
}
