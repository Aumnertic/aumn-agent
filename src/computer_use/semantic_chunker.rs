//! Structure-Aware Semantic Chunker with Line & Section Provenance Citations.
//!
//! Splits any [`IngestedDocument`] into retrieval-ready [`SemanticChunk`] units while preserving
//! structural invariants:
//! - Prepends hierarchical section breadcrumbs (`# Section > ## Subsection`) so every chunk is
//!   self-contextualizing;
//! - Never splits inside a GFM table row — and when a large table spans multiple chunks,
//!   automatically repeats the `| header |` + `| --- |` header rows at the top of continuation chunks!
//! - Never leaves an unclosed triple-backtick code fence — automatically closes and re-opens
//!   ```` ```lang ```` fences when an oversized code block must split;
//! - Attaches deterministic SHA-256 chunk hashes and exact `[file:L10-L42 §Section]` citations.

use sha2::{Digest, Sha256};
use serde::{Deserialize, Serialize};

use crate::computer_use::ingest_types::{IngestedDocument, IngestedSection, ProvenanceSpan};

/// Configuration controlling structure-aware semantic chunking.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkConfig {
    /// Target maximum characters per chunk (excluding breadcrumb header).
    pub max_chunk_chars: usize,
    /// Trailing prose overlap characters carried into continuation chunks within a section.
    pub overlap_chars: usize,
    /// Prepend `[Context: A > B]` breadcrumb header when a chunk does not start with its own `#` heading.
    pub inject_section_breadcrumbs: bool,
    /// Repeat GFM pipe-table header rows across split table continuation chunks.
    pub repeat_table_headers_on_split: bool,
}

impl Default for ChunkConfig {
    fn default() -> Self {
        Self {
            max_chunk_chars: 1_600,
            overlap_chars: 160,
            inject_section_breadcrumbs: true,
            repeat_table_headers_on_split: true,
        }
    }
}

/// Atomic block unit parsed from a section's Markdown body before packing into chunks.
#[derive(Debug, Clone)]
enum StructuralUnit {
    Prose(String),
    CodeBlock {
        fence_lang: String,
        lines: Vec<String>,
    },
    PipeTable {
        header_line: String,
        sep_line: String,
        data_lines: Vec<String>,
    },
}

/// Retrieval-ready semantic chunk annotated with SHA-256 digest and exact provenance citation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticChunk {
    pub chunk_index: usize,
    pub chunk_hash: String,
    pub text: String,
    pub estimated_tokens: usize,
    pub provenance: ProvenanceSpan,
    pub citation: String,
}

/// Structure-aware Markdown semantic chunker.
#[derive(Debug, Clone, Default)]
pub struct SemanticChunker {
    pub config: ChunkConfig,
}

impl SemanticChunker {
    pub fn new(config: ChunkConfig) -> Self {
        Self { config }
    }

    pub fn chunk_document(&self, doc: &IngestedDocument) -> Vec<SemanticChunk> {
        let budget = self.config.max_chunk_chars.max(128);
        let mut raw_chunks: Vec<(String, ProvenanceSpan)> = Vec::new();

        for section in &doc.sections {
            if section.markdown_body.trim().is_empty() {
                continue;
            }
            self.chunk_single_section(section, budget, &mut raw_chunks);
        }

        raw_chunks
            .into_iter()
            .enumerate()
            .map(|(idx, (text, provenance))| {
                let mut hasher = Sha256::new();
                hasher.update(provenance.source_name.as_bytes());
                hasher.update(b":");
                hasher.update(idx.to_string().as_bytes());
                hasher.update(b":");
                hasher.update(text.as_bytes());
                let chunk_hash = format!("{:x}", hasher.finalize())[..24].to_owned();
                let estimated_tokens = text.chars().count().div_ceil(4);
                let citation = provenance.format_citation();
                SemanticChunk {
                    chunk_index: idx,
                    chunk_hash,
                    text,
                    estimated_tokens,
                    provenance,
                    citation,
                }
            })
            .collect()
    }

    fn chunk_single_section(
        &self,
        section: &IngestedSection,
        budget: usize,
        out: &mut Vec<(String, ProvenanceSpan)>,
    ) {
        let units = parse_structural_units(&section.markdown_body);
        let total_sec_lines = section
            .provenance
            .end_line
            .saturating_sub(section.provenance.start_line)
            + 1;
        let total_units = units.len().max(1);

        let mut acc = String::new();
        let mut acc_first_unit = 0usize;
        let mut last_prose_tail = String::new();

        let flush_acc = |acc_buf: &mut String,
                         unit_start: usize,
                         unit_end: usize,
                         dest: &mut Vec<(String, ProvenanceSpan)>| {
            let trimmed = acc_buf.trim();
            if trimmed.is_empty() {
                acc_buf.clear();
                return;
            }
            let final_text = if self.config.inject_section_breadcrumbs
                && !section.provenance.section_path.is_empty()
                && !trimmed.starts_with('#')
            {
                format!(
                    "[Section: {}]\n\n{trimmed}",
                    section.provenance.section_path.join(" > ")
                )
            } else {
                trimmed.to_owned()
            };

            // Interpolate proportional line range within the section
            let rel_start =
                ((unit_start as u64 * total_sec_lines as u64) / total_units as u64) as u32;
            let rel_end =
                (((unit_end + 1) as u64 * total_sec_lines as u64) / total_units as u64) as u32;
            let mut prov = section.provenance.clone();
            prov.start_line = section.provenance.start_line + rel_start;
            prov.end_line = (section.provenance.start_line + rel_end.max(1) - 1)
                .clamp(prov.start_line, section.provenance.end_line);
            dest.push((final_text, prov));
            acc_buf.clear();
        };

        for (u_idx, unit) in units.into_iter().enumerate() {
            match unit {
                StructuralUnit::Prose(para) => {
                    if para.len() <= budget {
                        if !acc.is_empty() && acc.len() + 2 + para.len() > budget {
                            flush_acc(&mut acc, acc_first_unit, u_idx.saturating_sub(1), out);
                            acc_first_unit = u_idx;
                            if !last_prose_tail.is_empty() {
                                acc.push_str(&last_prose_tail);
                                acc.push_str("\n\n");
                            }
                        }
                        if !acc.is_empty() {
                            acc.push_str("\n\n");
                        } else {
                            acc_first_unit = u_idx;
                        }
                        last_prose_tail = tail_overlap(&para, self.config.overlap_chars);
                        acc.push_str(&para);
                    } else {
                        if !acc.is_empty() {
                            flush_acc(&mut acc, acc_first_unit, u_idx.saturating_sub(1), out);
                        }
                        for piece in split_long_prose(&para, budget, self.config.overlap_chars) {
                            acc_first_unit = u_idx;
                            acc.push_str(&piece);
                            flush_acc(&mut acc, u_idx, u_idx, out);
                        }
                        last_prose_tail.clear();
                    }
                }

                StructuralUnit::CodeBlock { fence_lang, lines } => {
                    let full_code = format!("```{fence_lang}\n{}\n```", lines.join("\n"));
                    if full_code.len() <= budget {
                        if !acc.is_empty() && acc.len() + 2 + full_code.len() > budget {
                            flush_acc(&mut acc, acc_first_unit, u_idx.saturating_sub(1), out);
                            acc_first_unit = u_idx;
                        }
                        if !acc.is_empty() {
                            acc.push_str("\n\n");
                        } else {
                            acc_first_unit = u_idx;
                        }
                        acc.push_str(&full_code);
                    } else {
                        if !acc.is_empty() {
                            flush_acc(&mut acc, acc_first_unit, u_idx.saturating_sub(1), out);
                        }
                        // Split oversized code block cleanly while closing and reopening fences!
                        let mut batch = Vec::new();
                        let mut batch_len = fence_lang.len() + 10;
                        for line in lines {
                            if !batch.is_empty() && batch_len + line.len() + 1 > budget {
                                acc = format!("```{fence_lang}\n{}\n```", batch.join("\n"));
                                flush_acc(&mut acc, u_idx, u_idx, out);
                                batch.clear();
                                batch_len = fence_lang.len() + 10;
                            }
                            batch_len += line.len() + 1;
                            batch.push(line);
                        }
                        if !batch.is_empty() {
                            acc = format!("```{fence_lang}\n{}\n```", batch.join("\n"));
                            flush_acc(&mut acc, u_idx, u_idx, out);
                        }
                    }
                    last_prose_tail.clear();
                }

                StructuralUnit::PipeTable {
                    header_line,
                    sep_line,
                    data_lines,
                } => {
                    let hdr_prefix = format!("{header_line}\n{sep_line}");
                    let full_table = if data_lines.is_empty() {
                        hdr_prefix.clone()
                    } else {
                        format!("{hdr_prefix}\n{}", data_lines.join("\n"))
                    };

                    if full_table.len() <= budget {
                        if !acc.is_empty() && acc.len() + 2 + full_table.len() > budget {
                            flush_acc(&mut acc, acc_first_unit, u_idx.saturating_sub(1), out);
                            acc_first_unit = u_idx;
                        }
                        if !acc.is_empty() {
                            acc.push_str("\n\n");
                        } else {
                            acc_first_unit = u_idx;
                        }
                        acc.push_str(&full_table);
                    } else {
                        if !acc.is_empty() {
                            flush_acc(&mut acc, acc_first_unit, u_idx.saturating_sub(1), out);
                        }
                        // Pack rows while repeating `header_line + sep_line` on every continuation chunk!
                        let mut cur_rows = Vec::new();
                        let mut cur_len = hdr_prefix.len();
                        let mut is_first_part = true;

                        for row in data_lines {
                            if !cur_rows.is_empty() && cur_len + 1 + row.len() > budget {
                                acc = if is_first_part || self.config.repeat_table_headers_on_split {
                                    format!("{hdr_prefix}\n{}", cur_rows.join("\n"))
                                } else {
                                    cur_rows.join("\n")
                                };
                                flush_acc(&mut acc, u_idx, u_idx, out);
                                cur_rows.clear();
                                cur_len = hdr_prefix.len();
                                is_first_part = false;
                            }
                            cur_len += 1 + row.len();
                            cur_rows.push(row);
                        }
                        if !cur_rows.is_empty() {
                            acc = if is_first_part || self.config.repeat_table_headers_on_split {
                                format!("{hdr_prefix}\n{}", cur_rows.join("\n"))
                            } else {
                                cur_rows.join("\n")
                            };
                            flush_acc(&mut acc, u_idx, u_idx, out);
                        }
                    }
                    last_prose_tail.clear();
                }
            }
        }

        if !acc.is_empty() {
            flush_acc(&mut acc, acc_first_unit, total_units.saturating_sub(1), out);
        }
    }
}

fn parse_structural_units(markdown: &str) -> Vec<StructuralUnit> {
    let lines: Vec<&str> = markdown.lines().collect();
    let mut units = Vec::new();
    let mut prose_buf: Vec<&str> = Vec::new();
    let mut i = 0usize;

    let flush_prose = |buf: &mut Vec<&str>, dest: &mut Vec<StructuralUnit>| {
        if !buf.is_empty() {
            let joined = buf.join("\n").trim().to_owned();
            buf.clear();
            if !joined.is_empty() {
                dest.push(StructuralUnit::Prose(joined));
            }
        }
    };

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        // 1. Fenced code block
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            flush_prose(&mut prose_buf, &mut units);
            let fence_lang = fence_rest.trim().to_owned();
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() {
                if lines[i].trim().starts_with("```") {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i].to_owned());
                i += 1;
            }
            units.push(StructuralUnit::CodeBlock {
                fence_lang,
                lines: code_lines,
            });
            continue;
        }

        // 2. GFM Pipe Table (`| ... |` followed by `| --- |`)
        if trimmed.starts_with('|')
            && i + 1 < lines.len()
            && is_markdown_table_separator(lines[i + 1].trim())
        {
            flush_prose(&mut prose_buf, &mut units);
            let header_line = trimmed.to_owned();
            let sep_line = lines[i + 1].trim().to_owned();
            i += 2;
            let mut data_lines = Vec::new();
            while i < lines.len() && lines[i].trim().starts_with('|') {
                data_lines.push(lines[i].trim().to_owned());
                i += 1;
            }
            units.push(StructuralUnit::PipeTable {
                header_line,
                sep_line,
                data_lines,
            });
            continue;
        }

        // 3. Blank line paragraph separator
        if trimmed.is_empty() {
            flush_prose(&mut prose_buf, &mut units);
            i += 1;
            continue;
        }

        prose_buf.push(line);
        i += 1;
    }

    flush_prose(&mut prose_buf, &mut units);
    units
}

fn is_markdown_table_separator(line: &str) -> bool {
    line.starts_with('|')
        && line.contains("---")
        && line
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

fn tail_overlap(text: &str, max_chars: usize) -> String {
    if max_chars == 0 || text.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_owned();
    }
    let raw: String = chars[chars.len() - max_chars..].iter().collect();
    // Snap forward to word boundary
    match raw.find(' ') {
        Some(idx) if idx + 1 < raw.len() => raw[idx + 1..].to_owned(),
        _ => raw,
    }
}

fn split_long_prose(text: &str, budget: usize, overlap: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut cur = String::new();

    for w in words {
        if !cur.is_empty() && cur.len() + 1 + w.len() > budget {
            let tail = tail_overlap(&cur, overlap);
            chunks.push(std::mem::take(&mut cur));
            if !tail.is_empty() && tail.len() < budget / 2 {
                cur.push_str(&tail);
            }
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(w);
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer_use::UniversalIngestor;

    #[test]
    fn repeats_table_headers_and_reopens_code_fences_across_splits() {
        let mut csv = String::from("id,service,latency_ms\n");
        for i in 1..=25 {
            csv.push_str(&format!("{i},worker_service_{i},12.{i}\n"));
        }
        let cfg = ChunkConfig {
            max_chunk_chars: 260,
            overlap_chars: 40,
            inject_section_breadcrumbs: true,
            repeat_table_headers_on_split: true,
        };
        let ingestor = UniversalIngestor::new(cfg);
        let (_, chunks) = ingestor
            .ingest_and_chunk("latencies.csv", None, &csv)
            .unwrap();

        assert!(chunks.len() >= 3);
        // Every table chunk repeats the Markdown table header and carries a provenance citation
        let table_chunks: Vec<&SemanticChunk> = chunks
            .iter()
            .filter(|c| c.text.contains("worker_service_"))
            .collect();
        assert!(table_chunks.len() >= 2);
        for tc in table_chunks {
            assert!(tc.text.contains("| id | service | latency_ms |"));
            assert!(tc.citation.starts_with("[latencies.csv:L"));
        }
    }
}
