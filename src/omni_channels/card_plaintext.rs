use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::card_ast::{
    ButtonStyle, CardNode, CardWidget, SignedCallbackClaims, UniversalCard,
    render_unicode_progress_bar,
};
use super::card_discord::{CompiledDiscordCard, DiscordCardCompiler};
use super::card_feishu::{CompiledFeishuCard, FeishuCardCompiler};
use super::card_slack::{CompiledSlackCard, SlackBlockKitCompiler};
use super::card_telegram::{CompiledTelegramCard, TelegramCardCompiler};
use super::envelope::CardActionCallback;
use super::error::{OmniResult, PlatformId};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NumericActionBinding {
    pub option_number: usize,
    pub card_id: String,
    pub action_id: String,
    pub label: String,
    pub selected_value: Option<String>,
    pub params: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledPlainTextCard {
    pub rendered_text: String,
    pub html_body: Option<String>,
    pub numeric_bindings: Vec<NumericActionBinding>,
}

/// Compiles `UniversalCard` into readable plain-text + optional Matrix HTML, preserving interactivity
/// via numbered options (`1`, `2`, `/choose 1`, `/act <action_id>`).
#[derive(Default)]
pub struct PlainTextCardCompiler {
    pub include_matrix_html: bool,
}

impl PlainTextCardCompiler {
    pub fn new(include_matrix_html: bool) -> Self {
        Self { include_matrix_html }
    }

    pub fn compile(&self, card: &UniversalCard) -> OmniResult<CompiledPlainTextCard> {
        card.validate()?;
        let mut lines: Vec<String> = Vec::new();
        let mut html_parts: Vec<String> = Vec::new();
        let mut bindings: Vec<NumericActionBinding> = Vec::new();

        if let Some(header) = &card.header {
            let badge = header.badge.as_ref().map(|b| format!(" [{}]", b.text)).unwrap_or_default();
            let title_line = format!("{} {}{}", header.accent.indicator_glyph(), header.title, badge);
            lines.push(title_line.clone());
            html_parts.push(format!("<h3>{}</h3>", escape_basic_html(&title_line)));
            if let Some(sub) = &header.subtitle {
                lines.push(format!("  {sub}"));
                html_parts.push(format!("<p><em>{}</em></p>", escape_basic_html(sub)));
            }
            lines.push("────────────────────────────────────────".into());
        }

        Self::render_nodes(&card.card_id, &card.nodes, &mut lines, &mut html_parts, &mut bindings);

        if !bindings.is_empty() {
            lines.push(String::new());
            lines.push("Reply with the option number (e.g. `1`) to trigger an action.".into());
        }

        Ok(CompiledPlainTextCard {
            rendered_text: lines.join("\n"),
            html_body: if self.include_matrix_html { Some(html_parts.join("\n")) } else { None },
            numeric_bindings: bindings,
        })
    }

    fn render_nodes(
        card_id: &str,
        nodes: &[CardNode],
        lines: &mut Vec<String>,
        html_parts: &mut Vec<String>,
        bindings: &mut Vec<NumericActionBinding>,
    ) {
        for node in nodes {
            match node {
                CardNode::MarkdownText { text, .. } => {
                    lines.push(text.clone());
                    html_parts.push(format!("<p>{}</p>", escape_basic_html(text)));
                }
                CardNode::KeyValueList { items, .. } => {
                    let mut ul = String::from("<ul>");
                    for kv in items {
                        lines.push(format!("• {}: {}", kv.key, kv.value));
                        ul.push_str(&format!(
                            "<li><strong>{}</strong>: {}</li>",
                            escape_basic_html(&kv.key),
                            escape_basic_html(&kv.value)
                        ));
                    }
                    ul.push_str("</ul>");
                    html_parts.push(ul);
                }
                CardNode::Callout { tone, title, body } => {
                    let head = title
                        .as_deref()
                        .map(|t| format!("{} {}: ", tone.indicator_glyph(), t))
                        .unwrap_or_else(|| format!("{} ", tone.indicator_glyph()));
                    lines.push(format!("| {head}{body}"));
                    html_parts.push(format!(
                        "<blockquote><strong>{}</strong>{}</blockquote>",
                        escape_basic_html(&head),
                        escape_basic_html(body)
                    ));
                }
                CardNode::CodeBlock { language, code, caption } => {
                    if let Some(cap) = caption {
                        lines.push(format!("[{cap}]"));
                    }
                    let lang = language.as_deref().unwrap_or("");
                    lines.push(format!("```{lang}\n{code}\n```"));
                    html_parts.push(format!("<pre><code>{}</code></pre>", escape_basic_html(code)));
                }
                CardNode::ProgressBar { label, current, total, status_note } => {
                    let (bar, pct) = render_unicode_progress_bar(*current, *total, 14);
                    let suffix = status_note.as_deref().map(|s| format!(" ({s})")).unwrap_or_default();
                    let line = format!("{label}: [{bar}] {pct}%{suffix}");
                    lines.push(line.clone());
                    html_parts.push(format!("<p><code>{}</code></p>", escape_basic_html(&line)));
                }
                CardNode::ImageBanner { url, alt_text, title } => {
                    let label = title.as_deref().unwrap_or(alt_text.as_str());
                    lines.push(format!("[Image: {label}] {url}"));
                    html_parts.push(format!("<p><a href=\"{}\">{}</a></p>", escape_basic_html(url), escape_basic_html(label)));
                }
                CardNode::Divider => {
                    lines.push("────────────────────────────────────────".into());
                    html_parts.push("<hr/>".into());
                }
                CardNode::CollapsibleSection { title, children, .. } => {
                    lines.push(format!("▾ {title}"));
                    html_parts.push(format!("<h4>{}</h4>", escape_basic_html(title)));
                    Self::render_nodes(card_id, children, lines, html_parts, bindings);
                }
                CardNode::ActionGroup { widgets, .. } => {
                    let mut action_lines = Vec::new();
                    for widget in widgets {
                        match widget {
                            CardWidget::Button(btn) if !btn.disabled => {
                                if let ButtonStyle::Link { url } = &btn.style {
                                    action_lines.push(format!("🔗 {}: {url}", btn.label));
                                } else {
                                    let num = bindings.len() + 1;
                                    bindings.push(NumericActionBinding {
                                        option_number: num,
                                        card_id: card_id.to_string(),
                                        action_id: btn.action_id.clone(),
                                        label: btn.label.clone(),
                                        selected_value: None,
                                        params: btn.payload.clone(),
                                    });
                                    action_lines.push(format!("[{num}] {}", btn.label));
                                }
                            }
                            CardWidget::SelectMenu(menu) if !menu.disabled => {
                                action_lines.push(format!("{}:", menu.placeholder));
                                for opt in &menu.options {
                                    let num = bindings.len() + 1;
                                    bindings.push(NumericActionBinding {
                                        option_number: num,
                                        card_id: card_id.to_string(),
                                        action_id: menu.action_id.clone(),
                                        label: opt.label.clone(),
                                        selected_value: Some(opt.value.clone()),
                                        params: BTreeMap::new(),
                                    });
                                    action_lines.push(format!("  [{num}] {} ({})", opt.label, opt.value));
                                }
                            }
                            _ => {}
                        }
                    }
                    if !action_lines.is_empty() {
                        let block = action_lines.join("\n");
                        lines.push(block.clone());
                        html_parts.push(format!("<pre>{}</pre>", escape_basic_html(&block)));
                    }
                }
                CardNode::ContextFooter { items } if !items.is_empty() => {
                    let ft = items.join(" • ");
                    lines.push(ft.clone());
                    html_parts.push(format!("<p><small>{}</small></p>", escape_basic_html(&ft)));
                }
                _ => {}
            }
        }
    }

    pub fn resolve_text_reply(
        user_input: &str,
        bindings: &[NumericActionBinding],
        source_message_id: Option<String>,
    ) -> Option<CardActionCallback> {
        let trimmed = user_input.trim();
        if trimmed.is_empty() || bindings.is_empty() {
            return None;
        }
        let normalized = trimmed
            .strip_prefix("/choose ")
            .or_else(|| trimmed.strip_prefix("/act "))
            .or_else(|| trimmed.strip_prefix('#'))
            .unwrap_or(trimmed)
            .trim();

        let matched = if let Ok(num) = normalized.parse::<usize>() {
            bindings.iter().find(|b| b.option_number == num)
        } else {
            bindings.iter().find(|b| {
                b.action_id.eq_ignore_ascii_case(normalized) || b.label.eq_ignore_ascii_case(normalized)
            })
        }?;

        Some(CardActionCallback {
            action_id: matched.action_id.clone(),
            card_id: Some(matched.card_id.clone()),
            selected_values: matched.selected_value.iter().cloned().collect(),
            state_payload: matched.params.clone(),
            signed_token: None,
            source_message_id,
            interaction_token: None,
            response_url: None,
        })
    }
}

fn escape_basic_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "target_platform", rename_all = "snake_case")]
pub enum CompiledPlatformCard {
    Telegram(CompiledTelegramCard),
    Slack(CompiledSlackCard),
    Discord(CompiledDiscordCard),
    Feishu(CompiledFeishuCard),
    MatrixFormatted(CompiledPlainTextCard),
    DingTalkActionCard {
        title: String,
        markdown_body: String,
        buttons: Vec<Value>,
        numeric_fallback: Vec<NumericActionBinding>,
    },
    PlainText(CompiledPlainTextCard),
}

impl CompiledPlatformCard {
    pub fn to_wire_json(&self) -> Value {
        match self {
            Self::Telegram(tg) => json!({
                "text": tg.text,
                "parse_mode": tg.parse_mode,
                "reply_markup": tg.reply_markup,
            }),
            Self::Slack(slack) => json!({ "text": slack.text, "blocks": slack.blocks }),
            Self::Discord(discord) => {
                let mut map = serde_json::Map::new();
                if discord.flags != 0 {
                    map.insert("flags".into(), json!(discord.flags));
                }
                if let Some(c) = &discord.content {
                    map.insert("content".into(), json!(c));
                }
                if !discord.embeds.is_empty() {
                    map.insert("embeds".into(), json!(discord.embeds));
                }
                if !discord.components.is_empty() {
                    map.insert("components".into(), json!(discord.components));
                }
                Value::Object(map)
            }
            Self::Feishu(feishu) => json!({ "msg_type": feishu.msg_type, "card": feishu.card_json }),
            Self::MatrixFormatted(mx) => json!({
                "msgtype": "m.text",
                "body": mx.rendered_text,
                "format": "org.matrix.custom.html",
                "formatted_body": mx.html_body.clone().unwrap_or_else(|| mx.rendered_text.clone()),
            }),
            Self::DingTalkActionCard { title, markdown_body, buttons, .. } => json!({
                "msgtype": "actionCard",
                "actionCard": { "title": title, "text": markdown_body, "btnOrientation": "0", "btns": buttons }
            }),
            Self::PlainText(pt) => json!({ "text": pt.rendered_text }),
        }
    }

    pub fn short_callback_claims(&self) -> BTreeMap<String, SignedCallbackClaims> {
        match self {
            Self::Telegram(tg) => tg.short_callback_registry.clone(),
            Self::Discord(dc) => dc.custom_id_registry.clone(),
            _ => BTreeMap::new(),
        }
    }

    pub fn numeric_bindings(&self) -> &[NumericActionBinding] {
        match self {
            Self::MatrixFormatted(pt) | Self::PlainText(pt) => &pt.numeric_bindings,
            Self::DingTalkActionCard { numeric_fallback, .. } => numeric_fallback,
            _ => &[],
        }
    }
}

/// Unified entry-point compiling a `UniversalCard` to any `PlatformId`.
#[derive(Default)]
pub struct UniversalCardCompiler {
    pub telegram: TelegramCardCompiler,
    pub discord: DiscordCardCompiler,
}

impl UniversalCardCompiler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn compile_for_platform(
        &self,
        card: &UniversalCard,
        platform: PlatformId,
    ) -> OmniResult<CompiledPlatformCard> {
        match platform {
            PlatformId::Telegram => Ok(CompiledPlatformCard::Telegram(self.telegram.compile(card)?)),
            PlatformId::Slack => Ok(CompiledPlatformCard::Slack(SlackBlockKitCompiler::compile(card)?)),
            PlatformId::Discord => Ok(CompiledPlatformCard::Discord(self.discord.compile(card)?)),
            PlatformId::Feishu => Ok(CompiledPlatformCard::Feishu(FeishuCardCompiler::compile(card)?)),
            PlatformId::Matrix => Ok(CompiledPlatformCard::MatrixFormatted(
                PlainTextCardCompiler::new(true).compile(card)?,
            )),
            PlatformId::DingTalk => Self::compile_dingtalk(card),
            PlatformId::WeCom
            | PlatformId::GenericWebhook
            | PlatformId::OneBot
            | PlatformId::PlainText => Ok(CompiledPlatformCard::PlainText(
                PlainTextCardCompiler::new(false).compile(card)?,
            )),
        }
    }

    fn compile_dingtalk(card: &UniversalCard) -> OmniResult<CompiledPlatformCard> {
        let plain = PlainTextCardCompiler::new(false).compile(card)?;
        let title = card.header.as_ref().map(|h| h.title.clone()).unwrap_or_else(|| card.notification_summary());
        let mut btns = Vec::new();
        for node in &card.nodes {
            if let CardNode::ActionGroup { widgets, .. } = node {
                for widget in widgets {
                    if let CardWidget::Button(btn) = widget
                        && !btn.disabled
                        && let ButtonStyle::Link { url } = &btn.style
                    {
                        btns.push(json!({ "title": btn.label, "actionURL": url }));
                    }
                }
            }
        }
        Ok(CompiledPlatformCard::DingTalkActionCard {
            title,
            markdown_body: plain.rendered_text,
            buttons: btns,
            numeric_fallback: plain.numeric_bindings,
        })
    }
}
