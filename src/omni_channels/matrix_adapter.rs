use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Client, Method};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::OmniChannelAdapter;
use super::card_plaintext::{NumericActionBinding, PlainTextCardCompiler};
use super::envelope::{DeliveryReceipt, InboundEvent, InboundPayload, OutboundAction, OutboundAttachment};
use super::error::{OmniError, OmniResult, PlatformId};
use super::matrix_crypto_bridge::MatrixCryptoBridge;
use super::matrix_wire::{MatrixSyncResponse, MatrixWireParser};
use super::slack_adapter::current_epoch_ms;
use super::webhook_http::percent_encode_component;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatrixAdapterConfig {
    pub homeserver_url: String,
    pub access_token: String,
    pub user_id: String,
    pub sync_timeout_ms: u64,
    pub auto_join_invites: bool,
    pub allowed_invite_domains: Vec<String>,
}

impl MatrixAdapterConfig {
    pub fn new(
        homeserver_url: impl Into<String>,
        access_token: impl Into<String>,
        user_id: impl Into<String>,
    ) -> Self {
        Self {
            homeserver_url: homeserver_url.into(),
            access_token: access_token.into(),
            user_id: user_id.into(),
            sync_timeout_ms: 25_000,
            auto_join_invites: true,
            allowed_invite_domains: Vec::new(),
        }
    }
}

#[derive(Default)]
struct MatrixRuntimeState {
    next_batch_token: Option<String>,
    direct_rooms: HashSet<String>,
    /// Per-room active numeric card bindings so plain-text `"1"` replies resolve to `CardActionCallback`.
    room_card_bindings: HashMap<String, (Option<String>, Vec<NumericActionBinding>)>,
}

/// Matrix Client-Server v1.11 `/sync` long-polling & Encrypted-Envelope Bridge adapter.
pub struct MatrixAdapter {
    cfg: MatrixAdapterConfig,
    http: Client,
    wire_parser: MatrixWireParser,
    crypto_bridge: Option<Arc<dyn MatrixCryptoBridge>>,
    txn_counter: AtomicU64,
    state: Mutex<MatrixRuntimeState>,
    inbound_tx: Option<mpsc::Sender<InboundEvent>>,
}

impl MatrixAdapter {
    pub fn new(
        cfg: MatrixAdapterConfig,
        crypto_bridge: Option<Arc<dyn MatrixCryptoBridge>>,
        inbound_tx: Option<mpsc::Sender<InboundEvent>>,
    ) -> OmniResult<Self> {
        if cfg.homeserver_url.trim().is_empty()
            || cfg.access_token.trim().is_empty()
            || !cfg.user_id.starts_with('@')
        {
            return Err(OmniError::Configuration {
                platform: PlatformId::Matrix,
                reason: "homeserver_url, access_token, and '@user:domain' user_id are required".into(),
            });
        }
        let http = Client::builder()
            .timeout(Duration::from_millis(cfg.sync_timeout_ms + 15_000))
            .build()
            .map_err(|e| OmniError::Transport {
                platform: PlatformId::Matrix,
                reason: e.to_string(),
            })?;
        let wire_parser = MatrixWireParser::new(cfg.user_id.clone(), cfg.homeserver_url.clone());
        Ok(Self {
            cfg,
            http,
            wire_parser,
            crypto_bridge,
            txn_counter: AtomicU64::new(1),
            state: Mutex::new(MatrixRuntimeState::default()),
            inbound_tx,
        })
    }

    pub fn set_sync_cursor(&self, next_batch: impl Into<String>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.next_batch_token = Some(next_batch.into());
    }

    pub fn sync_cursor(&self) -> Option<String> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).next_batch_token.clone()
    }

    pub fn mark_direct_room(&self, room_id: impl Into<String>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.direct_rooms.insert(room_id.into());
    }

    fn next_txn_id(&self) -> String {
        let seq = self.txn_counter.fetch_add(1, Ordering::Relaxed);
        format!("omni-{}-{seq}", current_epoch_ms())
    }

    /// Process a single `/_matrix/client/v3/sync` response batch: track `m.room.encryption` state,
    /// auto-join eligible invited rooms, decrypt `m.room.encrypted` events via `MatrixCryptoBridge`,
    /// intercept numeric card replies, and return normalized `InboundEvent`s.
    pub async fn ingest_sync_response(
        &self,
        sync_resp: MatrixSyncResponse,
        now_ms: i64,
    ) -> OmniResult<Vec<InboundEvent>> {
        if !sync_resp.next_batch.is_empty() {
            self.set_sync_cursor(sync_resp.next_batch);
        }

        if self.cfg.auto_join_invites {
            for (room_id, invited) in &sync_resp.rooms.invite {
                if self.is_invite_allowed(&invited.invite_state.events) {
                    let _ = self.join_room(room_id).await;
                }
            }
        }

        let mut events_out = Vec::new();
        for (room_id, joined) in &sync_resp.rooms.join {
            // Observe room state for `m.room.encryption` and 1:1 direct-chat detection.
            for st_ev in joined.state.events.iter().chain(joined.timeline.events.iter()) {
                if st_ev.event_type == "m.room.encryption"
                    && let Some(bridge) = &self.crypto_bridge
                {
                    let alg = st_ev
                        .content
                        .get("algorithm")
                        .and_then(Value::as_str)
                        .unwrap_or("m.megolm.v1.aes-sha2");
                    bridge.register_room_encryption(room_id, alg);
                }
                if st_ev.event_type == "m.room.member"
                    && st_ev.content.get("is_direct").and_then(Value::as_bool) == Some(true)
                {
                    self.mark_direct_room(room_id.clone());
                }
            }

            let is_direct = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .direct_rooms
                .contains(room_id);

            for raw_ev in &joined.timeline.events {
                let clear_ev = if raw_ev.event_type == "m.room.encrypted" {
                    let Some(bridge) = &self.crypto_bridge else { continue };
                    bridge.decrypt_event(room_id, raw_ev)?
                } else {
                    raw_ev.clone()
                };

                if let Some(mut inbound) =
                    self.wire_parser.parse_room_event(room_id, is_direct, &clear_ev, now_ms)?
                {
                    inbound = self.maybe_upgrade_numeric_card_reply(room_id, inbound);
                    if let Some(tx) = &self.inbound_tx {
                        let _ = tx.try_send(inbound.clone());
                    }
                    events_out.push(inbound);
                }
            }
        }
        Ok(events_out)
    }

    /// Execute one HTTP `/_matrix/client/v3/sync` long-poll cycle against the Matrix homeserver.
    pub async fn sync_once(&self) -> OmniResult<Vec<InboundEvent>> {
        let since = self.sync_cursor();
        let mut query_parts = vec![format!("timeout={}", self.cfg.sync_timeout_ms)];
        if let Some(token) = since {
            query_parts.push(format!("since={}", percent_encode_component(&token)));
        }
        let path = format!("/_matrix/client/v3/sync?{}", query_parts.join("&"));
        let val = self.matrix_json(Method::GET, &path, None).await?;
        let sync_resp: MatrixSyncResponse = serde_json::from_value(val)?;
        self.ingest_sync_response(sync_resp, current_epoch_ms()).await
    }

    /// Run continuous `/sync` long-polling with exponential backoff on transient failures.
    pub async fn run_sync_loop(self: Arc<Self>, cancel: CancellationToken) {
        let mut backoff_ms = 500u64;
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                res = self.sync_once() => {
                    match res {
                        Ok(_) => backoff_ms = 500,
                        Err(err) => {
                            let wait = err.retry_delay().map_or(backoff_ms, |d| d.as_millis() as u64);
                            backoff_ms = (backoff_ms * 2).min(30_000);
                            tokio::select! {
                                _ = cancel.cancelled() => break,
                                _ = tokio::time::sleep(Duration::from_millis(wait)) => {}
                            }
                        }
                    }
                }
            }
        }
    }

    pub async fn join_room(&self, room_id: &str) -> OmniResult<()> {
        let path = format!("/_matrix/client/v3/join/{}", percent_encode_component(room_id));
        let _ = self.matrix_json(Method::POST, &path, Some(&json!({}))).await?;
        Ok(())
    }

    fn is_invite_allowed(&self, invite_events: &[super::matrix_wire::MatrixRoomEvent]) -> bool {
        if self.cfg.allowed_invite_domains.is_empty() {
            return true;
        }
        invite_events.iter().any(|ev| {
            ev.sender
                .as_deref()
                .and_then(|s| s.split_once(':'))
                .is_some_and(|(_, dom)| self.cfg.allowed_invite_domains.iter().any(|d| d == dom))
        })
    }

    fn maybe_upgrade_numeric_card_reply(&self, room_id: &str, mut ev: InboundEvent) -> InboundEvent {
        let Some(text) = ev.plain_text().map(ToOwned::to_owned) else {
            return ev;
        };
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some((src_msg_id, bindings)) = guard.room_card_bindings.get(room_id) else {
            return ev;
        };
        if let Some(cb) = PlainTextCardCompiler::resolve_text_reply(&text, bindings, src_msg_id.clone()) {
            ev.payload = InboundPayload::CardAction(cb);
        }
        ev
    }

    async fn send_room_event(&self, room_id: &str, event_type: &str, content: Value) -> OmniResult<String> {
        let (wire_type, wire_content) = match &self.crypto_bridge {
            Some(bridge) if bridge.is_room_encrypted(room_id) && event_type != "m.reaction" => {
                let enc = bridge.encrypt_outbound(room_id, event_type, &content)?;
                ("m.room.encrypted", enc)
            }
            _ => (event_type, content),
        };
        let txn_id = self.next_txn_id();
        let path = format!(
            "/_matrix/client/v3/rooms/{}/send/{}/{}",
            percent_encode_component(room_id),
            percent_encode_component(wire_type),
            percent_encode_component(&txn_id)
        );
        let res = self.matrix_json(Method::PUT, &path, Some(&wire_content)).await?;
        Ok(res.get("event_id").and_then(Value::as_str).unwrap_or("").to_string())
    }

    async fn upload_and_send_attachment(
        &self,
        room_id: &str,
        att: &OutboundAttachment,
    ) -> OmniResult<String> {
        let mxc_url = if let Some(b64) = &att.data_base64 {
            let bytes = STANDARD.decode(b64).map_err(|e| OmniError::MediaStaging {
                attachment_id: att.filename.clone(),
                reason: e.to_string(),
            })?;
            let upload_url = format!(
                "{}/_matrix/media/v3/upload?filename={}",
                self.cfg.homeserver_url.trim_end_matches('/'),
                percent_encode_component(&att.filename)
            );
            let resp = self
                .http
                .post(&upload_url)
                .bearer_auth(&self.cfg.access_token)
                .header("content-type", &att.mime_type)
                .body(bytes)
                .send()
                .await
                .map_err(|e| OmniError::Transport { platform: PlatformId::Matrix, reason: e.to_string() })?;
            let val: Value = resp
                .json()
                .await
                .map_err(|e| OmniError::Transport { platform: PlatformId::Matrix, reason: e.to_string() })?;
            val.get("content_uri")
                .and_then(Value::as_str)
                .ok_or_else(|| OmniError::MediaStaging {
                    attachment_id: att.filename.clone(),
                    reason: "Matrix media upload missing content_uri".into(),
                })?
                .to_string()
        } else if let Some(ext) = &att.external_url {
            return self
                .send_room_event(
                    room_id,
                    "m.room.message",
                    json!({ "msgtype": "m.text", "body": format!("📎 {}: {ext}", att.filename) }),
                )
                .await;
        } else {
            return Err(OmniError::MediaStaging {
                attachment_id: att.filename.clone(),
                reason: "attachment has neither data_base64 nor external_url".into(),
            });
        };

        let msgtype = if att.mime_type.starts_with("image/") {
            "m.image"
        } else if att.mime_type.starts_with("audio/") {
            "m.audio"
        } else if att.mime_type.starts_with("video/") {
            "m.video"
        } else {
            "m.file"
        };
        self.send_room_event(
            room_id,
            "m.room.message",
            json!({
                "msgtype": msgtype,
                "body": att.caption.as_deref().unwrap_or(&att.filename),
                "filename": att.filename,
                "url": mxc_url,
                "info": { "mimetype": att.mime_type }
            }),
        )
        .await
    }

    async fn matrix_json(&self, method: Method, path: &str, body: Option<&Value>) -> OmniResult<Value> {
        let url = format!(
            "{}/{}",
            self.cfg.homeserver_url.trim_end_matches('/'),
            path.trim_start_matches('/')
        );
        let mut req = self.http.request(method, &url).bearer_auth(&self.cfg.access_token);
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().await.map_err(|e| OmniError::Transport {
            platform: PlatformId::Matrix,
            reason: e.to_string(),
        })?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|e| OmniError::Transport {
            platform: PlatformId::Matrix,
            reason: e.to_string(),
        })?;
        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);

        if status == 429 {
            let retry_ms = parsed.get("retry_after_ms").and_then(Value::as_u64).unwrap_or(2_000);
            return Err(OmniError::RateLimited {
                platform: PlatformId::Matrix,
                route: path.to_string(),
                retry_after_ms: retry_ms,
                global: false,
            });
        }
        if status == 401 || parsed.get("errcode").and_then(Value::as_str) == Some("M_UNKNOWN_TOKEN") {
            return Err(OmniError::AuthFailure {
                platform: PlatformId::Matrix,
                reason: "Matrix access token invalid or expired".into(),
                token_expired: true,
            });
        }
        if !(200..=299).contains(&status) {
            return Err(OmniError::UpstreamApi {
                platform: PlatformId::Matrix,
                endpoint: path.to_string(),
                status,
                error_code: parsed.get("errcode").and_then(Value::as_str).map(ToOwned::to_owned),
                body_excerpt: OmniError::sanitize_body_excerpt(&text, 240),
            });
        }
        Ok(parsed)
    }
}

#[async_trait]
impl OmniChannelAdapter for MatrixAdapter {
    fn platform(&self) -> PlatformId {
        PlatformId::Matrix
    }

    async fn dispatch(&self, action: OutboundAction) -> OmniResult<DeliveryReceipt> {
        match action {
            OutboundAction::SendText { target, text, .. } => {
                let content = MatrixWireParser::build_outbound_message_content(&text, None, &target.thread);
                let ev_id = self.send_room_event(&target.container_id, "m.room.message", content).await?;
                Ok(DeliveryReceipt::single(
                    PlatformId::Matrix,
                    target.container_id,
                    (!ev_id.is_empty()).then_some(ev_id),
                    current_epoch_ms(),
                ))
            }
            OutboundAction::EditText { edit_target, text, .. } => {
                let content = MatrixWireParser::build_edit_message_content(&edit_target.message_id, &text);
                let ev_id = self.send_room_event(&edit_target.container_id, "m.room.message", content).await?;
                Ok(DeliveryReceipt::single(
                    PlatformId::Matrix,
                    edit_target.container_id,
                    (!ev_id.is_empty()).then_some(ev_id),
                    current_epoch_ms(),
                ))
            }
            OutboundAction::SendCard { target, card } => {
                let compiled = PlainTextCardCompiler::new(true).compile(&card)?;
                let content = MatrixWireParser::build_outbound_message_content(
                    &compiled.rendered_text,
                    compiled.html_body.as_deref(),
                    &target.thread,
                );
                let ev_id = self.send_room_event(&target.container_id, "m.room.message", content).await?;
                let opt_id = (!ev_id.is_empty()).then_some(ev_id);
                if !compiled.numeric_bindings.is_empty() {
                    let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.room_card_bindings.insert(
                        target.container_id.clone(),
                        (opt_id.clone(), compiled.numeric_bindings),
                    );
                }
                Ok(DeliveryReceipt::single(PlatformId::Matrix, target.container_id, opt_id, current_epoch_ms()))
            }
            OutboundAction::UpdateCard { edit_target, card } => {
                let compiled = PlainTextCardCompiler::new(true).compile(&card)?;
                let content = MatrixWireParser::build_edit_message_content(
                    &edit_target.message_id,
                    &compiled.rendered_text,
                );
                let ev_id = self.send_room_event(&edit_target.container_id, "m.room.message", content).await?;
                if !compiled.numeric_bindings.is_empty() {
                    let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.room_card_bindings.insert(
                        edit_target.container_id.clone(),
                        (Some(edit_target.message_id), compiled.numeric_bindings),
                    );
                }
                Ok(DeliveryReceipt::single(
                    PlatformId::Matrix,
                    edit_target.container_id,
                    (!ev_id.is_empty()).then_some(ev_id),
                    current_epoch_ms(),
                ))
            }
            OutboundAction::SendAttachment { target, attachment } => {
                let ev_id = self.upload_and_send_attachment(&target.container_id, &attachment).await?;
                Ok(DeliveryReceipt::single(
                    PlatformId::Matrix,
                    target.container_id,
                    (!ev_id.is_empty()).then_some(ev_id),
                    current_epoch_ms(),
                ))
            }
            OutboundAction::DeleteMessage { edit_target } => {
                let txn = self.next_txn_id();
                let path = format!(
                    "/_matrix/client/v3/rooms/{}/redact/{}/{}",
                    percent_encode_component(&edit_target.container_id),
                    percent_encode_component(&edit_target.message_id),
                    percent_encode_component(&txn)
                );
                let _ = self.matrix_json(Method::PUT, &path, Some(&json!({}))).await?;
                Ok(DeliveryReceipt::single(
                    PlatformId::Matrix,
                    edit_target.container_id,
                    Some(edit_target.message_id),
                    current_epoch_ms(),
                ))
            }
            OutboundAction::AddReaction { edit_target, emoji } => {
                let content = json!({
                    "m.relates_to": {
                        "rel_type": "m.annotation",
                        "event_id": edit_target.message_id,
                        "key": emoji,
                    }
                });
                let ev_id = self.send_room_event(&edit_target.container_id, "m.reaction", content).await?;
                Ok(DeliveryReceipt::single(
                    PlatformId::Matrix,
                    edit_target.container_id,
                    (!ev_id.is_empty()).then_some(ev_id),
                    current_epoch_ms(),
                ))
            }
            OutboundAction::SendTypingIndicator { target } => {
                let path = format!(
                    "/_matrix/client/v3/rooms/{}/typing/{}",
                    percent_encode_component(&target.container_id),
                    percent_encode_component(&self.cfg.user_id)
                );
                let _ = self
                    .matrix_json(Method::PUT, &path, Some(&json!({ "typing": true, "timeout": 10_000 })))
                    .await?;
                Ok(DeliveryReceipt::single(PlatformId::Matrix, target.container_id, None, current_epoch_ms()))
            }
            OutboundAction::AcknowledgeCallback { target, ack } => {
                if let Some(notice) = ack.toast_notice {
                    let content = MatrixWireParser::build_outbound_message_content(&notice, None, &target.thread);
                    let _ = self.send_room_event(&target.container_id, "m.room.message", content).await?;
                }
                Ok(DeliveryReceipt::single(PlatformId::Matrix, target.container_id, None, current_epoch_ms()))
            }
        }
    }

    async fn health_check(&self) -> OmniResult<()> {
        let _ = self.matrix_json(Method::GET, "/_matrix/client/v3/account/whoami", None).await?;
        Ok(())
    }
}
