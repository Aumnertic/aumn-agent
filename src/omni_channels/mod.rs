#![forbid(unsafe_code)]

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub mod card_ast;
pub mod card_discord;
pub mod card_feishu;
pub mod card_plaintext;
pub mod card_slack;
pub mod card_telegram;
pub mod chunker;
pub mod envelope;
pub mod error;
pub mod stream_coalescer;
pub mod thread_context;
pub mod webhook_http;
pub mod slack_crypto_wire;
pub mod slack_adapter;
pub mod discord_ratelimit;
pub mod discord_wire;
pub mod discord_adapter;
pub mod matrix_wire;
pub mod matrix_crypto_bridge;
pub mod matrix_adapter;
pub mod protocol_supervisor;
pub mod feishu_auth_crypto;
pub mod feishu_wire;
pub mod feishu_adapter;
pub mod dingtalk_wire;
pub mod dingtalk_adapter;
pub mod wecom_xml_crypto;
pub mod wecom_adapter;
pub mod generic_webhook_adapter;
pub mod enterprise_router;
pub mod sqlite_schema;
pub mod identity_graph;
pub mod account_pairing;
pub mod presence_tracker;
pub mod session_handoff;
pub mod dnd_escalation;
pub mod approval_state_machine;
pub mod media_staging;
pub mod notification_orchestrator;

#[cfg(test)]
mod tests_pr1;
#[cfg(test)]
mod test_pr2;
#[cfg(test)]
mod test_pr3;
#[cfg(test)]
mod test_pr4;

use card_plaintext::PlainTextCardCompiler;
use chunker::MarkdownChunker;
use envelope::{DeliveryReceipt, InboundEvent, OutboundAction};
use error::{OmniError, OmniResult, PlatformId};
use thread_context::ThreadLineageTracker;

/// Capability matrix advertised by each registered `OmniChannelAdapter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformCapabilities {
    pub platform: PlatformId,
    pub max_text_len: usize,
    pub supports_in_place_edit: bool,
    pub supports_native_cards: bool,
    pub supports_threads: bool,
    pub supports_reactions: bool,
    pub supports_media_upload: bool,
    pub supports_ephemeral_messages: bool,
}

impl PlatformCapabilities {
    pub fn defaults_for(platform: PlatformId) -> Self {
        Self {
            platform,
            max_text_len: platform.default_message_char_limit(),
            supports_in_place_edit: platform.supports_in_place_edit(),
            supports_native_cards: matches!(
                platform,
                PlatformId::Telegram | PlatformId::Slack | PlatformId::Discord | PlatformId::Feishu
            ),
            supports_threads: !matches!(platform, PlatformId::PlainText | PlatformId::WeCom),
            supports_reactions: matches!(
                platform,
                PlatformId::Telegram
                    | PlatformId::Slack
                    | PlatformId::Discord
                    | PlatformId::Matrix
                    | PlatformId::Feishu
            ),
            supports_media_upload: platform != PlatformId::PlainText,
            supports_ephemeral_messages: matches!(platform, PlatformId::Slack | PlatformId::Discord),
        }
    }
}

/// Core protocol adapter trait implemented by every IM / webhook integration in `omni_channels`.
#[async_trait]
pub trait OmniChannelAdapter: Send + Sync {
    fn platform(&self) -> PlatformId;
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities::defaults_for(self.platform())
    }
    async fn dispatch(&self, action: OutboundAction) -> OmniResult<DeliveryReceipt>;
    async fn health_check(&self) -> OmniResult<()> {
        Ok(())
    }
}

/// Bounded TTL event-UID ring preventing webhook retries from executing duplicate turns.
pub struct InboundDeduplicator {
    capacity: usize,
    ttl_ms: i64,
    seen: HashMap<String, i64>,
    order: VecDeque<(String, i64)>,
}

impl InboundDeduplicator {
    pub fn new(capacity: usize, ttl_ms: i64) -> Self {
        Self {
            capacity: capacity.max(128),
            ttl_ms: ttl_ms.max(10_000),
            seen: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// Returns `true` if `event_uid` is newly observed, or `false` if duplicate within TTL.
    pub fn check_and_record(&mut self, event_uid: &str, now_ms: i64) -> bool {
        while let Some((front_id, ts)) = self.order.front() {
            if now_ms.saturating_sub(*ts) > self.ttl_ms {
                let expired = front_id.clone();
                self.order.pop_front();
                self.seen.remove(&expired);
            } else {
                break;
            }
        }
        if let Some(&prev_ts) = self.seen.get(event_uid)
            && now_ms.saturating_sub(prev_ts) <= self.ttl_ms
        {
            return false;
        }
        while self.seen.len() >= self.capacity {
            let Some((oldest, _)) = self.order.pop_front() else { break };
            self.seen.remove(&oldest);
        }
        self.seen.insert(event_uid.to_string(), now_ms);
        self.order.push_back((event_uid.to_string(), now_ms));
        true
    }
}

/// Central Omni-Channel Gateway Bus routing outbound actions, chunking oversized messages,
/// tracking thread lineage, deduplicating inbound deliveries, and degrading unsupported cards.
pub struct OmniGatewayBus {
    adapters: HashMap<PlatformId, Arc<dyn OmniChannelAdapter>>,
    dedup: Mutex<InboundDeduplicator>,
    lineage: Mutex<ThreadLineageTracker>,
}

impl Default for OmniGatewayBus {
    fn default() -> Self {
        Self::new()
    }
}

impl OmniGatewayBus {
    pub fn new() -> Self {
        Self {
            adapters: HashMap::new(),
            dedup: Mutex::new(InboundDeduplicator::new(4_096, 15 * 60 * 1_000)),
            lineage: Mutex::new(ThreadLineageTracker::new(8_192, 24 * 60 * 60 * 1_000)),
        }
    }

    pub fn register_adapter(&mut self, adapter: Arc<dyn OmniChannelAdapter>) {
        self.adapters.insert(adapter.platform(), adapter);
    }

    pub fn adapter(&self, platform: PlatformId) -> Option<&Arc<dyn OmniChannelAdapter>> {
        self.adapters.get(&platform)
    }

    /// Validate, deduplicate, and enrich thread lineage on an incoming `InboundEvent`.
    /// Returns `Ok(Some((event, session_key)))` if fresh, or `Ok(None)` if duplicate retry.
    pub fn ingest_inbound(&self, event: InboundEvent, now_ms: i64) -> OmniResult<Option<(InboundEvent, String)>> {
        event.validate()?;
        {
            let mut dedup = self.dedup.lock().unwrap_or_else(|e| e.into_inner());
            if !dedup.check_and_record(&event.event_uid, now_ms) {
                return Ok(None);
            }
        }
        let session_key = if let Some(msg_id) = event.platform_message_id.as_deref() {
            let mut lineage = self.lineage.lock().unwrap_or_else(|e| e.into_inner());
            lineage.observe_message(
                event.platform,
                &event.scope.container_id,
                msg_id,
                event.thread.parent_message_id.as_deref(),
                event.thread.root_thread_id.as_deref(),
                event.sender.is_bot,
                now_ms,
            )
        } else {
            event.thread.derive_session_key(event.platform, &event.scope.container_id)
        };
        Ok(Some((event, session_key)))
    }

    /// Dispatch an `OutboundAction`, automatically chunking oversized `SendText` messages and
    /// falling back to plain-text card rendering if the target platform rejects rich card payloads.
    pub async fn dispatch_outbound(&self, action: OutboundAction) -> OmniResult<DeliveryReceipt> {
        let platform = action.platform();
        let adapter = self.adapters.get(&platform).ok_or_else(|| OmniError::Configuration {
            platform,
            reason: "no adapter registered for target platform".into(),
        })?;

        match action {
            OutboundAction::SendText {
                target,
                text,
                disable_link_preview,
                silent_notification,
            } => {
                let chunks = MarkdownChunker::for_platform(platform).chunk(&text);
                let total_chunks = chunks.len().max(1);
                let mut last_receipt: Option<DeliveryReceipt> = None;
                for chunk in chunks {
                    let receipt = adapter
                        .dispatch(OutboundAction::SendText {
                            target: target.clone(),
                            text: chunk.content,
                            disable_link_preview,
                            silent_notification,
                        })
                        .await?;
                    last_receipt = Some(receipt);
                }
                let mut final_receipt = last_receipt.unwrap_or_else(|| {
                    DeliveryReceipt::single(platform, target.container_id, None, 0)
                });
                final_receipt.chunk_count = total_chunks;
                Ok(final_receipt)
            }
            OutboundAction::SendCard { target, card } => {
                match adapter
                    .dispatch(OutboundAction::SendCard {
                        target: target.clone(),
                        card: card.clone(),
                    })
                    .await
                {
                    Ok(receipt) => Ok(receipt),
                    Err(err) if err.recovery_directive().fallback_to_plain_text => {
                        let fallback = PlainTextCardCompiler::new(false).compile(&card)?;
                        let mut receipt = adapter
                            .dispatch(OutboundAction::SendText {
                                target,
                                text: fallback.rendered_text,
                                disable_link_preview: true,
                                silent_notification: false,
                            })
                            .await?;
                        receipt.degraded_to_fallback = true;
                        Ok(receipt)
                    }
                    Err(err) => Err(err),
                }
            }
            other => adapter.dispatch(other).await,
        }
    }
}
