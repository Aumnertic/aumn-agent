//! SubRip (`.srt`) / WebVTT (`.vtt`) Transcript and Source Code Outline Converters.
//!
//! Parses timestamped caption cues (extracting `<v Speaker>` voice tags, stripping inline karaoke
//! formatting tags, and coalescing adjacent fragmented cues from the same speaker into readable
//! timestamped turns) and converts source code files into symbol-indexed Markdown outlines.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::computer_use::{
    dom::collapse_whitespace,
    ingest_types::{DocumentFormat, IngestedDocument, IngestedSection, ProvenanceSpan},
};

/// Single parsed subtitle cue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleCue {
    pub start_ms: u64,
    pub end_ms: u64,
    pub speaker: Option<String>,
    pub text: String,
    pub start_line: u32,
    pub end_line: u32,
}

/// Converter for `.srt` and `.vtt` media transcripts.
#[derive(Debug, Clone, Default)]
pub struct TranscriptConverter;

impl TranscriptConverter {
    pub fn convert_srt(&self, source_name: &str, srt: &str) -> IngestedDocument {
        let cues = parse_caption_cues(srt, false);
        self.render_transcript(source_name, DocumentFormat::SrtTranscript, &cues)
    }

    pub fn convert_vtt(&self, source_name: &str, vtt: &str) -> IngestedDocument {
        let cues = parse_caption_cues(vtt, true);
        self.render_transcript(source_name, DocumentFormat::WebVttTranscript, &cues)
    }

    fn render_transcript(
        &self,
        source_name: &str,
        format: DocumentFormat,
        cues: &[SubtitleCue],
    ) -> IngestedDocument {
        let merged = coalesce_utterance_turns(cues, 2_500);
        let title = format!("Transcript: {source_name}");
        let mut metadata = BTreeMap::new();
        metadata.insert("raw_cues".to_owned(), cues.len().to_string());
        metadata.insert("merged_turns".to_owned(), merged.len().to_string());
        if let Some(last) = cues.last() {
            metadata.insert("duration".to_owned(), format_timestamp_ms(last.end_ms));
        }

        let mut sections = Vec::new();
        sections.push(IngestedSection {
            heading_level: 1,
            heading: title.clone(),
            markdown_body: format!("# {title}\n\n- **Cues**: {}", cues.len()),
            provenance: ProvenanceSpan::new(source_name, 1, 1, vec![title.clone()]),
        });

        // Group merged turns into ~60-second windows for clean section navigation
        let window_ms = 60_000u64;
        let mut bucket_idx = 0u64;
        let mut bucket_turns: Vec<&SubtitleCue> = Vec::new();

        for turn in &merged {
            let turn_bucket = turn.start_ms / window_ms;
            if !bucket_turns.is_empty() && turn_bucket > bucket_idx {
                sections.push(build_transcript_window_section(
                    source_name,
                    &title,
                    &bucket_turns,
                ));
                bucket_turns.clear();
            }
            bucket_idx = turn_bucket;
            bucket_turns.push(turn);
        }
        if !bucket_turns.is_empty() {
            sections.push(build_transcript_window_section(
                source_name,
                &title,
                &bucket_turns,
            ));
        }

        let markdown = sections
            .iter()
            .map(|s| s.markdown_body.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");

        IngestedDocument {
            source_name: source_name.to_owned(),
            format,
            title: Some(title),
            metadata,
            markdown,
            sections,
        }
    }
}

fn build_transcript_window_section(
    source_name: &str,
    doc_title: &str,
    turns: &[&SubtitleCue],
) -> IngestedSection {
    let first = turns[0];
    let last = turns[turns.len() - 1];
    let heading = format!(
        "{} - {}",
        format_timestamp_ms(first.start_ms),
        format_timestamp_ms(last.end_ms)
    );
    let mut md = format!("## {heading}\n\n");
    for t in turns {
        let ts = format_timestamp_ms(t.start_ms);
        if let Some(spk) = &t.speaker {
            let _ = writeln!(md, "- `[{ts}]` **{spk}**: {}", t.text);
        } else {
            let _ = writeln!(md, "- `[{ts}]` {}", t.text);
        }
    }
    let mut prov = ProvenanceSpan::new(
        source_name,
        first.start_line,
        last.end_line,
        vec![doc_title.to_owned(), heading.clone()],
    );
    prov.extra_locator = Some(format!(
        "t={}..{}",
        format_timestamp_ms(first.start_ms),
        format_timestamp_ms(last.end_ms)
    ));
    IngestedSection {
        heading_level: 2,
        heading,
        markdown_body: md.trim_end().to_owned(),
        provenance: prov,
    }
}

fn parse_caption_cues(input: &str, is_vtt: bool) -> Vec<SubtitleCue> {
    let lines: Vec<&str> = input.lines().collect();
    let mut cues = Vec::new();
    let mut i = 0usize;

    if is_vtt {
        while i < lines.len() && !lines[i].contains("-->") {
            if lines[i].trim().starts_with("NOTE") || lines[i].trim().starts_with("STYLE") {
                while i < lines.len() && !lines[i].trim().is_empty() {
                    i += 1;
                }
            }
            i += 1;
        }
    }

    while i < lines.len() {
        let line = lines[i].trim();
        if line.is_empty() {
            i += 1;
            continue;
        }
        if is_vtt && (line.starts_with("NOTE") || line.starts_with("STYLE")) {
            while i < lines.len() && !lines[i].trim().is_empty() {
                i += 1;
            }
            continue;
        }

        let cue_start_line = (i + 1) as u32;
        let timing_line = if line.contains("-->") {
            i += 1;
            line
        } else if i + 1 < lines.len() && lines[i + 1].contains("-->") {
            let tl = lines[i + 1].trim();
            i += 2;
            tl
        } else {
            i += 1;
            continue;
        };

        let Some((start_ms, end_ms)) = parse_timing_arrow(timing_line) else {
            continue;
        };

        let mut payload_lines = Vec::new();
        let mut cue_end_line = i as u32;
        while i < lines.len() && !lines[i].trim().is_empty() {
            payload_lines.push(lines[i].trim());
            cue_end_line = (i + 1) as u32;
            i += 1;
        }

        let raw_text = payload_lines.join(" ");
        let (speaker, clean_text) = extract_speaker_and_strip_vtt_tags(&raw_text);
        if !clean_text.is_empty() {
            cues.push(SubtitleCue {
                start_ms,
                end_ms,
                speaker,
                text: clean_text,
                start_line: cue_start_line,
                end_line: cue_end_line.max(cue_start_line),
            });
        }
    }
    cues
}

fn parse_timing_arrow(line: &str) -> Option<(u64, u64)> {
    let (lhs, rhs) = line.split_once("-->")?;
    let start_tok = lhs.split_ascii_whitespace().next()?;
    let end_tok = rhs.split_ascii_whitespace().next()?;
    Some((parse_timestamp_ms(start_tok)?, parse_timestamp_ms(end_tok)?))
}

fn parse_timestamp_ms(tok: &str) -> Option<u64> {
    let (hms, millis_str) = tok.split_once([',', '.']).unwrap_or((tok, "0"));
    let mut millis = 0u64;
    for (idx, ch) in millis_str.chars().take(3).enumerate() {
        let d = ch.to_digit(10)? as u64;
        millis += d * 10u64.pow(2 - idx as u32);
    }

    let parts: Vec<u64> = hms
        .split(':')
        .map(|p| p.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    let secs = match parts.as_slice() {
        [h, m, s] => h * 3_600 + m * 60 + s,
        [m, s] => m * 60 + s,
        _ => return None,
    };
    Some(secs * 1_000 + millis)
}

fn format_timestamp_ms(ms: u64) -> String {
    let total_secs = ms / 1_000;
    let h = total_secs / 3_600;
    let m = (total_secs % 3_600) / 60;
    let s = total_secs % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn extract_speaker_and_strip_vtt_tags(raw: &str) -> (Option<String>, String) {
    let mut speaker = None;
    let mut rest = raw.trim();

    // WebVTT `<v Speaker Name>Text</v>`
    if let Some(after_v) = rest.strip_prefix("<v ") {
        if let Some(close_idx) = after_v.find('>') {
            let spk = after_v[..close_idx].trim();
            if !spk.is_empty() {
                speaker = Some(spk.to_owned());
            }
            rest = &after_v[close_idx + 1..];
        }
    }

    // Strip remaining `<...>` tags
    let mut stripped = String::with_capacity(rest.len());
    let mut in_tag = false;
    for ch in rest.chars() {
        if ch == '<' {
            in_tag = true;
        } else if ch == '>' {
            in_tag = false;
        } else if !in_tag {
            stripped.push(ch);
        }
    }

    let collapsed = collapse_whitespace(&stripped);
    // Also detect leading `SPEAKER:` prefix when no `<v>` tag was present
    if speaker.is_none() {
        if let Some((prefix, body)) = collapsed.split_once(':') {
            let p = prefix.trim();
            if !p.is_empty()
                && p.len() <= 28
                && p.chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '.' | '-'))
                && !body.trim().is_empty()
            {
                return (Some(p.to_owned()), body.trim().to_owned());
            }
        }
    }
    (speaker, collapsed)
}

fn coalesce_utterance_turns(cues: &[SubtitleCue], max_gap_ms: u64) -> Vec<SubtitleCue> {
    let mut merged: Vec<SubtitleCue> = Vec::new();
    for cue in cues {
        if let Some(prev) = merged.last_mut() {
            let same_speaker = prev.speaker == cue.speaker;
            let small_gap = cue.start_ms.saturating_sub(prev.end_ms) <= max_gap_ms;
            let under_length = prev.text.len() + cue.text.len() <= 360;
            if same_speaker && small_gap && under_length {
                prev.end_ms = cue.end_ms;
                prev.end_line = cue.end_line;
                prev.text.push(' ');
                prev.text.push_str(&cue.text);
                continue;
            }
        }
        merged.push(cue.clone());
    }
    merged
}

// ============================================================================
// Source Code Symbol Outline & Markdown Converter
// ============================================================================

/// Extracted top-level symbol entry in a source code file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeSymbolEntry {
    pub kind: &'static str,
    pub name: String,
    pub line: u32,
}

/// Converter rendering source code files with extracted symbol outlines and line-anchored fences.
#[derive(Debug, Clone, Default)]
pub struct SourceCodeConverter;

impl SourceCodeConverter {
    pub fn convert(&self, source_name: &str, code: &str) -> IngestedDocument {
        let lang = detect_code_fence_language(source_name);
        let symbols = extract_source_symbols(code, lang);
        let total_lines = code.lines().count().max(1) as u32;
        let title = format!("Source: {source_name}");

        let mut metadata = BTreeMap::new();
        metadata.insert("language".to_owned(), lang.to_owned());
        metadata.insert("lines".to_owned(), total_lines.to_string());
        metadata.insert("symbol_count".to_owned(), symbols.len().to_string());

        let mut sections = Vec::new();
        let mut overview = format!("# {title}\n\n- **Language**: `{lang}`\n- **Lines**: {total_lines}");
        if !symbols.is_empty() {
            overview.push_str("\n\n## Symbol Outline\n");
            for sym in &symbols {
                let _ = writeln!(overview, "- `{}` **{}** (L{})", sym.kind, sym.name, sym.line);
            }
        }
        sections.push(IngestedSection {
            heading_level: 1,
            heading: title.clone(),
            markdown_body: overview.trim_end().to_owned(),
            provenance: ProvenanceSpan::new(source_name, 1, 1, vec![title.clone()]),
        });

        let all_lines: Vec<&str> = code.lines().collect();
        // Partition implementation into ~80-line sections aligned to symbol boundaries where possible
        let step = 80usize;
        let mut start_idx = 0usize;
        while start_idx < all_lines.len() {
            let mut end_idx = (start_idx + step).min(all_lines.len());
            if end_idx < all_lines.len() {
                // Snap backward to a blank line if one exists near the boundary
                for probe in ((start_idx + 20)..end_idx).rev() {
                    if all_lines[probe].trim().is_empty() {
                        end_idx = probe + 1;
                        break;
                    }
                }
            }
            let start_ln = (start_idx + 1) as u32;
            let end_ln = end_idx as u32;
            let heading = format!("Lines {start_ln}-{end_ln}");
            let snippet = all_lines[start_idx..end_idx].join("\n");
            let md = format!("## {heading}\n\n```{lang}\n{snippet}\n```");
            sections.push(IngestedSection {
                heading_level: 2,
                heading: heading.clone(),
                markdown_body: md,
                provenance: ProvenanceSpan::new(
                    source_name,
                    start_ln,
                    end_ln,
                    vec![title.clone(), heading],
                ),
            });
            start_idx = end_idx;
        }

        let markdown = sections
            .iter()
            .map(|s| s.markdown_body.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");

        IngestedDocument {
            source_name: source_name.to_owned(),
            format: DocumentFormat::SourceCode,
            title: Some(title),
            metadata,
            markdown,
            sections,
        }
    }
}

fn detect_code_fence_language(source_name: &str) -> &'static str {
    match source_name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("rs") => "rust",
        Some("py") => "python",
        Some("ts" | "tsx") => "typescript",
        Some("js" | "jsx") => "javascript",
        Some("go") => "go",
        Some("java") => "java",
        Some("c" | "h") => "c",
        Some("cc" | "cpp" | "hpp") => "cpp",
        Some("rb") => "ruby",
        Some("sh") => "bash",
        Some("sql") => "sql",
        _ => "text",
    }
}

fn extract_source_symbols(code: &str, lang: &str) -> Vec<CodeSymbolEntry> {
    let mut out = Vec::new();
    for (idx, raw) in code.lines().enumerate() {
        let ln = (idx + 1) as u32;
        let trimmed = raw.trim();
        if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("/*") {
            continue;
        }
        let stripped = trimmed
            .trim_start_matches("pub(crate) ")
            .trim_start_matches("pub ")
            .trim_start_matches("export ")
            .trim_start_matches("default ")
            .trim_start_matches("async ")
            .trim_start_matches("const ");

        let prefixes: &[(&str, &'static str)] = match lang {
            "rust" => &[
                ("fn ", "fn"),
                ("struct ", "struct"),
                ("enum ", "enum"),
                ("trait ", "trait"),
                ("mod ", "mod"),
            ],
            "python" => &[("def ", "def"), ("class ", "class")],
            "go" => &[("func ", "func"), ("type ", "type")],
            _ => &[
                ("function ", "function"),
                ("class ", "class"),
                ("interface ", "interface"),
                ("type ", "type"),
            ],
        };

        for &(kw, kind) in prefixes {
            if let Some(after) = stripped.strip_prefix(kw) {
                let ident: String = after
                    .trim_start_matches('(')
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                if !ident.is_empty() {
                    out.push(CodeSymbolEntry {
                        kind,
                        name: ident,
                        line: ln,
                    });
                    break;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_webvtt_speaker_cues_and_indexes_rust_symbols() {
        let vtt = concat!(
            "WEBVTT\n\n",
            "00:00:01.000 --> 00:00:03.000\n",
            "<v Alice>Welcome to the architecture</v>\n\n",
            "00:00:03.200 --> 00:00:05.500\n",
            "<v Alice>walkthrough session!</v>\n\n",
            "00:00:06.000 --> 00:00:08.000\n",
            "<v Bob>Glad to be here.</v>\n"
        );
        let doc = TranscriptConverter.convert_vtt("talk.vtt", vtt);
        assert!(doc
            .markdown
            .contains("`[00:01]` **Alice**: Welcome to the architecture walkthrough session!"));
        assert!(doc.markdown.contains("`[00:06]` **Bob**: Glad to be here."));

        let rs = "pub struct Engine {}\npub async fn run_loop() {}\n";
        let code_doc = SourceCodeConverter.convert("engine.rs", rs);
        assert!(code_doc.markdown.contains("`struct` **Engine** (L1)"));
        assert!(code_doc.markdown.contains("`fn` **run_loop** (L2)"));
    }
}
