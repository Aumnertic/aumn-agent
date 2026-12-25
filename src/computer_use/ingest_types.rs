//! Universal Document Ingestion Model, Format Sniffer, and MarkItDown Pipeline Facade.
//!
//! Defines unified [`IngestedDocument`], [`IngestedSection`], and [`ProvenanceSpan`] structures
//! shared across all pure-Rust document converters, along with magic/extension/content-based
//! [`FormatSniffer`] and the top-level [`UniversalIngestor`] entrypoint.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::computer_use::{
    ComputerUseError,
    ingest_calendar_contacts::{IcsCalendarConverter, VCardConverter},
    ingest_email::EmailMimeConverter,
    ingest_html_xml::{HtmlMarkdownConverter, XmlAndFeedConverter},
    ingest_notebook_latex::{JupyterNotebookConverter, LatexDocumentConverter},
    ingest_tabular_json::{CsvTsvConverter, JsonNdjsonConverter},
    ingest_transcripts_code::{SourceCodeConverter, TranscriptConverter},
    semantic_chunker::{ChunkConfig, SemanticChunk, SemanticChunker},
};

/// Supported document formats in the universal ingestion pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentFormat {
    Html,
    Csv,
    Tsv,
    Json,
    Ndjson,
    Xml,
    RssAtom,
    EmailMime,
    IcsCalendar,
    VCard,
    JupyterNotebook,
    Latex,
    SrtTranscript,
    WebVttTranscript,
    SourceCode,
    Markdown,
    PlainText,
}

impl DocumentFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Html => "html",
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::Json => "json",
            Self::Ndjson => "ndjson",
            Self::Xml => "xml",
            Self::RssAtom => "rss_atom",
            Self::EmailMime => "email_mime",
            Self::IcsCalendar => "ics_calendar",
            Self::VCard => "vcard",
            Self::JupyterNotebook => "jupyter_notebook",
            Self::Latex => "latex",
            Self::SrtTranscript => "srt_transcript",
            Self::WebVttTranscript => "webvtt_transcript",
            Self::SourceCode => "source_code",
            Self::Markdown => "markdown",
            Self::PlainText => "plain_text",
        }
    }
}

/// Exact line and section provenance anchor pointing back into the original source document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceSpan {
    pub source_name: String,
    pub start_line: u32,
    pub end_line: u32,
    pub section_path: Vec<String>,
    pub extra_locator: Option<String>,
}

impl ProvenanceSpan {
    pub fn new(
        source_name: impl Into<String>,
        start_line: u32,
        end_line: u32,
        section_path: Vec<String>,
    ) -> Self {
        Self {
            source_name: source_name.into(),
            start_line: start_line.max(1),
            end_line: end_line.max(start_line.max(1)),
            section_path,
            extra_locator: None,
        }
    }

    /// Format a compact citation tag such as `[report.tex:L14-L42 §Introduction > Background]`.
    pub fn format_citation(&self) -> String {
        let mut out = format!(
            "[{}:L{}-L{}",
            self.source_name, self.start_line, self.end_line
        );
        if !self.section_path.is_empty() {
            out.push_str(" §");
            out.push_str(&self.section_path.join(" > "));
        }
        if let Some(loc) = &self.extra_locator {
            out.push(' ');
            out.push_str(loc);
        }
        out.push(']');
        out
    }
}

impl fmt::Display for ProvenanceSpan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_citation())
    }
}

/// Logical section inside an [`IngestedDocument`] carrying its own provenance span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestedSection {
    pub heading_level: u8,
    pub heading: String,
    pub markdown_body: String,
    pub provenance: ProvenanceSpan,
}

/// Normalized Markdown output and section AST produced by any document converter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestedDocument {
    pub source_name: String,
    pub format: DocumentFormat,
    pub title: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub markdown: String,
    pub sections: Vec<IngestedSection>,
}

/// Multi-signal format sniffer inspecting file extensions, MIME hints, and content headers.
pub struct FormatSniffer;

impl FormatSniffer {
    pub fn detect(source_name: &str, mime_hint: Option<&str>, content: &str) -> DocumentFormat {
        // 1. Explicit MIME type hints
        if let Some(mime_raw) = mime_hint {
            let mime = mime_raw
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            match mime.as_str() {
                "text/html" | "application/xhtml+xml" => return DocumentFormat::Html,
                "text/csv" => return DocumentFormat::Csv,
                "text/tab-separated-values" => return DocumentFormat::Tsv,
                "application/x-ndjson" | "application/jsonl" => return DocumentFormat::Ndjson,
                "application/rss+xml" | "application/atom+xml" => return DocumentFormat::RssAtom,
                "application/xml" | "text/xml" => {
                    return if looks_like_rss_or_atom(content) {
                        DocumentFormat::RssAtom
                    } else {
                        DocumentFormat::Xml
                    };
                }
                "message/rfc822" => return DocumentFormat::EmailMime,
                "text/calendar" => return DocumentFormat::IcsCalendar,
                "text/vcard" | "text/x-vcard" => return DocumentFormat::VCard,
                "application/x-ipynb+json" => return DocumentFormat::JupyterNotebook,
                "application/x-latex" | "text/x-tex" => return DocumentFormat::Latex,
                "text/vtt" => return DocumentFormat::WebVttTranscript,
                "application/x-subrip" => return DocumentFormat::SrtTranscript,
                "text/markdown" => return DocumentFormat::Markdown,
                "application/json" => {
                    return if looks_like_ipynb_json(content) {
                        DocumentFormat::JupyterNotebook
                    } else {
                        DocumentFormat::Json
                    };
                }
                _ => {}
            }
        }

        // 2. File extension dispatch
        let ext = source_name
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase());
        if let Some(ext_str) = ext.as_deref() {
            match ext_str {
                "html" | "htm" | "xhtml" => return DocumentFormat::Html,
                "csv" => return DocumentFormat::Csv,
                "tsv" => return DocumentFormat::Tsv,
                "ipynb" => return DocumentFormat::JupyterNotebook,
                "jsonl" | "ndjson" => return DocumentFormat::Ndjson,
                "json" => {
                    return if looks_like_ipynb_json(content) {
                        DocumentFormat::JupyterNotebook
                    } else {
                        DocumentFormat::Json
                    };
                }
                "rss" | "atom" => return DocumentFormat::RssAtom,
                "xml" => {
                    return if looks_like_rss_or_atom(content) {
                        DocumentFormat::RssAtom
                    } else {
                        DocumentFormat::Xml
                    };
                }
                "eml" | "mime" | "msg" => return DocumentFormat::EmailMime,
                "ics" | "ical" | "ifb" | "vcs" => return DocumentFormat::IcsCalendar,
                "vcf" | "vcard" => return DocumentFormat::VCard,
                "tex" | "latex" | "ltx" => return DocumentFormat::Latex,
                "srt" => return DocumentFormat::SrtTranscript,
                "vtt" => return DocumentFormat::WebVttTranscript,
                "md" | "markdown" => return DocumentFormat::Markdown,
                "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "java" | "c" | "cc" | "cpp"
                | "h" | "hpp" | "rb" | "sh" | "sql" => return DocumentFormat::SourceCode,
                _ => {}
            }
        }

        // 3. Content signature heuristics
        let trimmed = content.trim_start_matches('\u{FEFF}').trim_start();
        if trimmed.starts_with("BEGIN:VCALENDAR") {
            return DocumentFormat::IcsCalendar;
        }
        if trimmed.starts_with("BEGIN:VCARD") {
            return DocumentFormat::VCard;
        }
        if trimmed.starts_with("WEBVTT") {
            return DocumentFormat::WebVttTranscript;
        }
        if looks_like_srt(trimmed) {
            return DocumentFormat::SrtTranscript;
        }
        if trimmed.starts_with("\\documentclass")
            || trimmed.starts_with("\\section{")
            || trimmed.contains("\\begin{document}")
        {
            return DocumentFormat::Latex;
        }
        let head_lower: String = trimmed.chars().take(256).collect::<String>().to_ascii_lowercase();
        if head_lower.starts_with("<!doctype html") || head_lower.starts_with("<html") {
            return DocumentFormat::Html;
        }
        if head_lower.starts_with("<?xml")
            || head_lower.starts_with("<rss")
            || head_lower.starts_with("<feed")
        {
            return if looks_like_rss_or_atom(trimmed) {
                DocumentFormat::RssAtom
            } else {
                DocumentFormat::Xml
            };
        }
        if looks_like_rfc5322_email(trimmed) {
            return DocumentFormat::EmailMime;
        }
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            if looks_like_ipynb_json(trimmed) {
                return DocumentFormat::JupyterNotebook;
            }
            if serde_json::from_str::<serde_json::Value>(trimmed).is_ok() {
                return DocumentFormat::Json;
            }
            let non_empty_lines: Vec<&str> =
                trimmed.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
            if non_empty_lines.len() >= 2
                && non_empty_lines
                    .iter()
                    .take(5)
                    .all(|l| l.starts_with('{') && serde_json::from_str::<serde_json::Value>(l).is_ok())
            {
                return DocumentFormat::Ndjson;
            }
        }
        if looks_like_delimited_table(trimmed, '\t') {
            return DocumentFormat::Tsv;
        }
        if looks_like_delimited_table(trimmed, ',') {
            return DocumentFormat::Csv;
        }

        DocumentFormat::PlainText
    }
}

fn looks_like_ipynb_json(s: &str) -> bool {
    s.contains("\"nbformat\"") && s.contains("\"cells\"")
}

fn looks_like_rss_or_atom(s: &str) -> bool {
    let prefix: String = s.chars().take(1024).collect::<String>().to_ascii_lowercase();
    prefix.contains("<rss") || prefix.contains("<feed") || prefix.contains("<rdf:rdf")
}

fn looks_like_srt(s: &str) -> bool {
    let mut lines = s.lines().map(str::trim).filter(|l| !l.is_empty());
    let Some(first) = lines.next() else {
        return false;
    };
    let Some(second) = lines.next() else {
        return false;
    };
    first.chars().all(|c| c.is_ascii_digit()) && second.contains("-->")
}

fn looks_like_rfc5322_email(s: &str) -> bool {
    let header_block = s.split("\n\n").next().unwrap_or("");
    let header_block = header_block.split("\r\n\r\n").next().unwrap_or(header_block);
    let mut matched_headers = 0usize;
    for line in header_block.lines().take(25) {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("from:")
            || lower.starts_with("to:")
            || lower.starts_with("subject:")
            || lower.starts_with("date:")
            || lower.starts_with("mime-version:")
            || lower.starts_with("message-id:")
        {
            matched_headers += 1;
        }
    }
    matched_headers >= 2
}

fn looks_like_delimited_table(s: &str, delim: char) -> bool {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).take(5).collect();
    if lines.len() < 2 {
        return false;
    }
    let first_count = lines[0].chars().filter(|&c| c == delim).count();
    first_count >= 1
        && lines[1..]
            .iter()
            .all(|l| l.chars().filter(|&c| c == delim).count() == first_count)
}

/// Top-level MarkItDown-style universal document ingestion and semantic chunking pipeline.
#[derive(Debug, Clone, Default)]
pub struct UniversalIngestor {
    pub chunk_config: ChunkConfig,
}

impl UniversalIngestor {
    pub fn new(chunk_config: ChunkConfig) -> Self {
        Self { chunk_config }
    }

    /// Detect format and convert `content` into a normalized [`IngestedDocument`].
    pub fn ingest(
        &self,
        source_name: &str,
        mime_hint: Option<&str>,
        content: &str,
    ) -> Result<IngestedDocument, ComputerUseError> {
        let format = FormatSniffer::detect(source_name, mime_hint, content);
        self.ingest_as(source_name, format, content)
    }

    /// Convert `content` using an explicit [`DocumentFormat`].
    pub fn ingest_as(
        &self,
        source_name: &str,
        format: DocumentFormat,
        content: &str,
    ) -> Result<IngestedDocument, ComputerUseError> {
        match format {
            DocumentFormat::Html => Ok(HtmlMarkdownConverter::default().convert(source_name, content)),
            DocumentFormat::Xml | DocumentFormat::RssAtom => {
                Ok(XmlAndFeedConverter.convert(source_name, format, content))
            }
            DocumentFormat::Csv => Ok(CsvTsvConverter::csv().convert(source_name, content)),
            DocumentFormat::Tsv => Ok(CsvTsvConverter::tsv().convert(source_name, content)),
            DocumentFormat::Json => JsonNdjsonConverter.convert_json(source_name, content),
            DocumentFormat::Ndjson => JsonNdjsonConverter.convert_ndjson(source_name, content),
            DocumentFormat::EmailMime => Ok(EmailMimeConverter.convert(source_name, content)),
            DocumentFormat::IcsCalendar => Ok(IcsCalendarConverter.convert(source_name, content)),
            DocumentFormat::VCard => Ok(VCardConverter.convert(source_name, content)),
            DocumentFormat::JupyterNotebook => {
                JupyterNotebookConverter.convert(source_name, content)
            }
            DocumentFormat::Latex => Ok(LatexDocumentConverter.convert(source_name, content)),
            DocumentFormat::SrtTranscript => {
                Ok(TranscriptConverter.convert_srt(source_name, content))
            }
            DocumentFormat::WebVttTranscript => {
                Ok(TranscriptConverter.convert_vtt(source_name, content))
            }
            DocumentFormat::SourceCode => Ok(SourceCodeConverter.convert(source_name, content)),
            DocumentFormat::Markdown | DocumentFormat::PlainText => {
                Ok(ingest_plain_or_markdown(source_name, format, content))
            }
        }
    }

    /// Ingest `content` and immediately split it into provenance-cited [`SemanticChunk`]s.
    pub fn ingest_and_chunk(
        &self,
        source_name: &str,
        mime_hint: Option<&str>,
        content: &str,
    ) -> Result<(IngestedDocument, Vec<SemanticChunk>), ComputerUseError> {
        let doc = self.ingest(source_name, mime_hint, content)?;
        let chunks = SemanticChunker::new(self.chunk_config.clone()).chunk_document(&doc);
        Ok((doc, chunks))
    }
}

fn ingest_plain_or_markdown(
    source_name: &str,
    format: DocumentFormat,
    content: &str,
) -> IngestedDocument {
    let total_lines = content.lines().count().max(1) as u32;
    let mut sections = Vec::new();
    let mut current_heading = String::from("Document");
    let mut current_level = 1u8;
    let mut current_start = 1u32;
    let mut current_buf = Vec::new();
    let mut title = None;

    for (idx, line) in content.lines().enumerate() {
        let ln = (idx + 1) as u32;
        if format == DocumentFormat::Markdown && line.starts_with('#') {
            let hashes = line.chars().take_while(|&c| c == '#').count();
            if (1..=6).contains(&hashes) && line[hashes..].starts_with(' ') {
                if !current_buf.is_empty() {
                    sections.push(IngestedSection {
                        heading_level: current_level,
                        heading: current_heading.clone(),
                        markdown_body: current_buf.join("\n").trim().to_owned(),
                        provenance: ProvenanceSpan::new(
                            source_name,
                            current_start,
                            ln.saturating_sub(1).max(current_start),
                            vec![current_heading.clone()],
                        ),
                    });
                    current_buf.clear();
                }
                current_heading = line[hashes..].trim().to_owned();
                current_level = hashes as u8;
                current_start = ln;
                if title.is_none() && current_level == 1 {
                    title = Some(current_heading.clone());
                }
                current_buf.push(line.to_owned());
                continue;
            }
        }
        current_buf.push(line.to_owned());
    }

    if !current_buf.is_empty() {
        sections.push(IngestedSection {
            heading_level: current_level,
            heading: current_heading.clone(),
            markdown_body: current_buf.join("\n").trim().to_owned(),
            provenance: ProvenanceSpan::new(
                source_name,
                current_start,
                total_lines,
                vec![current_heading],
            ),
        });
    }

    IngestedDocument {
        source_name: source_name.to_owned(),
        format,
        title,
        metadata: BTreeMap::new(),
        markdown: content.to_owned(),
        sections,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_formats_from_extensions_mime_and_magic_signatures() {
        assert_eq!(
            FormatSniffer::detect("calendar", None, "BEGIN:VCALENDAR\nVERSION:2.0"),
            DocumentFormat::IcsCalendar
        );
        assert_eq!(
            FormatSniffer::detect("contacts.dat", None, "BEGIN:VCARD\nFN:Ada"),
            DocumentFormat::VCard
        );
        assert_eq!(
            FormatSniffer::detect("lecture", None, "1\n00:00:01,000 --> 00:00:04,000\nHello"),
            DocumentFormat::SrtTranscript
        );
        assert_eq!(
            FormatSniffer::detect("paper", None, "\\documentclass{article}\n\\begin{document}"),
            DocumentFormat::Latex
        );
        assert_eq!(
            FormatSniffer::detect("events.log", None, "{\"id\":1}\n{\"id\":2}\n"),
            DocumentFormat::Ndjson
        );
    }
}
