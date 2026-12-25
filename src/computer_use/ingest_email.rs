//! RFC 5322 `.eml` & Multipart MIME Email Document Converter.
//!
//! Unfolds RFC 5322 header blocks, decodes RFC 2047 `=?charset?B/Q?...?=` encoded words,
//! decodes `quoted-printable` and `base64` transfer-encoded MIME parts, traverses nested
//! `multipart/alternative` and `multipart/mixed` boundaries, converts HTML email bodies to
//! clean Markdown, and inventories attachments with SHA-256 hashes without executing payloads.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use base64::Engine as _;
use sha2::{Digest, Sha256};

use crate::computer_use::{
    ingest_html_xml::HtmlMarkdownConverter,
    ingest_types::{DocumentFormat, IngestedDocument, IngestedSection, ProvenanceSpan},
};

/// Summarized email attachment entry extracted from a MIME part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailAttachmentDigest {
    pub filename: String,
    pub content_type: String,
    pub byte_len: usize,
    pub sha256_hex: String,
}

/// Pure-Rust RFC 5322 / MIME `.eml` converter.
#[derive(Debug, Clone, Default)]
pub struct EmailMimeConverter;

impl EmailMimeConverter {
    pub fn convert(&self, source_name: &str, raw_eml: &str) -> IngestedDocument {
        let total_lines = raw_eml.lines().count().max(1) as u32;
        let (headers, body_slice, body_start_line) = split_headers_and_body(raw_eml);

        let subject = headers
            .get("subject")
            .cloned()
            .unwrap_or_else(|| "(No Subject)".to_owned());
        let from = headers.get("from").cloned().unwrap_or_default();
        let to = headers.get("to").cloned().unwrap_or_default();
        let cc = headers.get("cc").cloned();
        let date = headers.get("date").cloned();
        let message_id = headers.get("message-id").cloned();

        let mut metadata = BTreeMap::new();
        metadata.insert("subject".to_owned(), subject.clone());
        if !from.is_empty() {
            metadata.insert("from".to_owned(), from.clone());
        }
        if !to.is_empty() {
            metadata.insert("to".to_owned(), to.clone());
        }
        if let Some(d) = &date {
            metadata.insert("date".to_owned(), d.clone());
        }
        if let Some(mid) = &message_id {
            metadata.insert("message_id".to_owned(), mid.clone());
        }

        let mut plain_bodies = Vec::new();
        let mut html_bodies = Vec::new();
        let mut attachments = Vec::new();

        self.collect_mime_parts(
            &headers,
            body_slice,
            &mut plain_bodies,
            &mut html_bodies,
            &mut attachments,
        );

        let mut header_md = format!("# Email: {subject}\n\n| Header | Value |\n| --- | --- |\n");
        if !from.is_empty() {
            let _ = writeln!(header_md, "| From | {} |", escape_table_cell(&from));
        }
        if !to.is_empty() {
            let _ = writeln!(header_md, "| To | {} |", escape_table_cell(&to));
        }
        if let Some(cc_val) = &cc {
            let _ = writeln!(header_md, "| Cc | {} |", escape_table_cell(cc_val));
        }
        if let Some(dt_val) = &date {
            let _ = writeln!(header_md, "| Date | {} |", escape_table_cell(dt_val));
        }
        if let Some(mid_val) = &message_id {
            let _ = writeln!(header_md, "| Message-ID | `{}` |", escape_table_cell(mid_val));
        }

        let mut sections = Vec::new();
        sections.push(IngestedSection {
            heading_level: 1,
            heading: subject.clone(),
            markdown_body: header_md.trim_end().to_owned(),
            provenance: ProvenanceSpan::new(
                source_name,
                1,
                body_start_line.saturating_sub(1).max(1),
                vec![subject.clone(), "Headers".to_owned()],
            ),
        });

        let chosen_body = if !plain_bodies.is_empty() {
            plain_bodies.join("\n\n---\n\n")
        } else if !html_bodies.is_empty() {
            html_bodies
                .iter()
                .map(|h| HtmlMarkdownConverter::default().convert(source_name, h).markdown)
                .collect::<Vec<_>>()
                .join("\n\n---\n\n")
        } else {
            String::new()
        };

        if !chosen_body.trim().is_empty() {
            sections.push(IngestedSection {
                heading_level: 2,
                heading: "Message Body".to_owned(),
                markdown_body: format!("## Message Body\n\n{}", chosen_body.trim()),
                provenance: ProvenanceSpan::new(
                    source_name,
                    body_start_line,
                    total_lines,
                    vec![subject.clone(), "Message Body".to_owned()],
                ),
            });
        }

        if !attachments.is_empty() {
            metadata.insert("attachment_count".to_owned(), attachments.len().to_string());
            let mut att_md = String::from(
                "## Attachments\n\n| Filename | Content-Type | Size (bytes) | SHA-256 |\n| --- | --- | ---: | --- |\n",
            );
            for att in &attachments {
                let _ = writeln!(
                    att_md,
                    "| {} | `{}` | {} | `{}` |",
                    escape_table_cell(&att.filename),
                    att.content_type,
                    att.byte_len,
                    &att.sha256_hex[..16]
                );
            }
            sections.push(IngestedSection {
                heading_level: 2,
                heading: "Attachments".to_owned(),
                markdown_body: att_md.trim_end().to_owned(),
                provenance: ProvenanceSpan::new(
                    source_name,
                    body_start_line,
                    total_lines,
                    vec![subject.clone(), "Attachments".to_owned()],
                ),
            });
        }

        let markdown = sections
            .iter()
            .map(|s| s.markdown_body.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");

        IngestedDocument {
            source_name: source_name.to_owned(),
            format: DocumentFormat::EmailMime,
            title: Some(subject),
            metadata,
            markdown,
            sections,
        }
    }

    fn collect_mime_parts(
        &self,
        headers: &BTreeMap<String, String>,
        raw_body: &str,
        plain_out: &mut Vec<String>,
        html_out: &mut Vec<String>,
        attachments_out: &mut Vec<EmailAttachmentDigest>,
    ) {
        let ct_raw = headers
            .get("content-type")
            .map(String::as_str)
            .unwrap_or("text/plain; charset=utf-8");
        let (mime_main, ct_params) = parse_header_with_params(ct_raw);
        let disp_raw = headers
            .get("content-disposition")
            .map(String::as_str)
            .unwrap_or("");
        let (disp_kind, disp_params) = parse_header_with_params(disp_raw);

        if mime_main.starts_with("multipart/") {
            if let Some(boundary) = ct_params.get("boundary") {
                for part_raw in split_multipart_body(raw_body, boundary) {
                    let (part_headers, part_body, _) = split_headers_and_body(part_raw);
                    self.collect_mime_parts(
                        &part_headers,
                        part_body,
                        plain_out,
                        html_out,
                        attachments_out,
                    );
                }
                return;
            }
        }

        let transfer_encoding = headers
            .get("content-transfer-encoding")
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let decoded_bytes = decode_transfer_payload(raw_body, &transfer_encoding);

        let filename = disp_params
            .get("filename")
            .or_else(|| ct_params.get("name"))
            .cloned();
        let is_attachment = disp_kind == "attachment"
            || (filename.is_some() && !matches!(mime_main.as_str(), "text/plain" | "text/html"));

        if is_attachment {
            let mut hasher = Sha256::new();
            hasher.update(&decoded_bytes);
            let sha256_hex = format!("{:x}", hasher.finalize());
            attachments_out.push(EmailAttachmentDigest {
                filename: filename.unwrap_or_else(|| "unnamed_attachment".to_owned()),
                content_type: mime_main,
                byte_len: decoded_bytes.len(),
                sha256_hex,
            });
            return;
        }

        let text = String::from_utf8_lossy(&decoded_bytes).into_owned();
        if mime_main == "text/html" {
            html_out.push(text);
        } else if mime_main.starts_with("text/") || mime_main.is_empty() {
            plain_out.push(text);
        } else {
            let mut hasher = Sha256::new();
            hasher.update(&decoded_bytes);
            attachments_out.push(EmailAttachmentDigest {
                filename: filename.unwrap_or_else(|| "inline_blob".to_owned()),
                content_type: mime_main,
                byte_len: decoded_bytes.len(),
                sha256_hex: format!("{:x}", hasher.finalize()),
            });
        }
    }
}

fn split_headers_and_body(raw: &str) -> (BTreeMap<String, String>, &str, u32) {
    let mut header_end_byte = raw.len();
    let mut body_start_byte = raw.len();
    let mut body_start_line = 1u32;

    if let Some(pos) = raw.find("\r\n\r\n") {
        header_end_byte = pos;
        body_start_byte = pos + 4;
    }
    if let Some(pos_lf) = raw.find("\n\n") {
        if pos_lf < header_end_byte {
            header_end_byte = pos_lf;
            body_start_byte = pos_lf + 2;
        }
    }

    let header_section = &raw[..header_end_byte];
    body_start_line += header_section.lines().count() as u32 + 1;

    // Unfold continuation lines starting with space or tab
    let mut unfolded: Vec<String> = Vec::new();
    for line in header_section.lines() {
        if (line.starts_with(' ') || line.starts_with('\t')) && !unfolded.is_empty() {
            if let Some(last) = unfolded.last_mut() {
                last.push(' ');
                last.push_str(line.trim());
            }
        } else {
            unfolded.push(line.trim_end_matches('\r').to_owned());
        }
    }

    let mut headers = BTreeMap::new();
    for line in unfolded {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let decoded_val = decode_rfc2047_words(v.trim());
            headers
                .entry(key)
                .and_modify(|existing: &mut String| {
                    existing.push_str(", ");
                    existing.push_str(&decoded_val);
                })
                .or_insert(decoded_val);
        }
    }

    (headers, &raw[body_start_byte..], body_start_line)
}

fn parse_header_with_params(raw: &str) -> (String, BTreeMap<String, String>) {
    let mut parts = raw.split(';');
    let main_val = parts
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let mut params = BTreeMap::new();
    for part in parts {
        if let Some((k, v)) = part.split_once('=') {
            let clean_k = k.trim().to_ascii_lowercase();
            let clean_v = v.trim().trim_matches('"').trim_matches('\'');
            params.insert(clean_k, decode_rfc2047_words(clean_v));
        }
    }
    (main_val, params)
}

fn split_multipart_body<'a>(body: &'a str, boundary: &str) -> Vec<&'a str> {
    let delim = format!("--{boundary}");
    let end_delim = format!("--{boundary}--");
    let mut parts = Vec::new();

    let mut segments = body.split(&delim);
    // Discard preamble before first `--boundary`
    let _ = segments.next();
    for seg in segments {
        let trimmed_cr = seg.strip_prefix("\r\n").or_else(|| seg.strip_prefix('\n'));
        if seg.starts_with("--") || body.contains(&end_delim) && seg.trim_start().starts_with("--")
        {
            break;
        }
        if let Some(clean_seg) = trimmed_cr {
            let clean_end = clean_seg
                .strip_suffix("\r\n")
                .or_else(|| clean_seg.strip_suffix('\n'))
                .unwrap_or(clean_seg);
            if !clean_end.trim().is_empty() {
                parts.push(clean_end);
            }
        }
    }
    parts
}

fn decode_transfer_payload(raw: &str, encoding: &str) -> Vec<u8> {
    match encoding {
        "base64" => {
            let compact: String = raw.chars().filter(|c| !c.is_ascii_whitespace()).collect();
            base64::engine::general_purpose::STANDARD
                .decode(compact.as_bytes())
                .unwrap_or_else(|_| raw.as_bytes().to_vec())
        }
        "quoted-printable" => decode_quoted_printable(raw, false),
        _ => raw.as_bytes().to_vec(),
    }
}

/// Decode RFC 2045 `quoted-printable` bytes (or RFC 2047 `Q`-encoding when `underscore_as_space` is true).
pub fn decode_quoted_printable(input: &str, underscore_as_space: bool) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if underscore_as_space && b == b'_' {
            out.push(b' ');
            i += 1;
        } else if b == b'=' {
            if i + 2 < bytes.len() && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n' {
                i += 3;
            } else if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else if i + 2 < bytes.len() {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                } else {
                    out.push(b'=');
                    i += 1;
                }
            } else {
                out.push(b'=');
                i += 1;
            }
        } else {
            out.push(b);
            i += 1;
        }
    }
    out
}

/// Decode RFC 2047 `=?charset?B?...?=` and `=?charset?Q?...?=` encoded words in headers.
pub fn decode_rfc2047_words(header_val: &str) -> String {
    if !header_val.contains("=?") {
        return header_val.to_owned();
    }
    let mut out = String::with_capacity(header_val.len());
    let mut rest = header_val;

    while let Some(start) = rest.find("=?") {
        if !rest[..start].chars().all(char::is_whitespace) || out.is_empty() {
            out.push_str(&rest[..start]);
        }
        let after_start = &rest[start + 2..];
        if let Some((decoded, consumed_after_start)) = try_parse_encoded_word(after_start) {
            out.push_str(&decoded);
            rest = &after_start[consumed_after_start..];
        } else {
            out.push_str("=?");
            rest = after_start;
        }
    }
    out.push_str(rest);
    out
}

fn try_parse_encoded_word(s: &str) -> Option<(String, usize)> {
    let q1 = s.find('?')?;
    let rest1 = &s[q1 + 1..];
    let q2 = rest1.find('?')?;
    let encoding = &rest1[..q2];
    let rest2 = &rest1[q2 + 1..];
    let end = rest2.find("?=")?;
    let payload = &rest2[..end];

    let bytes = if encoding.eq_ignore_ascii_case("b") {
        base64::engine::general_purpose::STANDARD
            .decode(payload.as_bytes())
            .ok()?
    } else if encoding.eq_ignore_ascii_case("q") {
        decode_quoted_printable(payload, true)
    } else {
        return None;
    };

    let text = String::from_utf8_lossy(&bytes).into_owned();
    let total_consumed = (q1 + 1) + (q2 + 1) + end + 2;
    Some((text, total_consumed))
}

fn escape_table_cell(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multipart_mime_rfc2047_quoted_printable_and_attachments() {
        let eml = concat!(
            "From: =?UTF-8?Q?Ada_Lovelace?= <ada@analytical.org>\r\n",
            "To: charles@babbage.org\r\n",
            "Subject: =?UTF-8?B?UkwgUmVwb3J0ICMyMDI2?=\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"bnd123\"\r\n",
            "\r\n",
            "--bnd123\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n",
            "\r\n",
            "Hello Charles,=0AHere is the 100=25 verified report soft-=\r\nwrapped cleanly.\r\n",
            "--bnd123\r\n",
            "Content-Type: application/pdf; name=\"notes.pdf\"\r\n",
            "Content-Disposition: attachment; filename=\"notes.pdf\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "JVBERi0xLjQK\r\n",
            "--bnd123--\r\n"
        );

        let doc = EmailMimeConverter.convert("report.eml", eml);
        assert_eq!(doc.title.as_deref(), Some("RL Report #2026"));
        assert!(doc.markdown.contains("Ada Lovelace <ada@analytical.org>"));
        assert!(doc.markdown.contains("100% verified report soft-wrapped cleanly."));
        assert!(doc.markdown.contains("| notes.pdf | `application/pdf` | 9 |"));
    }
}
