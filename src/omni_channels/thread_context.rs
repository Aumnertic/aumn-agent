use std::collections::{BTreeMap, HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::error::PlatformId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyTopology {
    None,
    FlatQuoteReply,
    SlackThreadTs,
    DiscordThreadChannel,
    TelegramForumTopic,
    MatrixRelationThread,
    FeishuRootParentChain,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotedExcerpt {
    pub quoted_message_id: String,
    pub quoted_sender_id: Option<String>,
    pub quoted_sender_name: Option<String>,
    pub quoted_text_preview: Option<String>,
}

/// Platform-neutral Intermediate Representation for thread & reply lineage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadContextIr {
    pub topology: ReplyTopology,
    pub root_thread_id: Option<String>,
    pub parent_message_id: Option<String>,
    pub topic_title: Option<String>,
    pub broadcast_to_channel: bool,
    pub quoted_excerpt: Option<QuotedExcerpt>,
    pub platform_hints: BTreeMap<String, String>,
}

impl Default for ThreadContextIr {
    fn default() -> Self {
        Self::unthreaded()
    }
}

impl ThreadContextIr {
    pub fn unthreaded() -> Self {
        Self {
            topology: ReplyTopology::None,
            root_thread_id: None,
            parent_message_id: None,
            topic_title: None,
            broadcast_to_channel: false,
            quoted_excerpt: None,
            platform_hints: BTreeMap::new(),
        }
    }

    pub fn slack_thread(thread_ts: impl Into<String>, parent_ts: Option<String>) -> Self {
        let root = thread_ts.into();
        Self {
            topology: ReplyTopology::SlackThreadTs,
            parent_message_id: parent_ts.or_else(|| Some(root.clone())),
            root_thread_id: Some(root),
            ..Self::unthreaded()
        }
    }

    pub fn discord_thread(
        thread_channel_id: impl Into<String>,
        referenced_message_id: Option<String>,
        topic_title: Option<String>,
    ) -> Self {
        Self {
            topology: ReplyTopology::DiscordThreadChannel,
            root_thread_id: Some(thread_channel_id.into()),
            parent_message_id: referenced_message_id,
            topic_title,
            ..Self::unthreaded()
        }
    }

    pub fn telegram_topic(
        message_thread_id: i64,
        reply_to_message_id: Option<i64>,
        topic_title: Option<String>,
    ) -> Self {
        Self {
            topology: ReplyTopology::TelegramForumTopic,
            root_thread_id: Some(message_thread_id.to_string()),
            parent_message_id: reply_to_message_id.map(|id| id.to_string()),
            topic_title,
            ..Self::unthreaded()
        }
    }

    pub fn matrix_thread(root_event_id: impl Into<String>, latest_reply_event_id: Option<String>) -> Self {
        let root = root_event_id.into();
        Self {
            topology: ReplyTopology::MatrixRelationThread,
            parent_message_id: latest_reply_event_id.or_else(|| Some(root.clone())),
            root_thread_id: Some(root),
            ..Self::unthreaded()
        }
    }

    pub fn feishu_chain(
        root_id: impl Into<String>,
        parent_id: impl Into<String>,
        thread_id: Option<String>,
    ) -> Self {
        let mut hints = BTreeMap::new();
        if let Some(tid) = thread_id {
            hints.insert("feishu_thread_id".into(), tid);
        }
        Self {
            topology: ReplyTopology::FeishuRootParentChain,
            root_thread_id: Some(root_id.into()),
            parent_message_id: Some(parent_id.into()),
            platform_hints: hints,
            ..Self::unthreaded()
        }
    }

    pub fn flat_quote(reply_to_message_id: impl Into<String>) -> Self {
        Self {
            topology: ReplyTopology::FlatQuoteReply,
            parent_message_id: Some(reply_to_message_id.into()),
            ..Self::unthreaded()
        }
    }

    pub fn is_threaded(&self) -> bool {
        self.root_thread_id.is_some() || self.parent_message_id.is_some()
    }

    pub fn for_outbound_reply(&self, trigger_message_id: Option<&str>) -> Self {
        let mut next = self.clone();
        let trigger = trigger_message_id.filter(|s| !s.is_empty());
        match self.topology {
            ReplyTopology::None => {
                if let Some(msg_id) = trigger {
                    next.topology = ReplyTopology::FlatQuoteReply;
                    next.parent_message_id = Some(msg_id.to_string());
                    next.root_thread_id = Some(msg_id.to_string());
                }
            }
            ReplyTopology::SlackThreadTs
            | ReplyTopology::MatrixRelationThread
            | ReplyTopology::FeishuRootParentChain => {
                if next.root_thread_id.is_none()
                    && let Some(msg_id) = trigger
                {
                    next.root_thread_id = Some(msg_id.to_string());
                }
                if let Some(msg_id) = trigger {
                    next.parent_message_id = Some(msg_id.to_string());
                }
            }
            ReplyTopology::TelegramForumTopic
            | ReplyTopology::DiscordThreadChannel
            | ReplyTopology::FlatQuoteReply => {
                if let Some(msg_id) = trigger {
                    next.parent_message_id = Some(msg_id.to_string());
                }
            }
        }
        next
    }

    pub fn derive_session_key(&self, platform: PlatformId, container_id: &str) -> String {
        if let Some(root) = self.root_thread_id.as_deref().filter(|s| !s.is_empty()) {
            format!("{}:{container_id}:thread:{root}", platform.as_str())
        } else {
            format!("{}:{container_id}:main", platform.as_str())
        }
    }

    pub fn encode_platform_wire_fields(&self, target_platform: PlatformId) -> Value {
        match target_platform {
            PlatformId::Slack => match self.root_thread_id.as_deref().or(self.parent_message_id.as_deref()) {
                Some(ts) => json!({ "thread_ts": ts, "reply_broadcast": self.broadcast_to_channel }),
                None => json!({}),
            },
            PlatformId::Telegram => {
                let mut map = serde_json::Map::new();
                if self.topology == ReplyTopology::TelegramForumTopic
                    && let Some(tid) = self.root_thread_id.as_deref().and_then(|s| s.parse::<i64>().ok())
                {
                    map.insert("message_thread_id".into(), json!(tid));
                }
                if let Some(reply_id) = self.parent_message_id.as_deref().and_then(|s| s.parse::<i64>().ok()) {
                    map.insert(
                        "reply_parameters".into(),
                        json!({ "message_id": reply_id, "allow_sending_without_reply": true }),
                    );
                }
                Value::Object(map)
            }
            PlatformId::Discord => match self.parent_message_id.as_deref() {
                Some(pid) => json!({ "message_reference": { "message_id": pid, "fail_if_not_exists": false } }),
                None => json!({}),
            },
            PlatformId::Matrix => {
                if let Some(root_id) = self.root_thread_id.as_deref() {
                    let fallback = self.parent_message_id.as_deref().unwrap_or(root_id);
                    json!({
                        "m.relates_to": {
                            "rel_type": "m.thread",
                            "event_id": root_id,
                            "is_falling_back": true,
                            "m.in_reply_to": { "event_id": fallback }
                        }
                    })
                } else if let Some(reply_id) = self.parent_message_id.as_deref() {
                    json!({ "m.relates_to": { "m.in_reply_to": { "event_id": reply_id } } })
                } else {
                    json!({})
                }
            }
            PlatformId::Feishu => {
                let mut map = serde_json::Map::new();
                if let Some(pid) = self.parent_message_id.as_deref().or(self.root_thread_id.as_deref()) {
                    map.insert("reply_to_message_id".into(), json!(pid));
                }
                if self.topology == ReplyTopology::FeishuRootParentChain {
                    map.insert("reply_in_thread".into(), json!(true));
                }
                Value::Object(map)
            }
            _ => match self.parent_message_id.as_deref().or(self.root_thread_id.as_deref()) {
                Some(reply_id) => json!({ "reply_to": reply_id }),
                None => json!({}),
            },
        }
    }
}

#[derive(Debug, Clone)]
struct LineageRecord {
    session_key: String,
    root_thread_id: String,
    recorded_at_ms: i64,
    is_bot_authored: bool,
}

/// Bounded TTL/FIFO tracker resolving single-hop reply quotes back to transitive root threads.
#[derive(Debug)]
pub struct ThreadLineageTracker {
    capacity: usize,
    ttl_ms: i64,
    records: HashMap<(PlatformId, String, String), LineageRecord>,
    order: VecDeque<(PlatformId, String, String)>,
}

impl ThreadLineageTracker {
    pub fn new(capacity: usize, ttl_ms: i64) -> Self {
        Self {
            capacity: capacity.max(64),
            ttl_ms: ttl_ms.max(60_000),
            records: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe_message(
        &mut self,
        platform: PlatformId,
        container_id: &str,
        message_id: &str,
        parent_message_id: Option<&str>,
        explicit_root_id: Option<&str>,
        is_bot_authored: bool,
        now_ms: i64,
    ) -> String {
        self.evict_expired(now_ms);
        let inherited = parent_message_id.and_then(|pid| {
            self.records.get(&(platform, container_id.to_string(), pid.to_string())).cloned()
        });
        let root_id = explicit_root_id
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| inherited.as_ref().map(|rec| rec.root_thread_id.clone()))
            .or_else(|| parent_message_id.filter(|s| !s.is_empty()).map(ToOwned::to_owned))
            .unwrap_or_else(|| message_id.to_string());

        let session_key = inherited
            .map(|rec| rec.session_key)
            .unwrap_or_else(|| format!("{}:{container_id}:thread:{root_id}", platform.as_str()));

        let key = (platform, container_id.to_string(), message_id.to_string());
        if !self.records.contains_key(&key) {
            while self.records.len() >= self.capacity {
                let Some(oldest) = self.order.pop_front() else { break };
                self.records.remove(&oldest);
            }
            self.order.push_back(key.clone());
        }
        self.records.insert(
            key,
            LineageRecord {
                session_key: session_key.clone(),
                root_thread_id: root_id,
                recorded_at_ms: now_ms,
                is_bot_authored,
            },
        );
        session_key
    }

    pub fn resolve_parent(
        &self,
        platform: PlatformId,
        container_id: &str,
        parent_message_id: &str,
        now_ms: i64,
    ) -> Option<(String, String, bool)> {
        let rec = self.records.get(&(platform, container_id.to_string(), parent_message_id.to_string()))?;
        if now_ms.saturating_sub(rec.recorded_at_ms) > self.ttl_ms {
            return None;
        }
        Some((rec.root_thread_id.clone(), rec.session_key.clone(), rec.is_bot_authored))
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    fn evict_expired(&mut self, now_ms: i64) {
        while let Some(front_key) = self.order.front() {
            let expired = self
                .records
                .get(front_key)
                .is_none_or(|rec| now_ms.saturating_sub(rec.recorded_at_ms) > self.ttl_ms);
            if expired {
                if let Some(removed_key) = self.order.pop_front() {
                    self.records.remove(&removed_key);
                }
            } else {
                break;
            }
        }
    }
}
