use std::collections::{BTreeMap, HashSet};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::error::{OmniError, OmniResult, PlatformId};

type HmacSha256 = Hmac<Sha256>;

/// Semantic theme color mapped consistently across Slack, Discord, Feishu, Telegram, and plain text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CardAccentColor {
    Neutral,
    InfoBlue,
    SuccessGreen,
    WarningAmber,
    DangerRed,
    AccentPurple,
    Teal,
}

impl CardAccentColor {
    const fn palette(self) -> (u32, &'static str, &'static str, &'static str) {
        match self {
            Self::Neutral => (0x64748B, "#64748B", "grey", "•"),
            Self::InfoBlue => (0x2563EB, "#2563EB", "blue", "ℹ"),
            Self::SuccessGreen => (0x16A34A, "#16A34A", "green", "✓"),
            Self::WarningAmber => (0xD97706, "#D97706", "orange", "⚠"),
            Self::DangerRed => (0xDC2626, "#DC2626", "red", "✖"),
            Self::AccentPurple => (0x7C3AED, "#7C3AED", "purple", "◆"),
            Self::Teal => (0x0D9488, "#0D9488", "turquoise", "◈"),
        }
    }
    pub fn rgb_u32(self) -> u32 { self.palette().0 }
    pub fn hex_str(self) -> &'static str { self.palette().1 }
    pub fn feishu_template(self) -> &'static str { self.palette().2 }
    pub fn indicator_glyph(self) -> &'static str { self.palette().3 }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardBadge { pub text: String, pub color: CardAccentColor }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardHeader {
    pub title: String,
    pub subtitle: Option<String>,
    pub accent: CardAccentColor,
    pub badge: Option<CardBadge>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyValueItem { pub key: String, pub value: String, pub inline: bool }

impl KeyValueItem {
    pub fn new(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self { key: key.into(), value: value.into(), inline: true }
    }
    pub fn full_width(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self { key: key.into(), value: value.into(), inline: false }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmPrompt {
    pub title: String,
    pub body: String,
    pub confirm_label: String,
    pub cancel_label: String,
    pub danger: bool,
}

impl ConfirmPrompt {
    pub fn danger(title: impl Into<String>, body: impl Into<String>) -> Self {
        Self { title: title.into(), body: body.into(), confirm_label: "Confirm".into(), cancel_label: "Cancel".into(), danger: true }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ButtonStyle { Primary, Secondary, Success, Danger, Link { url: String } }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardButton {
    pub action_id: String,
    pub label: String,
    pub style: ButtonStyle,
    pub payload: BTreeMap<String, String>,
    pub confirm: Option<ConfirmPrompt>,
    pub disabled: bool,
}

impl CardButton {
    pub fn callback(action_id: impl Into<String>, label: impl Into<String>, style: ButtonStyle) -> Self {
        Self { action_id: action_id.into(), label: label.into(), style, payload: BTreeMap::new(), confirm: None, disabled: false }
    }
    pub fn link(label: impl Into<String>, url: impl Into<String>) -> Self {
        let u = url.into();
        Self { action_id: format!("link:{u}"), label: label.into(), style: ButtonStyle::Link { url: u }, payload: BTreeMap::new(), confirm: None, disabled: false }
    }
    pub fn with_param(mut self, key: impl Into<String>, val: impl Into<String>) -> Self {
        self.payload.insert(key.into(), val.into());
        self
    }
    pub fn with_confirm(mut self, confirm: ConfirmPrompt) -> Self { self.confirm = Some(confirm); self }
    pub fn with_disabled(mut self, disabled: bool) -> Self { self.disabled = disabled; self }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardSelectOption {
    pub label: String,
    pub value: String,
    pub description: Option<String>,
    pub is_default: bool,
}

impl CardSelectOption {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self { label: label.into(), value: value.into(), description: None, is_default: false }
    }
    pub fn with_description(mut self, desc: impl Into<String>) -> Self { self.description = Some(desc.into()); self }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardSelectMenu {
    pub action_id: String,
    pub placeholder: String,
    pub options: Vec<CardSelectOption>,
    pub min_values: usize,
    pub max_values: usize,
    pub disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "widget", rename_all = "snake_case")]
pub enum CardWidget {
    Button(CardButton),
    SelectMenu(CardSelectMenu),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "node", rename_all = "snake_case")]
pub enum CardNode {
    MarkdownText { text: String, muted: bool },
    KeyValueList { items: Vec<KeyValueItem>, two_column: bool },
    Callout { tone: CardAccentColor, title: Option<String>, body: String },
    CodeBlock { language: Option<String>, code: String, caption: Option<String> },
    ProgressBar { label: String, current: u64, total: u64, status_note: Option<String> },
    ImageBanner { url: String, alt_text: String, title: Option<String> },
    Divider,
    CollapsibleSection { title: String, expanded: bool, children: Vec<CardNode> },
    ActionGroup { group_id: Option<String>, widgets: Vec<CardWidget> },
    ContextFooter { items: Vec<String> },
}

/// Platform-neutral Interactive UI Card AST.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UniversalCard {
    pub card_id: String,
    pub header: Option<CardHeader>,
    pub nodes: Vec<CardNode>,
    pub fallback_summary: Option<String>,
    pub ttl_seconds: Option<u64>,
}

impl UniversalCard {
    pub fn builder(card_id: impl Into<String>) -> UniversalCardBuilder {
        UniversalCardBuilder {
            card_id: card_id.into(),
            header: None,
            nodes: Vec::new(),
            fallback_summary: None,
            ttl_seconds: None,
        }
    }

    pub fn tool_approval(
        approval_id: &str,
        tool_name: &str,
        risk_summary: &str,
        arguments_preview: &str,
        requester_session: &str,
    ) -> Self {
        Self::builder(format!("approval:{approval_id}"))
            .header_with_badge(
                format!("Tool Execution Approval: {tool_name}"),
                Some(format!("Session {requester_session}")),
                CardAccentColor::WarningAmber,
                "APPROVAL REQUIRED",
                CardAccentColor::WarningAmber,
            )
            .callout(CardAccentColor::WarningAmber, Some("Security Gate".into()), risk_summary.to_string())
            .key_values(
                vec![
                    KeyValueItem::new("Tool", format!("`{tool_name}`")),
                    KeyValueItem::new("Request ID", format!("`{approval_id}`")),
                ],
                true,
            )
            .code_block(Some("json".into()), arguments_preview.to_string(), Some("Proposed Arguments".into()))
            .divider()
            .buttons(vec![
                CardButton::callback("approve_once", "Approve Once", ButtonStyle::Success)
                    .with_param("approval_id", approval_id)
                    .with_param("scope", "once"),
                CardButton::callback("approve_session", "Allow in Session", ButtonStyle::Primary)
                    .with_param("approval_id", approval_id)
                    .with_param("scope", "session"),
                CardButton::callback("deny_tool", "Deny", ButtonStyle::Danger)
                    .with_param("approval_id", approval_id)
                    .with_confirm(ConfirmPrompt::danger(
                        "Deny tool execution?",
                        "The agent turn will receive a permission-denied tool error.",
                    )),
            ])
            .footer(vec![format!("Omni-Channel Gate • ID {approval_id}")])
            .fallback(format!("[Approval Required] Tool {tool_name} ({approval_id}): {risk_summary}"))
            .build()
    }

    pub fn validate(&self) -> OmniResult<()> {
        if self.card_id.trim().is_empty() {
            return Err(OmniError::InvalidCardSchema {
                field: "card_id".into(),
                reason: "card_id cannot be empty".into(),
            });
        }
        if self.header.is_none() && self.nodes.is_empty() {
            return Err(OmniError::InvalidCardSchema {
                field: "nodes".into(),
                reason: "card must contain a header or at least one body node".into(),
            });
        }
        let mut seen_actions = HashSet::new();
        self.validate_nodes(&self.nodes, &mut seen_actions, 0)
    }

    fn validate_nodes(
        &self,
        nodes: &[CardNode],
        seen_actions: &mut HashSet<String>,
        depth: usize,
    ) -> OmniResult<()> {
        if depth > 3 {
            return Err(OmniError::InvalidCardSchema {
                field: "CollapsibleSection".into(),
                reason: "nested collapsible depth cannot exceed 3".into(),
            });
        }
        for node in nodes {
            match node {
                CardNode::ImageBanner { url, .. } => {
                    if !url.starts_with("https://") && !url.starts_with("http://") && !url.starts_with("img_v") {
                        return Err(OmniError::InvalidCardSchema {
                            field: "ImageBanner.url".into(),
                            reason: format!("image URL must be http(s) or img_key: '{url}'"),
                        });
                    }
                }
                CardNode::CollapsibleSection { children, .. } => {
                    self.validate_nodes(children, seen_actions, depth + 1)?;
                }
                CardNode::ActionGroup { widgets, .. } => {
                    if widgets.is_empty() || widgets.len() > 25 {
                        return Err(OmniError::InvalidCardSchema {
                            field: "ActionGroup.widgets".into(),
                            reason: "action group must contain 1..=25 widgets".into(),
                        });
                    }
                    for widget in widgets {
                        match widget {
                            CardWidget::Button(btn) => {
                                if btn.label.trim().is_empty() {
                                    return Err(OmniError::InvalidCardSchema {
                                        field: "CardButton.label".into(),
                                        reason: "button label cannot be empty".into(),
                                    });
                                }
                                if let ButtonStyle::Link { url } = &btn.style {
                                    if !url.starts_with("https://") && !url.starts_with("http://") {
                                        return Err(OmniError::InvalidCardSchema {
                                            field: "CardButton.style.url".into(),
                                            reason: format!("button link must be http(s): '{url}'"),
                                        });
                                    }
                                } else if btn.action_id.trim().is_empty()
                                    || !seen_actions.insert(btn.action_id.clone())
                                {
                                    return Err(OmniError::InvalidCardSchema {
                                        field: "CardButton.action_id".into(),
                                        reason: format!("empty or duplicate action_id '{}'", btn.action_id),
                                    });
                                }
                            }
                            CardWidget::SelectMenu(menu) => {
                                if menu.options.is_empty() || menu.options.len() > 100 {
                                    return Err(OmniError::InvalidCardSchema {
                                        field: "CardSelectMenu.options".into(),
                                        reason: "select menu requires 1..=100 options".into(),
                                    });
                                }
                                if menu.action_id.trim().is_empty()
                                    || !seen_actions.insert(menu.action_id.clone())
                                {
                                    return Err(OmniError::InvalidCardSchema {
                                        field: "CardSelectMenu.action_id".into(),
                                        reason: format!("empty or duplicate action_id '{}'", menu.action_id),
                                    });
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn notification_summary(&self) -> String {
        if let Some(summary) = &self.fallback_summary
            && !summary.trim().is_empty()
        {
            return summary.trim().to_string();
        }
        if let Some(header) = &self.header {
            return match &header.subtitle {
                Some(sub) => format!("{} — {sub}", header.title),
                None => header.title.clone(),
            };
        }
        for node in &self.nodes {
            if let CardNode::MarkdownText { text, .. } = node {
                let first = text.lines().next().unwrap_or("").trim();
                if !first.is_empty() {
                    return first.chars().take(140).collect();
                }
            }
        }
        format!("Interactive Card ({})", self.card_id)
    }
}

pub struct UniversalCardBuilder {
    card_id: String,
    header: Option<CardHeader>,
    nodes: Vec<CardNode>,
    fallback_summary: Option<String>,
    ttl_seconds: Option<u64>,
}

impl UniversalCardBuilder {
    pub fn header(mut self, title: impl Into<String>, subtitle: Option<String>, accent: CardAccentColor) -> Self {
        self.header = Some(CardHeader { title: title.into(), subtitle, accent, badge: None });
        self
    }

    pub fn header_with_badge(
        mut self,
        title: impl Into<String>,
        subtitle: Option<String>,
        accent: CardAccentColor,
        badge_text: impl Into<String>,
        badge_color: CardAccentColor,
    ) -> Self {
        self.header = Some(CardHeader {
            title: title.into(),
            subtitle,
            accent,
            badge: Some(CardBadge { text: badge_text.into(), color: badge_color }),
        });
        self
    }

    pub fn markdown(mut self, text: impl Into<String>) -> Self {
        self.nodes.push(CardNode::MarkdownText { text: text.into(), muted: false });
        self
    }

    pub fn muted_text(mut self, text: impl Into<String>) -> Self {
        self.nodes.push(CardNode::MarkdownText { text: text.into(), muted: true });
        self
    }

    pub fn key_values(mut self, items: Vec<KeyValueItem>, two_column: bool) -> Self {
        self.nodes.push(CardNode::KeyValueList { items, two_column });
        self
    }

    pub fn callout(mut self, tone: CardAccentColor, title: Option<String>, body: impl Into<String>) -> Self {
        self.nodes.push(CardNode::Callout { tone, title, body: body.into() });
        self
    }

    pub fn code_block(mut self, language: Option<String>, code: impl Into<String>, caption: Option<String>) -> Self {
        self.nodes.push(CardNode::CodeBlock { language, code: code.into(), caption });
        self
    }

    pub fn progress(mut self, label: impl Into<String>, current: u64, total: u64, status_note: Option<String>) -> Self {
        self.nodes.push(CardNode::ProgressBar { label: label.into(), current, total, status_note });
        self
    }

    pub fn image(mut self, url: impl Into<String>, alt_text: impl Into<String>, title: Option<String>) -> Self {
        self.nodes.push(CardNode::ImageBanner { url: url.into(), alt_text: alt_text.into(), title });
        self
    }

    pub fn divider(mut self) -> Self {
        self.nodes.push(CardNode::Divider);
        self
    }

    pub fn collapsible(mut self, title: impl Into<String>, expanded: bool, children: Vec<CardNode>) -> Self {
        self.nodes.push(CardNode::CollapsibleSection { title: title.into(), expanded, children });
        self
    }

    pub fn buttons(mut self, buttons: Vec<CardButton>) -> Self {
        self.nodes.push(CardNode::ActionGroup {
            group_id: None,
            widgets: buttons.into_iter().map(CardWidget::Button).collect(),
        });
        self
    }

    pub fn select_menu(mut self, menu: CardSelectMenu) -> Self {
        self.nodes.push(CardNode::ActionGroup {
            group_id: None,
            widgets: vec![CardWidget::SelectMenu(menu)],
        });
        self
    }

    pub fn footer(mut self, items: Vec<String>) -> Self {
        self.nodes.push(CardNode::ContextFooter { items });
        self
    }

    pub fn fallback(mut self, summary: impl Into<String>) -> Self {
        self.fallback_summary = Some(summary.into());
        self
    }

    pub fn ttl_seconds(mut self, ttl: u64) -> Self {
        self.ttl_seconds = Some(ttl);
        self
    }

    pub fn build(self) -> UniversalCard {
        UniversalCard {
            card_id: self.card_id,
            header: self.header,
            nodes: self.nodes,
            fallback_summary: self.fallback_summary,
            ttl_seconds: self.ttl_seconds,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedCallbackClaims {
    pub card_id: String,
    pub action_id: String,
    pub params: BTreeMap<String, String>,
    pub expires_at_ms: i64,
}

/// HMAC-SHA256 signer and compact short-code generator for tamper-proof interactive card callbacks.
pub struct SignedActionCodec {
    secret: Vec<u8>,
}

impl SignedActionCodec {
    pub fn new(secret: impl AsRef<[u8]>) -> Self {
        Self { secret: secret.as_ref().to_vec() }
    }

    pub fn encode_signed(&self, claims: &SignedCallbackClaims) -> OmniResult<String> {
        let json_bytes = serde_json::to_vec(claims)?;
        let payload_b64 = URL_SAFE_NO_PAD.encode(&json_bytes);
        let mut mac = HmacSha256::new_from_slice(&self.secret).expect("HMAC accepts any key length");
        mac.update(b"omni-card-cb-v1:");
        mac.update(payload_b64.as_bytes());
        let sig_b64 = URL_SAFE_NO_PAD.encode(&mac.finalize().into_bytes()[..16]);
        Ok(format!("{payload_b64}.{sig_b64}"))
    }

    pub fn decode_and_verify(&self, token: &str, now_ms: i64) -> OmniResult<SignedCallbackClaims> {
        let (payload_b64, sig_b64) = token.split_once('.').ok_or_else(|| OmniError::SignatureMismatch {
            platform: PlatformId::PlainText,
            detail: "missing '.' delimiter in signed callback token".into(),
        })?;
        let provided_tag = URL_SAFE_NO_PAD.decode(sig_b64).map_err(|_| OmniError::SignatureMismatch {
            platform: PlatformId::PlainText,
            detail: "invalid base64url signature tag".into(),
        })?;
        let mut mac = HmacSha256::new_from_slice(&self.secret).expect("HMAC accepts any key length");
        mac.update(b"omni-card-cb-v1:");
        mac.update(payload_b64.as_bytes());
        let expected = mac.finalize().into_bytes();
        if provided_tag.len() != 16 || !constant_time_eq(&provided_tag, &expected[..16]) {
            return Err(OmniError::SignatureMismatch {
                platform: PlatformId::PlainText,
                detail: "HMAC tag mismatch on interactive card callback".into(),
            });
        }
        let json_bytes = URL_SAFE_NO_PAD.decode(payload_b64).map_err(|e| OmniError::MalformedWirePayload {
            platform: PlatformId::PlainText,
            reason: format!("invalid callback claims base64: {e}"),
        })?;
        let claims: SignedCallbackClaims = serde_json::from_slice(&json_bytes)?;
        if claims.expires_at_ms > 0 && now_ms > claims.expires_at_ms {
            return Err(OmniError::ReplayRejected {
                platform: PlatformId::PlainText,
                skew_seconds: (now_ms - claims.expires_at_ms) / 1_000,
                event_id: Some(format!("{}:{}", claims.card_id, claims.action_id)),
            });
        }
        Ok(claims)
    }

    /// Derive a 27-byte `oc:<24-hex>` handle fitting inside Telegram's 64-byte `callback_data` budget.
    pub fn derive_short_handle(claims: &SignedCallbackClaims) -> String {
        let mut hasher = Sha256::new();
        hasher.update(claims.card_id.as_bytes());
        hasher.update(b"|");
        hasher.update(claims.action_id.as_bytes());
        for (k, v) in &claims.params {
            hasher.update(b"|");
            hasher.update(k.as_bytes());
            hasher.update(b"=");
            hasher.update(v.as_bytes());
        }
        let digest = hasher.finalize();
        let mut out = String::from("oc:");
        for b in &digest[..12] {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }
}

pub fn render_unicode_progress_bar(current: u64, total: u64, width: usize) -> (String, u64) {
    let safe_width = width.clamp(5, 30);
    let pct = if total == 0 { 0 } else { ((current.saturating_mul(100)) / total).min(100) };
    let filled = ((pct as usize) * safe_width) / 100;
    let mut bar = String::with_capacity(safe_width * 3);
    for _ in 0..filled {
        bar.push('█');
    }
    for _ in 0..safe_width.saturating_sub(filled) {
        bar.push('░');
    }
    (bar, pct)
}

pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).fold(0u8, |acc, (&x, &y)| acc | (x ^ y)) == 0
}
