//! HTML-to-Markdown and XML / RSS 2.0 / Atom 1.0 Feed Document Converters.
//!
//! Converts messy real-world HTML documents (via [`DomArena`] + [`DomCleaner`] +
//! [`TableAndListExtractor`]) and XML/RSS/Atom feeds into clean GitHub-Flavored Markdown
//! annotated with exact source line [`ProvenanceSpan`]s.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::computer_use::{
    dom::{collapse_whitespace, DomArena, NodeId, NodeKind},
    entities::decode_html_entities,
    extract_tables::TableAndListExtractor,
    ingest_types::{DocumentFormat, IngestedDocument, IngestedSection, ProvenanceSpan},
    sanitizer::DomCleaner,
    tokenizer::{HtmlTokenKind, HtmlTokenizer},
};

/// High-fidelity HTML5 to GitHub-Flavored Markdown converter with source line provenance.
#[derive(Debug, Clone, Default)]
pub struct HtmlMarkdownConverter {
    pub cleaner: DomCleaner,
    pub table_extractor: TableAndListExtractor,
}

impl HtmlMarkdownConverter {
    pub fn convert(&self, source_name: &str, html: &str) -> IngestedDocument {
        let mut dom = DomArena::parse(html);
        let title = dom.title();
        let mut metadata = BTreeMap::new();
        if let Some(t) = &title {
            metadata.insert("title".to_owned(), t.clone());
        }
        let _ = self.cleaner.clean_in_place(&mut dom);

        let root = dom.body_element().unwrap_or(NodeId::DOCUMENT_ROOT);
        let mut sections: Vec<IngestedSection> = Vec::new();
        let mut heading_stack: Vec<(u8, String)> = Vec::new();
        let mut active_heading = title.clone().unwrap_or_else(|| "Document".to_owned());
        let mut active_level = 1u8;
        let mut active_start_line = 1u32;
        let mut active_last_line = 1u32;
        let mut current_blocks: Vec<String> = Vec::new();

        for child in dom.children(root) {
            self.walk_block_sections(
                source_name,
                &dom,
                child,
                &mut heading_stack,
                &mut active_heading,
                &mut active_level,
                &mut active_start_line,
                &mut active_last_line,
                &mut current_blocks,
                &mut sections,
            );
        }

        if !current_blocks.is_empty() {
            let path = build_section_path(&heading_stack, &active_heading);
            sections.push(IngestedSection {
                heading_level: active_level,
                heading: active_heading,
                markdown_body: current_blocks.join("\n\n").trim().to_owned(),
                provenance: ProvenanceSpan::new(
                    source_name,
                    active_start_line,
                    active_last_line.max(active_start_line),
                    path,
                ),
            });
        }

        let full_md = sections
            .iter()
            .map(|s| s.markdown_body.as_str())
            .filter(|b| !b.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");

        IngestedDocument {
            source_name: source_name.to_owned(),
            format: DocumentFormat::Html,
            title,
            metadata,
            markdown: full_md,
            sections,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_block_sections(
        &self,
        source_name: &str,
        dom: &DomArena,
        node: NodeId,
        heading_stack: &mut Vec<(u8, String)>,
        active_heading: &mut String,
        active_level: &mut u8,
        active_start_line: &mut u32,
        active_last_line: &mut u32,
        current_blocks: &mut Vec<String>,
        sections: &mut Vec<IngestedSection>,
    ) {
        let Some(dom_node) = dom.get(node) else {
            return;
        };
        let node_start = dom_node.span.start.line.max(1);
        let node_end = dom_node.span.end.line.max(node_start);

        if let NodeKind::Element(el) = &dom_node.kind {
            if let Some(lvl) = heading_level_from_tag(&el.tag) {
                let h_text = dom.normalized_text(node);
                if !h_text.is_empty() {
                    if !current_blocks.is_empty() {
                        let path = build_section_path(heading_stack, active_heading);
                        sections.push(IngestedSection {
                            heading_level: *active_level,
                            heading: active_heading.clone(),
                            markdown_body: current_blocks.join("\n\n").trim().to_owned(),
                            provenance: ProvenanceSpan::new(
                                source_name,
                                *active_start_line,
                                (*active_last_line).max(*active_start_line),
                                path,
                            ),
                        });
                        current_blocks.clear();
                    }

                    while heading_stack.last().is_some_and(|(l, _)| *l >= lvl) {
                        heading_stack.pop();
                    }
                    heading_stack.push((lvl, h_text.clone()));
                    *active_heading = h_text.clone();
                    *active_level = lvl;
                    *active_start_line = node_start;
                    *active_last_line = node_end;
                    let hashes = "#".repeat(lvl as usize);
                    current_blocks.push(format!("{hashes} {h_text}"));
                    return;
                }
            }

            // Descend transparently into structural layout containers so nested `<h2>`/`<h3>` split sections cleanly
            if matches!(
                el.tag.as_str(),
                "div" | "main" | "article" | "section" | "header" | "footer" | "aside" | "nav"
            ) {
                for cid in dom.children(node) {
                    self.walk_block_sections(
                        source_name,
                        dom,
                        cid,
                        heading_stack,
                        active_heading,
                        active_level,
                        active_start_line,
                        active_last_line,
                        current_blocks,
                        sections,
                    );
                }
                return;
            }
        }

        let rendered = self.render_block_node(dom, node, 0);
        if !rendered.trim().is_empty() {
            if current_blocks.is_empty() {
                *active_start_line = node_start;
            }
            *active_last_line = (*active_last_line).max(node_end);
            current_blocks.push(rendered.trim().to_owned());
        }
    }

    fn render_block_node(&self, dom: &DomArena, node: NodeId, list_indent: usize) -> String {
        let Some(dom_node) = dom.get(node) else {
            return String::new();
        };
        match &dom_node.kind {
            NodeKind::Text(t) => collapse_whitespace(t),
            NodeKind::Element(el) => match el.tag.as_str() {
                "script" | "style" | "noscript" | "template" => String::new(),
                "hr" => "---".to_owned(),
                "br" => "\n".to_owned(),
                "p" => self.render_inline_children(dom, node),
                "blockquote" => {
                    let inner = self.render_children_blocks(dom, node, list_indent);
                    inner
                        .lines()
                        .map(|l| {
                            if l.trim().is_empty() {
                                ">".to_owned()
                            } else {
                                format!("> {l}")
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
                "pre" => {
                    let lang = dom
                        .elements_by_tag(node, "code")
                        .into_iter()
                        .next()
                        .and_then(|cid| dom.element(cid))
                        .and_then(|ce| {
                            ce.classes().find_map(|c| {
                                c.strip_prefix("language-")
                                    .or_else(|| c.strip_prefix("lang-"))
                            })
                        })
                        .unwrap_or("");
                    let code = dom.inner_text_raw(node);
                    let trimmed = code.trim_matches('\n');
                    format!("```{lang}\n{trimmed}\n```")
                }
                "ul" | "ol" => {
                    let ordered = el.tag == "ol";
                    self.render_list(dom, node, ordered, list_indent)
                }
                "dl" => self.render_definition_list(dom, node),
                "table" => {
                    let table = self.table_extractor.extract_single_table(dom, node, 0);
                    if table.is_layout_table && table.headers.len() <= 1 {
                        self.render_children_blocks(dom, node, list_indent)
                    } else {
                        table.to_markdown()
                    }
                }
                tag if heading_level_from_tag(tag).is_some() => {
                    let lvl = heading_level_from_tag(tag).unwrap_or(2);
                    let txt = dom.normalized_text(node);
                    if txt.is_empty() {
                        String::new()
                    } else {
                        format!("{} {txt}", "#".repeat(lvl as usize))
                    }
                }
                _ => self.render_inline_node(dom, node),
            },
            _ => String::new(),
        }
    }

    fn render_children_blocks(&self, dom: &DomArena, parent: NodeId, list_indent: usize) -> String {
        dom.children(parent)
            .into_iter()
            .map(|c| self.render_block_node(dom, c, list_indent))
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    fn render_list(&self, dom: &DomArena, list_node: NodeId, ordered: bool, indent: usize) -> String {
        let mut lines = Vec::new();
        let mut num = 1usize;
        let pad = "  ".repeat(indent);

        for li in dom.children(list_node) {
            if dom.tag_name(li) != Some("li") {
                continue;
            }
            let mut inline_parts = Vec::new();
            let mut sublists = Vec::new();
            let mut task_prefix: Option<&str> = None;

            for sub in dom.children(li) {
                match dom.tag_name(sub) {
                    Some("ul") => sublists.push(self.render_list(dom, sub, false, indent + 1)),
                    Some("ol") => sublists.push(self.render_list(dom, sub, true, indent + 1)),
                    Some("input")
                        if dom
                            .element(sub)
                            .and_then(|e| e.get_attr("type"))
                            .is_some_and(|t| t.eq_ignore_ascii_case("checkbox")) =>
                    {
                        let checked = dom.element(sub).is_some_and(|e| e.has_attr("checked"));
                        task_prefix = Some(if checked { "[x] " } else { "[ ] " });
                    }
                    _ => {
                        let part = self.render_inline_node(dom, sub);
                        if !part.trim().is_empty() {
                            inline_parts.push(part.trim().to_owned());
                        }
                    }
                }
            }

            let bullet = if ordered {
                let b = format!("{num}.");
                num += 1;
                b
            } else {
                "-".to_owned()
            };
            let task = task_prefix.unwrap_or("");
            let item_text = inline_parts.join(" ");
            lines.push(format!("{pad}{bullet} {task}{item_text}"));
            for sub in sublists {
                if !sub.is_empty() {
                    lines.push(sub);
                }
            }
        }
        lines.join("\n")
    }

    fn render_definition_list(&self, dom: &DomArena, dl_node: NodeId) -> String {
        let mut lines = Vec::new();
        for child in dom.children(dl_node) {
            match dom.tag_name(child) {
                Some("dt") => {
                    let t = dom.normalized_text(child);
                    if !t.is_empty() {
                        lines.push(format!("**{t}**"));
                    }
                }
                Some("dd") => {
                    let d = self.render_inline_children(dom, child);
                    if !d.is_empty() {
                        lines.push(format!(": {d}"));
                    }
                }
                _ => {}
            }
        }
        lines.join("\n")
    }

    fn render_inline_children(&self, dom: &DomArena, parent: NodeId) -> String {
        let mut out = String::new();
        for cid in dom.children(parent) {
            let piece = self.render_inline_node(dom, cid);
            if piece.is_empty() {
                continue;
            }
            if !out.is_empty()
                && !out.ends_with([' ', '\n', '(', '['])
                && !piece.starts_with([' ', '\n', '.', ',', ';', ':', '!', '?', ')', ']'])
            {
                out.push(' ');
            }
            out.push_str(&piece);
        }
        out.trim().to_owned()
    }

    fn render_inline_node(&self, dom: &DomArena, node: NodeId) -> String {
        let Some(dom_node) = dom.get(node) else {
            return String::new();
        };
        match &dom_node.kind {
            NodeKind::Text(t) => collapse_whitespace(t),
            NodeKind::Element(el) => match el.tag.as_str() {
                "strong" | "b" => {
                    let inner = self.render_inline_children(dom, node);
                    if inner.is_empty() {
                        String::new()
                    } else {
                        format!("**{inner}**")
                    }
                }
                "em" | "i" => {
                    let inner = self.render_inline_children(dom, node);
                    if inner.is_empty() {
                        String::new()
                    } else {
                        format!("*{inner}*")
                    }
                }
                "del" | "s" | "strike" => {
                    let inner = self.render_inline_children(dom, node);
                    if inner.is_empty() {
                        String::new()
                    } else {
                        format!("~~{inner}~~")
                    }
                }
                "code" | "kbd" | "samp" => {
                    let raw = collapse_whitespace(&dom.inner_text_raw(node));
                    if raw.is_empty() {
                        String::new()
                    } else if raw.contains('`') {
                        format!("`` {raw} ``")
                    } else {
                        format!("`{raw}`")
                    }
                }
                "a" => {
                    let label = self.render_inline_children(dom, node);
                    match el.get_attr("href").filter(|h| !h.is_empty() && !h.starts_with("javascript:")) {
                        Some(href) if !label.is_empty() => format!("[{label}]({href})"),
                        Some(href) => format!("<{href}>"),
                        None => label,
                    }
                }
                "img" => {
                    let alt = el.get_attr("alt").unwrap_or("").trim();
                    match el.get_attr("src").filter(|s| !s.is_empty() && !s.starts_with("data:")) {
                        Some(src) => format!("![{alt}]({src})"),
                        None if !alt.is_empty() => format!("[Image: {alt}]"),
                        None => String::new(),
                    }
                }
                "br" => "\n".to_owned(),
                _ => self.render_inline_children(dom, node),
            },
            _ => String::new(),
        }
    }
}

fn heading_level_from_tag(tag: &str) -> Option<u8> {
    match tag {
        "h1" => Some(1),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => None,
    }
}

fn build_section_path(stack: &[(u8, String)], fallback: &str) -> Vec<String> {
    if stack.is_empty() {
        vec![fallback.to_owned()]
    } else {
        stack.iter().map(|(_, h)| h.clone()).collect()
    }
}

// ============================================================================
// Pure-Rust XML / RSS 2.0 / Atom 1.0 Feed Converter
// ============================================================================

#[derive(Debug, Clone)]
struct XmlNode {
    tag: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<XmlNode>,
    start_line: u32,
    end_line: u32,
}

impl XmlNode {
    fn child(&self, local_or_qname: &str) -> Option<&XmlNode> {
        self.children.iter().find(|c| xml_tag_matches(&c.tag, local_or_qname))
    }

    fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a XmlNode> {
        self.children.iter().filter(move |c| xml_tag_matches(&c.tag, name))
    }

    fn child_text(&self, name: &str) -> Option<String> {
        self.child(name)
            .map(Self::all_text)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    fn all_text(&self) -> String {
        let mut out = self.text.clone();
        for c in &self.children {
            let ct = c.all_text();
            if !ct.is_empty() {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&ct);
            }
        }
        decode_html_entities(&out)
    }
}

fn xml_tag_matches(actual: &str, expected: &str) -> bool {
    actual.eq_ignore_ascii_case(expected)
        || actual
            .rsplit_once(':')
            .is_some_and(|(_, local)| local.eq_ignore_ascii_case(expected))
}

/// Converter transforming RSS 2.0, Atom 1.0, and generic XML documents into Markdown.
#[derive(Debug, Clone, Default)]
pub struct XmlAndFeedConverter;

impl XmlAndFeedConverter {
    pub fn convert(
        &self,
        source_name: &str,
        format: DocumentFormat,
        xml: &str,
    ) -> IngestedDocument {
        let roots = parse_xml_forest(xml);
        if let Some(feed_root) = roots
            .iter()
            .find(|r| matches!(r.tag.as_str(), "rss" | "feed" | "rdf:rdf"))
        {
            return self.convert_rss_or_atom(source_name, feed_root);
        }

        // Generic structured XML outline rendering
        let mut sections = Vec::new();
        let mut full_md = String::new();
        for root in &roots {
            let mut body = String::new();
            render_generic_xml_md(root, 0, &mut body);
            let title = root.tag.clone();
            if !full_md.is_empty() {
                full_md.push_str("\n\n");
            }
            full_md.push_str(body.trim());
            sections.push(IngestedSection {
                heading_level: 1,
                heading: title.clone(),
                markdown_body: body.trim().to_owned(),
                provenance: ProvenanceSpan::new(
                    source_name,
                    root.start_line,
                    root.end_line,
                    vec![title],
                ),
            });
        }

        IngestedDocument {
            source_name: source_name.to_owned(),
            format,
            title: roots.first().map(|r| r.tag.clone()),
            metadata: BTreeMap::new(),
            markdown: full_md,
            sections,
        }
    }

    fn convert_rss_or_atom(&self, source_name: &str, root: &XmlNode) -> IngestedDocument {
        let is_atom = xml_tag_matches(&root.tag, "feed");
        let container = if is_atom {
            root
        } else {
            root.child("channel").unwrap_or(root)
        };

        let feed_title = container
            .child_text("title")
            .unwrap_or_else(|| "Syndicated Feed".to_owned());
        let feed_desc = container
            .child_text("subtitle")
            .or_else(|| container.child_text("description"));

        let mut metadata = BTreeMap::new();
        metadata.insert("feed_type".to_owned(), if is_atom { "atom" } else { "rss" }.to_owned());
        metadata.insert("title".to_owned(), feed_title.clone());

        let mut sections = Vec::new();
        let mut header_md = format!("# {feed_title}");
        if let Some(desc) = &feed_desc {
            let _ = write!(header_md, "\n\n{desc}");
        }
        sections.push(IngestedSection {
            heading_level: 1,
            heading: feed_title.clone(),
            markdown_body: header_md,
            provenance: ProvenanceSpan::new(
                source_name,
                container.start_line,
                container.start_line,
                vec![feed_title.clone()],
            ),
        });

        let item_tag = if is_atom { "entry" } else { "item" };
        let items: Vec<&XmlNode> = if container.children_named(item_tag).next().is_some() {
            container.children_named(item_tag).collect()
        } else {
            root.children_named("item").collect()
        };

        for (idx, entry) in items.into_iter().enumerate() {
            let item_title = entry
                .child_text("title")
                .unwrap_or_else(|| format!("Entry {}", idx + 1));
            let link = entry
                .children_named("link")
                .find_map(|l| l.attr("href").map(str::to_owned).or_else(|| {
                    let t = l.all_text();
                    (!t.trim().is_empty()).then(|| t.trim().to_owned())
                }));
            let published = entry
                .child_text("pubDate")
                .or_else(|| entry.child_text("published"))
                .or_else(|| entry.child_text("updated"));
            let author = entry
                .child("author")
                .and_then(|a| a.child_text("name").or_else(|| Some(a.all_text())))
                .or_else(|| entry.child_text("creator"))
                .filter(|s| !s.trim().is_empty());

            let raw_body = entry
                .child_text("encoded")
                .or_else(|| entry.child_text("content"))
                .or_else(|| entry.child_text("summary"))
                .or_else(|| entry.child_text("description"))
                .unwrap_or_default();

            let clean_body = if raw_body.contains('<') && raw_body.contains('>') {
                HtmlMarkdownConverter::default()
                    .convert(source_name, &raw_body)
                    .markdown
            } else {
                collapse_whitespace(&raw_body)
            };

            let mut md = format!("## {item_title}");
            if let Some(url) = &link {
                let _ = write!(md, "\n- **Link**: {url}");
            }
            if let Some(dt) = &published {
                let _ = write!(md, "\n- **Published**: {dt}");
            }
            if let Some(au) = &author {
                let _ = write!(md, "\n- **Author**: {}", au.trim());
            }
            if !clean_body.is_empty() {
                let _ = write!(md, "\n\n{clean_body}");
            }

            sections.push(IngestedSection {
                heading_level: 2,
                heading: item_title.clone(),
                markdown_body: md,
                provenance: ProvenanceSpan::new(
                    source_name,
                    entry.start_line,
                    entry.end_line,
                    vec![feed_title.clone(), item_title],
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
            format: DocumentFormat::RssAtom,
            title: Some(feed_title),
            metadata,
            markdown,
            sections,
        }
    }
}

fn parse_xml_forest(xml: &str) -> Vec<XmlNode> {
    let mut cfg = crate::computer_use::tokenizer::TokenizerConfig::default();
    // In XML/RSS, `<title>`, `<style>`, `<script>` are standard XML tags rather than HTML raw states!
    cfg.auto_switch_raw_states = false;
    let tokens = HtmlTokenizer::with_config(xml, cfg).tokenize_all();

    let mut stack: Vec<XmlNode> = Vec::new();
    let mut roots: Vec<XmlNode> = Vec::new();

    for tok in tokens {
        match tok.kind {
            HtmlTokenKind::StartTag {
                name,
                attrs,
                self_closing,
            } => {
                let node = XmlNode {
                    tag: name,
                    attrs: attrs.into_iter().map(|a| (a.name, a.value)).collect(),
                    text: String::new(),
                    children: Vec::new(),
                    start_line: tok.span.start.line.max(1),
                    end_line: tok.span.end.line.max(1),
                };
                if self_closing {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(node);
                    } else {
                        roots.push(node);
                    }
                } else {
                    stack.push(node);
                }
            }
            HtmlTokenKind::EndTag { name } => {
                if let Some(pos) = stack.iter().rposition(|n| n.tag == name) {
                    while stack.len() > pos {
                        let mut closed = stack.pop().unwrap();
                        closed.end_line = tok.span.end.line.max(closed.start_line);
                        if let Some(parent) = stack.last_mut() {
                            parent.children.push(closed);
                        } else {
                            roots.push(closed);
                        }
                    }
                }
            }
            HtmlTokenKind::Text(t) | HtmlTokenKind::Cdata(t) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&t);
                }
            }
            _ => {}
        }
    }

    while let Some(unclosed) = stack.pop() {
        if let Some(parent) = stack.last_mut() {
            parent.children.push(unclosed);
        } else {
            roots.push(unclosed);
        }
    }
    roots
}

fn render_generic_xml_md(node: &XmlNode, depth: usize, out: &mut String) {
    let indent = "  ".repeat(depth);
    let attr_str = if node.attrs.is_empty() {
        String::new()
    } else {
        let pairs: Vec<String> = node
            .attrs
            .iter()
            .map(|(k, v)| format!("{k}={v:?}"))
            .collect();
        format!(" ({})", pairs.join(", "))
    };
    let direct_txt = collapse_whitespace(&node.text);
    if node.children.is_empty() {
        if direct_txt.is_empty() {
            let _ = writeln!(out, "{indent}- **{}**{attr_str}", node.tag);
        } else {
            let _ = writeln!(out, "{indent}- **{}**{attr_str}: {direct_txt}", node.tag);
        }
    } else {
        if depth == 0 {
            let _ = writeln!(out, "# {}{attr_str}\n", node.tag);
        } else {
            let _ = writeln!(out, "{indent}- **{}**{attr_str}", node.tag);
        }
        if !direct_txt.is_empty() {
            let _ = writeln!(out, "{indent}  {direct_txt}");
        }
        for child in &node.children {
            render_generic_xml_md(child, depth + 1, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_html_and_rss_feeds_with_line_provenance() {
        let html = r#"<html><head><title>Spec</title></head><body>
<h1>Overview</h1>
<p>Supports <strong>bold</strong> and <code>inline_code()</code>.</p>
<h2>Checklist</h2>
<ul>
  <li><input type="checkbox" checked /> Tokenizer</li>
  <li><input type="checkbox" /> Chunker</li>
</ul>
</body></html>"#;

        let doc = HtmlMarkdownConverter::default().convert("spec.html", html);
        assert_eq!(doc.sections.len(), 2);
        assert!(doc.markdown.contains("**bold**"));
        assert!(doc.markdown.contains("- [x] Tokenizer"));
        assert_eq!(doc.sections[1].provenance.start_line, 4);

        let rss = r#"<?xml version="1.0"?>
<rss version="2.0"><channel>
  <title>Security Advisories</title>
  <item>
    <title>Advisory 2026-01</title>
    <link>https://sec.example/2026-01</link>
    <description><![CDATA[<p>Upgrade to <b>0.4.2</b> immediately.</p>]]></description>
  </item>
</channel></rss>"#;
        let feed_doc = XmlAndFeedConverter.convert("feed.rss", DocumentFormat::RssAtom, rss);
        assert!(feed_doc.markdown.contains("## Advisory 2026-01"));
        assert!(feed_doc.markdown.contains("**0.4.2**"));
    }
}
