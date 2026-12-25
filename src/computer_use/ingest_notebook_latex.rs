//! Jupyter `.ipynb` Notebook and LaTeX `.tex` Document Converters.
//!
//! Converts nbformat v4 Jupyter notebooks (Markdown cells, execution-numbered code cells,
//! stdout/stderr streams, HTML/Markdown/plain `execute_result` payloads, sanitized tracebacks,
//! and base64 image summaries) and academic LaTeX documents (sections, abstracts, formatting
//! macros, math environments, lists, and `tabular` tables) into provenance-cited Markdown.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::Value as JsonValue;

use crate::computer_use::{
    ComputerUseError,
    ingest_html_xml::HtmlMarkdownConverter,
    ingest_types::{DocumentFormat, IngestedDocument, IngestedSection, ProvenanceSpan},
};

/// nbformat v4 Jupyter `.ipynb` to Markdown converter.
#[derive(Debug, Clone, Default)]
pub struct JupyterNotebookConverter;

impl JupyterNotebookConverter {
    pub fn convert(
        &self,
        source_name: &str,
        raw_ipynb: &str,
    ) -> Result<IngestedDocument, ComputerUseError> {
        let root: JsonValue = serde_json::from_str(raw_ipynb).map_err(|e| {
            ComputerUseError::DistillationError(format!("invalid .ipynb JSON in {source_name}: {e}"))
        })?;

        let kernel_lang = root
            .pointer("/metadata/kernelspec/language")
            .or_else(|| root.pointer("/metadata/language_info/name"))
            .and_then(JsonValue::as_str)
            .unwrap_or("python")
            .to_owned();

        let cells = root
            .get("cells")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                ComputerUseError::DistillationError(format!(
                    "{source_name} missing top-level 'cells' array"
                ))
            })?;

        let mut metadata = BTreeMap::new();
        metadata.insert("kernel_language".to_owned(), kernel_lang.clone());
        metadata.insert("cell_count".to_owned(), cells.len().to_string());

        let mut sections = Vec::new();
        let mut notebook_title: Option<String> = None;

        for (idx, cell) in cells.iter().enumerate() {
            let cell_num = idx + 1;
            let cell_type = cell
                .get("cell_type")
                .and_then(JsonValue::as_str)
                .unwrap_or("raw");
            let source_text = join_ipynb_lines(cell.get("source"));

            let heading = match cell_type {
                "markdown" => extract_first_md_heading(&source_text)
                    .inspect(|h| {
                        if notebook_title.is_none() {
                            notebook_title = Some(h.clone());
                        }
                    })
                    .unwrap_or_else(|| format!("Cell {cell_num} (Markdown)")),
                "code" => {
                    let exec = cell
                        .get("execution_count")
                        .and_then(JsonValue::as_i64)
                        .map_or_else(|| "*".to_owned(), |n| n.to_string());
                    format!("Cell {cell_num} [In {exec}]")
                }
                _ => format!("Cell {cell_num} (Raw)"),
            };

            let mut md_body = String::new();
            match cell_type {
                "markdown" => {
                    md_body.push_str(source_text.trim());
                }
                "code" => {
                    let _ = writeln!(md_body, "### {heading}\n");
                    let _ = writeln!(
                        md_body,
                        "```{kernel_lang}\n{}\n```",
                        source_text.trim_end()
                    );
                    if let Some(outputs) = cell.get("outputs").and_then(JsonValue::as_array) {
                        let rendered_out = render_ipynb_outputs(source_name, outputs);
                        if !rendered_out.is_empty() {
                            let _ = write!(md_body, "\n**Output:**\n\n{rendered_out}");
                        }
                    }
                }
                _ => {
                    if !source_text.trim().is_empty() {
                        let _ = write!(md_body, "```text\n{}\n```", source_text.trim_end());
                    }
                }
            }

            if !md_body.trim().is_empty() {
                let mut prov = ProvenanceSpan::new(
                    source_name,
                    cell_num as u32,
                    cell_num as u32,
                    vec![heading.clone()],
                );
                prov.extra_locator = Some(format!("cell[{idx}]"));
                sections.push(IngestedSection {
                    heading_level: if cell_type == "markdown" { 2 } else { 3 },
                    heading,
                    markdown_body: md_body.trim().to_owned(),
                    provenance: prov,
                });
            }
        }

        let title = notebook_title.unwrap_or_else(|| format!("Notebook: {source_name}"));
        let markdown = sections
            .iter()
            .map(|s| s.markdown_body.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");

        Ok(IngestedDocument {
            source_name: source_name.to_owned(),
            format: DocumentFormat::JupyterNotebook,
            title: Some(title),
            metadata,
            markdown,
            sections,
        })
    }
}

fn join_ipynb_lines(val: Option<&JsonValue>) -> String {
    match val {
        Some(JsonValue::String(s)) => s.clone(),
        Some(JsonValue::Array(arr)) => arr
            .iter()
            .filter_map(JsonValue::as_str)
            .collect::<Vec<_>>()
            .concat(),
        _ => String::new(),
    }
}

fn extract_first_md_heading(md: &str) -> Option<String> {
    for line in md.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            let hashes = trimmed.chars().take_while(|&c| c == '#').count();
            let rest = trimmed[hashes..].trim();
            if !rest.is_empty() {
                return Some(rest.to_owned());
            }
        }
    }
    None
}

fn render_ipynb_outputs(source_name: &str, outputs: &[JsonValue]) -> String {
    let mut blocks = Vec::new();
    for out in outputs {
        let out_type = out
            .get("output_type")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        match out_type {
            "stream" => {
                let name = out
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("stdout");
                let text = join_ipynb_lines(out.get("text"));
                if !text.trim().is_empty() {
                    blocks.push(format!("```text\n[{name}]\n{}\n```", text.trim_end()));
                }
            }
            "execute_result" | "display_data" => {
                if let Some(data) = out.get("data").and_then(JsonValue::as_object) {
                    if let Some(md_val) = data.get("text/markdown") {
                        let md = join_ipynb_lines(Some(md_val));
                        if !md.trim().is_empty() {
                            blocks.push(md.trim().to_owned());
                            continue;
                        }
                    }
                    if let Some(html_val) = data.get("text/html") {
                        let html = join_ipynb_lines(Some(html_val));
                        if !html.trim().is_empty() {
                            let converted = HtmlMarkdownConverter::default()
                                .convert(source_name, &html)
                                .markdown;
                            if !converted.is_empty() {
                                blocks.push(converted);
                                continue;
                            }
                        }
                    }
                    if let Some(img_b64) = data
                        .get("image/png")
                        .or_else(|| data.get("image/jpeg"))
                    {
                        let raw = join_ipynb_lines(Some(img_b64));
                        blocks.push(format!(
                            "*[Embedded Notebook Plot/Image ({} base64 chars)]*",
                            raw.trim().len()
                        ));
                    }
                    if let Some(plain_val) = data.get("text/plain") {
                        let txt = join_ipynb_lines(Some(plain_val));
                        if !txt.trim().is_empty() {
                            blocks.push(format!("```text\n{}\n```", txt.trim_end()));
                        }
                    }
                }
            }
            "error" => {
                let ename = out
                    .get("ename")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("Error");
                let evalue = out
                    .get("evalue")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("");
                let tb = out
                    .get("traceback")
                    .and_then(JsonValue::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(JsonValue::as_str)
                            .map(strip_ansi_escapes)
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                if tb.trim().is_empty() {
                    blocks.push(format!("```text\n{ename}: {evalue}\n```"));
                } else {
                    blocks.push(format!("```text\n{}\n```", tb.trim_end()));
                }
            }
            _ => {}
        }
    }
    blocks.join("\n\n")
}

fn strip_ansi_escapes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

// ============================================================================
// Academic LaTeX `.tex` Document Converter
// ============================================================================

/// Pure-Rust LaTeX `.tex` to Markdown converter.
#[derive(Debug, Clone, Default)]
pub struct LatexDocumentConverter;

impl LatexDocumentConverter {
    pub fn convert(&self, source_name: &str, tex: &str) -> IngestedDocument {
        let mut title = None;
        let mut author = None;
        let mut sections: Vec<IngestedSection> = Vec::new();
        let mut heading_stack: Vec<(u8, String)> = Vec::new();

        let mut active_heading = String::from("Preamble & Abstract");
        let mut active_level = 1u8;
        let mut active_start_line = 1u32;
        let mut cur_lines: Vec<String> = Vec::new();

        let raw_lines: Vec<&str> = tex.lines().collect();
        let total_lines = raw_lines.len().max(1) as u32;
        let mut idx = 0usize;
        let mut list_mode_stack: Vec<bool> = Vec::new(); // true = enumerate, false = itemize

        while idx < raw_lines.len() {
            let ln = (idx + 1) as u32;
            let stripped = strip_latex_comment(raw_lines[idx]).trim();
            idx += 1;

            if stripped.is_empty() {
                if cur_lines.last().is_some_and(|l| !l.is_empty()) {
                    cur_lines.push(String::new());
                }
                continue;
            }

            // Preamble metadata extraction
            if let Some(arg) = extract_command_arg(stripped, "\\title") {
                title = Some(convert_inline_latex(&arg));
                continue;
            }
            if let Some(arg) = extract_command_arg(stripped, "\\author") {
                author = Some(convert_inline_latex(&arg));
                continue;
            }
            if stripped.starts_with("\\documentclass")
                || stripped.starts_with("\\usepackage")
                || stripped == "\\maketitle"
                || stripped == "\\begin{document}"
                || stripped == "\\end{document}"
            {
                continue;
            }

            // Sectioning commands
            if let Some((lvl, sec_title)) = match_latex_section_heading(stripped) {
                flush_latex_section(
                    source_name,
                    &heading_stack,
                    &active_heading,
                    active_level,
                    active_start_line,
                    ln.saturating_sub(1).max(active_start_line),
                    &mut cur_lines,
                    &mut sections,
                );
                while heading_stack.last().is_some_and(|(l, _)| *l >= lvl) {
                    heading_stack.pop();
                }
                heading_stack.push((lvl, sec_title.clone()));
                active_heading = sec_title.clone();
                active_level = lvl;
                active_start_line = ln;
                cur_lines.push(format!("{} {sec_title}", "#".repeat(lvl as usize)));
                cur_lines.push(String::new());
                continue;
            }

            // Block environments: verbatim / lstlisting
            if stripped.starts_with("\\begin{verbatim}")
                || stripped.starts_with("\\begin{lstlisting}")
            {
                let end_marker = if stripped.contains("verbatim") {
                    "\\end{verbatim}"
                } else {
                    "\\end{lstlisting}"
                };
                cur_lines.push("```text".to_owned());
                while idx < raw_lines.len() {
                    let code_line = raw_lines[idx];
                    idx += 1;
                    if code_line.trim().starts_with(end_marker) {
                        break;
                    }
                    cur_lines.push(code_line.to_owned());
                }
                cur_lines.push("```".to_owned());
                continue;
            }

            // Math environments: equation / align
            if stripped.starts_with("\\begin{equation")
                || stripped.starts_with("\\begin{align")
            {
                cur_lines.push("$$".to_owned());
                while idx < raw_lines.len() {
                    let math_line = strip_latex_comment(raw_lines[idx]).trim().to_owned();
                    idx += 1;
                    if math_line.starts_with("\\end{equation")
                        || math_line.starts_with("\\end{align")
                    {
                        break;
                    }
                    if !math_line.is_empty() {
                        cur_lines.push(math_line);
                    }
                }
                cur_lines.push("$$".to_owned());
                continue;
            }

            // Tabular environment -> GFM Markdown pipe table
            if stripped.starts_with("\\begin{tabular}") {
                let mut tab_rows: Vec<Vec<String>> = Vec::new();
                while idx < raw_lines.len() {
                    let tline = strip_latex_comment(raw_lines[idx]).trim().to_owned();
                    idx += 1;
                    if tline.starts_with("\\end{tabular}") {
                        break;
                    }
                    let cleaned = tline
                        .replace("\\hline", "")
                        .replace("\\toprule", "")
                        .replace("\\midrule", "")
                        .replace("\\bottomrule", "");
                    for row_piece in cleaned.split("\\\\") {
                        let row_trim = row_piece.trim();
                        if row_trim.is_empty() {
                            continue;
                        }
                        let cells: Vec<String> = row_trim
                            .split('&')
                            .map(|c| convert_inline_latex(c.trim()))
                            .collect();
                        if !cells.is_empty() {
                            tab_rows.push(cells);
                        }
                    }
                }
                if !tab_rows.is_empty() {
                    let cols = tab_rows.iter().map(Vec::len).max().unwrap_or(1);
                    let hdr = &tab_rows[0];
                    let hdr_str: Vec<String> = (0..cols)
                        .map(|i| hdr.get(i).cloned().unwrap_or_default())
                        .collect();
                    cur_lines.push(format!("| {} |", hdr_str.join(" | ")));
                    cur_lines.push(format!(
                        "| {} |",
                        std::iter::repeat_n("---", cols).collect::<Vec<_>>().join(" | ")
                    ));
                    for r in tab_rows.iter().skip(1) {
                        let row_str: Vec<String> = (0..cols)
                            .map(|i| r.get(i).cloned().unwrap_or_default())
                            .collect();
                        cur_lines.push(format!("| {} |", row_str.join(" | ")));
                    }
                }
                continue;
            }

            if stripped == "\\begin{abstract}" {
                cur_lines.push("## Abstract".to_owned());
                continue;
            }
            if stripped == "\\end{abstract}" {
                continue;
            }
            if stripped.starts_with("\\begin{itemize}") {
                list_mode_stack.push(false);
                continue;
            }
            if stripped.starts_with("\\begin{enumerate}") {
                list_mode_stack.push(true);
                continue;
            }
            if stripped.starts_with("\\end{itemize}") || stripped.starts_with("\\end{enumerate}") {
                let _ = list_mode_stack.pop();
                continue;
            }

            if let Some(item_rest) = stripped.strip_prefix("\\item") {
                let indent = "  ".repeat(list_mode_stack.len().saturating_sub(1));
                let bullet = if list_mode_stack.last().copied().unwrap_or(false) {
                    "1."
                } else {
                    "-"
                };
                cur_lines.push(format!(
                    "{indent}{bullet} {}",
                    convert_inline_latex(item_rest.trim())
                ));
                continue;
            }

            cur_lines.push(convert_inline_latex(stripped));
        }

        flush_latex_section(
            source_name,
            &heading_stack,
            &active_heading,
            active_level,
            active_start_line,
            total_lines,
            &mut cur_lines,
            &mut sections,
        );

        let mut metadata = BTreeMap::new();
        if let Some(t) = &title {
            metadata.insert("title".to_owned(), t.clone());
        }
        if let Some(a) = &author {
            metadata.insert("author".to_owned(), a.clone());
        }

        if let Some(doc_title) = &title {
            let mut header = format!("# {doc_title}");
            if let Some(a) = &author {
                let _ = write!(header, "\n\n*Author: {a}*");
            }
            sections.insert(
                0,
                IngestedSection {
                    heading_level: 1,
                    heading: doc_title.clone(),
                    markdown_body: header,
                    provenance: ProvenanceSpan::new(source_name, 1, 1, vec![doc_title.clone()]),
                },
            );
        }

        let markdown = sections
            .iter()
            .map(|s| s.markdown_body.as_str())
            .filter(|b| !b.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");

        IngestedDocument {
            source_name: source_name.to_owned(),
            format: DocumentFormat::Latex,
            title,
            metadata,
            markdown,
            sections,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn flush_latex_section(
    source_name: &str,
    heading_stack: &[(u8, String)],
    heading: &str,
    level: u8,
    start_line: u32,
    end_line: u32,
    cur_lines: &mut Vec<String>,
    sections: &mut Vec<IngestedSection>,
) {
    let body = cur_lines.join("\n").trim().to_owned();
    cur_lines.clear();
    if body.is_empty() {
        return;
    }
    let path = if heading_stack.is_empty() {
        vec![heading.to_owned()]
    } else {
        heading_stack.iter().map(|(_, h)| h.clone()).collect()
    };
    sections.push(IngestedSection {
        heading_level: level,
        heading: heading.to_owned(),
        markdown_body: body,
        provenance: ProvenanceSpan::new(source_name, start_line, end_line, path),
    });
}

fn strip_latex_comment(line: &str) -> &str {
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == '%' {
            return &line[..idx];
        }
    }
    line
}

fn match_latex_section_heading(line: &str) -> Option<(u8, String)> {
    for (cmd, lvl) in [
        ("\\section*", 2u8),
        ("\\section", 2),
        ("\\subsection*", 3),
        ("\\subsection", 3),
        ("\\subsubsection*", 4),
        ("\\subsubsection", 4),
        ("\\paragraph", 5),
    ] {
        if let Some(arg) = extract_command_arg(line, cmd) {
            return Some((lvl, convert_inline_latex(&arg)));
        }
    }
    None
}

fn extract_command_arg(input: &str, cmd: &str) -> Option<String> {
    let rest = input.strip_prefix(cmd)?.trim_start();
    if !rest.starts_with('{') {
        return None;
    }
    let (arg, _) = consume_balanced_braces(rest)?;
    Some(arg)
}

fn consume_balanced_braces(s: &str) -> Option<(String, usize)> {
    if !s.starts_with('{') {
        return None;
    }
    let mut depth = 0usize;
    let mut out = String::new();
    for (idx, ch) in s.char_indices() {
        if ch == '{' {
            if depth > 0 {
                out.push(ch);
            }
            depth += 1;
        } else if ch == '}' {
            depth -= 1;
            if depth == 0 {
                return Some((out, idx + 1));
            }
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
    None
}

/// Convert common inline LaTeX macros (`\textbf`, `\textit`, `\emph`, `\texttt`, `\href`, `\cite`) to Markdown.
pub fn convert_inline_latex(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        let rem = &input[i..];
        if rem.starts_with("\\%") {
            out.push('%');
            i += 2;
            continue;
        }
        if rem.starts_with("\\&") {
            out.push('&');
            i += 2;
            continue;
        }
        if rem.starts_with("\\_") {
            out.push('_');
            i += 2;
            continue;
        }
        if let Some(after) = rem.strip_prefix("\\href") {
            if let Some((url, c1)) = consume_balanced_braces(after) {
                if let Some((lbl, c2)) = consume_balanced_braces(&after[c1..]) {
                    let _ = write!(out, "[{}]({url})", convert_inline_latex(&lbl));
                    i += 5 + c1 + c2;
                    continue;
                }
            }
        }
        let mut matched_macro = false;
        for (cmd, wrap) in [
            ("\\textbf", "**"),
            ("\\textit", "*"),
            ("\\emph", "*"),
            ("\\texttt", "`"),
        ] {
            if let Some(after) = rem.strip_prefix(cmd) {
                if let Some((inner, consumed)) = consume_balanced_braces(after) {
                    let rendered = if wrap == "`" {
                        inner
                    } else {
                        convert_inline_latex(&inner)
                    };
                    let _ = write!(out, "{wrap}{rendered}{wrap}");
                    i += cmd.len() + consumed;
                    matched_macro = true;
                    break;
                }
            }
        }
        if matched_macro {
            continue;
        }

        for (cmd, prefix) in [("\\cite", "cite:"), ("\\ref", "ref:")] {
            if let Some(after) = rem.strip_prefix(cmd) {
                if let Some((inner, consumed)) = consume_balanced_braces(after) {
                    let _ = write!(out, "[{prefix}{inner}]");
                    i += cmd.len() + consumed;
                    matched_macro = true;
                    break;
                }
            }
        }
        if matched_macro {
            continue;
        }

        if rem.starts_with("\\label{") {
            if let Some((_, consumed)) = consume_balanced_braces(&rem[6..]) {
                i += 6 + consumed;
                continue;
            }
        }

        let ch = rem.chars().next().unwrap();
        if ch == '~' {
            out.push(' ');
        } else {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    out.replace("``", "\"").replace("''", "\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_jupyter_notebooks_and_latex_papers() {
        let ipynb = r##"{
          "nbformat": 4,
          "metadata": { "kernelspec": { "language": "rust" } },
          "cells": [
            { "cell_type": "markdown", "source": ["# Benchmark Notebook\n", "Testing throughput."] },
            {
              "cell_type": "code",
              "execution_count": 1,
              "source": ["let x = 42;\n", "println!(\"{x}\");"],
              "outputs": [
                { "output_type": "stream", "name": "stdout", "text": ["42\n"] }
              ]
            }
          ]
        }"##;
        let nb_doc = JupyterNotebookConverter.convert("bench.ipynb", ipynb).unwrap();
        assert_eq!(nb_doc.title.as_deref(), Some("Benchmark Notebook"));
        assert!(nb_doc.markdown.contains("```rust\nlet x = 42;"));
        assert!(nb_doc.markdown.contains("[stdout]\n42"));

        let tex = r#"
            \documentclass{article}
            \title{Deterministic DOM Distillation}
            \author{Aumn Research}
            \begin{document}
            \section{Introduction}
            We evaluate \textbf{Set-of-Marks} indexing~\cite{som2024}.
            \begin{tabular}{ll}
            Model & Score \\
            \hline
            Arena & 99.4 \\
            \end{tabular}
            \end{document}
        "#;
        let tex_doc = LatexDocumentConverter.convert("paper.tex", tex);
        assert_eq!(
            tex_doc.title.as_deref(),
            Some("Deterministic DOM Distillation")
        );
        assert!(tex_doc.markdown.contains("**Set-of-Marks** indexing [cite:som2024]"));
        assert!(tex_doc.markdown.contains("| Arena | 99.4 |"));
    }
}
