//! Interactive Telegram & Omni-Channel Conflict, Proposal & Reschedule Approval Cards.
//!
//! Renders rich one-tap approval UI payloads across:
//! - **Telegram Bot API** (`InlineKeyboardMarkup` with strict `<= 64`-byte HMAC-SHA256 signed `callback_data`!)
//! - **Slack Block Kit** (`section` + `actions` interactive blocks)
//! - **Feishu / DingTalk Interactive Card** JSON
//! - **Plain-Text Numbered Reply Fallback** (`1`, `2`, `3`, ...) for SMS / OneBot / Email / CLI
//!
//! Includes constant-time HMAC callback verification, single-use replay protection, TTL expiration,
//! and optimistic `aumn-cal` `version` conflict guards.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use anyhow::{Context, Result, bail, ensure};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;

use crate::tools::format_ms_in_tz;
use crate::trilogy_federation::inbox_to_cal::{RecommendedSlot, ScheduleConflictReport};

type HmacSha256 = Hmac<Sha256>;

/// Telegram Bot API hard limit on `InlineKeyboardButton.callback_data` length in bytes.
pub const TELEGRAM_MAX_CALLBACK_BYTES: usize = 64;

/// User action encoded inside an interactive approval button or numbered quick-reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ApprovalCardDecision {
    /// Confirm the tentative proposal at its current window.
    ConfirmCurrent,
    /// Reschedule / counter-propose using recommended alternative slot `slot_index` (`0..K`).
    PickAlternativeSlot { slot_index: usize },
    /// Decline / dismiss the proposal and record a dismissal tombstone.
    DeclineAndDismiss,
    /// Snooze decision reminder for `minutes`.
    Snooze { minutes: u32 },
}

impl ApprovalCardDecision {
    pub fn short_code(&self) -> String {
        match self {
            Self::ConfirmCurrent => "c".to_owned(),
            Self::PickAlternativeSlot { slot_index } => format!("s{slot_index}"),
            Self::DeclineAndDismiss => "d".to_owned(),
            Self::Snooze { minutes } => format!("z{minutes}"),
        }
    }

    pub fn from_short_code(code: &str) -> Result<Self> {
        if code == "c" {
            return Ok(Self::ConfirmCurrent);
        }
        if code == "d" {
            return Ok(Self::DeclineAndDismiss);
        }
        if let Some(idx_str) = code.strip_prefix('s') {
            let idx: usize = idx_str.parse().context("invalid slot index in callback")?;
            return Ok(Self::PickAlternativeSlot { slot_index: idx });
        }
        if let Some(min_str) = code.strip_prefix('z') {
            let mins: u32 = min_str.parse().context("invalid snooze mins in callback")?;
            return Ok(Self::Snooze { minutes: mins });
        }
        bail!("unrecognized approval short_code `{code}`")
    }
}

/// Registered interactive card context stored while awaiting user tap/reply.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssuedApprovalCard {
    pub card_handle: String, // 8-char compact handle so Telegram callback fits in <=64 bytes!
    pub session_id: String,
    pub cal_event_id: String,
    pub expected_cal_version: i64,
    pub event_title: String,
    pub current_start_ms: i64,
    pub current_end_ms: i64,
    pub timezone: String,
    pub alternatives: Vec<RecommendedSlot>,
    pub numbered_options: Vec<(u8, ApprovalCardDecision, String)>,
    pub issued_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Multi-channel rendered interactive card bundle ready for dispatch over any `aumn-agent` channel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalCardBundle {
    pub card_handle: String,
    pub session_id: String,
    pub headline: String,
    pub telegram_text_markdown: String,
    pub telegram_reply_markup: Value,
    pub slack_blocks: Value,
    pub feishu_card: Value,
    pub plain_text_fallback: String,
}

/// Verified decision decoded from a user's button tap or numbered text reply.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifiedApprovalCallback {
    pub card_handle: String,
    pub session_id: String,
    pub cal_event_id: String,
    pub expected_cal_version: i64,
    pub decision: ApprovalCardDecision,
    pub chosen_slot: Option<RecommendedSlot>,
}

/// Stateful HMAC-authenticated approval card issuer & callback verifier.
pub struct OmniApprovalCardEngine {
    signing_secret: String,
    card_ttl_ms: i64,
    state: Mutex<CardRegistryState>,
}

#[derive(Default)]
struct CardRegistryState {
    cards_by_handle: BTreeMap<String, IssuedApprovalCard>,
    latest_handle_by_chat: BTreeMap<String, String>,
    consumed_handles: BTreeSet<String>,
    counter: u64,
}

impl OmniApprovalCardEngine {
    pub fn new(signing_secret: impl Into<String>, card_ttl_ms: i64) -> Self {
        let secret = signing_secret.into();
        Self {
            signing_secret: if secret.is_empty() {
                "trilogy-default-card-hmac-key".to_owned()
            } else {
                secret
            },
            card_ttl_ms: card_ttl_ms.clamp(60_000, 7 * 86_400_000),
            state: Mutex::new(CardRegistryState::default()),
        }
    }

    /// Issue a new multi-channel approval card for a tentative/conflicting `aumn-cal` event.
    #[allow(clippy::too_many_arguments)]
    pub fn issue_conflict_or_proposal_card(
        &self,
        session_id: &str,
        chat_routing_key: Option<&str>,
        cal_event_id: &str,
        expected_cal_version: i64,
        event_title: &str,
        conflict: &ScheduleConflictReport,
        now_ms: i64,
    ) -> Result<ApprovalCardBundle> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.cards_by_handle.retain(|_, c| c.expires_at_ms > now_ms);
        guard.counter = guard.counter.saturating_add(1);

        let card_handle = self.derive_short_handle(session_id, cal_event_id, guard.counter);
        let alternatives: Vec<RecommendedSlot> = conflict
            .recommended_alternatives
            .iter()
            .take(3)
            .cloned()
            .collect();

        let mut numbered = Vec::new();
        let mut num: u8 = 1;
        numbered.push((
            num,
            ApprovalCardDecision::ConfirmCurrent,
            "Confirm current time".to_owned(),
        ));
        for (idx, alt) in alternatives.iter().enumerate() {
            num += 1;
            numbered.push((
                num,
                ApprovalCardDecision::PickAlternativeSlot { slot_index: idx },
                format!("Reschedule to {}", alt.local_label),
            ));
        }
        num += 1;
        numbered.push((
            num,
            ApprovalCardDecision::DeclineAndDismiss,
            "Decline & dismiss proposal".to_owned(),
        ));
        num += 1;
        numbered.push((
            num,
            ApprovalCardDecision::Snooze { minutes: 30 },
            "Snooze 30m".to_owned(),
        ));

        let card = IssuedApprovalCard {
            card_handle: card_handle.clone(),
            session_id: session_id.to_owned(),
            cal_event_id: cal_event_id.to_owned(),
            expected_cal_version,
            event_title: event_title.to_owned(),
            current_start_ms: conflict.requested_start_ms,
            current_end_ms: conflict.requested_end_ms,
            timezone: conflict.timezone.clone(),
            alternatives: alternatives.clone(),
            numbered_options: numbered.clone(),
            issued_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(self.card_ttl_ms),
        };

        if let Some(chat_key) = chat_routing_key {
            guard
                .latest_handle_by_chat
                .insert(chat_key.to_owned(), card_handle.clone());
        }
        guard.cards_by_handle.insert(card_handle.clone(), card);
        drop(guard);

        let cur_window = format!(
            "{} -> {}",
            format_ms_in_tz(conflict.requested_start_ms, &conflict.timezone),
            format_ms_in_tz(conflict.requested_end_ms, &conflict.timezone)
        );
        let headline = if conflict.severity.requires_user_arbitration() {
            format!("⚠️ Schedule Conflict: {event_title}")
        } else {
            format!("📅 Meeting Proposal: {event_title}")
        };

        let mut body_lines = vec![
            format!("*{headline}*"),
            format!("Requested: `{cur_window}` ({})", conflict.timezone),
        ];
        for col in &conflict.colliding_events {
            body_lines.push(format!(
                "• Overlaps `{}` ({}, `{}m`)",
                col.title, col.status, col.overlap_mins
            ));
        }

        // Build Telegram InlineKeyboardMarkup ensuring EVERY `callback_data` <= 64 bytes!
        let mut tg_rows: Vec<Vec<Value>> = Vec::new();
        let confirm_cb = self.encode_callback_token(&card_handle, expected_cal_version, &ApprovalCardDecision::ConfirmCurrent)?;
        let decline_cb = self.encode_callback_token(&card_handle, expected_cal_version, &ApprovalCardDecision::DeclineAndDismiss)?;
        let snooze_cb = self.encode_callback_token(&card_handle, expected_cal_version, &ApprovalCardDecision::Snooze { minutes: 30 })?;

        tg_rows.push(vec![
            json!({"text": "✅ Confirm Anyway", "callback_data": confirm_cb}),
            json!({"text": "❌ Decline", "callback_data": decline_cb}),
        ]);

        let mut alt_callbacks = Vec::new();
        for (idx, alt) in alternatives.iter().enumerate() {
            let decision = ApprovalCardDecision::PickAlternativeSlot { slot_index: idx };
            let cb = self.encode_callback_token(&card_handle, expected_cal_version, &decision)?;
            alt_callbacks.push((alt.clone(), cb.clone()));
            tg_rows.push(vec![json!({
                "text": format!("🔄 Move to {}", alt.local_label),
                "callback_data": cb,
            })]);
        }
        tg_rows.push(vec![json!({"text": "⏰ Snooze 30m", "callback_data": snooze_cb})]);

        // Slack Block Kit representation
        let mut slack_actions = vec![
            json!({"type": "button", "style": "primary", "text": {"type": "plain_text", "text": "Confirm"}, "action_id": "trilogy_confirm", "value": confirm_cb}),
            json!({"type": "button", "style": "danger", "text": {"type": "plain_text", "text": "Decline"}, "action_id": "trilogy_decline", "value": decline_cb}),
        ];
        for (idx, (alt, cb)) in alt_callbacks.iter().enumerate() {
            slack_actions.push(json!({
                "type": "button",
                "text": {"type": "plain_text", "text": format!("Slot {}: {}", idx + 1, alt.local_label)},
                "action_id": format!("trilogy_slot_{idx}"),
                "value": cb,
            }));
        }
        let slack_blocks = json!({
            "blocks": [
                {"type": "section", "text": {"type": "mrkdwn", "text": body_lines.join("\n")}},
                {"type": "actions", "elements": slack_actions}
            ]
        });

        // Feishu / Lark interactive card JSON
        let feishu_actions: Vec<Value> = numbered
            .iter()
            .filter_map(|(_, dec, label)| {
                let tok = self.encode_callback_token(&card_handle, expected_cal_version, dec).ok()?;
                Some(json!({
                    "tag": "button",
                    "text": {"tag": "plain_text", "content": label},
                    "type": if matches!(dec, ApprovalCardDecision::ConfirmCurrent) { "primary" } else { "default" },
                    "value": {"trilogy_callback": tok}
                }))
            })
            .collect();
        let feishu_card = json!({
            "config": {"wide_screen_mode": true},
            "header": {"title": {"tag": "plain_text", "content": headline.clone()}},
            "elements": [
                {"tag": "markdown", "content": body_lines.join("\n")},
                {"tag": "action", "actions": feishu_actions}
            ]
        });

        // Plain-text numbered menu fallback
        let mut plain = body_lines.join("\n");
        plain.push_str(&format!("\n\nReply with option number (Ref #{card_handle}):\n"));
        for (n, _, label) in &numbered {
            plain.push_str(&format!("  [{n}] {label}\n"));
        }

        Ok(ApprovalCardBundle {
            card_handle,
            session_id: session_id.to_owned(),
            headline,
            telegram_text_markdown: body_lines.join("\n"),
            telegram_reply_markup: json!({"inline_keyboard": tg_rows}),
            slack_blocks,
            feishu_card,
            plain_text_fallback: plain,
        })
    }

    /// Encode a compact HMAC-SHA256 signed callback token (`trg:<handle>:<ver>:<act>:<12-hex-mac>`)
    /// guaranteed to fit strictly within Telegram's 64-byte `callback_data` ceiling.
    pub fn encode_callback_token(
        &self,
        card_handle: &str,
        version: i64,
        decision: &ApprovalCardDecision,
    ) -> Result<String> {
        let act = decision.short_code();
        let mac = self.compute_short_mac(card_handle, version, &act);
        let token = format!("trg:{card_handle}:{version}:{act}:{mac}");
        ensure!(
            token.len() <= TELEGRAM_MAX_CALLBACK_BYTES,
            "Telegram callback_data exceeded 64 bytes ({} bytes): `{token}`",
            token.len()
        );
        Ok(token)
    }

    /// Verify and consume an incoming button `callback_data` token (`trg:...`).
    pub fn verify_and_consume_callback(
        &self,
        callback_data: &str,
        current_cal_version: Option<i64>,
        now_ms: i64,
    ) -> Result<VerifiedApprovalCallback> {
        let rest = callback_data
            .trim()
            .strip_prefix("trg:")
            .context("callback_data missing `trg:` prefix")?;
        let parts: Vec<&str> = rest.split(':').collect();
        ensure!(parts.len() == 4, "malformed `trg:` callback token");

        let (handle, ver_str, act_str, provided_mac) = (parts[0], parts[1], parts[2], parts[3]);
        let ver: i64 = ver_str.parse().context("invalid version in callback")?;
        let expected_mac = self.compute_short_mac(handle, ver, act_str);
        ensure!(
            constant_time_eq_hex(&expected_mac, provided_mac),
            "invalid HMAC signature on approval callback token"
        );

        let decision = ApprovalCardDecision::from_short_code(act_str)?;
        self.consume_card_decision(handle, Some(ver), current_cal_version, decision, now_ms)
    }

    /// Parse and consume a plain-text quick reply (`"1"`, `"2"`, `"#a1b2c3d4 2"`) from channels
    /// without interactive buttons.
    pub fn verify_and_consume_text_reply(
        &self,
        chat_routing_key: &str,
        reply_text: &str,
        current_cal_version: Option<i64>,
        now_ms: i64,
    ) -> Result<VerifiedApprovalCallback> {
        let trimmed = reply_text.trim();
        let (explicit_handle, choice_num): (Option<String>, u8) =
            if let Some(rest) = trimmed.strip_prefix('#') {
                let mut iter = rest.split_whitespace();
                let h = iter.next().context("missing card handle after `#`")?.to_owned();
                let n: u8 = iter
                    .next()
                    .context("missing option number after card handle")?
                    .parse()
                    .context("invalid option number")?;
                (Some(h), n)
            } else {
                let n: u8 = trimmed
                    .trim_matches(|c: char| c == '[' || c == ']')
                    .parse()
                    .context("plain-text reply is not a valid option number")?;
                (None, n)
            };

        let (handle, decision) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let resolved_handle = match explicit_handle {
                Some(h) => h,
                None => guard
                    .latest_handle_by_chat
                    .get(chat_routing_key)
                    .cloned()
                    .context("no active approval card bound to this chat")?,
            };
            let card = guard
                .cards_by_handle
                .get(&resolved_handle)
                .with_context(|| format!("approval card `{resolved_handle}` not found or expired"))?;
            let (_, dec, _) = card
                .numbered_options
                .iter()
                .find(|(n, _, _)| *n == choice_num)
                .with_context(|| format!("option [{choice_num}] out of range for card `{resolved_handle}`"))?;
            (resolved_handle, dec.clone())
        };

        self.consume_card_decision(&handle, None, current_cal_version, decision, now_ms)
    }

    fn consume_card_decision(
        &self,
        handle: &str,
        token_version: Option<i64>,
        current_cal_version: Option<i64>,
        decision: ApprovalCardDecision,
        now_ms: i64,
    ) -> Result<VerifiedApprovalCallback> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.consumed_handles.contains(handle) {
            bail!("approval card `{handle}` was already consumed");
        }
        let card = guard
            .cards_by_handle
            .get(handle)
            .cloned()
            .with_context(|| format!("approval card `{handle}` unknown or expired"))?;

        ensure!(
            now_ms <= card.expires_at_ms,
            "approval card `{handle}` expired at {}",
            card.expires_at_ms
        );
        if let Some(tv) = token_version {
            ensure!(
                tv == card.expected_cal_version,
                "callback version {tv} != issued card version {}",
                card.expected_cal_version
            );
        }
        if let Some(live_ver) = current_cal_version {
            ensure!(
                live_ver == card.expected_cal_version,
                "stale approval card: aumn-cal event `{}` moved to version {live_ver} (card issued at v{})",
                card.cal_event_id,
                card.expected_cal_version
            );
        }

        let chosen_slot = match &decision {
            ApprovalCardDecision::PickAlternativeSlot { slot_index } => Some(
                card.alternatives
                    .get(*slot_index)
                    .cloned()
                    .with_context(|| format!("alternative slot index {slot_index} out of bounds"))?,
            ),
            _ => None,
        };

        // Snooze keeps the card reusable after snooze window; terminal actions consume it permanently!
        if !matches!(decision, ApprovalCardDecision::Snooze { .. }) {
            guard.consumed_handles.insert(handle.to_owned());
            guard.cards_by_handle.remove(handle);
        }

        Ok(VerifiedApprovalCallback {
            card_handle: card.card_handle,
            session_id: card.session_id,
            cal_event_id: card.cal_event_id,
            expected_cal_version: card.expected_cal_version,
            decision,
            chosen_slot,
        })
    }

    fn derive_short_handle(&self, session_id: &str, event_id: &str, seq: u64) -> String {
        let mut mac = HmacSha256::new_from_slice(self.signing_secret.as_bytes()).expect("HMAC key");
        mac.update(session_id.as_bytes());
        mac.update(b":");
        mac.update(event_id.as_bytes());
        mac.update(&seq.to_le_bytes());
        let bytes = mac.finalize().into_bytes();
        hex_prefix(&bytes, 4) // 8 lowercase hex chars
    }

    fn compute_short_mac(&self, handle: &str, version: i64, act: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(self.signing_secret.as_bytes()).expect("HMAC key");
        mac.update(handle.as_bytes());
        mac.update(b"|");
        mac.update(version.to_string().as_bytes());
        mac.update(b"|");
        mac.update(act.as_bytes());
        let bytes = mac.finalize().into_bytes();
        hex_prefix(&bytes, 6) // 12 lowercase hex chars (48-bit MAC tag)
    }
}

fn hex_prefix(bytes: &[u8], n_bytes: usize) -> String {
    let mut out = String::with_capacity(n_bytes * 2);
    for &b in bytes.iter().take(n_bytes) {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn constant_time_eq_hex(expected: &str, provided: &str) -> bool {
    let eb = expected.as_bytes();
    let pb = provided.trim().as_bytes();
    let mut diff = u8::from(eb.len() != pb.len());
    for i in 0..eb.len() {
        diff |= eb[i] ^ pb.get(i).copied().unwrap_or(0).to_ascii_lowercase();
    }
    diff == 0
}
