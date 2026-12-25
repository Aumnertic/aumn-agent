//! RFC 4180 CSV/TSV and JSON/NDJSON Document Converters.
//!
//! Parses streaming delimited tables (auto-sniffing `,`, `\t`, `;`, `|` when needed, supporting
//! multiline quoted fields and `""` escapes) and JSON / NDJSON payloads into clean Markdown
//! tables and structured JSONPath-annotated sections.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde_json::Value as JsonValue;

use crate::computer_use::{
    ComputerUseError,
    ingest_types::{DocumentFormat, IngestedDocument, IngestedSection, ProvenanceSpan},
};

/// RFC 4180 compliant CSV / TSV to Markdown converter.
#[derive(Debug, Clone)]
pub struct CsvTsvConverter {
    pub delimiter: Option<char>,
    pub format: DocumentFormat,
    /// Tables wider than `max_inline_table_cols` render each row as a structured Markdown card.
    pub max_inline_table_cols: usize,
    pub rows_per_section: usize,
}

impl CsvTsvConverter {
    pub const fn csv() -> Self {
        Self {
            delimiter: None,
            format: DocumentFormat::Csv,
            max_inline_table_cols: 16,
            rows_per_section: 50,
        }
    }

    pub const fn tsv() -> Self {
        Self {
            delimiter: Some('\t'),
            format: DocumentFormat::Tsv,
            max_inline_table_cols: 16,
            rows_per_section: 50,
        }
    }

    pub fn convert(&self, source_name: &str, input: &str) -> IngestedDocument {
        let delim = self.delimiter.unwrap_or_else(|| sniff_delimiter(input));
        let records = parse_delimited_records_with_lines(input, delim);

        if records.is_empty() {
            return IngestedDocument {
                source_name: source_name.to_owned(),
                format: self.format,
                title: Some(source_name.to_owned()),
                metadata: BTreeMap::new(),
                markdown: String::new(),
                sections: Vec::new(),
            };
        }

        let headers = &records[0].2;
        let col_count = headers
            .len()
            .max(records.iter().map(|r| r.2.len()).max().unwrap_or(0));
        let norm_headers: Vec<String> = (0..col_count)
            .map(|i| {
                headers
                    .get(i)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| format!("col_{}", i + 1), str::to_owned)
            })
            .collect();

        let data_rows = &records[1..];
        let mut metadata = BTreeMap::new();
        metadata.insert("columns".to_owned(), col_count.to_string());
        metadata.insert("rows".to_owned(), data_rows.len().to_string());
        metadata.insert("delimiter".to_owned(), format!("{delim:?}"));

        let mut sections = Vec::new();
        let title = format!("Table: {source_name}");

        let summary_md = format!(
            "# {title}\n\n- **Rows**: {}\n- **Columns ({col_count})**: {}",
            data_rows.len(),
            norm_headers.join(", ")
        );
        sections.push(IngestedSection {
            heading_level: 1,
            heading: title.clone(),
            markdown_body: summary_md,
            provenance: ProvenanceSpan::new(
                source_name,
                records[0].0,
                records[0].1,
                vec![title.clone()],
            ),
        });

        let batch_size = self.rows_per_section.max(1);
        for (batch_idx, chunk) in data_rows.chunks(batch_size).enumerate() {
            let first_row_num = batch_idx * batch_size + 1;
            let last_row_num = first_row_num + chunk.len() - 1;
            let start_ln = chunk.first().map_or(1, |r| r.0);
            let end_ln = chunk.last().map_or(start_ln, |r| r.1);
            let sec_heading = format!("Rows {first_row_num}-{last_row_num}");

            let mut body = format!("## {sec_heading}\n\n");
            if col_count <= self.max_inline_table_cols {
                body.push_str(&render_pipe_table(&norm_headers, chunk.iter().map(|r| r.2.as_slice())));
            } else {
                for (offset, (_, _, cells)) in chunk.iter().enumerate() {
                    let _ = writeln!(body, "### Row {}", first_row_num + offset);
                    for (c_idx, h) in norm_headers.iter().enumerate() {
                        let v = cells.get(c_idx).map_or("", String::as_str).trim();
                        if !v.is_empty() {
                            let _ = writeln!(body, "- **{h}**: {v}");
                        }
                    }
                    body.push('\n');
                }
            }

            sections.push(IngestedSection {
                heading_level: 2,
                heading: sec_heading.clone(),
                markdown_body: body.trim_end().to_owned(),
                provenance: ProvenanceSpan::new(
                    source_name,
                    start_ln,
                    end_ln,
                    vec![title.clone(), sec_heading],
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
            format: self.format,
            title: Some(title),
            metadata,
            markdown,
            sections,
        }
    }
}

fn sniff_delimiter(input: &str) -> char {
    let sample_lines: Vec<&str> = input
        .lines()
        .filter(|l| !l.trim().is_empty())
        .take(10)
        .collect();
    if sample_lines.is_empty() {
        return ',';
    }
    let mut best = (',', 0usize);
    for candidate in [',', '\t', ';', '|'] {
        let first_cnt = count_unquoted_delim(sample_lines[0], candidate);
        if first_cnt == 0 {
            continue;
        }
        let consistent = sample_lines[1..]
            .iter()
            .filter(|l| count_unquoted_delim(l, candidate) == first_cnt)
            .count();
        let score = first_cnt * 10 + consistent * 25;
        if score > best.1 {
            best = (candidate, score);
        }
    }
    best.0
}

fn count_unquoted_delim(line: &str, delim: char) -> usize {
    let mut in_quotes = false;
    let mut cnt = 0usize;
    for ch in line.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == delim && !in_quotes {
            cnt += 1;
        }
    }
    cnt
}

/// Returns `Vec<(start_line, end_line, Vec<cell>)>` using an RFC 4180 state machine.
fn parse_delimited_records_with_lines(
    input: &str,
    delim: char,
) -> Vec<(u32, u32, Vec<String>)> {
    let mut rows = Vec::new();
    let mut cur_row: Vec<String> = Vec::new();
    let mut cur_cell = String::new();
    let mut in_quotes = false;
    let mut line_no = 1u32;
    let mut row_start_line = 1u32;

    let mut chars = input.trim_start_matches('\u{FEFF}').chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    let _ = chars.next();
                    cur_cell.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                if ch == '\r' {
                    if chars.peek() == Some(&'\n') {
                        let _ = chars.next();
                    }
                    line_no += 1;
                    cur_cell.push('\n');
                } else if ch == '\n' {
                    line_no += 1;
                    cur_cell.push('\n');
                } else {
                    cur_cell.push(ch);
                }
            }
        } else if ch == '"' && cur_cell.trim().is_empty() {
            cur_cell.clear();
            in_quotes = true;
        } else if ch == delim {
            cur_row.push(std::mem::take(&mut cur_cell));
        } else if ch == '\r' || ch == '\n' {
            if ch == '\r' && chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            cur_row.push(std::mem::take(&mut cur_cell));
            if cur_row.iter().any(|c| !c.is_empty()) || cur_row.len() > 1 {
                rows.push((row_start_line, line_no, std::mem::take(&mut cur_row)));
            } else {
                cur_row.clear();
            }
            line_no += 1;
            row_start_line = line_no;
        } else {
            cur_cell.push(ch);
        }
    }

    if !cur_cell.is_empty() || !cur_row.is_empty() {
        cur_row.push(cur_cell);
        if cur_row.iter().any(|c| !c.is_empty()) || cur_row.len() > 1 {
            rows.push((row_start_line, line_no, cur_row));
        }
    }

    rows
}

fn render_pipe_table<'a>(
    headers: &[String],
    rows: impl Iterator<Item = &'a [String]>,
) -> String {
    let cols = headers.len();
    let mut lines = Vec::new();
    let hdr_cells: Vec<String> = headers.iter().map(|h| escape_pipe(h)).collect();
    lines.push(format!("| {} |", hdr_cells.join(" | ")));
    lines.push(format!(
        "| {} |",
        std::iter::repeat_n("---", cols).collect::<Vec<_>>().join(" | ")
    ));
    for r in rows {
        let cells: Vec<String> = (0..cols)
            .map(|i| escape_pipe(r.get(i).map_or("", String::as_str)))
            .collect();
        lines.push(format!("| {} |", cells.join(" | ")));
    }
    lines.join("\n")
}

fn escape_pipe(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ").trim().to_owned()
}

// ============================================================================
// JSON & NDJSON Document Converter
// ============================================================================

/// Converter turning structured JSON documents and NDJSON streams into navigable Markdown.
#[derive(Debug, Clone, Default)]
pub struct JsonNdjsonConverter;

impl JsonNdjsonConverter {
    pub fn convert_json(
        &self,
        source_name: &str,
        raw_json: &str,
    ) -> Result<IngestedDocument, ComputerUseError> {
        let parsed: JsonValue = serde_json::from_str(raw_json).map_err(|e| {
            ComputerUseError::DistillationError(format!("invalid JSON in {source_name}: {e}"))
        })?;
        let total_lines = raw_json.lines().count().max(1) as u32;
        let title = format!("JSON: {source_name}");
        let mut sections = Vec::new();

        match &parsed {
            JsonValue::Array(items) if is_flat_object_array(items) => {
                let md_table = render_json_object_array_table(items);
                let body = format!("# {title}\n\n{md_table}");
                sections.push(IngestedSection {
                    heading_level: 1,
                    heading: title.clone(),
                    markdown_body: body,
                    provenance: ProvenanceSpan::new(source_name, 1, total_lines, vec![title.clone()]),
                });
            }
            JsonValue::Object(map) => {
                sections.push(IngestedSection {
                    heading_level: 1,
                    heading: title.clone(),
                    markdown_body: format!("# {title}"),
                    provenance: ProvenanceSpan::new(source_name, 1, 1, vec![title.clone()]),
                });
                for (key, val) in map {
                    let json_path = format!("$.{key}");
                    let mut body = format!("## `{key}`\n\n");
                    if let JsonValue::Array(arr) = val {
                        if is_flat_object_array(arr) {
                            body.push_str(&render_json_object_array_table(arr));
                        } else {
                            render_json_tree(val, &json_path, 0, &mut body);
                        }
                    } else {
                        render_json_tree(val, &json_path, 0, &mut body);
                    }
                    let mut prov =
                        ProvenanceSpan::new(source_name, 1, total_lines, vec![title.clone(), key.clone()]);
                    prov.extra_locator = Some(json_path);
                    sections.push(IngestedSection {
                        heading_level: 2,
                        heading: key.clone(),
                        markdown_body: body.trim_end().to_owned(),
                        provenance: prov,
                    });
                }
            }
            other => {
                let mut body = format!("# {title}\n\n");
                render_json_tree(other, "$", 0, &mut body);
                sections.push(IngestedSection {
                    heading_level: 1,
                    heading: title.clone(),
                    markdown_body: body.trim_end().to_owned(),
                    provenance: ProvenanceSpan::new(source_name, 1, total_lines, vec![title.clone()]),
                });
            }
        }

        let markdown = sections
            .iter()
            .map(|s| s.markdown_body.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");

        Ok(IngestedDocument {
            source_name: source_name.to_owned(),
            format: DocumentFormat::Json,
            title: Some(title),
            metadata: BTreeMap::new(),
            markdown,
            sections,
        })
    }

    pub fn convert_ndjson(
        &self,
        source_name: &str,
        raw_ndjson: &str,
    ) -> Result<IngestedDocument, ComputerUseError> {
        let mut records: Vec<(u32, JsonValue)> = Vec::new();
        for (idx, line) in raw_ndjson.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let ln = (idx + 1) as u32;
            let val: JsonValue = serde_json::from_str(trimmed).map_err(|e| {
                ComputerUseError::DistillationError(format!(
                    "invalid NDJSON at {source_name}:{ln}: {e}"
                ))
            })?;
            records.push((ln, val));
        }

        let title = format!("NDJSON Stream: {source_name}");
        let mut metadata = BTreeMap::new();
        metadata.insert("record_count".to_owned(), records.len().to_string());

        let mut sections = Vec::new();
        sections.push(IngestedSection {
            heading_level: 1,
            heading: title.clone(),
            markdown_body: format!("# {title}\n\n- **Records**: {}", records.len()),
            provenance: ProvenanceSpan::new(source_name, 1, 1, vec![title.clone()]),
        });

        for chunk in records.chunks(40) {
            let start_ln = chunk.first().map_or(1, |r| r.0);
            let end_ln = chunk.last().map_or(start_ln, |r| r.0);
            let heading = format!("Lines {start_ln}-{end_ln}");
            let vals: Vec<JsonValue> = chunk.iter().map(|(_, v)| v.clone()).collect();

            let mut body = format!("## {heading}\n\n");
            if is_flat_object_array(&vals) {
                body.push_str(&render_json_object_array_table(&vals));
            } else {
                for (ln, v) in chunk {
                    let _ = writeln!(body, "- **L{ln}**: `{}`", v);
                }
            }
            sections.push(IngestedSection {
                heading_level: 2,
                heading: heading.clone(),
                markdown_body: body.trim_end().to_owned(),
                provenance: ProvenanceSpan::new(
                    source_name,
                    start_ln,
                    end_ln,
                    vec![title.clone(), heading],
                ),
            });
        }

        let markdown = sections
            .iter()
            .map(|s| s.markdown_body.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");

        Ok(IngestedDocument {
            source_name: source_name.to_owned(),
            format: DocumentFormat::Ndjson,
            title: Some(title),
            metadata,
            markdown,
            sections,
        })
    }
}

fn is_flat_object_array(items: &[JsonValue]) -> bool {
    !items.is_empty()
        && items.iter().all(|v| match v {
            JsonValue::Object(m) => m
                .values()
                .all(|inner| !matches!(inner, JsonValue::Object(_) | JsonValue::Array(_))),
            _ => false,
        })
}

fn render_json_object_array_table(items: &[JsonValue]) -> String {
    let mut keys = BTreeSet::new();
    for item in items {
        if let JsonValue::Object(m) = item {
            for k in m.keys() {
                keys.insert(k.clone());
            }
        }
    }
    let headers: Vec<String> = keys.into_iter().collect();
    let rows: Vec<Vec<String>> = items
        .iter()
        .filter_map(|v| v.as_object())
        .map(|obj| {
            headers
                .iter()
                .map(|k| format_scalar_json(obj.get(k).unwrap_or(&JsonValue::Null)))
                .collect()
        })
        .collect();
    render_pipe_table(&headers, rows.iter().map(Vec::as_slice))
}

fn format_scalar_json(v: &JsonValue) -> String {
    match v {
        JsonValue::Null => String::new(),
        JsonValue::Bool(b) => b.to_string(),
        JsonValue::Number(n) => n.to_string(),
        JsonValue::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn render_json_tree(val: &JsonValue, path: &str, depth: usize, out: &mut String) {
    let indent = "  ".repeat(depth);
    match val {
        JsonValue::Object(map) => {
            for (k, v) in map {
                let sub = format!("{path}.{k}");
                if matches!(v, JsonValue::Object(_) | JsonValue::Array(_)) {
                    let _ = writeln!(out, "{indent}- **{k}**:");
                    render_json_tree(v, &sub, depth + 1, out);
                } else {
                    let _ = writeln!(out, "{indent}- **{k}**: {}", format_scalar_json(v));
                }
            }
        }
        JsonValue::Array(arr) => {
            for (i, v) in arr.iter().enumerate() {
                let sub = format!("{path}[{i}]");
                if matches!(v, JsonValue::Object(_) | JsonValue::Array(_)) {
                    let _ = writeln!(out, "{indent}- `[{i}]`:");
                    render_json_tree(v, &sub, depth + 1, out);
                } else {
                    let _ = writeln!(out, "{indent}- {}", format_scalar_json(v));
                }
            }
        }
        scalar => {
            let _ = writeln!(out, "{indent}{}", format_scalar_json(scalar));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_rfc4180_multiline_csv_and_ndjson_streams() {
        let csv = "id,title,notes\n1,\"Engine, Core\",\"Supports \"\"safe\"\"\nmultiline cells\"\n2,Parser,Fast\n";
        let csv_doc = CsvTsvConverter::csv().convert("metrics.csv", csv);
        assert!(csv_doc.markdown.contains("| 1 | Engine, Core | Supports \"safe\" multiline cells |"));

        let ndjson = "{\"ts\":100,\"level\":\"INFO\",\"msg\":\"boot\"}\n{\"ts\":105,\"level\":\"WARN\",\"msg\":\"retry\"}\n";
        let nd_doc = JsonNdjsonConverter.convert_ndjson("app.jsonl", ndjson).unwrap();
        assert!(nd_doc.markdown.contains("| INFO | boot | 100 |"));
        assert_eq!(nd_doc.sections[1].provenance.start_line, 1);
        assert_eq!(nd_doc.sections[1].provenance.end_line, 2);
    }
}
