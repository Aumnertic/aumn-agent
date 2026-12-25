//! Arena-allocated DOM tree and tolerant HTML5 tree builder.
//!
//! Provides an index-backed [`DomArena`] (`NodeId` handles without `Rc<RefCell<...>>` cycles)
//! and an [`HtmlTreeBuilder`] implementing HTML5 void elements, implicit `<html>`/`<head>`/`<body>`
//! scaffolding, optional-closing tag auto-closure (`<p>`, `<li>`, `<dt>`/`<dd>`, `<option>`,
//! table sections/rows/cells), scoped mismatched end-tag recovery, traversal iterators, and
//! deterministic HTML serialization.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::computer_use::entities::{encode_html_attr, encode_html_text};
use crate::computer_use::tokenizer::{
    AttributeToken, ContentModelFlag, HtmlTokenKind, HtmlTokenizer, SourceSpan,
};

/// Arena index identifying a node in a [`DomArena`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
pub struct NodeId(pub usize);

impl NodeId {
    pub const DOCUMENT_ROOT: Self = Self(0);

    pub const fn index(self) -> usize {
        self.0
    }
}

/// Namespace of a DOM element.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ElementNamespace {
    #[default]
    Html,
    Svg,
    MathMl,
}

/// Document quirks mode inferred from DOCTYPE.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum QuirksMode {
    #[default]
    NoQuirks,
    LimitedQuirks,
    Quirks,
}

/// Element tag, namespace, and ordered attribute map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElementData {
    pub tag: String,
    pub namespace: ElementNamespace,
    pub attrs: Vec<(String, String)>,
}

impl ElementData {
    pub fn new(tag: impl Into<String>, namespace: ElementNamespace) -> Self {
        Self {
            tag: tag.into().to_ascii_lowercase(),
            namespace,
            attrs: Vec::new(),
        }
    }

    pub fn get_attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn has_attr(&self, name: &str) -> bool {
        self.attrs
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(name))
    }

    pub fn set_attr(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let key = name.into().to_ascii_lowercase();
        let val = value.into();
        if let Some((_, slot)) = self.attrs.iter_mut().find(|(k, _)| *k == key) {
            *slot = val;
        } else {
            self.attrs.push((key, val));
        }
    }

    pub fn remove_attr(&mut self, name: &str) -> Option<String> {
        let pos = self
            .attrs
            .iter()
            .position(|(k, _)| k.eq_ignore_ascii_case(name))?;
        Some(self.attrs.remove(pos).1)
    }

    pub fn id(&self) -> Option<&str> {
        self.get_attr("id").filter(|s| !s.trim().is_empty())
    }

    pub fn classes(&self) -> impl Iterator<Item = &str> {
        self.get_attr("class")
            .unwrap_or("")
            .split_ascii_whitespace()
    }

    pub fn has_class(&self, target_class: &str) -> bool {
        self.classes().any(|c| c == target_class)
    }

    /// Parse inline `style="prop: value; ..."` declarations into normalized lowercase pairs.
    pub fn inline_styles(&self) -> BTreeMap<String, String> {
        let mut styles = BTreeMap::new();
        let Some(raw) = self.get_attr("style") else {
            return styles;
        };
        for decl in raw.split(';') {
            let Some((prop, val)) = decl.split_once(':') else {
                continue;
            };
            let key = prop.trim().to_ascii_lowercase();
            let cleaned = val
                .trim()
                .trim_end_matches("!important")
                .trim()
                .to_ascii_lowercase();
            if !key.is_empty() && !cleaned.is_empty() {
                styles.insert(key, cleaned);
            }
        }
        styles
    }

    pub fn is_void_html_element(&self) -> bool {
        self.namespace == ElementNamespace::Html && is_void_element(&self.tag)
    }
}

/// Discriminated DOM node payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeKind {
    Document,
    Doctype { name: String },
    Element(ElementData),
    Text(String),
    Comment(String),
}

/// Single node record stored in [`DomArena`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomNode {
    pub id: NodeId,
    pub kind: NodeKind,
    pub parent: Option<NodeId>,
    pub first_child: Option<NodeId>,
    pub last_child: Option<NodeId>,
    pub prev_sibling: Option<NodeId>,
    pub next_sibling: Option<NodeId>,
    pub span: SourceSpan,
    pub detached: bool,
}

/// Summary statistics for a parsed DOM tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DomStats {
    pub total_live_nodes: usize,
    pub element_count: usize,
    pub text_node_count: usize,
    pub comment_count: usize,
    pub max_depth: usize,
    pub total_text_bytes: usize,
}

/// Contiguous arena storing a parsed HTML5 DOM tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomArena {
    nodes: Vec<DomNode>,
    pub quirks_mode: QuirksMode,
    pub base_url: Option<String>,
}

impl Default for DomArena {
    fn default() -> Self {
        Self::new()
    }
}

impl DomArena {
    pub fn new() -> Self {
        let root = DomNode {
            id: NodeId::DOCUMENT_ROOT,
            kind: NodeKind::Document,
            parent: None,
            first_child: None,
            last_child: None,
            prev_sibling: None,
            next_sibling: None,
            span: SourceSpan::default(),
            detached: false,
        };
        Self {
            nodes: vec![root],
            quirks_mode: QuirksMode::NoQuirks,
            base_url: None,
        }
    }

    /// Parse an HTML5 document string into a tolerant [`DomArena`].
    pub fn parse(html: &str) -> Self {
        HtmlTreeBuilder::new().parse(html)
    }

    /// Parse an HTML5 document string and attach a known base URL.
    pub fn parse_with_url(html: &str, base_url: impl Into<String>) -> Self {
        let mut arena = Self::parse(html);
        arena.base_url = Some(base_url.into());
        arena
    }

    pub const fn document_root(&self) -> NodeId {
        NodeId::DOCUMENT_ROOT
    }

    pub fn capacity_len(&self) -> usize {
        self.nodes.len()
    }

    pub fn get(&self, id: NodeId) -> Option<&DomNode> {
        self.nodes.get(id.0).filter(|n| !n.detached)
    }

    pub fn get_mut(&mut self, id: NodeId) -> Option<&mut DomNode> {
        self.nodes.get_mut(id.0).filter(|n| !n.detached)
    }

    pub fn element(&self, id: NodeId) -> Option<&ElementData> {
        match &self.get(id)?.kind {
            NodeKind::Element(el) => Some(el),
            _ => None,
        }
    }

    pub fn element_mut(&mut self, id: NodeId) -> Option<&mut ElementData> {
        match &mut self.get_mut(id)?.kind {
            NodeKind::Element(el) => Some(el),
            _ => None,
        }
    }

    pub fn tag_name(&self, id: NodeId) -> Option<&str> {
        self.element(id).map(|e| e.tag.as_str())
    }

    /// Allocate an unattached node in the arena.
    pub fn alloc_node(&mut self, kind: NodeKind, span: SourceSpan) -> NodeId {
        let id = NodeId(self.nodes.len());
        self.nodes.push(DomNode {
            id,
            kind,
            parent: None,
            first_child: None,
            last_child: None,
            prev_sibling: None,
            next_sibling: None,
            span,
            detached: false,
        });
        id
    }

    /// Append `child` as the last child of `parent`. Coalesces adjacent `Text` nodes automatically.
    pub fn append_child(&mut self, parent: NodeId, child: NodeId) {
        if parent == child {
            return;
        }
        // Coalesce consecutive text nodes under the same parent
        if let Some(text_to_append) = self.nodes.get(child.0).and_then(|n| match &n.kind {
            NodeKind::Text(t) => Some(t.clone()),
            _ => None,
        }) {
            if let Some(last_id) = self.nodes.get(parent.0).and_then(|p| p.last_child) {
                if let Some(NodeKind::Text(existing)) =
                    self.nodes.get_mut(last_id.0).map(|n| &mut n.kind)
                {
                    existing.push_str(&text_to_append);
                    if let Some(dead) = self.nodes.get_mut(child.0) {
                        dead.detached = true;
                    }
                    return;
                }
            }
        }

        self.unlink_only(child);
        let prev_last = self.nodes[parent.0].last_child;
        if let Some(last_id) = prev_last {
            self.nodes[last_id.0].next_sibling = Some(child);
        } else {
            self.nodes[parent.0].first_child = Some(child);
        }
        self.nodes[parent.0].last_child = Some(child);
        self.nodes[child.0].parent = Some(parent);
        self.nodes[child.0].prev_sibling = prev_last;
        self.nodes[child.0].next_sibling = None;
        self.nodes[child.0].detached = false;
    }

    /// Insert `new_node` immediately before `reference` under `reference`'s parent.
    pub fn insert_before(&mut self, reference: NodeId, new_node: NodeId) {
        if reference == new_node {
            return;
        }
        let Some(parent) = self.nodes.get(reference.0).and_then(|n| n.parent) else {
            return;
        };
        self.unlink_only(new_node);
        let prev = self.nodes[reference.0].prev_sibling;
        if let Some(prev_id) = prev {
            self.nodes[prev_id.0].next_sibling = Some(new_node);
        } else {
            self.nodes[parent.0].first_child = Some(new_node);
        }
        self.nodes[reference.0].prev_sibling = Some(new_node);
        self.nodes[new_node.0].parent = Some(parent);
        self.nodes[new_node.0].prev_sibling = prev;
        self.nodes[new_node.0].next_sibling = Some(reference);
        self.nodes[new_node.0].detached = false;
    }

    fn unlink_only(&mut self, target: NodeId) {
        let Some(parent) = self.nodes.get(target.0).and_then(|n| n.parent) else {
            return;
        };
        let prev = self.nodes[target.0].prev_sibling;
        let next = self.nodes[target.0].next_sibling;
        if let Some(p) = prev {
            self.nodes[p.0].next_sibling = next;
        } else {
            self.nodes[parent.0].first_child = next;
        }
        if let Some(nx) = next {
            self.nodes[nx.0].prev_sibling = prev;
        } else {
            self.nodes[parent.0].last_child = prev;
        }
        self.nodes[target.0].parent = None;
        self.nodes[target.0].prev_sibling = None;
        self.nodes[target.0].next_sibling = None;
    }

    /// Detach and mark `target` and all of its descendants as removed from the tree.
    pub fn remove_subtree(&mut self, target: NodeId) {
        if target == NodeId::DOCUMENT_ROOT {
            return;
        }
        self.unlink_only(target);
        let mut stack = vec![target];
        while let Some(curr) = stack.pop() {
            let mut child = self.nodes[curr.0].first_child;
            while let Some(cid) = child {
                let next = self.nodes[cid.0].next_sibling;
                stack.push(cid);
                child = next;
            }
            self.nodes[curr.0].detached = true;
            self.nodes[curr.0].parent = None;
            self.nodes[curr.0].first_child = None;
            self.nodes[curr.0].last_child = None;
            self.nodes[curr.0].prev_sibling = None;
            self.nodes[curr.0].next_sibling = None;
        }
    }

    /// Iterate direct children of `node` in document order.
    pub fn children(&self, node: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut cur = self.get(node).and_then(|n| n.first_child);
        while let Some(cid) = cur {
            out.push(cid);
            cur = self.get(cid).and_then(|n| n.next_sibling);
        }
        out
    }

    /// Return ancestor chain from immediate parent up to `DOCUMENT_ROOT`.
    pub fn ancestors(&self, node: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut cur = self.get(node).and_then(|n| n.parent);
        while let Some(pid) = cur {
            out.push(pid);
            cur = self.get(pid).and_then(|n| n.parent);
        }
        out
    }

    /// Return all descendants of `root` in pre-order (excluding `root` itself).
    pub fn descendants(&self, root: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut stack: Vec<NodeId> = self.children(root).into_iter().rev().collect();
        while let Some(curr) = stack.pop() {
            out.push(curr);
            let kids = self.children(curr);
            for cid in kids.into_iter().rev() {
                stack.push(cid);
            }
        }
        out
    }

    /// Find the `<html>` document element if present.
    pub fn document_element(&self) -> Option<NodeId> {
        self.children(NodeId::DOCUMENT_ROOT)
            .into_iter()
            .find(|&id| self.tag_name(id) == Some("html"))
    }

    /// Find the `<head>` element if present.
    pub fn head_element(&self) -> Option<NodeId> {
        let html = self.document_element()?;
        self.children(html)
            .into_iter()
            .find(|&id| self.tag_name(id) == Some("head"))
    }

    /// Find the `<body>` element if present.
    pub fn body_element(&self) -> Option<NodeId> {
        let html = self.document_element()?;
        self.children(html)
            .into_iter()
            .find(|&id| self.tag_name(id) == Some("body"))
    }

    /// Find the first element matching `id` attribute.
    pub fn element_by_id(&self, target_id: &str) -> Option<NodeId> {
        self.descendants(NodeId::DOCUMENT_ROOT)
            .into_iter()
            .find(|&nid| self.element(nid).and_then(ElementData::id) == Some(target_id))
    }

    /// Find all elements with tag name `tag` (case-insensitive) under `root`.
    pub fn elements_by_tag(&self, root: NodeId, tag: &str) -> Vec<NodeId> {
        let lower = tag.to_ascii_lowercase();
        self.descendants(root)
            .into_iter()
            .filter(|&nid| self.tag_name(nid) == Some(lower.as_str()))
            .collect()
    }

    /// Extract document `<title>` text if present.
    pub fn title(&self) -> Option<String> {
        let head = self.head_element().unwrap_or(NodeId::DOCUMENT_ROOT);
        let title_node = self.elements_by_tag(head, "title").into_iter().next()?;
        let txt = self.normalized_text(title_node);
        (!txt.is_empty()).then_some(txt)
    }

    /// Collect raw uncollapsed text inside `root` (skipping `<script>` and `<style>` bodies).
    pub fn inner_text_raw(&self, root: NodeId) -> String {
        let mut buf = String::new();
        self.collect_text_rec(root, &mut buf, false);
        buf
    }

    /// Collect whitespace-collapsed readable text inside `root`.
    pub fn normalized_text(&self, root: NodeId) -> String {
        let mut raw = String::new();
        self.collect_text_rec(root, &mut raw, true);
        collapse_whitespace(&raw)
    }

    fn collect_text_rec(&self, node: NodeId, out: &mut String, insert_block_spaces: bool) {
        let Some(dom_node) = self.get(node) else {
            return;
        };
        match &dom_node.kind {
            NodeKind::Text(t) => out.push_str(t),
            NodeKind::Element(el) => {
                if matches!(el.tag.as_str(), "script" | "style" | "noscript" | "template") {
                    return;
                }
                if el.tag == "br" {
                    out.push('\n');
                    return;
                }
                let is_block = insert_block_spaces && is_block_level_tag(&el.tag);
                if is_block && !out.is_empty() && !out.ends_with(char::is_whitespace) {
                    out.push(' ');
                }
                for child in self.children(node) {
                    self.collect_text_rec(child, out, insert_block_spaces);
                }
                if is_block && !out.is_empty() && !out.ends_with(char::is_whitespace) {
                    out.push(' ');
                }
            }
            NodeKind::Document => {
                for child in self.children(node) {
                    self.collect_text_rec(child, out, insert_block_spaces);
                }
            }
            NodeKind::Doctype { .. } | NodeKind::Comment(_) => {}
        }
    }

    /// Serialize `node` and its subtree back to well-formed HTML5.
    pub fn outer_html(&self, node: NodeId) -> String {
        let mut buf = String::new();
        self.serialize_node(node, &mut buf);
        buf
    }

    /// Serialize only the children of `node` as HTML5.
    pub fn inner_html(&self, node: NodeId) -> String {
        let mut buf = String::new();
        for child in self.children(node) {
            self.serialize_node(child, &mut buf);
        }
        buf
    }

    fn serialize_node(&self, node: NodeId, out: &mut String) {
        let Some(dom_node) = self.get(node) else {
            return;
        };
        match &dom_node.kind {
            NodeKind::Document => {
                for child in self.children(node) {
                    self.serialize_node(child, out);
                }
            }
            NodeKind::Doctype { name } => {
                out.push_str("<!DOCTYPE ");
                out.push_str(name);
                out.push('>');
            }
            NodeKind::Comment(c) => {
                out.push_str("<!--");
                out.push_str(c);
                out.push_str("-->");
            }
            NodeKind::Text(t) => {
                let parent_raw = dom_node
                    .parent
                    .and_then(|pid| self.tag_name(pid))
                    .is_some_and(|tag| matches!(tag, "script" | "style" | "xmp" | "plaintext"));
                if parent_raw {
                    out.push_str(t);
                } else {
                    out.push_str(&encode_html_text(t));
                }
            }
            NodeKind::Element(el) => {
                out.push('<');
                out.push_str(&el.tag);
                for (k, v) in &el.attrs {
                    out.push(' ');
                    out.push_str(k);
                    out.push_str("=\"");
                    out.push_str(&encode_html_attr(v));
                    out.push('"');
                }
                out.push('>');
                if !el.is_void_html_element() {
                    for child in self.children(node) {
                        self.serialize_node(child, out);
                    }
                    out.push_str("</");
                    out.push_str(&el.tag);
                    out.push('>');
                }
            }
        }
    }

    /// Compute structural metrics across all live nodes reachable from `DOCUMENT_ROOT`.
    pub fn compute_stats(&self) -> DomStats {
        let mut stats = DomStats::default();
        let mut stack = vec![(NodeId::DOCUMENT_ROOT, 0usize)];
        while let Some((nid, depth)) = stack.pop() {
            let Some(node) = self.get(nid) else {
                continue;
            };
            stats.total_live_nodes += 1;
            stats.max_depth = stats.max_depth.max(depth);
            match &node.kind {
                NodeKind::Element(_) => stats.element_count += 1,
                NodeKind::Text(t) => {
                    stats.text_node_count += 1;
                    stats.total_text_bytes += t.len();
                }
                NodeKind::Comment(_) => stats.comment_count += 1,
                NodeKind::Document | NodeKind::Doctype { .. } => {}
            }
            for cid in self.children(nid) {
                stack.push((cid, depth + 1));
            }
        }
        stats
    }
}

/// Collapse arbitrary Unicode/ASCII whitespace runs into single spaces and trim edges.
pub fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = true;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !in_space {
                out.push(' ');
                in_space = true;
            }
        } else {
            out.push(ch);
            in_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Returns `true` if `tag` is an HTML5 void element that never takes an end tag or children.
pub fn is_void_element(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

/// Returns `true` if `tag` typically introduces a visual block/line boundary.
pub fn is_block_level_tag(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "dd"
            | "details"
            | "dialog"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hr"
            | "li"
            | "main"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "summary"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "tr"
            | "ul"
    )
}

fn is_head_only_tag(tag: &str) -> bool {
    matches!(tag, "base" | "link" | "meta" | "style" | "title")
}

fn closes_open_p_tag(new_tag: &str) -> bool {
    matches!(
        new_tag,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "details"
            | "div"
            | "dl"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hgroup"
            | "hr"
            | "main"
            | "menu"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "search"
            | "section"
            | "table"
            | "ul"
    )
}

fn is_scope_boundary(tag: &str) -> bool {
    matches!(
        tag,
        "applet" | "caption" | "html" | "marquee" | "object" | "table" | "td" | "template" | "th"
    )
}

/// Tolerant HTML5 tree builder producing a [`DomArena`].
pub struct HtmlTreeBuilder {
    pub max_nesting_depth: usize,
}

impl Default for HtmlTreeBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl HtmlTreeBuilder {
    pub const fn new() -> Self {
        Self {
            max_nesting_depth: 512,
        }
    }

    pub fn parse(&self, html: &str) -> DomArena {
        let mut arena = DomArena::new();
        let mut tokenizer = HtmlTokenizer::new(html);
        let mut open_stack: Vec<NodeId> = Vec::with_capacity(32);

        let mut html_node: Option<NodeId> = None;
        let mut head_node: Option<NodeId> = None;
        let mut body_node: Option<NodeId> = None;
        let mut in_head_phase = true;

        loop {
            let token = tokenizer.next_token();
            let span = token.span;
            match token.kind {
                HtmlTokenKind::Eof => break,

                HtmlTokenKind::Doctype {
                    name, force_quirks, ..
                } => {
                    if force_quirks || name.as_deref() != Some("html") {
                        arena.quirks_mode = QuirksMode::Quirks;
                    }
                    let dt = arena.alloc_node(
                        NodeKind::Doctype {
                            name: name.unwrap_or_else(|| "html".to_owned()),
                        },
                        span,
                    );
                    arena.append_child(NodeId::DOCUMENT_ROOT, dt);
                }

                HtmlTokenKind::Comment(c) => {
                    let target = open_stack
                        .last()
                        .copied()
                        .unwrap_or(NodeId::DOCUMENT_ROOT);
                    let cid = arena.alloc_node(NodeKind::Comment(c), span);
                    arena.append_child(target, cid);
                }

                HtmlTokenKind::Cdata(text) => {
                    self.ensure_body(
                        &mut arena,
                        &mut open_stack,
                        &mut html_node,
                        &mut head_node,
                        &mut body_node,
                        &mut in_head_phase,
                        span,
                    );
                    let parent = open_stack.last().copied().unwrap_or(NodeId::DOCUMENT_ROOT);
                    let tid = arena.alloc_node(NodeKind::Text(text), span);
                    arena.append_child(parent, tid);
                }

                HtmlTokenKind::Text(text) => {
                    if text.is_empty() {
                        continue;
                    }
                    if open_stack.is_empty() && text.chars().all(char::is_whitespace) {
                        continue;
                    }
                    let top_tag = open_stack.last().and_then(|&id| arena.tag_name(id));
                    if (open_stack.is_empty() || top_tag == Some("html") || top_tag == Some("head"))
                        && !text.chars().all(char::is_whitespace)
                    {
                        self.ensure_body(
                            &mut arena,
                            &mut open_stack,
                            &mut html_node,
                            &mut head_node,
                            &mut body_node,
                            &mut in_head_phase,
                            span,
                        );
                    }
                    let parent = open_stack
                        .last()
                        .copied()
                        .or(body_node)
                        .or(html_node)
                        .unwrap_or(NodeId::DOCUMENT_ROOT);
                    let tid = arena.alloc_node(NodeKind::Text(text), span);
                    arena.append_child(parent, tid);
                }

                HtmlTokenKind::StartTag {
                    name,
                    attrs,
                    self_closing,
                } => {
                    if name == "html" {
                        let root_html = self.ensure_html(&mut arena, &mut open_stack, &mut html_node, span);
                        copy_missing_attrs(&mut arena, root_html, &attrs);
                        continue;
                    }

                    if name == "head" {
                        let hd = self.ensure_head(
                            &mut arena,
                            &mut open_stack,
                            &mut html_node,
                            &mut head_node,
                            span,
                        );
                        copy_missing_attrs(&mut arena, hd, &attrs);
                        if !open_stack.contains(&hd) {
                            open_stack.push(hd);
                        }
                        in_head_phase = true;
                        continue;
                    }

                    if name == "body" {
                        self.ensure_body(
                            &mut arena,
                            &mut open_stack,
                            &mut html_node,
                            &mut head_node,
                            &mut body_node,
                            &mut in_head_phase,
                            span,
                        );
                        if let Some(bd) = body_node {
                            copy_missing_attrs(&mut arena, bd, &attrs);
                        }
                        continue;
                    }

                    // Head-metadata elements before <body> enters
                    if in_head_phase && (is_head_only_tag(&name) || name == "script" || name == "noscript") {
                        let hd = self.ensure_head(
                            &mut arena,
                            &mut open_stack,
                            &mut html_node,
                            &mut head_node,
                            span,
                        );
                        if name == "base" {
                            if let Some(href) = attrs.iter().find(|a| a.name == "href") {
                                if arena.base_url.is_none() && !href.value.trim().is_empty() {
                                    arena.base_url = Some(href.value.trim().to_owned());
                                }
                            }
                        }
                        let el_id = alloc_element_from_token(
                            &mut arena,
                            &name,
                            ElementNamespace::Html,
                            attrs,
                            span,
                        );
                        arena.append_child(hd, el_id);
                        if !self_closing && !is_void_element(&name) {
                            if !open_stack.contains(&hd) {
                                open_stack.push(hd);
                            }
                            open_stack.push(el_id);
                        } else if matches!(name.as_str(), "script" | "style" | "title") {
                            tokenizer.set_content_model(ContentModelFlag::Data, None);
                        }
                        continue;
                    }

                    // Any body-content tag transitions out of head phase into <body>
                    self.ensure_body(
                        &mut arena,
                        &mut open_stack,
                        &mut html_node,
                        &mut head_node,
                        &mut body_node,
                        &mut in_head_phase,
                        span,
                    );

                    self.apply_implicit_auto_close(&arena, &mut open_stack, &name);

                    let current_ns = open_stack
                        .last()
                        .and_then(|&id| arena.element(id))
                        .map(|e| e.namespace)
                        .unwrap_or(ElementNamespace::Html);
                    let ns = match name.as_str() {
                        "svg" => ElementNamespace::Svg,
                        "math" => ElementNamespace::MathMl,
                        _ => current_ns,
                    };

                    // Implicitly synthesize <tbody> if <tr> opened directly inside <table>
                    if name == "tr"
                        && open_stack.last().and_then(|&id| arena.tag_name(id)) == Some("table")
                    {
                        let table_id = *open_stack.last().unwrap_or(&NodeId::DOCUMENT_ROOT);
                        let tbody = arena.alloc_node(
                            NodeKind::Element(ElementData::new("tbody", ElementNamespace::Html)),
                            span,
                        );
                        arena.append_child(table_id, tbody);
                        open_stack.push(tbody);
                    }

                    let parent = open_stack
                        .last()
                        .copied()
                        .or(body_node)
                        .unwrap_or(NodeId::DOCUMENT_ROOT);

                    let el_id = alloc_element_from_token(&mut arena, &name, ns, attrs, span);
                    arena.append_child(parent, el_id);

                    let is_void = ns == ElementNamespace::Html && is_void_element(&name);
                    if !is_void && !self_closing {
                        if open_stack.len() < self.max_nesting_depth {
                            open_stack.push(el_id);
                        }
                    } else if matches!(
                        name.as_str(),
                        "script" | "style" | "title" | "textarea" | "iframe" | "xmp"
                    ) {
                        // Self-closed raw tag (e.g. `<script src="..." />` in XHTML-ish markup):
                        // reset tokenizer back to Data mode so remainder of page isn't swallowed!
                        tokenizer.set_content_model(ContentModelFlag::Data, None);
                    }
                }

                HtmlTokenKind::EndTag { name } => {
                    if name == "head" {
                        pop_up_to_tag(&arena, &mut open_stack, "head", false);
                        in_head_phase = false;
                        continue;
                    }
                    if name == "body" || name == "html" {
                        continue;
                    }
                    if name == "br" {
                        // Stray </br> treated as <br> per HTML5 spec!
                        self.ensure_body(
                            &mut arena,
                            &mut open_stack,
                            &mut html_node,
                            &mut head_node,
                            &mut body_node,
                            &mut in_head_phase,
                            span,
                        );
                        let parent = open_stack
                            .last()
                            .copied()
                            .or(body_node)
                            .unwrap_or(NodeId::DOCUMENT_ROOT);
                        let br = arena.alloc_node(
                            NodeKind::Element(ElementData::new("br", ElementNamespace::Html)),
                            span,
                        );
                        arena.append_child(parent, br);
                        continue;
                    }
                    pop_up_to_tag(&arena, &mut open_stack, &name, true);
                }
            }
        }

        // Ensure minimal <html><head></head><body></body></html> skeleton exists even for empty docs
        let h_id = self.ensure_html(
            &mut arena,
            &mut open_stack,
            &mut html_node,
            SourceSpan::default(),
        );
        if head_node.is_none() {
            let hd = arena.alloc_node(
                NodeKind::Element(ElementData::new("head", ElementNamespace::Html)),
                SourceSpan::default(),
            );
            if let Some(bd) = body_node {
                arena.insert_before(bd, hd);
            } else {
                arena.append_child(h_id, hd);
            }
            head_node = Some(hd);
        }
        let _ = head_node;
        if body_node.is_none() {
            let bd = arena.alloc_node(
                NodeKind::Element(ElementData::new("body", ElementNamespace::Html)),
                SourceSpan::default(),
            );
            arena.append_child(h_id, bd);
        }

        arena
    }

    fn ensure_html(
        &self,
        arena: &mut DomArena,
        open_stack: &mut Vec<NodeId>,
        html_node: &mut Option<NodeId>,
        span: SourceSpan,
    ) -> NodeId {
        if let Some(id) = *html_node {
            return id;
        }
        let id = arena.alloc_node(
            NodeKind::Element(ElementData::new("html", ElementNamespace::Html)),
            span,
        );
        arena.append_child(NodeId::DOCUMENT_ROOT, id);
        *html_node = Some(id);
        if open_stack.is_empty() {
            open_stack.push(id);
        }
        id
    }

    fn ensure_head(
        &self,
        arena: &mut DomArena,
        open_stack: &mut Vec<NodeId>,
        html_node: &mut Option<NodeId>,
        head_node: &mut Option<NodeId>,
        span: SourceSpan,
    ) -> NodeId {
        let h_id = self.ensure_html(arena, open_stack, html_node, span);
        if let Some(hd) = *head_node {
            return hd;
        }
        let hd = arena.alloc_node(
            NodeKind::Element(ElementData::new("head", ElementNamespace::Html)),
            span,
        );
        arena.append_child(h_id, hd);
        *head_node = Some(hd);
        hd
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_body(
        &self,
        arena: &mut DomArena,
        open_stack: &mut Vec<NodeId>,
        html_node: &mut Option<NodeId>,
        head_node: &mut Option<NodeId>,
        body_node: &mut Option<NodeId>,
        in_head_phase: &mut bool,
        span: SourceSpan,
    ) {
        *in_head_phase = false;
        if let Some(bd) = *body_node {
            if !open_stack.contains(&bd) {
                open_stack.retain(|&id| Some(id) == *html_node);
                open_stack.push(bd);
            }
            return;
        }
        let h_id = self.ensure_html(arena, open_stack, html_node, span);
        let _ = self.ensure_head(arena, open_stack, html_node, head_node, span);
        pop_up_to_tag(arena, open_stack, "head", false);

        let bd = arena.alloc_node(
            NodeKind::Element(ElementData::new("body", ElementNamespace::Html)),
            span,
        );
        arena.append_child(h_id, bd);
        *body_node = Some(bd);
        open_stack.retain(|&id| id == h_id);
        open_stack.push(bd);
    }

    fn apply_implicit_auto_close(
        &self,
        arena: &DomArena,
        open_stack: &mut Vec<NodeId>,
        incoming_tag: &str,
    ) {
        if closes_open_p_tag(incoming_tag) {
            pop_if_in_button_scope(arena, open_stack, "p");
        }

        match incoming_tag {
            "li" => {
                for idx in (0..open_stack.len()).rev() {
                    let Some(t) = arena.tag_name(open_stack[idx]) else {
                        continue;
                    };
                    if t == "li" {
                        open_stack.truncate(idx);
                        break;
                    }
                    if matches!(t, "ul" | "ol" | "menu") || is_scope_boundary(t) {
                        break;
                    }
                }
            }
            "dt" | "dd" => {
                for idx in (0..open_stack.len()).rev() {
                    let Some(t) = arena.tag_name(open_stack[idx]) else {
                        continue;
                    };
                    if t == "dt" || t == "dd" {
                        open_stack.truncate(idx);
                        break;
                    }
                    if t == "dl" || is_scope_boundary(t) {
                        break;
                    }
                }
            }
            "option" => {
                if open_stack.last().and_then(|&id| arena.tag_name(id)) == Some("option") {
                    open_stack.pop();
                }
            }
            "optgroup" => {
                if open_stack.last().and_then(|&id| arena.tag_name(id)) == Some("option") {
                    open_stack.pop();
                }
                if open_stack.last().and_then(|&id| arena.tag_name(id)) == Some("optgroup") {
                    open_stack.pop();
                }
            }
            "td" | "th" => {
                pop_within_table_scope(arena, open_stack, &["td", "th"]);
            }
            "tr" => {
                pop_within_table_scope(arena, open_stack, &["td", "th", "tr"]);
            }
            "thead" | "tbody" | "tfoot" => {
                pop_within_table_scope(
                    arena,
                    open_stack,
                    &["td", "th", "tr", "thead", "tbody", "tfoot", "caption", "colgroup"],
                );
            }
            "a" => {
                // Nested <a> inside <a> implicitly closes the active <a>
                for idx in (0..open_stack.len()).rev() {
                    let Some(t) = arena.tag_name(open_stack[idx]) else {
                        continue;
                    };
                    if t == "a" {
                        open_stack.truncate(idx);
                        break;
                    }
                    if is_scope_boundary(t) {
                        break;
                    }
                }
            }
            "button" => {
                pop_if_in_button_scope(arena, open_stack, "button");
            }
            _ => {}
        }
    }
}

fn alloc_element_from_token(
    arena: &mut DomArena,
    name: &str,
    ns: ElementNamespace,
    attrs: Vec<AttributeToken>,
    span: SourceSpan,
) -> NodeId {
    let mut el = ElementData::new(name, ns);
    el.attrs = attrs.into_iter().map(|a| (a.name, a.value)).collect();
    arena.alloc_node(NodeKind::Element(el), span)
}

fn copy_missing_attrs(arena: &mut DomArena, node: NodeId, attrs: &[AttributeToken]) {
    let Some(el) = arena.element_mut(node) else {
        return;
    };
    for attr in attrs {
        if !el.has_attr(&attr.name) {
            el.attrs.push((attr.name.clone(), attr.value.clone()));
        }
    }
}

fn pop_up_to_tag(
    arena: &DomArena,
    open_stack: &mut Vec<NodeId>,
    target_tag: &str,
    respect_scope: bool,
) {
    for idx in (0..open_stack.len()).rev() {
        let Some(t) = arena.tag_name(open_stack[idx]) else {
            continue;
        };
        if t == target_tag {
            open_stack.truncate(idx);
            return;
        }
        if respect_scope && is_scope_boundary(t) && target_tag != t {
            // Do not pop across <table> / <html> / <body> boundaries on stray end tags
            return;
        }
        if matches!(t, "body" | "html") {
            return;
        }
    }
}

fn pop_if_in_button_scope(arena: &DomArena, open_stack: &mut Vec<NodeId>, target: &str) {
    for idx in (0..open_stack.len()).rev() {
        let Some(t) = arena.tag_name(open_stack[idx]) else {
            continue;
        };
        if t == target {
            open_stack.truncate(idx);
            return;
        }
        if is_scope_boundary(t) || t == "button" {
            return;
        }
    }
}

fn pop_within_table_scope(arena: &DomArena, open_stack: &mut Vec<NodeId>, targets: &[&str]) {
    let mut cut = None;
    for idx in (0..open_stack.len()).rev() {
        let Some(t) = arena.tag_name(open_stack[idx]) else {
            continue;
        };
        if targets.contains(&t) {
            cut = Some(idx);
            continue;
        }
        if matches!(t, "table" | "template" | "html") {
            break;
        }
    }
    if let Some(idx) = cut {
        open_stack.truncate(idx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_implicit_skeleton_and_auto_closes_optional_tags() {
        let html = r#"
            <title>Dashboard</title>
            <p>First paragraph
            <p>Second paragraph
            <ul><li>Item 1<li>Item 2</ul>
            <table><tr><td>A<td>B<tr><td>C<td>D</table>
        "#;
        let dom = DomArena::parse(html);
        assert_eq!(dom.title().as_deref(), Some("Dashboard"));

        let body = dom.body_element().expect("synthesized body");
        let paragraphs = dom.elements_by_tag(body, "p");
        assert_eq!(paragraphs.len(), 2);
        assert_eq!(dom.normalized_text(paragraphs[0]), "First paragraph");
        assert_eq!(dom.normalized_text(paragraphs[1]), "Second paragraph");

        let items = dom.elements_by_tag(body, "li");
        assert_eq!(items.len(), 2);
        assert_eq!(dom.children(items[0]).len(), 1);

        let rows = dom.elements_by_tag(body, "tr");
        assert_eq!(rows.len(), 2);
        assert_eq!(dom.elements_by_tag(rows[0], "td").len(), 2);
        assert_eq!(dom.elements_by_tag(rows[1], "td").len(), 2);
    }

    #[test]
    fn supports_subtree_removal_and_inline_styles() {
        let mut dom = DomArena::parse(
            r#"<div id="wrap"><span id="drop" style="Display: NONE !important; color: red">secret</span><b>visible</b></div>"#,
        );
        let drop_id = dom.element_by_id("drop").expect("drop span");
        let styles = dom.element(drop_id).unwrap().inline_styles();
        assert_eq!(styles.get("display").map(String::as_str), Some("none"));

        dom.remove_subtree(drop_id);
        assert!(dom.element_by_id("drop").is_none());
        let wrap = dom.element_by_id("wrap").unwrap();
        assert_eq!(dom.normalized_text(wrap), "visible");
    }
}
