use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::card_ast::{
    ButtonStyle, CardButton, CardNode, CardSelectMenu, CardWidget, SignedActionCodec,
    SignedCallbackClaims, UniversalCard, render_unicode_progress_bar,
};
use super::error::OmniResult;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelegramParseMode {
    Html,
    MarkdownV2,
}

impl TelegramParseMode {
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::Html => "HTML",
            Self::MarkdownV2 => "MarkdownV2",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledTelegramCard {
    pub parse_mode: String,
    pub text: String,
    pub reply_markup: Value,
    pub short_callback_registry: BTreeMap<String, SignedCallbackClaims>,
}

/// Compiles `UniversalCard` AST into Telegram `HTML` or `MarkdownV2` + `InlineKeyboardMarkup`.
pub struct TelegramCardCompiler {
    pub parse_mode: TelegramParseMode,
    pub max_buttons_per_row: usize,
}

impl Default for TelegramCardCompiler {
    fn default() -> Self {
        Self { parse_mode: TelegramParseMode::Html, max_buttons_per_row: 3 }
    }
}

impl TelegramCardCompiler {
    pub fn new(parse_mode: TelegramParseMode) -> Self {
        Self { parse_mode, max_buttons_per_row: 3 }
    }

    pub fn compile(&self, card: &UniversalCard) -> OmniResult<CompiledTelegramCard> {
        card.validate()?;
        let mut sections: Vec<String> = Vec::new();
        let mut keyboard_rows: Vec<Vec<Value>> = Vec::new();
        let mut short_registry: BTreeMap<String, SignedCallbackClaims> = BTreeMap::new();

        if let Some(header) = &card.header {
            let glyph = header.accent.indicator_glyph();
            let badge = header.badge.as_ref().map(|b| format!(" [{}]", b.text)).unwrap_or_default();
            let title_line = match self.parse_mode {
                TelegramParseMode::Html => format!(
                    "<b>{} {}{}</b>",
                    escape_tg_html(glyph),
                    escape_tg_html(&header.title),
                    escape_tg_html(&badge)
                ),
                TelegramParseMode::MarkdownV2 => format!(
                    "*{} {}{}*",
                    escape_tg_md_v2(glyph),
                    escape_tg_md_v2(&header.title),
                    escape_tg_md_v2(&badge)
                ),
            };
            if let Some(sub) = &header.subtitle {
                let sub_line = match self.parse_mode {
                    TelegramParseMode::Html => format!("<i>{}</i>", escape_tg_html(sub)),
                    TelegramParseMode::MarkdownV2 => format!("_{}_", escape_tg_md_v2(sub)),
                };
                sections.push(format!("{title_line}\n{sub_line}"));
            } else {
                sections.push(title_line);
            }
        }

        self.compile_nodes(&card.card_id, &card.nodes, &mut sections, &mut keyboard_rows, &mut short_registry);

        let mut text = sections.join("\n\n");
        if text.trim().is_empty() {
            let summary = card.notification_summary();
            text = match self.parse_mode {
                TelegramParseMode::Html => escape_tg_html(&summary),
                TelegramParseMode::MarkdownV2 => escape_tg_md_v2(&summary),
            };
        }

        let reply_markup = if keyboard_rows.is_empty() {
            Value::Null
        } else {
            json!({ "inline_keyboard": keyboard_rows })
        };

        Ok(CompiledTelegramCard {
            parse_mode: self.parse_mode.wire_name().to_string(),
            text,
            reply_markup,
            short_callback_registry: short_registry,
        })
    }

    fn compile_nodes(
        &self,
        card_id: &str,
        nodes: &[CardNode],
        sections: &mut Vec<String>,
        keyboard_rows: &mut Vec<Vec<Value>>,
        short_registry: &mut BTreeMap<String, SignedCallbackClaims>,
    ) {
        for node in nodes {
            match node {
                CardNode::MarkdownText { text, muted } => {
                    let formatted = match self.parse_mode {
                        TelegramParseMode::Html => {
                            let esc = escape_tg_html(text);
                            if *muted { format!("<i>{esc}</i>") } else { esc }
                        }
                        TelegramParseMode::MarkdownV2 => {
                            let esc = escape_tg_md_v2(text);
                            if *muted { format!("_{esc}_") } else { esc }
                        }
                    };
                    sections.push(formatted);
                }
                CardNode::KeyValueList { items, .. } => {
                    let lines: Vec<String> = items
                        .iter()
                        .map(|item| match self.parse_mode {
                            TelegramParseMode::Html => {
                                format!("• <b>{}</b>: {}", escape_tg_html(&item.key), escape_tg_html(&item.value))
                            }
                            TelegramParseMode::MarkdownV2 => {
                                format!("• *{}*: {}", escape_tg_md_v2(&item.key), escape_tg_md_v2(&item.value))
                            }
                        })
                        .collect();
                    if !lines.is_empty() {
                        sections.push(lines.join("\n"));
                    }
                }
                CardNode::Callout { tone, title, body } => {
                    let glyph = tone.indicator_glyph();
                    let head = title.as_deref().map(|t| format!("{glyph} {t}\n")).unwrap_or_else(|| format!("{glyph} "));
                    let rendered = match self.parse_mode {
                        TelegramParseMode::Html => {
                            format!("<blockquote><b>{}</b>{}</blockquote>", escape_tg_html(&head), escape_tg_html(body))
                        }
                        TelegramParseMode::MarkdownV2 => format!("{head}{body}")
                            .lines()
                            .map(|l| format!(">{}", escape_tg_md_v2(l)))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    };
                    sections.push(rendered);
                }
                CardNode::CodeBlock { language, code, caption } => {
                    let lang = language.as_deref().unwrap_or("");
                    let block = match self.parse_mode {
                        TelegramParseMode::Html => {
                            let tag = if lang.is_empty() {
                                format!("<pre>{}</pre>", escape_tg_html(code))
                            } else {
                                format!(
                                    "<pre><code class=\"language-{}\">{}</code></pre>",
                                    escape_tg_html(lang),
                                    escape_tg_html(code)
                                )
                            };
                            caption.as_ref().map_or(tag.clone(), |c| format!("<b>{}</b>\n{tag}", escape_tg_html(c)))
                        }
                        TelegramParseMode::MarkdownV2 => {
                            let escaped = code.replace('\\', "\\\\").replace('`', "\\`");
                            let fence = format!("```{lang}\n{escaped}\n```");
                            caption.as_ref().map_or(fence.clone(), |c| format!("*{}*\n{fence}", escape_tg_md_v2(c)))
                        }
                    };
                    sections.push(block);
                }
                CardNode::ProgressBar { label, current, total, status_note } => {
                    let (bar, pct) = render_unicode_progress_bar(*current, *total, 12);
                    let suffix = status_note.as_deref().map(|n| format!(" ({n})")).unwrap_or_default();
                    let raw = format!("{label}: [{bar}] {pct}%{suffix}");
                    sections.push(match self.parse_mode {
                        TelegramParseMode::Html => format!("<code>{}</code>", escape_tg_html(&raw)),
                        TelegramParseMode::MarkdownV2 => format!("`{}`", raw.replace('\\', "\\\\").replace('`', "\\`")),
                    });
                }
                CardNode::ImageBanner { url, alt_text, title } => {
                    let label = title.as_deref().unwrap_or(alt_text.as_str());
                    sections.push(match self.parse_mode {
                        TelegramParseMode::Html => {
                            format!("<a href=\"{}\">🖼 {}</a>", escape_tg_html(url), escape_tg_html(label))
                        }
                        TelegramParseMode::MarkdownV2 => {
                            format!("[🖼 {}]({})", escape_tg_md_v2(label), url.replace(')', "\\)"))
                        }
                    });
                }
                CardNode::Divider => sections.push("────────────────".into()),
                CardNode::CollapsibleSection { title, children, .. } => {
                    sections.push(match self.parse_mode {
                        TelegramParseMode::Html => format!("<b>▾ {}</b>", escape_tg_html(title)),
                        TelegramParseMode::MarkdownV2 => format!("*▾ {}*", escape_tg_md_v2(title)),
                    });
                    self.compile_nodes(card_id, children, sections, keyboard_rows, short_registry);
                }
                CardNode::ActionGroup { widgets, .. } => {
                    let mut row: Vec<Value> = Vec::new();
                    let mut row_chars = 0usize;
                    for widget in widgets {
                        match widget {
                            CardWidget::Button(btn) if !btn.disabled => {
                                let tg_btn = self.compile_button(card_id, btn, short_registry);
                                let chars = btn.label.chars().count();
                                if !row.is_empty() && (row.len() >= self.max_buttons_per_row || row_chars + chars > 32) {
                                    keyboard_rows.push(std::mem::take(&mut row));
                                    row_chars = 0;
                                }
                                row_chars += chars;
                                row.push(tg_btn);
                            }
                            CardWidget::SelectMenu(menu) if !menu.disabled => {
                                if !row.is_empty() {
                                    keyboard_rows.push(std::mem::take(&mut row));
                                    row_chars = 0;
                                }
                                self.compile_select_buttons(card_id, menu, keyboard_rows, short_registry);
                            }
                            _ => {}
                        }
                    }
                    if !row.is_empty() {
                        keyboard_rows.push(row);
                    }
                }
                CardNode::ContextFooter { items } if !items.is_empty() => {
                    let joined = items.join(" • ");
                    sections.push(match self.parse_mode {
                        TelegramParseMode::Html => format!("<i>{}</i>", escape_tg_html(&joined)),
                        TelegramParseMode::MarkdownV2 => format!("_{}_", escape_tg_md_v2(&joined)),
                    });
                }
                _ => {}
            }
        }
    }

    fn compile_button(
        &self,
        card_id: &str,
        btn: &CardButton,
        short_registry: &mut BTreeMap<String, SignedCallbackClaims>,
    ) -> Value {
        let label = match &btn.style {
            ButtonStyle::Success => format!("✓ {}", btn.label),
            ButtonStyle::Danger => format!("✖ {}", btn.label),
            _ => btn.label.clone(),
        };
        if let ButtonStyle::Link { url } = &btn.style {
            return json!({ "text": label, "url": url });
        }
        let claims = SignedCallbackClaims {
            card_id: card_id.to_string(),
            action_id: btn.action_id.clone(),
            params: btn.payload.clone(),
            expires_at_ms: 0,
        };
        let inline_compact = if btn.payload.is_empty() {
            format!("cb:{card_id}:{}", btn.action_id)
        } else {
            String::new()
        };
        let callback_data = if !inline_compact.is_empty() && inline_compact.len() <= 64 {
            inline_compact
        } else {
            let short = SignedActionCodec::derive_short_handle(&claims);
            short_registry.insert(short.clone(), claims);
            short
        };
        json!({ "text": label, "callback_data": callback_data })
    }

    fn compile_select_buttons(
        &self,
        card_id: &str,
        menu: &CardSelectMenu,
        keyboard_rows: &mut Vec<Vec<Value>>,
        short_registry: &mut BTreeMap<String, SignedCallbackClaims>,
    ) {
        let mut row = Vec::new();
        for opt in menu.options.iter().take(8) {
            let mut params = BTreeMap::new();
            params.insert("selected".into(), opt.value.clone());
            let claims = SignedCallbackClaims {
                card_id: card_id.to_string(),
                action_id: menu.action_id.clone(),
                params,
                expires_at_ms: 0,
            };
            let short = SignedActionCodec::derive_short_handle(&claims);
            short_registry.insert(short.clone(), claims);
            let label = if opt.is_default { format!("● {}", opt.label) } else { opt.label.clone() };
            row.push(json!({ "text": label, "callback_data": short }));
            if row.len() >= 2 {
                keyboard_rows.push(std::mem::take(&mut row));
            }
        }
        if !row.is_empty() {
            keyboard_rows.push(row);
        }
    }
}

pub fn escape_tg_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn escape_tg_md_v2(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    for ch in raw.chars() {
        if matches!(
            ch,
            '_' | '*' | '[' | ']' | '(' | ')' | '~' | '`' | '>' | '#' | '+' | '-' | '=' | '|' | '{' | '}' | '.' | '!' | '\\'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}
