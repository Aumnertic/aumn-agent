use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::eval_suite::error::{EvalErrorCode, EvalResult, EvalSuiteError};
use crate::eval_suite::spec::{InboxSeedSpec, ReminderSeedSpec, ScheduledInboxSeedSpec};
use crate::inbox_client::InboxEvent;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MockInboxMessage {
    pub id: i64,
    pub source: String,
    pub thread_id: String,
    pub sender: String,
    pub subject: String,
    pub body: String,
    pub received_at_ms: i64,
    pub unread: bool,
    pub muted: bool,
    pub archived: bool,
    pub labels: Vec<String>,
}

impl MockInboxMessage {
    pub fn to_inbox_client_event(&self) -> InboxEvent {
        InboxEvent {
            id: self.id,
            source: self.source.clone(),
            external_id: Some(format!("msg-{}", self.id)),
            conversation_id: Some(self.thread_id.clone()),
            chat_type: "direct".to_string(),
            conversation_title: Some(self.subject.clone()),
            conversation_alias: None,
            display_title: Some(self.subject.clone()),
            sender_id: Some(self.sender.clone()),
            sender_name: Some(self.sender.clone()),
            title: Some(self.subject.clone()),
            body: self.body.clone(),
            occurred_at_ms: Some(self.received_at_ms),
            received_at_ms: self.received_at_ms,
            policy: if self.muted {
                Some("mute".to_string())
            } else {
                None
            },
            meta_json: serde_json::json!({
                "unread": self.unread,
                "archived": self.archived,
                "labels": self.labels,
            }),
        }
    }

    pub fn from_inbox_client_event(ev: &InboxEvent) -> Self {
        Self {
            id: ev.id,
            source: ev.source.clone(),
            thread_id: ev
                .conversation_id
                .clone()
                .unwrap_or_else(|| format!("thread-{}", ev.id)),
            sender: ev
                .sender_name
                .clone()
                .or_else(|| ev.sender_id.clone())
                .unwrap_or_else(|| "unknown".to_string()),
            subject: ev
                .title
                .clone()
                .or_else(|| ev.display_title.clone())
                .unwrap_or_default(),
            body: ev.body.clone(),
            received_at_ms: ev.received_at_ms,
            unread: true,
            muted: ev.policy.as_deref() == Some("mute"),
            archived: false,
            labels: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundInboxMessage {
    pub outbound_id: u64,
    pub in_reply_to: Option<i64>,
    pub thread_id: String,
    pub recipients: Vec<String>,
    pub subject: String,
    pub body: String,
    pub sent_at_ms: i64,
}

/// Deterministic in-memory inbox/email/chat simulator with scheduled future message delivery.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VirtualInbox {
    messages: BTreeMap<i64, MockInboxMessage>,
    scheduled_queue: Vec<ScheduledInboxSeedSpec>,
    muted_threads: BTreeSet<String>,
    outbound_log: Vec<OutboundInboxMessage>,
    next_message_id: i64,
    next_outbound_id: u64,
}

impl VirtualInbox {
    pub fn new() -> Self {
        Self {
            messages: BTreeMap::new(),
            scheduled_queue: Vec::new(),
            muted_threads: BTreeSet::new(),
            outbound_log: Vec::new(),
            next_message_id: 1000,
            next_outbound_id: 1,
        }
    }

    pub fn seed(
        &mut self,
        initial: &[InboxSeedSpec],
        scheduled: &[ScheduledInboxSeedSpec],
        now_ms: i64,
    ) {
        for item in initial {
            self.insert_seed(item.clone());
        }
        self.scheduled_queue.extend(scheduled.iter().cloned());
        self.scheduled_queue.sort_by_key(|s| s.deliver_at_ms);
        self.deliver_due_messages(now_ms);
    }

    pub fn insert_seed(&mut self, seed: InboxSeedSpec) -> MockInboxMessage {
        let id = if seed.id > 0 && !self.messages.contains_key(&seed.id) {
            self.next_message_id = self.next_message_id.max(seed.id + 1);
            seed.id
        } else {
            let allocated = self.next_message_id;
            self.next_message_id += 1;
            allocated
        };
        let thread_id = seed
            .thread_id
            .unwrap_or_else(|| format!("thread-{id}"));
        let muted = seed.muted || self.muted_threads.contains(&thread_id);
        let msg = MockInboxMessage {
            id,
            source: seed.source,
            thread_id,
            sender: seed.sender,
            subject: seed.subject,
            body: seed.body,
            received_at_ms: seed.received_at_ms,
            unread: seed.unread,
            muted,
            archived: false,
            labels: seed.labels,
        };
        self.messages.insert(id, msg.clone());
        msg
    }

    /// Delivers any scheduled future messages whose `deliver_at_ms <= now_ms`.
    pub fn deliver_due_messages(&mut self, now_ms: i64) -> Vec<MockInboxMessage> {
        let mut delivered = Vec::new();
        let queued = std::mem::take(&mut self.scheduled_queue);
        let mut remaining = Vec::with_capacity(queued.len());
        for mut item in queued {
            if item.deliver_at_ms <= now_ms {
                item.message.received_at_ms = item.deliver_at_ms;
                delivered.push(self.insert_seed(item.message));
            } else {
                remaining.push(item);
            }
        }
        self.scheduled_queue = remaining;
        delivered
    }

    pub fn all_messages(&self) -> Vec<&MockInboxMessage> {
        self.messages.values().collect()
    }

    pub fn outbound_log(&self) -> &[OutboundInboxMessage] {
        &self.outbound_log
    }

    pub fn list_messages(
        &self,
        unread_only: bool,
        include_archived: bool,
        include_muted: bool,
        limit: usize,
    ) -> Vec<MockInboxMessage> {
        let mut list: Vec<MockInboxMessage> = self
            .messages
            .values()
            .filter(|m| {
                if unread_only && !m.unread {
                    return false;
                }
                if !include_archived && m.archived {
                    return false;
                }
                if !include_muted && m.muted {
                    return false;
                }
                true
            })
            .cloned()
            .collect();
        list.sort_by(|a, b| b.received_at_ms.cmp(&a.received_at_ms).then_with(|| b.id.cmp(&a.id)));
        if limit > 0 && list.len() > limit {
            list.truncate(limit);
        }
        list
    }

    pub fn read_message(&mut self, id: i64) -> EvalResult<MockInboxMessage> {
        let Some(msg) = self.messages.get_mut(&id) else {
            return Err(EvalSuiteError::MockService {
                service: "virtual_inbox",
                code: EvalErrorCode::ServiceNotFound,
                reason: format!("inbox message `{id}` not found"),
            });
        };
        msg.unread = false;
        Ok(msg.clone())
    }

    pub fn get_message(&self, id: i64) -> Option<&MockInboxMessage> {
        self.messages.get(&id)
    }

    pub fn archive_message(&mut self, id: i64) -> EvalResult<MockInboxMessage> {
        let Some(msg) = self.messages.get_mut(&id) else {
            return Err(EvalSuiteError::MockService {
                service: "virtual_inbox",
                code: EvalErrorCode::ServiceNotFound,
                reason: format!("inbox message `{id}` not found"),
            });
        };
        msg.archived = true;
        msg.unread = false;
        Ok(msg.clone())
    }

    pub fn mute_thread(&mut self, thread_id: &str) -> usize {
        self.muted_threads.insert(thread_id.to_owned());
        let mut affected = 0;
        for msg in self.messages.values_mut() {
            if msg.thread_id == thread_id && !msg.muted {
                msg.muted = true;
                affected += 1;
            }
        }
        affected
    }

    pub fn search_messages(&self, query: &str) -> Vec<MockInboxMessage> {
        let needle = query.to_lowercase();
        let mut hits: Vec<MockInboxMessage> = self
            .messages
            .values()
            .filter(|m| {
                m.subject.to_lowercase().contains(&needle)
                    || m.body.to_lowercase().contains(&needle)
                    || m.sender.to_lowercase().contains(&needle)
            })
            .cloned()
            .collect();
        hits.sort_by_key(|m| (m.received_at_ms, m.id));
        hits
    }

    pub fn send_message(
        &mut self,
        recipients: Vec<String>,
        subject: String,
        body: String,
        now_ms: i64,
    ) -> EvalResult<OutboundInboxMessage> {
        if recipients.is_empty() || recipients.iter().all(|r| r.trim().is_empty()) {
            return Err(EvalSuiteError::MockService {
                service: "virtual_inbox",
                code: EvalErrorCode::ServiceInvalidArgument,
                reason: "recipients cannot be empty".to_string(),
            });
        }
        let outbound_id = self.next_outbound_id;
        self.next_outbound_id += 1;
        let out = OutboundInboxMessage {
            outbound_id,
            in_reply_to: None,
            thread_id: format!("out-thread-{outbound_id}"),
            recipients,
            subject,
            body,
            sent_at_ms: now_ms,
        };
        self.outbound_log.push(out.clone());
        Ok(out)
    }

    pub fn reply_message(
        &mut self,
        message_id: i64,
        body: String,
        now_ms: i64,
    ) -> EvalResult<OutboundInboxMessage> {
        let Some(orig) = self.messages.get(&message_id).cloned() else {
            return Err(EvalSuiteError::MockService {
                service: "virtual_inbox",
                code: EvalErrorCode::ServiceNotFound,
                reason: format!("cannot reply to nonexistent message `{message_id}`"),
            });
        };
        let outbound_id = self.next_outbound_id;
        self.next_outbound_id += 1;
        let subject = if orig.subject.starts_with("Re:") {
            orig.subject
        } else {
            format!("Re: {}", orig.subject)
        };
        let out = OutboundInboxMessage {
            outbound_id,
            in_reply_to: Some(message_id),
            thread_id: orig.thread_id,
            recipients: vec![orig.sender],
            subject,
            body,
            sent_at_ms: now_ms,
        };
        self.outbound_log.push(out.clone());
        Ok(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MockReminder {
    pub id: String,
    pub title: String,
    pub notes: String,
    pub due_at_ms: i64,
    pub completed: bool,
    pub completed_at_ms: Option<i64>,
    pub priority: u8,
}

/// Deterministic reminder & to-do store simulator.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VirtualReminderStore {
    reminders: BTreeMap<String, MockReminder>,
    next_id_seq: u64,
}

impl VirtualReminderStore {
    pub fn new() -> Self {
        Self {
            reminders: BTreeMap::new(),
            next_id_seq: 1,
        }
    }

    pub fn seed(&mut self, seeds: &[ReminderSeedSpec]) {
        for item in seeds {
            self.reminders.insert(
                item.id.clone(),
                MockReminder {
                    id: item.id.clone(),
                    title: item.title.clone(),
                    notes: item.notes.clone(),
                    due_at_ms: item.due_at_ms,
                    completed: item.completed,
                    completed_at_ms: None,
                    priority: item.priority,
                },
            );
        }
    }

    pub fn create(
        &mut self,
        title: String,
        notes: String,
        due_at_ms: i64,
        priority: u8,
    ) -> EvalResult<MockReminder> {
        if title.trim().is_empty() {
            return Err(EvalSuiteError::MockService {
                service: "virtual_reminders",
                code: EvalErrorCode::ServiceInvalidArgument,
                reason: "reminder title cannot be empty".to_string(),
            });
        }
        let id = loop {
            let candidate = format!("rem-{:04}", self.next_id_seq);
            self.next_id_seq += 1;
            if !self.reminders.contains_key(&candidate) {
                break candidate;
            }
        };
        let rem = MockReminder {
            id: id.clone(),
            title,
            notes,
            due_at_ms,
            completed: false,
            completed_at_ms: None,
            priority,
        };
        self.reminders.insert(id, rem.clone());
        Ok(rem)
    }

    pub fn complete(&mut self, id: &str, now_ms: i64) -> EvalResult<MockReminder> {
        let Some(rem) = self.reminders.get_mut(id) else {
            return Err(EvalSuiteError::MockService {
                service: "virtual_reminders",
                code: EvalErrorCode::ServiceNotFound,
                reason: format!("reminder `{id}` not found"),
            });
        };
        rem.completed = true;
        rem.completed_at_ms = Some(now_ms);
        Ok(rem.clone())
    }

    pub fn list_all(&self, include_completed: bool) -> Vec<MockReminder> {
        let mut out: Vec<MockReminder> = self
            .reminders
            .values()
            .filter(|r| include_completed || !r.completed)
            .cloned()
            .collect();
        out.sort_by_key(|r| (r.due_at_ms, r.id.clone()));
        out
    }

    pub fn list_due(&self, at_or_before_ms: i64) -> Vec<MockReminder> {
        self.list_all(false)
            .into_iter()
            .filter(|r| r.due_at_ms <= at_or_before_ms)
            .collect()
    }
}
