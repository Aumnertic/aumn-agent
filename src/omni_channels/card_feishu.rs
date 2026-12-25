use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::card_ast::{
    ButtonStyle, CardButton, CardNode, CardSelectMenu, CardWidget, UniversalCard,
    render_unicode_progress_bar,
};
use super::error::OmniResult;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledFeishuCard {
    pub msg_type: String,
    pub card_json: Value,
}

/// Compiles `UniversalCard` AST into Feishu / Lark Interactive Card JSON Schema 2.0.
#[derive(Default)]
pub struct FeishuCardCompiler;

impl FeishuCardCompiler {
    pub fn compile(card: &UniversalCard) -> OmniResult<CompiledFeishuCard> {
        card.validate()?;
        let mut elements: Vec<Value> = Vec::new();
        Self::compile_nodes(&card.card_id, &card.nodes, &mut elements);

        let mut root = serde_json::Map::new();
        root.insert("schema".into(), json!("2.0"));
        root.insert("config".into(), json!({ "wide_screen_mode": true, "update_multi": true }));

        if let Some(header) = &card.header {
            let mut hdr = serde_json::Map::new();
            hdr.insert("template".into(), json!(header.accent.feishu_template()));
            hdr.insert("title".into(), json!({ "tag": "plain_text", "content": header.title }));
            if let Some(sub) = &header.subtitle {
                hdr.insert("subtitle".into(), json!({ "tag": "plain_text", "content": sub }));
            }
            if let Some(badge) = &header.badge {
                hdr.insert(
                    "text_tag_list".into(),
                    json!([{
                        "tag": "text_tag",
                        "text": { "tag": "plain_text", "content": badge.text },
                        "color": badge.color.feishu_template()
                    }]),
                );
            }
            root.insert("header".into(), Value::Object(hdr));
        }

        root.insert("body".into(), json!({ "elements": elements }));
        Ok(CompiledFeishuCard { msg_type: "interactive".into(), card_json: Value::Object(root) })
    }

    fn compile_nodes(card_id: &str, nodes: &[CardNode], elements: &mut Vec<Value>) {
        for node in nodes {
            match node {
                CardNode::MarkdownText { text, muted } => {
                    let content = if *muted { format!("<font color='grey'>{text}</font>") } else { text.clone() };
                    elements.push(json!({ "tag": "markdown", "content": content }));
                }
                CardNode::KeyValueList { items, two_column } => {
                    if *two_column {
                        for pair in items.chunks(2) {
                            let cols: Vec<Value> = pair
                                .iter()
                                .map(|kv| {
                                    json!({
                                        "tag": "column",
                                        "width": "weighted",
                                        "weight": 1,
                                        "elements": [{ "tag": "markdown", "content": format!("**{}**\n{}", kv.key, kv.value) }]
                                    })
                                })
                                .collect();
                            elements.push(json!({
                                "tag": "column_set",
                                "flex_mode": "bisect",
                                "background_style": "default",
                                "columns": cols
                            }));
                        }
                    } else {
                        let content = items.iter().map(|kv| format!("• **{}**: {}", kv.key, kv.value)).collect::<Vec<_>>().join("\n");
                        elements.push(json!({ "tag": "markdown", "content": content }));
                    }
                }
                CardNode::Callout { tone, title, body } => {
                    let head = title
                        .as_deref()
                        .map(|t| format!("**{} {}**\n", tone.indicator_glyph(), t))
                        .unwrap_or_else(|| format!("**{}** ", tone.indicator_glyph()));
                    elements.push(json!({
                        "tag": "column_set",
                        "background_style": "grey",
                        "columns": [{
                            "tag": "column",
                            "width": "weighted",
                            "weight": 1,
                            "elements": [{ "tag": "markdown", "content": format!("{head}{body}") }]
                        }]
                    }));
                }
                CardNode::CodeBlock { language, code, caption } => {
                    let lang = language.as_deref().unwrap_or("");
                    let cap = caption.as_deref().map(|c| format!("**{c}**\n")).unwrap_or_default();
                    elements.push(json!({ "tag": "markdown", "content": format!("{cap}```{lang}\n{code}\n```") }));
                }
                CardNode::ProgressBar { label, current, total, status_note } => {
                    let (bar, pct) = render_unicode_progress_bar(*current, *total, 16);
                    let suffix = status_note.as_deref().map(|n| format!(" ({n})")).unwrap_or_default();
                    elements.push(json!({
                        "tag": "markdown",
                        "content": format!("**{label}**\n`{bar}` **{pct}%**{suffix}")
                    }));
                }
                CardNode::ImageBanner { url, alt_text, title } => {
                    if url.starts_with("img_v") {
                        elements.push(json!({
                            "tag": "img",
                            "img_key": url,
                            "alt": { "tag": "plain_text", "content": alt_text }
                        }));
                    } else {
                        let label = title.as_deref().unwrap_or(alt_text.as_str());
                        elements.push(json!({ "tag": "markdown", "content": format!("🖼 [{label}]({url})") }));
                    }
                }
                CardNode::Divider => elements.push(json!({ "tag": "hr" })),
                CardNode::CollapsibleSection { title, expanded, children } => {
                    let mut inner = Vec::new();
                    Self::compile_nodes(card_id, children, &mut inner);
                    elements.push(json!({
                        "tag": "collapsible_panel",
                        "expanded": expanded,
                        "header": { "title": { "tag": "plain_text", "content": title } },
                        "elements": inner
                    }));
                }
                CardNode::ActionGroup { widgets, .. } => {
                    for widget in widgets {
                        match widget {
                            CardWidget::Button(btn) => elements.push(Self::compile_button(card_id, btn)),
                            CardWidget::SelectMenu(menu) => elements.push(Self::compile_select(card_id, menu)),
                        }
                    }
                }
                CardNode::ContextFooter { items } if !items.is_empty() => {
                    elements.push(json!({
                        "tag": "markdown",
                        "content": format!("<font color='grey'>{}</font>", items.join(" • "))
                    }));
                }
                _ => {}
            }
        }
    }

    fn compile_button(card_id: &str, btn: &CardButton) -> Value {
        let btn_type = match &btn.style {
            ButtonStyle::Primary | ButtonStyle::Success => "primary",
            ButtonStyle::Danger => "danger",
            ButtonStyle::Secondary | ButtonStyle::Link { .. } => "default",
        };
        let behaviors = match &btn.style {
            ButtonStyle::Link { url } => json!([{ "type": "open_url", "default_url": url }]),
            _ => json!([{
                "type": "callback",
                "value": { "card_id": card_id, "action_id": btn.action_id, "params": btn.payload }
            }]),
        };
        let mut obj = serde_json::Map::new();
        obj.insert("tag".into(), json!("button"));
        obj.insert("type".into(), json!(btn_type));
        obj.insert("disabled".into(), json!(btn.disabled));
        obj.insert("text".into(), json!({ "tag": "plain_text", "content": btn.label }));
        obj.insert("behaviors".into(), behaviors);
        if let Some(confirm) = &btn.confirm {
            obj.insert(
                "confirm".into(),
                json!({
                    "title": { "tag": "plain_text", "content": confirm.title },
                    "text": { "tag": "plain_text", "content": confirm.body }
                }),
            );
        }
        Value::Object(obj)
    }

    fn compile_select(card_id: &str, menu: &CardSelectMenu) -> Value {
        let options: Vec<Value> = menu
            .options
            .iter()
            .map(|opt| json!({ "text": { "tag": "plain_text", "content": opt.label }, "value": opt.value }))
            .collect();
        json!({
            "tag": "select_static",
            "placeholder": { "tag": "plain_text", "content": menu.placeholder },
            "disabled": menu.disabled,
            "options": options,
            "value": { "card_id": card_id, "action_id": menu.action_id }
        })
    }
}
