//! HTML Table, Nested List, and Definition List Structured Extractor.
//!
//! Expands irregular HTML tables containing `colspan` and `rowspan` spans into normalized
//! rectangular matrices, classifies layout tables vs genuine data tables, infers column data
//! types, and exports tables as GFM Markdown, CSV, or JSON record arrays. Also extracts nested
//! `<ul>`/`<ol>` hierarchies and `<dl>`/`<dt>`/`<dd>` key-value records.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue};

use crate::computer_use::dom::{DomArena, NodeId};

/// Inferred semantic data type for an extracted table column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnDataType {
    Empty,
    Integer,
    Float,
    Currency,
    Percentage,
    Boolean,
    IsoDate,
    Text,
}

/// Normalized data table extracted from an HTML `<table>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedTable {
    pub table_index: usize,
    pub dom_node: NodeId,
    pub caption: Option<String>,
    pub headers: Vec<String>,
    pub column_types: Vec<ColumnDataType>,
    pub rows: Vec<Vec<String>>,
    pub is_layout_table: bool,
}

impl ExtractedTable {
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    pub fn col_count(&self) -> usize {
        self.headers.len()
    }

    /// Render the extracted table as a GitHub-Flavored Markdown pipe table.
    pub fn to_markdown(&self) -> String {
        if self.headers.is_empty() && self.rows.is_empty() {
            return String::new();
        }
        let cols = self
            .headers
            .len()
            .max(self.rows.iter().map(Vec::len).max().unwrap_or(0));
        if cols == 0 {
            return String::new();
        }

        let mut lines = Vec::new();
        if let Some(cap) = &self.caption {
            if !cap.is_empty() {
                lines.push(format!("**{cap}**\n"));
            }
        }

        let hdrs: Vec<String> = (0..cols)
            .map(|i| {
                let h = self.headers.get(i).map_or("", String::as_str);
                if h.is_empty() {
                    escape_md_pipe(&format!("col_{}", i + 1))
                } else {
                    escape_md_pipe(h)
                }
            })
            .collect();
        lines.push(format!("| {} |", hdrs.join(" | ")));

        let seps: Vec<&str> = (0..cols)
            .map(|i| match self.column_types.get(i) {
                Some(
                    ColumnDataType::Integer
                    | ColumnDataType::Float
                    | ColumnDataType::Currency
                    | ColumnDataType::Percentage,
                ) => "---:",
                _ => "---",
            })
            .collect();
        lines.push(format!("| {} |", seps.join(" | ")));

        for row in &self.rows {
            let cells: Vec<String> = (0..cols)
                .map(|i| escape_md_pipe(row.get(i).map_or("", String::as_str)))
                .collect();
            lines.push(format!("| {} |", cells.join(" | ")));
        }

        lines.join("\n")
    }

    /// Export rows as RFC 4180 CSV (including header row).
    pub fn to_csv(&self) -> String {
        let mut out = Vec::new();
        if !self.headers.is_empty() {
            out.push(format_csv_row(&self.headers));
        }
        for row in &self.rows {
            out.push(format_csv_row(row));
        }
        out.join("\n")
    }

    /// Convert each row into a `serde_json::Value::Object` keyed by column header.
    pub fn to_json_records(&self) -> Vec<JsonValue> {
        self.rows
            .iter()
            .map(|row| {
                let mut obj = JsonMap::new();
                for (col_idx, cell) in row.iter().enumerate() {
                    let key = self
                        .headers
                        .get(col_idx)
                        .filter(|h| !h.is_empty())
                        .cloned()
                        .unwrap_or_else(|| format!("col_{}", col_idx + 1));
                    obj.insert(key, JsonValue::String(cell.clone()));
                }
                JsonValue::Object(obj)
            })
            .collect()
    }
}

/// Hierarchical item inside an [`ExtractedList`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListItemNode {
    pub text: String,
    pub href: Option<String>,
    pub children: Vec<ListItemNode>,
}

/// Extracted `<ul>` or `<ol>` structure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedList {
    pub dom_node: NodeId,
    pub ordered: bool,
    pub items: Vec<ListItemNode>,
}

/// Extracted `<dl>` key-value definition list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefinitionListRecord {
    pub dom_node: NodeId,
    pub entries: Vec<(String, Vec<String>)>,
}

/// Extractor for HTML tables, nested lists, and definition lists.
#[derive(Debug, Clone)]
pub struct TableAndListExtractor {
    pub skip_layout_tables: bool,
    pub max_span_clamp: usize,
}

impl Default for TableAndListExtractor {
    fn default() -> Self {
        Self {
            skip_layout_tables: true,
            max_span_clamp: 64,
        }
    }
}

impl TableAndListExtractor {
    pub fn extract_tables(&self, arena: &DomArena) -> Vec<ExtractedTable> {
        let mut results = Vec::new();
        for (idx, tid) in arena
            .elements_by_tag(NodeId::DOCUMENT_ROOT, "table")
            .into_iter()
            .enumerate()
        {
            // Skip nested inner tables when scanning outer layout wrappers cleanly; each <table>
            // is evaluated independently from its own direct sections/rows.
            let table = self.extract_single_table(arena, tid, idx);
            if self.skip_layout_tables && table.is_layout_table {
                continue;
            }
            if !table.headers.is_empty() || !table.rows.is_empty() {
                results.push(table);
            }
        }
        results
    }

    pub fn extract_single_table(
        &self,
        arena: &DomArena,
        table_id: NodeId,
        table_index: usize,
    ) -> ExtractedTable {
        let explicit_layout_role = arena
            .element(table_id)
            .and_then(|e| e.get_attr("role"))
            .is_some_and(|r| matches!(r, "presentation" | "none"));

        let mut caption = None;
        let mut tr_nodes = Vec::new();

        for child in arena.children(table_id) {
            match arena.tag_name(child) {
                Some("caption") if caption.is_none() => {
                    let txt = arena.normalized_text(child);
                    if !txt.is_empty() {
                        caption = Some(txt);
                    }
                }
                Some("thead" | "tbody" | "tfoot") => {
                    for sub in arena.children(child) {
                        if arena.tag_name(sub) == Some("tr") {
                            tr_nodes.push((sub, arena.tag_name(child) == Some("thead")));
                        }
                    }
                }
                Some("tr") => tr_nodes.push((child, false)),
                _ => {}
            }
        }

        // Expand colspan & rowspan onto a 2D sparse coordinate map `(row, col) -> (text, is_th)`
        let mut grid: BTreeMap<(usize, usize), (String, bool)> = BTreeMap::new();
        let mut max_col = 0usize;
        let total_rows = tr_nodes.len();
        let mut thead_row_count = 0usize;

        for (r_idx, &(tr_id, in_thead)) in tr_nodes.iter().enumerate() {
            if in_thead {
                thead_row_count = r_idx + 1;
            }
            let mut c_idx = 0usize;
            for cell_id in arena.children(tr_id) {
                let Some(el) = arena.element(cell_id) else {
                    continue;
                };
                if !matches!(el.tag.as_str(), "td" | "th") {
                    continue;
                }
                while grid.contains_key(&(r_idx, c_idx)) {
                    c_idx += 1;
                }

                let colspan = el
                    .get_attr("colspan")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, self.max_span_clamp);
                let rowspan = el
                    .get_attr("rowspan")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, self.max_span_clamp);

                let text = arena.normalized_text(cell_id);
                let is_th = el.tag == "th" || in_thead;

                for dr in 0..rowspan {
                    let target_r = r_idx + dr;
                    if target_r >= total_rows.max(r_idx + 1) && dr > 0 && target_r >= total_rows {
                        break;
                    }
                    for dc in 0..colspan {
                        let target_c = c_idx + dc;
                        grid.entry((target_r, target_c))
                            .or_insert_with(|| (text.clone(), is_th));
                        max_col = max_col.max(target_c + 1);
                    }
                }
                c_idx += colspan;
            }
        }

        if total_rows == 0 || max_col == 0 {
            return ExtractedTable {
                table_index,
                dom_node: table_id,
                caption,
                headers: Vec::new(),
                column_types: Vec::new(),
                rows: Vec::new(),
                is_layout_table: true,
            };
        }

        let mut dense_rows: Vec<(Vec<String>, bool)> = Vec::with_capacity(total_rows);
        for r in 0..total_rows {
            let mut row_vals = Vec::with_capacity(max_col);
            let mut all_th = true;
            for c in 0..max_col {
                if let Some((txt, is_th)) = grid.get(&(r, c)) {
                    row_vals.push(txt.clone());
                    if !*is_th && !txt.is_empty() {
                        all_th = false;
                    }
                } else {
                    row_vals.push(String::new());
                    all_th = false;
                }
            }
            dense_rows.push((row_vals, all_th));
        }

        let header_rows = if thead_row_count > 0 {
            thead_row_count.min(dense_rows.len())
        } else if dense_rows.first().is_some_and(|(_, all_th)| *all_th) {
            1
        } else {
            0
        };

        let headers: Vec<String> = if header_rows > 0 {
            (0..max_col)
                .map(|c| {
                    let mut parts = Vec::new();
                    for r in 0..header_rows {
                        let val = &dense_rows[r].0[c];
                        if !val.is_empty() && parts.last() != Some(val) {
                            parts.push(val.clone());
                        }
                    }
                    if parts.is_empty() {
                        format!("col_{}", c + 1)
                    } else {
                        parts.join(" / ")
                    }
                })
                .collect()
        } else {
            (0..max_col).map(|c| format!("col_{}", c + 1)).collect()
        };

        let data_rows: Vec<Vec<String>> = dense_rows
            .into_iter()
            .skip(header_rows)
            .map(|(r, _)| r)
            .filter(|r| r.iter().any(|cell| !cell.is_empty()))
            .collect();

        let is_layout_table = explicit_layout_role
            || (header_rows == 0 && (total_rows <= 1 || max_col <= 1) && caption.is_none());

        let column_types = (0..max_col)
            .map(|c| infer_column_type(data_rows.iter().filter_map(|r| r.get(c))))
            .collect();

        ExtractedTable {
            table_index,
            dom_node: table_id,
            caption,
            headers,
            column_types,
            rows: data_rows,
            is_layout_table,
        }
    }

    /// Extract top-level `<ul>` and `<ol>` lists from `arena`.
    pub fn extract_lists(&self, arena: &DomArena) -> Vec<ExtractedList> {
        let mut out = Vec::new();
        let root = arena.body_element().unwrap_or(NodeId::DOCUMENT_ROOT);
        for nid in arena.descendants(root) {
            let Some(tag) = arena.tag_name(nid) else {
                continue;
            };
            if !matches!(tag, "ul" | "ol") {
                continue;
            }
            // Skip nested sublists (they are attached recursively under parent ListItemNode)
            if arena
                .ancestors(nid)
                .into_iter()
                .any(|aid| matches!(arena.tag_name(aid), Some("ul" | "ol")))
            {
                continue;
            }
            let items = extract_list_items(arena, nid);
            if !items.is_empty() {
                out.push(ExtractedList {
                    dom_node: nid,
                    ordered: tag == "ol",
                    items,
                });
            }
        }
        out
    }

    /// Extract `<dl>` definition lists as `(term, Vec<definition>)` records.
    pub fn extract_definition_lists(&self, arena: &DomArena) -> Vec<DefinitionListRecord> {
        let mut out = Vec::new();
        for dl_id in arena.elements_by_tag(NodeId::DOCUMENT_ROOT, "dl") {
            let mut entries: Vec<(String, Vec<String>)> = Vec::new();
            let mut current_term: Option<String> = None;
            let mut current_defs: Vec<String> = Vec::new();

            for child in arena.children(dl_id) {
                match arena.tag_name(child) {
                    Some("dt") => {
                        if let Some(term) = current_term.take() {
                            if !current_defs.is_empty() {
                                entries.push((term, std::mem::take(&mut current_defs)));
                            }
                        }
                        let txt = arena.normalized_text(child);
                        if !txt.is_empty() {
                            current_term = Some(txt);
                        }
                    }
                    Some("dd") => {
                        let txt = arena.normalized_text(child);
                        if !txt.is_empty() {
                            current_defs.push(txt);
                        }
                    }
                    _ => {}
                }
            }
            if let Some(term) = current_term {
                if !current_defs.is_empty() {
                    entries.push((term, current_defs));
                }
            }
            if !entries.is_empty() {
                out.push(DefinitionListRecord {
                    dom_node: dl_id,
                    entries,
                });
            }
        }
        out
    }
}

fn extract_list_items(arena: &DomArena, list_node: NodeId) -> Vec<ListItemNode> {
    let mut items = Vec::new();
    for li in arena.children(list_node) {
        if arena.tag_name(li) != Some("li") {
            continue;
        }
        let mut direct_text_parts = Vec::new();
        let mut first_href = None;
        let mut nested_children = Vec::new();

        for sub in arena.children(li) {
            match arena.tag_name(sub) {
                Some("ul" | "ol") => {
                    nested_children.extend(extract_list_items(arena, sub));
                }
                Some("a") => {
                    if first_href.is_none() {
                        first_href = arena
                            .element(sub)
                            .and_then(|e| e.get_attr("href"))
                            .map(str::to_owned);
                    }
                    let t = arena.normalized_text(sub);
                    if !t.is_empty() {
                        direct_text_parts.push(t);
                    }
                }
                _ => {
                    let t = arena.normalized_text(sub);
                    if !t.is_empty() {
                        direct_text_parts.push(t);
                    }
                }
            }
        }

        let text = direct_text_parts.join(" ");
        if !text.is_empty() || !nested_children.is_empty() {
            items.push(ListItemNode {
                text,
                href: first_href,
                children: nested_children,
            });
        }
    }
    items
}

fn infer_column_type<'a>(cells: impl Iterator<Item = &'a String>) -> ColumnDataType {
    let non_empty: Vec<&str> = cells
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "-" && *s != "N/A")
        .collect();
    if non_empty.is_empty() {
        return ColumnDataType::Empty;
    }

    if non_empty
        .iter()
        .all(|s| matches!(s.to_ascii_lowercase().as_str(), "true" | "false" | "yes" | "no"))
    {
        return ColumnDataType::Boolean;
    }
    if non_empty.iter().all(|s| {
        s.ends_with('%')
            && s.trim_end_matches('%')
                .trim()
                .replace(',', "")
                .parse::<f64>()
                .is_ok()
    }) {
        return ColumnDataType::Percentage;
    }
    if non_empty.iter().all(|s| {
        let stripped = s.trim_start_matches(['$', '€', '£', '¥']).replace(',', "");
        (s.starts_with(['$', '€', '£', '¥'])) && stripped.parse::<f64>().is_ok()
    }) {
        return ColumnDataType::Currency;
    }
    if non_empty
        .iter()
        .all(|s| s.replace(',', "").parse::<i64>().is_ok())
    {
        return ColumnDataType::Integer;
    }
    if non_empty
        .iter()
        .all(|s| s.replace(',', "").parse::<f64>().is_ok())
    {
        return ColumnDataType::Float;
    }
    if non_empty.iter().all(|s| looks_like_iso_date(s)) {
        return ColumnDataType::IsoDate;
    }
    ColumnDataType::Text
}

fn looks_like_iso_date(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 10
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

fn escape_md_pipe(cell: &str) -> String {
    cell.replace('|', "\\|").replace('\n', " ")
}

fn format_csv_row(cells: &[String]) -> String {
    cells
        .iter()
        .map(|c| {
            if c.contains([',', '"', '\n', '\r']) {
                format!("\"{}\"", c.replace('"', "\"\""))
            } else {
                c.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_rowspan_colspan_and_infers_column_types() {
        let html = r#"
            <table>
              <caption>Quarterly Revenue</caption>
              <thead>
                <tr><th rowspan="2">Region</th><th colspan="2">FY2026</th></tr>
                <tr><th>Revenue</th><th>Growth</th></tr>
              </thead>
              <tbody>
                <tr><td>North America</td><td>$1,250.50</td><td>14.2%</td></tr>
                <tr><td>Europe</td><td>$980.00</td><td>9.5%</td></tr>
              </tbody>
            </table>
        "#;
        let dom = DomArena::parse(html);
        let tables = TableAndListExtractor::default().extract_tables(&dom);
        assert_eq!(tables.len(), 1);
        let t = &tables[0];
        assert_eq!(t.caption.as_deref(), Some("Quarterly Revenue"));
        assert_eq!(
            t.headers,
            vec!["Region", "FY2026 / Revenue", "FY2026 / Growth"]
        );
        assert_eq!(
            t.column_types,
            vec![
                ColumnDataType::Text,
                ColumnDataType::Currency,
                ColumnDataType::Percentage
            ]
        );
        assert!(t.to_markdown().contains("| North America | $1,250.50 | 14.2% |"));
        assert_eq!(t.to_json_records().len(), 2);
    }
}
