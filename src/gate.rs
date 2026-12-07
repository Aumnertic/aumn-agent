use regex::Regex;

use crate::config::IdentityConfig;
use crate::inbox_client::InboxEvent;
use crate::store::{Store, WatchRule, now_ms};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateDecision {
    /// Conversation policy is explicitly `mute`; skip silently.
    Muted,
    /// Normal group chatter (99%): mark `pending_batch = true` and wait for 25m HeartbeatPatrol.
    DeferToBatch,
    /// Urgent 1%: break glass after 3s debounce!
    BreakGlass { reason: String },
}

/// Zero-token `<0.1ms` deterministic urgency classifier sitting directly behind the SSE stream.
#[derive(Clone)]
pub struct UrgencyGate {
    identity: IdentityConfig,
    store: Store,
}

impl UrgencyGate {
    pub fn new(identity: IdentityConfig, store: Store) -> Self {
        Self { identity, store }
    }

    pub fn evaluate(&self, event: &InboxEvent) -> GateDecision {
        if event.policy.as_deref() == Some("mute") {
            return GateDecision::Muted;
        }
        if event.policy.as_deref() == Some("priority") {
            return GateDecision::BreakGlass {
                reason: "会话策略为 priority 高优破窗".to_string(),
            };
        }

        // 1. Upstream notification urgency hint (e.g. momora D-Bus critical urgency)
        if event
            .meta_json
            .get("hints")
            .and_then(|h| h.get("urgency"))
            .and_then(|u| u.as_str())
            .is_some_and(|u| u.eq_ignore_ascii_case("critical"))
        {
            return GateDecision::BreakGlass {
                reason: "通知带 critical 紧急标记".to_string(),
            };
        }

        let combined_text = format!(
            "{} {} {}",
            event.conversation_title.as_deref().unwrap_or_default(),
            event.title.as_deref().unwrap_or_default(),
            event.body
        );
        let lower_text = combined_text.to_lowercase();

        // 2. Direct @me / @all mention check
        for mention in &self.identity.mention_keywords {
            let m = mention.trim().to_lowercase();
            if !m.is_empty() && lower_text.contains(&m) {
                return GateDecision::BreakGlass {
                    reason: format!("命中提及关键词 `{mention}`"),
                };
            }
        }

        // 3. VIP sender check
        if let Some(sender) = event.sender_name.as_deref().or(event.sender_id.as_deref())
            && self
                .identity
                .vip_senders
                .iter()
                .any(|vip| vip.eq_ignore_ascii_case(sender) || sender.contains(vip))
        {
            return GateDecision::BreakGlass {
                reason: format!("VIP 联系人 `{sender}` 来信"),
            };
        }

        // 4. Urgent keyword check (especially in single chats or explicit alert words)
        for kw in &self.identity.urgent_keywords {
            let k = kw.trim().to_lowercase();
            if !k.is_empty() && lower_text.contains(&k) {
                return GateDecision::BreakGlass {
                    reason: format!("命中紧急词 `{kw}`"),
                };
            }
        }

        // 5. Dynamic temporary `watch_rules` set by the user via Telegram
        if let Ok(rules) = self.store.list_active_watch_rules(now_ms()) {
            for rule in rules {
                if matches_watch_rule(&rule, event, &combined_text) {
                    return GateDecision::BreakGlass {
                        reason: format!("命中临时盯群规则 #{}: {}", rule.id, rule.note),
                    };
                }
            }
        }

        GateDecision::DeferToBatch
    }
}

pub fn matches_watch_rule(rule: &WatchRule, event: &InboxEvent, combined_text: &str) -> bool {
    if let Some(src) = rule.source.as_deref().filter(|s| !s.is_empty())
        && !src.eq_ignore_ascii_case(&event.source)
    {
        return false;
    }
    if let Some(cid) = rule.conversation_id.as_deref().filter(|s| !s.is_empty()) {
        let ev_cid = event.conversation_id.as_deref().unwrap_or_default();
        let ev_title = event.conversation_title.as_deref().unwrap_or_default();
        if cid != ev_cid && !ev_title.contains(cid) {
            return false;
        }
    }
    if let Some(pattern) = rule.keyword_regex.as_deref().filter(|s| !s.is_empty()) {
        let haystack = format!(
            "{} {}",
            event.sender_name.as_deref().unwrap_or_default(),
            combined_text
        );
        match Regex::new(pattern) {
            Ok(re) => {
                if !re.is_match(&haystack) {
                    return false;
                }
            }
            Err(_) => {
                if !haystack.contains(pattern) {
                    return false;
                }
            }
        }
    }
    true
}
