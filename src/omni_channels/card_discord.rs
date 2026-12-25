use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::card_ast::{
    ButtonStyle, CardAccentColor, CardButton, CardNode, CardSelectMenu, CardWidget,
    SignedActionCodec, SignedCallbackClaims, UniversalCard, render_unicode_progress_bar,
    truncate_chars,
};
use super::error::OmniResult;

/// Discord message flag bit enabling Components v2 (`1 << 15`).
pub const DISCORD_FLAG_IS_COMPONENTS_V2: u64 = 1 << 15;

pub mod discord_component_type {
    pub const ACTION_ROW: u8 = 1;
    pub const BUTTON: u8 = 2;
    pub const STRING_SELECT: u8 = 3;
    pub const TEXT_DISPLAY: u8 = 10;
    pub const MEDIA_GALLERY: u8 = 12;
    pub const SEPARATOR: u8 = 14;
    pub const CONTAINER: u8 = 17;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordRenderMode {
    ComponentsV2,
    LegacyEmbed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledDiscordCard {
    pub flags: u64,
    pub content: Option<String>,
    pub embeds: Vec<Value>,
    pub components: Vec<Value>,
    pub custom_id_registry: BTreeMap<String, SignedCallbackClaims>,
}

/// Compiles `UniversalCard` AST into Discord Components v2 (`IS_COMPONENTS_V2`) or Legacy Rich Embeds.
pub struct DiscordCardCompiler {
    pub mode: DiscordRenderMode,
}

impl Default for DiscordCardCompiler {
    fn default() -> Self {
        Self { mode: DiscordRenderMode::ComponentsV2 }
    }
}

impl DiscordCardCompiler {
    pub fn new(mode: DiscordRenderMode) -> Self {
        Self { mode }
    }

    pub fn compile(&self, card: &UniversalCard) -> OmniResult<CompiledDiscordCard> {
        card.validate()?;
        match self.mode {
            DiscordRenderMode::ComponentsV2 => self.compile_v2(card),
            DiscordRenderMode::LegacyEmbed => self.compile_legacy_embed(card),
        }
    }

    fn compile_v2(&self, card: &UniversalCard) -> OmniResult<CompiledDiscordCard> {
        let mut children: Vec<Value> = Vec::new();
        let mut registry: BTreeMap<String, SignedCallbackClaims> = BTreeMap::new();
        let accent = card.header.as_ref().map(|h| h.accent).unwrap_or(CardAccentColor::InfoBlue);

        if let Some(header) = &card.header {
            let badge = header.badge.as_ref().map(|b| format!(" `{}`", b.text)).unwrap_or_default();
            let mut heading = format!("## {}{}", header.title, badge);
            if let Some(sub) = &header.subtitle {
                heading.push_str("\n-# ");
                heading.push_str(sub);
            }
            children.push(json!({
                "type": discord_component_type::TEXT_DISPLAY,
                "content": truncate_chars(&heading, 4000)
            }));
        }

        self.compile_v2_nodes(&card.card_id, &card.nodes, &mut children, &mut registry);
        if children.len() > 38 {
            children.truncate(38);
        }

        let container = json!({
            "type": discord_component_type::CONTAINER,
            "accent_color": accent.rgb_u32(),
            "components": children
        });

        Ok(CompiledDiscordCard {
            flags: DISCORD_FLAG_IS_COMPONENTS_V2,
            content: None,
            embeds: Vec::new(),
            components: vec![container],
            custom_id_registry: registry,
        })
    }

    fn compile_v2_nodes(
        &self,
        card_id: &str,
        nodes: &[CardNode],
        children: &mut Vec<Value>,
        registry: &mut BTreeMap<String, SignedCallbackClaims>,
    ) {
        for node in nodes {
            match node {
                CardNode::MarkdownText { text, muted } => {
                    let body = if *muted {
                        text.lines().map(|l| format!("-# {l}")).collect::<Vec<_>>().join("\n")
                    } else {
                        text.clone()
                    };
                    children.push(json!({
                        "type": discord_component_type::TEXT_DISPLAY,
                        "content": truncate_chars(&body, 4000)
                    }));
                }
                CardNode::KeyValueList { items, .. } => {
                    let lines = items
                        .iter()
                        .map(|kv| format!("**{}:** {}", kv.key, kv.value))
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !lines.is_empty() {
                        children.push(json!({
                            "type": discord_component_type::TEXT_DISPLAY,
                            "content": truncate_chars(&lines, 4000)
                        }));
                    }
                }
                CardNode::Callout { tone, title, body } => {
                    let glyph = tone.indicator_glyph();
                    let head = title.as_deref().map(|t| format!("**{glyph} {t}**\n")).unwrap_or_else(|| format!("**{glyph}** "));
                    let quoted = format!("{head}{body}").lines().map(|l| format!("> {l}")).collect::<Vec<_>>().join("\n");
                    children.push(json!({
                        "type": discord_component_type::TEXT_DISPLAY,
                        "content": truncate_chars(&quoted, 4000)
                    }));
                }
                CardNode::CodeBlock { language, code, caption } => {
                    let lang = language.as_deref().unwrap_or("");
                    let cap = caption.as_deref().map(|c| format!("**{c}**\n")).unwrap_or_default();
                    let block = format!("{cap}```{lang}\n{}\n```", truncate_chars(code, 3800));
                    children.push(json!({
                        "type": discord_component_type::TEXT_DISPLAY,
                        "content": truncate_chars(&block, 4000)
                    }));
                }
                CardNode::ProgressBar { label, current, total, status_note } => {
                    let (bar, pct) = render_unicode_progress_bar(*current, *total, 16);
                    let suffix = status_note.as_deref().map(|s| format!(" • *{s}*")).unwrap_or_default();
                    children.push(json!({
                        "type": discord_component_type::TEXT_DISPLAY,
                        "content": format!("**{label}**\n`{bar}` **{pct}%**{suffix}")
                    }));
                }
                CardNode::ImageBanner { url, alt_text, .. } => {
                    children.push(json!({
                        "type": discord_component_type::MEDIA_GALLERY,
                        "items": [{ "media": { "url": url }, "description": truncate_chars(alt_text, 1024) }]
                    }));
                }
                CardNode::Divider => {
                    children.push(json!({ "type": discord_component_type::SEPARATOR, "divider": true, "spacing": 1 }));
                }
                CardNode::CollapsibleSection { title, children: inner, .. } => {
                    children.push(json!({
                        "type": discord_component_type::TEXT_DISPLAY,
                        "content": format!("### ▾ {title}")
                    }));
                    self.compile_v2_nodes(card_id, inner, children, registry);
                }
                CardNode::ActionGroup { widgets, .. } => {
                    children.extend(compile_action_rows(card_id, widgets, registry));
                }
                CardNode::ContextFooter { items } if !items.is_empty() => {
                    children.push(json!({
                        "type": discord_component_type::TEXT_DISPLAY,
                        "content": truncate_chars(&format!("-# {}", items.join(" • ")), 4000)
                    }));
                }
                _ => {}
            }
        }
    }

    fn compile_legacy_embed(&self, card: &UniversalCard) -> OmniResult<CompiledDiscordCard> {
        let mut desc_parts: Vec<String> = Vec::new();
        let mut fields: Vec<Value> = Vec::new();
        let mut action_rows: Vec<Value> = Vec::new();
        let mut registry: BTreeMap<String, SignedCallbackClaims> = BTreeMap::new();
        let mut image_url: Option<String> = None;
        let mut footer_text: Option<String> = None;

        for node in &card.nodes {
            match node {
                CardNode::MarkdownText { text, .. } => desc_parts.push(text.clone()),
                CardNode::KeyValueList { items, two_column } => {
                    for kv in items.iter().take(25) {
                        fields.push(json!({
                            "name": truncate_chars(&kv.key, 256),
                            "value": truncate_chars(&kv.value, 1024),
                            "inline": *two_column && kv.inline
                        }));
                    }
                }
                CardNode::Callout { tone, title, body } => {
                    let head = title.as_deref().map(|t| format!("**{} {}**\n", tone.indicator_glyph(), t)).unwrap_or_default();
                    desc_parts.push(format!("> {head}{body}"));
                }
                CardNode::CodeBlock { language, code, caption } => {
                    let lang = language.as_deref().unwrap_or("");
                    let cap = caption.as_deref().map(|c| format!("**{c}**\n")).unwrap_or_default();
                    desc_parts.push(format!("{cap}```{lang}\n{code}\n```"));
                }
                CardNode::ProgressBar { label, current, total, .. } => {
                    let (bar, pct) = render_unicode_progress_bar(*current, *total, 14);
                    desc_parts.push(format!("**{label}**: `{bar}` {pct}%"));
                }
                CardNode::ImageBanner { url, .. } if image_url.is_none() => image_url = Some(url.clone()),
                CardNode::Divider => desc_parts.push("────────────────".into()),
                CardNode::CollapsibleSection { title, children, .. } => {
                    desc_parts.push(format!("**▾ {title}**"));
                    for child in children {
                        if let CardNode::MarkdownText { text, .. } = child {
                            desc_parts.push(text.clone());
                        }
                    }
                }
                CardNode::ActionGroup { widgets, .. } => {
                    action_rows.extend(compile_action_rows(&card.card_id, widgets, &mut registry));
                }
                CardNode::ContextFooter { items } => footer_text = Some(items.join(" • ")),
                _ => {}
            }
        }

        let accent = card.header.as_ref().map(|h| h.accent).unwrap_or(CardAccentColor::InfoBlue);
        let mut embed = serde_json::Map::new();
        embed.insert("color".into(), json!(accent.rgb_u32()));
        if let Some(header) = &card.header {
            embed.insert("title".into(), json!(truncate_chars(&header.title, 256)));
            if let Some(sub) = &header.subtitle {
                desc_parts.insert(0, format!("*{sub}*"));
            }
        }
        if !desc_parts.is_empty() {
            embed.insert("description".into(), json!(truncate_chars(&desc_parts.join("\n\n"), 4096)));
        }
        if !fields.is_empty() {
            embed.insert("fields".into(), Value::Array(fields));
        }
        if let Some(img) = image_url {
            embed.insert("image".into(), json!({ "url": img }));
        }
        if let Some(ft) = footer_text {
            embed.insert("footer".into(), json!({ "text": truncate_chars(&ft, 2048) }));
        }
        action_rows.truncate(5);

        Ok(CompiledDiscordCard {
            flags: 0,
            content: None,
            embeds: vec![Value::Object(embed)],
            components: action_rows,
            custom_id_registry: registry,
        })
    }
}

fn compile_action_rows(
    card_id: &str,
    widgets: &[CardWidget],
    registry: &mut BTreeMap<String, SignedCallbackClaims>,
) -> Vec<Value> {
    let mut rows: Vec<Value> = Vec::new();
    let mut btn_row: Vec<Value> = Vec::new();
    for widget in widgets {
        match widget {
            CardWidget::Button(btn) => {
                if btn_row.len() >= 5 {
                    rows.push(json!({ "type": discord_component_type::ACTION_ROW, "components": std::mem::take(&mut btn_row) }));
                }
                btn_row.push(compile_button(card_id, btn, registry));
            }
            CardWidget::SelectMenu(menu) => {
                if !btn_row.is_empty() {
                    rows.push(json!({ "type": discord_component_type::ACTION_ROW, "components": std::mem::take(&mut btn_row) }));
                }
                rows.push(json!({
                    "type": discord_component_type::ACTION_ROW,
                    "components": [compile_select(card_id, menu, registry)]
                }));
            }
        }
    }
    if !btn_row.is_empty() {
        rows.push(json!({ "type": discord_component_type::ACTION_ROW, "components": btn_row }));
    }
    rows
}

fn compile_button(
    card_id: &str,
    btn: &CardButton,
    registry: &mut BTreeMap<String, SignedCallbackClaims>,
) -> Value {
    if let ButtonStyle::Link { url } = &btn.style {
        return json!({
            "type": discord_component_type::BUTTON,
            "style": 5,
            "label": truncate_chars(&btn.label, 80),
            "url": url,
            "disabled": btn.disabled
        });
    }
    let style_code: u8 = match &btn.style {
        ButtonStyle::Primary => 1,
        ButtonStyle::Secondary => 2,
        ButtonStyle::Success => 3,
        ButtonStyle::Danger => 4,
        ButtonStyle::Link { .. } => 5,
    };
    let claims = SignedCallbackClaims {
        card_id: card_id.to_string(),
        action_id: btn.action_id.clone(),
        params: btn.payload.clone(),
        expires_at_ms: 0,
    };
    let direct = if btn.payload.is_empty() { format!("oc:{card_id}:{}", btn.action_id) } else { String::new() };
    let custom_id = if !direct.is_empty() && direct.len() <= 100 {
        registry.insert(direct.clone(), claims);
        direct
    } else {
        let short = SignedActionCodec::derive_short_handle(&claims);
        registry.insert(short.clone(), claims);
        short
    };
    json!({
        "type": discord_component_type::BUTTON,
        "style": style_code,
        "label": truncate_chars(&btn.label, 80),
        "custom_id": custom_id,
        "disabled": btn.disabled
    })
}

fn compile_select(
    card_id: &str,
    menu: &CardSelectMenu,
    registry: &mut BTreeMap<String, SignedCallbackClaims>,
) -> Value {
    let claims = SignedCallbackClaims {
        card_id: card_id.to_string(),
        action_id: menu.action_id.clone(),
        params: BTreeMap::new(),
        expires_at_ms: 0,
    };
    let candidate = format!("oc:{card_id}:{}", menu.action_id);
    let custom_id = if candidate.len() <= 100 { candidate } else { SignedActionCodec::derive_short_handle(&claims) };
    registry.insert(custom_id.clone(), claims);

    let options: Vec<Value> = menu
        .options
        .iter()
        .take(25)
        .map(|opt| {
            let mut o = serde_json::Map::new();
            o.insert("label".into(), json!(truncate_chars(&opt.label, 100)));
            o.insert("value".into(), json!(truncate_chars(&opt.value, 100)));
            o.insert("default".into(), json!(opt.is_default));
            if let Some(desc) = &opt.description {
                o.insert("description".into(), json!(truncate_chars(desc, 100)));
            }
            Value::Object(o)
        })
        .collect();
    let max_vals = menu.max_values.clamp(1, options.len().max(1));
    let min_vals = menu.min_values.min(max_vals);
    json!({
        "type": discord_component_type::STRING_SELECT,
        "custom_id": custom_id,
        "placeholder": truncate_chars(&menu.placeholder, 150),
        "min_values": min_vals,
        "max_values": max_vals,
        "disabled": menu.disabled,
        "options": options
    })
}
