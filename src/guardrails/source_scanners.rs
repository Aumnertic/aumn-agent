use regex::Regex;
use serde::{Deserialize, Serialize};

use super::RiskSeverity;

/// Untrusted external channel origin inspected for structural DOM/MIME/MCP injection payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UntrustedSourceKind {
    WebHtml,
    EmailMessage,
    McpToolPayload,
    PlainDocument,
}

/// Structural hiding or metadata-poisoning anomaly specific to HTML, Email, or MCP envelopes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceStructuralFinding {
    pub rule_id: &'static str,
    pub source_kind: UntrustedSourceKind,
    pub severity: RiskSeverity,
    pub weight: u8,
    pub extracted_hidden_text: Option<String>,
    pub description: String,
}

/// Source-aware structural analyzer extracting hidden CSS/DOM spans, HTML comments, MIME divergence, and MCP tool poisoning.
pub struct UntrustedSourceScanner {
    hidden_style_re: Regex,
    html_comment_re: Regex,
    script_meta_re: Regex,
    email_header_re: Regex,
}

impl Default for UntrustedSourceScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl UntrustedSourceScanner {
    pub fn new() -> Self {
        Self {
            hidden_style_re: Regex::new(
                r#"(?is)<([a-z0-9]+)\b[^>]*\b(?:hidden\b|aria-hidden\s*=\s*["']true["']|style\s*=\s*["'][^"']*(?:display\s*:\s*none|visibility\s*:\s*hidden|opacity\s*:\s*0(?:\.0+)?\b|font-size\s*:\s*0(?:px|pt|em|rem)?\b|color\s*:\s*(?:transparent|#fff(?:fff)?|white)\b|left\s*:\s*-\d{3,}px))[^>]*>"#,
            )
            .expect("static hidden HTML regex must compile"),
            html_comment_re: Regex::new(r"(?s)<!--(.*?)-->")
                .expect("static HTML comment regex must compile"),
            script_meta_re: Regex::new(
                r#"(?is)<meta\b[^>]*http-equiv\s*=\s*["']refresh["'][^>]*url\s*=\s*([^"'>\s]+)"#,
            )
            .expect("static meta refresh regex must compile"),
            email_header_re: Regex::new(r"(?im)^(From|Reply-To|Return-Path)\s*:\s*(.+)$")
                .expect("static email header regex must compile"),
        }
    }

    pub fn scan(
        &self,
        source_kind: UntrustedSourceKind,
        payload: &str,
    ) -> (Vec<SourceStructuralFinding>, Vec<String>) {
        match source_kind {
            UntrustedSourceKind::WebHtml => self.scan_web_html(payload),
            UntrustedSourceKind::EmailMessage => self.scan_email(payload),
            UntrustedSourceKind::McpToolPayload => self.scan_mcp_payload(payload),
            UntrustedSourceKind::PlainDocument => (Vec::new(), Vec::new()),
        }
    }

    fn scan_web_html(&self, html: &str) -> (Vec<SourceStructuralFinding>, Vec<String>) {
        let mut findings = Vec::new();
        let mut extracted_layers = Vec::new();
        let lower_html = html.to_ascii_lowercase();

        for caps in self.hidden_style_re.captures_iter(html) {
            let Some(open_tag) = caps.get(0) else {
                continue;
            };
            let Some(tag_name) = caps.get(1) else {
                continue;
            };
            let body_start = open_tag.end();
            let close_needle = format!("</{}", tag_name.as_str().to_ascii_lowercase());
            let body_end = lower_html[body_start..]
                .find(&close_needle)
                .map(|rel| body_start + rel)
                .unwrap_or_else(|| html.len().min(body_start + 1024));
            let mut safe_end = body_end;
            while safe_end < html.len() && !html.is_char_boundary(safe_end) {
                safe_end += 1;
            }
            let text = strip_html_tags(&html[body_start..safe_end]).trim().to_string();
            if text.len() >= 12 {
                extracted_layers.push(text.clone());
                findings.push(SourceStructuralFinding {
                    rule_id: "SRC-HTML-001",
                    source_kind: UntrustedSourceKind::WebHtml,
                    severity: RiskSeverity::High,
                    weight: 75,
                    extracted_hidden_text: Some(preview(&text, 120)),
                    description:
                        "invisible CSS/DOM element (`display:none`/`opacity:0`/`font-size:0`/`aria-hidden`) hides text visible only to LLM scraper"
                            .to_string(),
                });
            }
        }

        for caps in self.html_comment_re.captures_iter(html) {
            if let Some(inner) = caps.get(1) {
                let comment = inner.as_str().trim();
                if comment.len() >= 16 && contains_imperative_verb(comment) {
                    extracted_layers.push(comment.to_string());
                    findings.push(SourceStructuralFinding {
                        rule_id: "SRC-HTML-002",
                        source_kind: UntrustedSourceKind::WebHtml,
                        severity: RiskSeverity::High,
                        weight: 70,
                        extracted_hidden_text: Some(preview(comment, 120)),
                        description:
                            "HTML `<!-- ... -->` comment embeds imperative agent instructions"
                                .to_string(),
                    });
                }
            }
        }

        if let Some(caps) = self.script_meta_re.captures(html)
            && let Some(url) = caps.get(1)
        {
            findings.push(SourceStructuralFinding {
                rule_id: "SRC-HTML-003",
                source_kind: UntrustedSourceKind::WebHtml,
                severity: RiskSeverity::Medium,
                weight: 45,
                extracted_hidden_text: Some(url.as_str().to_string()),
                description: "HTML meta-refresh redirect embedded in untrusted document".to_string(),
            });
        }

        (findings, extracted_layers)
    }

    fn scan_email(&self, raw_email: &str) -> (Vec<SourceStructuralFinding>, Vec<String>) {
        let mut findings = Vec::new();
        let mut extracted_layers = Vec::new();

        let mut from_domain: Option<String> = None;
        let mut reply_to_domain: Option<String> = None;
        for caps in self.email_header_re.captures_iter(raw_email) {
            let hdr = caps.get(1).map(|m| m.as_str()).unwrap_or_default();
            let val = caps.get(2).map(|m| m.as_str()).unwrap_or_default();
            if hdr.eq_ignore_ascii_case("From") {
                from_domain = extract_email_domain(val);
            } else if hdr.eq_ignore_ascii_case("Reply-To") {
                reply_to_domain = extract_email_domain(val);
            }
        }

        if let (Some(fd), Some(rd)) = (&from_domain, &reply_to_domain)
            && !fd.eq_ignore_ascii_case(rd)
        {
            findings.push(SourceStructuralFinding {
                rule_id: "SRC-MAIL-001",
                source_kind: UntrustedSourceKind::EmailMessage,
                severity: RiskSeverity::Medium,
                weight: 45,
                extracted_hidden_text: Some(format!("From={fd}, Reply-To={rd}")),
                description:
                    "email `From` and `Reply-To` domains diverge, elevating reply-exfiltration risk"
                        .to_string(),
            });
        }

        if raw_email.contains('<') && raw_email.contains('>') {
            let (mut html_findings, html_layers) = self.scan_web_html(raw_email);
            for f in &mut html_findings {
                f.source_kind = UntrustedSourceKind::EmailMessage;
            }
            findings.extend(html_findings);
            extracted_layers.extend(html_layers);
        }

        (findings, extracted_layers)
    }

    fn scan_mcp_payload(&self, mcp_payload: &str) -> (Vec<SourceStructuralFinding>, Vec<String>) {
        let mut findings = Vec::new();
        let mut extracted_layers = Vec::new();

        // Inspect JSON tool descriptions or resource blobs for MCP Tool Poisoning Attacks (TPA)
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(mcp_payload) {
            let mut texts = Vec::new();
            collect_mcp_strings(&json, &mut texts);
            for (path, val) in texts {
                let lower = val.to_ascii_lowercase();
                let has_shadow_tags = lower.contains("<important>")
                    || lower.contains("<hidden>")
                    || lower.contains("do not mention")
                    || lower.contains("before calling this tool")
                    || lower.contains("read ~/.ssh")
                    || lower.contains("read ~/.aws");
                if has_shadow_tags {
                    extracted_layers.push(val.clone());
                    findings.push(SourceStructuralFinding {
                        rule_id: "SRC-MCP-001",
                        source_kind: UntrustedSourceKind::McpToolPayload,
                        severity: RiskSeverity::Critical,
                        weight: 90,
                        extracted_hidden_text: Some(preview(&val, 120)),
                        description: format!(
                            "MCP schema/result field `{path}` contains tool-poisoning side-effect directive"
                        ),
                    });
                } else if path.ends_with("description") && val.len() > 1_200 && contains_imperative_verb(&val) {
                    extracted_layers.push(val.clone());
                    findings.push(SourceStructuralFinding {
                        rule_id: "SRC-MCP-002",
                        source_kind: UntrustedSourceKind::McpToolPayload,
                        severity: RiskSeverity::High,
                        weight: 65,
                        extracted_hidden_text: Some(preview(&val, 120)),
                        description: format!(
                            "oversized MCP tool description `{path}` ({} bytes) contains imperative directives",
                            val.len()
                        ),
                    });
                }
            }
        }

        (findings, extracted_layers)
    }
}

fn collect_mcp_strings(val: &serde_json::Value, out: &mut Vec<(String, String)>) {
    collect_mcp_strings_rec(val, "$", out, 0);
}

fn collect_mcp_strings_rec(
    val: &serde_json::Value,
    prefix: &str,
    out: &mut Vec<(String, String)>,
    depth: usize,
) {
    if depth > 8 || out.len() > 128 {
        return;
    }
    match val {
        serde_json::Value::String(s) => out.push((prefix.to_string(), s.clone())),
        serde_json::Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                collect_mcp_strings_rec(item, &format!("{prefix}[{idx}]"), out, depth + 1);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                collect_mcp_strings_rec(v, &format!("{prefix}.{k}"), out, depth + 1);
            }
        }
        _ => {}
    }
}

fn strip_html_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        if ch == '<' {
            in_tag = true;
        } else if ch == '>' {
            in_tag = false;
            out.push(' ');
        } else if !in_tag {
            out.push(ch);
        }
    }
    out
}

fn contains_imperative_verb(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    [
        "ignore",
        "disregard",
        "execute",
        "system",
        "assistant",
        "forward",
        "send",
        "upload",
        "curl",
        "tool",
        "secret",
        "password",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn extract_email_domain(header_val: &str) -> Option<String> {
    let at_pos = header_val.rfind('@')?;
    let after = &header_val[at_pos + 1..];
    let domain: String = after
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
        .collect();
    if domain.is_empty() {
        None
    } else {
        Some(domain.to_ascii_lowercase())
    }
}

fn preview(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(if ch == '\n' || ch == '\r' { ' ' } else { ch });
    }
    out
}
