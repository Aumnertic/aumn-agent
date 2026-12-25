use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::card_ast::{
    ButtonStyle, CardButton, CardNode, CardSelectMenu, CardWidget, UniversalCard,
    render_unicode_progress_bar, truncate_chars,
};
use super::error::OmniResult;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledSlackCard {
    pub text: String,
    pub blocks: Vec<Value>,
}

/// Compiles `UniversalCard` AST into Slack Block Kit JSON (`blocks` + top-level notification `text`).
#[derive(Default)]
pub struct SlackBlockKitCompiler;

impl SlackBlockKitCompiler {
    pub const MAX_BLOCKS: usize = 50;

    pub fn compile(card: &UniversalCard) -> OmniResult<CompiledSlackCard> {
        card.validate()?;
        let mut blocks: Vec<Value> = Vec::new();

        if let Some(header) = &card.header {
            let badge = header.badge.as_ref().map(|b| format!(" [{}]", b.text)).unwrap_or_default();
            let header_text = truncate_chars(
                &format!("{} {}{}", header.accent.indicator_glyph(), header.title, badge),
                150,
            );
            blocks.push(json!({
                "type": "header",
                "text": { "type": "plain_text", "text": header_text, "emoji": true }
            }));
            if let Some(subtitle) = &header.subtitle {
                blocks.push(json!({
                    "type": "context",
                    "elements": [{ "type": "mrkdwn", "text": truncate_chars(&commonmark_to_slack_mrkdwn(subtitle), 2000) }]
                }));
            }
        }

        Self::compile_nodes(&card.card_id, &card.nodes, &mut blocks);

        if blocks.len() > Self::MAX_BLOCKS {
            blocks.truncate(Self::MAX_BLOCKS - 1);
            blocks.push(json!({
                "type": "context",
                "elements": [{ "type": "mrkdwn", "text": "_Additional card sections truncated to fit Slack 50-block limit._" }]
            }));
        }

        Ok(CompiledSlackCard { text: card.notification_summary(), blocks })
    }

    fn compile_nodes(card_id: &str, nodes: &[CardNode], blocks: &mut Vec<Value>) {
        for node in nodes {
            match node {
                CardNode::MarkdownText { text, muted } => {
                    let mrkdwn = commonmark_to_slack_mrkdwn(text);
                    if *muted {
                        blocks.push(json!({
                            "type": "context",
                            "elements": [{ "type": "mrkdwn", "text": truncate_chars(&mrkdwn, 2000) }]
                        }));
                    } else {
                        blocks.push(json!({
                            "type": "section",
                            "text": { "type": "mrkdwn", "text": truncate_chars(&mrkdwn, 3000) }
                        }));
                    }
                }
                CardNode::KeyValueList { items, two_column } => {
                    if *two_column {
                        for slice in items.chunks(10) {
                            let fields: Vec<Value> = slice
                                .iter()
                                .map(|kv| {
                                    let cell = format!("*{}*\n{}", kv.key, commonmark_to_slack_mrkdwn(&kv.value));
                                    json!({ "type": "mrkdwn", "text": truncate_chars(&cell, 2000) })
                                })
                                .collect();
                            blocks.push(json!({ "type": "section", "fields": fields }));
                        }
                    } else {
                        let joined = items
                            .iter()
                            .map(|kv| format!("• *{}*: {}", kv.key, commonmark_to_slack_mrkdwn(&kv.value)))
                            .collect::<Vec<_>>()
                            .join("\n");
                        blocks.push(json!({
                            "type": "section",
                            "text": { "type": "mrkdwn", "text": truncate_chars(&joined, 3000) }
                        }));
                    }
                }
                CardNode::Callout { tone, title, body } => {
                    let glyph = tone.indicator_glyph();
                    let head = title.as_deref().map(|t| format!("*{glyph} {t}*\n")).unwrap_or_else(|| format!("*{glyph}* "));
                    let quoted = format!("{head}{}", commonmark_to_slack_mrkdwn(body))
                        .lines()
                        .map(|l| format!("> {l}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    blocks.push(json!({
                        "type": "section",
                        "text": { "type": "mrkdwn", "text": truncate_chars(&quoted, 3000) }
                    }));
                }
                CardNode::CodeBlock { code, caption, .. } => {
                    let prefix = caption.as_deref().map(|c| format!("*{c}*\n")).unwrap_or_default();
                    let body = format!("{prefix}```\n{}\n```", truncate_chars(code, 2850));
                    blocks.push(json!({
                        "type": "section",
                        "text": { "type": "mrkdwn", "text": truncate_chars(&body, 3000) }
                    }));
                }
                CardNode::ProgressBar { label, current, total, status_note } => {
                    let (bar, pct) = render_unicode_progress_bar(*current, *total, 16);
                    let note = status_note.as_deref().map(|s| format!(" — _{s}_")).unwrap_or_default();
                    blocks.push(json!({
                        "type": "section",
                        "text": { "type": "mrkdwn", "text": format!("*{label}*\n`{bar}` *{pct}%*{note}") }
                    }));
                }
                CardNode::ImageBanner { url, alt_text, title } => {
                    let mut img = json!({
                        "type": "image",
                        "image_url": url,
                        "alt_text": truncate_chars(alt_text, 2000),
                    });
                    if let Some(t) = title
                        && let Some(obj) = img.as_object_mut()
                    {
                        obj.insert("title".into(), json!({ "type": "plain_text", "text": truncate_chars(t, 2000), "emoji": true }));
                    }
                    blocks.push(img);
                }
                CardNode::Divider => blocks.push(json!({ "type": "divider" })),
                CardNode::CollapsibleSection { title, children, .. } => {
                    blocks.push(json!({
                        "type": "section",
                        "text": { "type": "mrkdwn", "text": format!("*▾ {}*", commonmark_to_slack_mrkdwn(title)) }
                    }));
                    Self::compile_nodes(card_id, children, blocks);
                }
                CardNode::ActionGroup { group_id, widgets } => {
                    let mut elements: Vec<Value> = Vec::new();
                    for widget in widgets {
                        match widget {
                            CardWidget::Button(btn) if !btn.disabled => elements.push(Self::compile_button(card_id, btn)),
                            CardWidget::SelectMenu(menu) if !menu.disabled => elements.push(Self::compile_select(menu)),
                            _ => {}
                        }
                    }
                    for (idx, slice) in elements.chunks(25).enumerate() {
                        let mut action_block = json!({ "type": "actions", "elements": slice });
                        if let Some(gid) = group_id
                            && let Some(obj) = action_block.as_object_mut()
                        {
                            let bid = if idx == 0 { gid.clone() } else { format!("{gid}_{idx}") };
                            obj.insert("block_id".into(), json!(bid));
                        }
                        blocks.push(action_block);
                    }
                }
                CardNode::ContextFooter { items } if !items.is_empty() => {
                    let elements: Vec<Value> = items
                        .iter()
                        .take(10)
                        .map(|i| json!({ "type": "mrkdwn", "text": truncate_chars(&commonmark_to_slack_mrkdwn(i), 2000) }))
                        .collect();
                    blocks.push(json!({ "type": "context", "elements": elements }));
                }
                _ => {}
            }
        }
    }

    fn compile_button(card_id: &str, btn: &CardButton) -> Value {
        let value_json = serde_json::to_string(&json!({
            "card_id": card_id,
            "action_id": btn.action_id,
            "params": btn.payload,
        }))
        .unwrap_or_else(|_| btn.action_id.clone());

        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("button"));
        obj.insert("action_id".into(), json!(truncate_chars(&btn.action_id, 255)));
        obj.insert("text".into(), json!({ "type": "plain_text", "text": truncate_chars(&btn.label, 75), "emoji": true }));

        match &btn.style {
            ButtonStyle::Primary | ButtonStyle::Success => {
                obj.insert("style".into(), json!("primary"));
                obj.insert("value".into(), json!(truncate_chars(&value_json, 2000)));
            }
            ButtonStyle::Danger => {
                obj.insert("style".into(), json!("danger"));
                obj.insert("value".into(), json!(truncate_chars(&value_json, 2000)));
            }
            ButtonStyle::Secondary => {
                obj.insert("value".into(), json!(truncate_chars(&value_json, 2000)));
            }
            ButtonStyle::Link { url } => {
                obj.insert("url".into(), json!(url));
            }
        }

        if let Some(confirm) = &btn.confirm {
            obj.insert(
                "confirm".into(),
                json!({
                    "title": { "type": "plain_text", "text": truncate_chars(&confirm.title, 100) },
                    "text": { "type": "mrkdwn", "text": truncate_chars(&confirm.body, 300) },
                    "confirm": { "type": "plain_text", "text": truncate_chars(&confirm.confirm_label, 30) },
                    "deny": { "type": "plain_text", "text": truncate_chars(&confirm.cancel_label, 30) },
                    "style": if confirm.danger { "danger" } else { "primary" }
                }),
            );
        }
        Value::Object(obj)
    }

    fn compile_select(menu: &CardSelectMenu) -> Value {
        let is_multi = menu.max_values > 1;
        let options: Vec<Value> = menu
            .options
            .iter()
            .take(100)
            .map(|opt| {
                let mut o = serde_json::Map::new();
                o.insert("text".into(), json!({ "type": "plain_text", "text": truncate_chars(&opt.label, 75), "emoji": true }));
                o.insert("value".into(), json!(truncate_chars(&opt.value, 75)));
                if let Some(desc) = &opt.description {
                    o.insert("description".into(), json!({ "type": "plain_text", "text": truncate_chars(desc, 75) }));
                }
                Value::Object(o)
            })
            .collect();

        let mut select = serde_json::Map::new();
        select.insert("type".into(), json!(if is_multi { "multi_static_select" } else { "static_select" }));
        select.insert("action_id".into(), json!(truncate_chars(&menu.action_id, 255)));
        select.insert(
            "placeholder".into(),
            json!({ "type": "plain_text", "text": truncate_chars(&menu.placeholder, 150), "emoji": true }),
        );
        select.insert("options".into(), Value::Array(options));
        if is_multi {
            select.insert("max_selected_items".into(), json!(menu.max_values));
        }
        Value::Object(select)
    }
}

pub fn commonmark_to_slack_mrkdwn(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_fence = false;
    for (idx, line) in input.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }
        if in_fence {
            out.push_str(line);
            continue;
        }
        out.push_str(&convert_prose_line(line));
    }
    out
}

fn convert_prose_line(line: &str) -> String {
    let stripped = line.trim_start();
    let hashes = stripped.bytes().take_while(|&b| b == b'#').count();
    let working = if (1..=6).contains(&hashes) && stripped.as_bytes().get(hashes) == Some(&b' ') {
        format!("*{}*", stripped[hashes + 1..].trim())
    } else {
        line.replace("**", "*")
    };

    let mut result = String::with_capacity(working.len());
    let mut rest = working.as_str();
    while let Some(open_b) = rest.find('[') {
        result.push_str(&rest[..open_b]);
        let after_open = &rest[open_b + 1..];
        if let Some(mid) = after_open.find("](") {
            let label = &after_open[..mid];
            let after_mid = &after_open[mid + 2..];
            if let Some(close_p) = after_mid.find(')') {
                let url = &after_mid[..close_p];
                if url.starts_with("http://") || url.starts_with("https://") {
                    result.push('<');
                    result.push_str(url);
                    result.push('|');
                    result.push_str(label);
                    result.push('>');
                    rest = &after_mid[close_p + 1..];
                    continue;
                }
            }
        }
        result.push('[');
        rest = after_open;
    }
    result.push_str(rest);
    result
}
