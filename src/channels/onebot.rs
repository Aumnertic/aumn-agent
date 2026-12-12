use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::channels::{CardRouter, Channel, ChannelCapabilities, OutboundCard};
use crate::config::OneBotConfig;
use crate::mailbox::MailboxSender;

/// Phase 2 reserved OneBot v11 adapter (NapCat / Lagrange QQ & WeChat bridge).
/// Implements the exact same `Channel` trait so `MainAgent` and `CardRouter` remain 100% channel-agnostic.
pub struct OneBotChannel {
    cfg: OneBotConfig,
}

impl OneBotChannel {
    pub fn new(cfg: OneBotConfig) -> Self {
        Self { cfg }
    }
}

#[async_trait]
impl Channel for OneBotChannel {
    fn name(&self) -> &'static str {
        "onebot"
    }

    fn capabilities(&self) -> ChannelCapabilities {
        ChannelCapabilities {
            native_buttons: false,
            editable_cards: false,
            typing_indicator: false,
        }
    }

    fn is_enabled(&self) -> bool {
        self.cfg.enabled
    }

    fn is_user_authorized(&self, user_id: &str) -> Result<bool> {
        Ok(self.cfg.allowed_user_ids.is_empty()
            || self.cfg.allowed_user_ids.iter().any(|id| id == user_id))
    }

    fn default_chat_id(&self) -> Option<String> {
        self.cfg
            .allowed_user_ids
            .iter()
            .map(|s| s.trim())
            .find(|s| !s.is_empty())
            .map(str::to_owned)
    }

    async fn send_text(&self, _chat_id: &str, _text: &str) -> Result<String> {
        anyhow::bail!("OneBot v11 channel is reserved for Phase 2 and not currently enabled")
    }

    async fn send_card(&self, chat_id: &str, card: &OutboundCard) -> Result<String> {
        self.send_text(chat_id, &card.text).await
    }

    async fn edit_card(
        &self,
        _chat_id: &str,
        _message_id: &str,
        _card: &OutboundCard,
    ) -> Result<()> {
        Ok(())
    }

    async fn run_inbound_loop(
        self: Arc<Self>,
        _mailbox_tx: MailboxSender,
        _card_router: Arc<CardRouter>,
        _shutdown: CancellationToken,
    ) -> Result<()> {
        if self.cfg.enabled {
            info!(ws = %self.cfg.ws_url, "OneBotChannel placeholder active");
        }
        Ok(())
    }
}
