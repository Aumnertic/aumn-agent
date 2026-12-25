//! Set-of-Marks (SoM) Interactive Element Indexer and Browser-Use DOM Distiller.
//!
//! Scans a [`DomArena`] to discover all interactive elements (buttons, links, form controls,
//! ARIA widgets, `<summary>` disclosures, `contenteditable` regions, and scrollable viewports),
//! assigns stable 1-based `[1]..[N]` mark indices, attaches optional layout [`BoundingRect`]
//! geometry and resilient [`SelectorBundle`] locators, and renders compact LLM-ready DOM views.

use std::collections::HashMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::computer_use::a11y::{
    CheckedState, AriaRole, compute_accessible_name, index_explicit_labels, infer_aria_role,
    truncate_label,
};
use crate::computer_use::dom::{collapse_whitespace, DomArena, ElementData, NodeId, NodeKind};
use crate::computer_use::selectors::{SelectorBundle, SelectorGenerator};

/// 2D bounding box in CSS logical viewport pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BoundingRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl BoundingRect {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn center(&self) -> (f64, f64) {
        (self.x + self.width * 0.5, self.y + self.height * 0.5)
    }

    pub fn area(&self) -> f64 {
        self.width.max(0.0) * self.height.max(0.0)
    }

    pub fn is_non_empty(&self) -> bool {
        self.width > 0.5 && self.height > 0.5
    }

    pub fn contains_point(&self, px: f64, py: f64) -> bool {
        px >= self.x
            && px <= self.x + self.width
            && py >= self.y
            && py <= self.y + self.height
    }

    pub fn intersects(&self, other: &Self) -> bool {
        self.x < other.x + other.width
            && self.x + self.width > other.x
            && self.y < other.y + other.height
            && self.y + self.height > other.y
    }

    /// Parse `x,y,width,height` (from `data-bbox` or `data-som-rect` attributes).
    pub fn parse_csv(raw: &str) -> Option<Self> {
        let mut nums = raw
            .split([',', ' '])
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches("px").parse::<f64>().ok());
        let x = nums.next()??;
        let y = nums.next()??;
        let width = nums.next()??;
        let height = nums.next()??;
        if !x.is_finite() || !y.is_finite() || !width.is_finite() || !height.is_finite() {
            return None;
        }
        Some(Self {
            x,
            y,
            width,
            height,
        })
    }
}

/// High-level interaction modality of a marked DOM element.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractiveKind {
    Click,
    NavigationLink,
    TextInput,
    SelectDropdown,
    ToggleCheck,
    RangeSlider,
    FileUpload,
    ContentEditable,
    SummaryDisclosure,
    ScrollableRegion,
}

impl InteractiveKind {
    pub fn action_hint(self) -> &'static str {
        match self {
            Self::Click => "click",
            Self::NavigationLink => "click/navigate",
            Self::TextInput => "type",
            Self::SelectDropdown => "select",
            Self::ToggleCheck => "toggle",
            Self::RangeSlider => "set_value",
            Self::FileUpload => "upload",
            Self::ContentEditable => "edit_rich_text",
            Self::SummaryDisclosure => "expand_collapse",
            Self::ScrollableRegion => "scroll",
        }
    }
}

/// A single indexed interactive element in a [`SomDocument`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SomMark {
    pub mark_id: u32,
    pub dom_node: NodeId,
    pub tag: String,
    pub role: AriaRole,
    pub kind: InteractiveKind,
    pub label: String,
    pub value: Option<String>,
    pub placeholder: Option<String>,
    pub href: Option<String>,
    pub input_type: Option<String>,
    pub name_attr: Option<String>,
    pub disabled: bool,
    pub required: bool,
    pub checked: Option<CheckedState>,
    pub expanded: Option<bool>,
    pub in_viewport: bool,
    pub bbox: Option<BoundingRect>,
    pub selectors: SelectorBundle,
}

impl SomMark {
    /// Render a single Browser-Use style line such as `[1] <button "Submit">` or
    /// `[2] <input type=email "Email Address" value="ada@example.com" required>`.
    pub fn format_compact_line(&self) -> String {
        let mut out = String::with_capacity(96);
        let _ = write!(out, "[{}] <{}", self.mark_id, self.tag);

        if let Some(it) = &self.input_type {
            let _ = write!(out, " type={it}");
        } else if self.role != AriaRole::Generic
            && !tag_implies_obvious_role(&self.tag, self.role)
        {
            let _ = write!(out, " role={}", self.role.as_str());
        }

        if let Some(nm) = &self.name_attr {
            let _ = write!(out, " name={:?}", truncate_label(nm, 32));
        }

        if !self.label.is_empty() {
            let _ = write!(out, " {:?}", truncate_label(&self.label, 80));
        }

        if let Some(val) = &self.value {
            if !val.is_empty() {
                let _ = write!(out, " value={:?}", truncate_label(val, 48));
            }
        } else if let Some(ph) = &self.placeholder {
            if !ph.is_empty() && *ph != self.label {
                let _ = write!(out, " placeholder={:?}", truncate_label(ph, 48));
            }
        }

        if let Some(href) = &self.href {
            if !href.is_empty() && !href.starts_with("javascript:") {
                let _ = write!(out, " href={:?}", truncate_label(href, 60));
            }
        }

        if let Some(chk) = self.checked {
            match chk {
                CheckedState::True => out.push_str(" checked"),
                CheckedState::False => out.push_str(" unchecked"),
                CheckedState::Mixed => out.push_str(" indeterminate"),
            }
        }
        if let Some(exp) = self.expanded {
            out.push_str(if exp { " expanded" } else { " collapsed" });
        }
        if self.required {
            out.push_str(" required");
        }
        if self.disabled {
            out.push_str(" disabled");
        }
        if !self.in_viewport {
            out.push_str(" offscreen");
        }
        out.push('>');
        out
    }
}

fn tag_implies_obvious_role(tag: &str, role: AriaRole) -> bool {
    matches!(
        (tag, role),
        ("button", AriaRole::Button)
            | ("a", AriaRole::Link)
            | ("select", AriaRole::Combobox | AriaRole::Listbox)
            | ("textarea", AriaRole::Textbox)
            | ("summary", AriaRole::Summary)
            | ("input", _)
    )
}

/// Configuration controlling Set-of-Marks indexing and output token budget.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SomConfig {
    pub viewport: Option<BoundingRect>,
    pub include_out_of_viewport: bool,
    pub include_disabled: bool,
    pub include_scrollable_containers: bool,
    pub max_marks: usize,
    pub max_label_chars: usize,
    pub max_distilled_chars: usize,
}

impl Default for SomConfig {
    fn default() -> Self {
        Self {
            viewport: None,
            include_out_of_viewport: true,
            include_disabled: true,
            include_scrollable_containers: true,
            max_marks: 500,
            max_label_chars: 120,
            max_distilled_chars: 32_000,
        }
    }
}

/// Indexed Set-of-Marks snapshot of a web page.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SomDocument {
    pub title: Option<String>,
    pub url: Option<String>,
    pub marks: Vec<SomMark>,
    pub node_to_mark: HashMap<NodeId, u32>,
    pub total_candidates: usize,
    pub truncated: bool,
    pub distilled_view: String,
}

impl SomDocument {
    /// Index a [`DomArena`] using default configuration.
    pub fn from_dom(arena: &DomArena) -> Self {
        SomIndexer::default().index(arena)
    }

    /// Look up a [`SomMark`] by its 1-based `mark_id` (`[1]`, `[2]`, ...).
    pub fn get_mark(&self, mark_id: u32) -> Option<&SomMark> {
        self.marks.iter().find(|m| m.mark_id == mark_id)
    }

    /// Look up the mark covering viewport point `(px, py)` (smallest area bounding box wins).
    pub fn hit_test_point(&self, px: f64, py: f64) -> Option<&SomMark> {
        self.marks
            .iter()
            .filter(|m| m.bbox.is_some_and(|b| b.contains_point(px, py)))
            .min_by(|a, b| {
                let area_a = a.bbox.map_or(f64::INFINITY, |r| r.area());
                let area_b = b.bbox.map_or(f64::INFINITY, |r| r.area());
                area_a.total_cmp(&area_b)
            })
    }

    /// Render only the flat `[1] <...>` catalog of interactive elements.
    pub fn render_mark_catalog(&self) -> String {
        self.marks
            .iter()
            .map(SomMark::format_compact_line)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Indexer constructing a [`SomDocument`] from a [`DomArena`].
#[derive(Debug, Clone, Default)]
pub struct SomIndexer {
    pub config: SomConfig,
    pub external_bboxes: HashMap<NodeId, BoundingRect>,
}

impl SomIndexer {
    pub fn new(config: SomConfig) -> Self {
        Self {
            config,
            external_bboxes: HashMap::new(),
        }
    }

    pub fn with_bboxes(mut self, bboxes: HashMap<NodeId, BoundingRect>) -> Self {
        self.external_bboxes = bboxes;
        self
    }

    pub fn index(&self, arena: &DomArena) -> SomDocument {
        let label_map = index_explicit_labels(arena);
        let sel_builder = SelectorGenerator::new();
        let root = arena.body_element().unwrap_or(NodeId::DOCUMENT_ROOT);

        let mut marks = Vec::new();
        let mut node_to_mark = HashMap::new();
        let mut total_candidates = 0usize;
        let mut truncated = false;

        for nid in arena.descendants(root) {
            let Some(el) = arena.element(nid) else {
                continue;
            };
            if is_hidden_or_non_visual(arena, nid, el) {
                continue;
            }
            let Some((role, kind)) = classify_interactive_element(
                arena,
                nid,
                el,
                self.config.include_scrollable_containers,
            ) else {
                continue;
            };

            // Avoid double-indexing an inner interactive control when a wrapping <label> is just a label,
            // or avoid indexing a generic `[onclick]` wrapper if its sole child is already a `<button>`/`<a>`.
            if is_redundant_interactive_wrapper(arena, nid, el) {
                continue;
            }

            let disabled = is_control_disabled(arena, nid, el);
            if disabled && !self.config.include_disabled {
                continue;
            }

            let bbox = self.resolve_bbox(el, nid);
            if let Some(rect) = bbox {
                if !rect.is_non_empty() {
                    continue;
                }
            }

            let in_viewport = match (self.config.viewport, bbox) {
                (Some(vp), Some(rect)) => vp.intersects(&rect),
                _ => true,
            };
            if !in_viewport && !self.config.include_out_of_viewport {
                continue;
            }

            total_candidates += 1;
            if marks.len() >= self.config.max_marks {
                truncated = true;
                continue;
            }

            let Some(selectors) = sel_builder.generate(arena, nid) else {
                continue;
            };

            let mark_id = (marks.len() + 1) as u32;
            let label = compute_accessible_name(
                arena,
                nid,
                el,
                role,
                &label_map,
                self.config.max_label_chars,
            );
            let value = extract_mark_value(arena, nid, el);
            let placeholder = el
                .get_attr("placeholder")
                .map(collapse_whitespace)
                .filter(|s| !s.is_empty());
            let href = (el.tag == "a" || el.tag == "area")
                .then(|| el.get_attr("href").map(str::to_owned))
                .flatten();
            let input_type = (el.tag == "input").then(|| {
                el.get_attr("type")
                    .unwrap_or("text")
                    .to_ascii_lowercase()
            });
            let name_attr = el
                .get_attr("name")
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let required = el.has_attr("required")
                || el
                    .get_attr("aria-required")
                    .is_some_and(|v| v.eq_ignore_ascii_case("true"));
            let checked = resolve_checked_state(el, role);
            let expanded = el
                .get_attr("aria-expanded")
                .and_then(|v| match v.to_ascii_lowercase().as_str() {
                    "true" => Some(true),
                    "false" => Some(false),
                    _ => None,
                });

            node_to_mark.insert(nid, mark_id);
            marks.push(SomMark {
                mark_id,
                dom_node: nid,
                tag: el.tag.clone(),
                role,
                kind,
                label,
                value,
                placeholder,
                href,
                input_type,
                name_attr,
                disabled,
                required,
                checked,
                expanded,
                in_viewport,
                bbox,
                selectors,
            });
        }

        let distilled_view = self.render_interleaved_view(arena, root, &marks, &node_to_mark);

        SomDocument {
            title: arena.title(),
            url: arena.base_url.clone(),
            marks,
            node_to_mark,
            total_candidates,
            truncated,
            distilled_view,
        }
    }

    fn resolve_bbox(&self, el: &ElementData, nid: NodeId) -> Option<BoundingRect> {
        if let Some(&ext) = self.external_bboxes.get(&nid) {
            return Some(ext);
        }
        el.get_attr("data-bbox")
            .or_else(|| el.get_attr("data-som-rect"))
            .and_then(BoundingRect::parse_csv)
    }

    fn render_interleaved_view(
        &self,
        arena: &DomArena,
        root: NodeId,
        marks: &[SomMark],
        node_to_mark: &HashMap<NodeId, u32>,
    ) -> String {
        let mark_lookup: HashMap<u32, &SomMark> =
            marks.iter().map(|m| (m.mark_id, m)).collect();
        let mut out = String::new();
        if let Some(title) = arena.title() {
            let _ = writeln!(out, "# Page: {title}");
        }
        if let Some(url) = &arena.base_url {
            let _ = writeln!(out, "URL: {url}");
        }
        self.walk_interleaved(
            arena,
            root,
            0,
            node_to_mark,
            &mark_lookup,
            &mut out,
        );
        if out.len() > self.config.max_distilled_chars {
            let mut cut = self.config.max_distilled_chars;
            while !out.is_char_boundary(cut) {
                cut -= 1;
            }
            out.truncate(cut);
            out.push_str("\n... [distilled DOM truncated to budget]");
        }
        out.trim_end().to_owned()
    }

    fn walk_interleaved(
        &self,
        arena: &DomArena,
        nid: NodeId,
        depth: usize,
        node_to_mark: &HashMap<NodeId, u32>,
        mark_lookup: &HashMap<u32, &SomMark>,
        out: &mut String,
    ) {
        if out.len() > self.config.max_distilled_chars {
            return;
        }
        let Some(node) = arena.get(nid) else {
            return;
        };

        if let Some(&mark_id) = node_to_mark.get(&nid) {
            if let Some(mark) = mark_lookup.get(&mark_id) {
                let indent = "  ".repeat(depth.min(10));
                let _ = writeln!(out, "{indent}{}", mark.format_compact_line());
                // For container marks like `<select>` or scrollable regions, only recurse if scrollable
                if mark.kind == InteractiveKind::ScrollableRegion {
                    for cid in arena.children(nid) {
                        self.walk_interleaved(arena, cid, depth + 1, node_to_mark, mark_lookup, out);
                    }
                }
                return;
            }
        }

        match &node.kind {
            NodeKind::Text(raw) => {
                let txt = collapse_whitespace(raw);
                if !txt.is_empty() {
                    let indent = "  ".repeat(depth.min(10));
                    let _ = writeln!(out, "{indent}{txt}");
                }
            }
            NodeKind::Element(el) => {
                if is_hidden_or_non_visual(arena, nid, el) {
                    return;
                }
                let landmark_header = match el.tag.as_str() {
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        let htxt = arena.normalized_text(nid);
                        if !htxt.is_empty() {
                            let indent = "  ".repeat(depth.min(10));
                            let _ = writeln!(out, "{indent}<{}> {htxt}", el.tag);
                        }
                        return;
                    }
                    "main" | "nav" | "header" | "footer" | "aside" | "form" | "dialog"
                    | "table" => Some(el.tag.as_str()),
                    _ => None,
                };

                let next_depth = if let Some(lm) = landmark_header {
                    let indent = "  ".repeat(depth.min(10));
                    if let Some(aria) = el.get_attr("aria-label").filter(|s| !s.is_empty()) {
                        let _ = writeln!(out, "{indent}[{lm} {:?}]", truncate_label(aria, 48));
                    } else {
                        let _ = writeln!(out, "{indent}[{lm}]");
                    }
                    depth + 1
                } else {
                    depth
                };

                for cid in arena.children(nid) {
                    self.walk_interleaved(arena, cid, next_depth, node_to_mark, mark_lookup, out);
                }
            }
            _ => {
                for cid in arena.children(nid) {
                    self.walk_interleaved(arena, cid, depth, node_to_mark, mark_lookup, out);
                }
            }
        }
    }
}

fn classify_interactive_element(
    arena: &DomArena,
    nid: NodeId,
    el: &ElementData,
    allow_scrollable: bool,
) -> Option<(AriaRole, InteractiveKind)> {
    let (role, _) = infer_aria_role(arena, nid, el);

    match el.tag.as_str() {
        "button" => return Some((role, InteractiveKind::Click)),
        "a" | "area" if el.has_attr("href") => return Some((role, InteractiveKind::NavigationLink)),
        "select" => return Some((role, InteractiveKind::SelectDropdown)),
        "textarea" => return Some((role, InteractiveKind::TextInput)),
        "summary" => return Some((role, InteractiveKind::SummaryDisclosure)),
        "input" => {
            let kind = el.get_attr("type").unwrap_or("text").to_ascii_lowercase();
            return match kind.as_str() {
                "hidden" => None,
                "checkbox" | "radio" => Some((role, InteractiveKind::ToggleCheck)),
                "button" | "submit" | "reset" | "image" => Some((role, InteractiveKind::Click)),
                "range" => Some((role, InteractiveKind::RangeSlider)),
                "file" => Some((role, InteractiveKind::FileUpload)),
                _ => Some((role, InteractiveKind::TextInput)),
            };
        }
        _ => {}
    }

    // Contenteditable regions
    if el
        .get_attr("contenteditable")
        .is_some_and(|v| v.is_empty() || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("plaintext-only"))
    {
        return Some((AriaRole::Textbox, InteractiveKind::ContentEditable));
    }

    // Explicit interactive ARIA widget roles
    match role {
        AriaRole::Button
        | AriaRole::MenuItem
        | AriaRole::Tab
        | AriaRole::TreeItem => return Some((role, InteractiveKind::Click)),
        AriaRole::Link => return Some((role, InteractiveKind::NavigationLink)),
        AriaRole::Textbox | AriaRole::Searchbox | AriaRole::Spinbutton => {
            return Some((role, InteractiveKind::TextInput));
        }
        AriaRole::Checkbox
        | AriaRole::Radio
        | AriaRole::Switch
        | AriaRole::MenuItemCheckbox
        | AriaRole::MenuItemRadio => return Some((role, InteractiveKind::ToggleCheck)),
        AriaRole::Combobox | AriaRole::Listbox => {
            return Some((role, InteractiveKind::SelectDropdown));
        }
        AriaRole::Option => {
            // Index standalone ARIA options when not inside native <select>
            let inside_native_select = arena
                .ancestors(nid)
                .into_iter()
                .any(|aid| arena.tag_name(aid) == Some("select"));
            if !inside_native_select {
                return Some((role, InteractiveKind::Click));
            }
        }
        AriaRole::Slider => return Some((role, InteractiveKind::RangeSlider)),
        _ => {}
    }

    // Explicit onclick / keyboard focusable custom clickable widgets
    if el.has_attr("onclick")
        || el
            .get_attr("tabindex")
            .and_then(|t| t.trim().parse::<i32>().ok())
            .is_some_and(|idx| idx >= 0)
        || el.inline_styles().get("cursor").map(String::as_str) == Some("pointer")
    {
        return Some((AriaRole::Button, InteractiveKind::Click));
    }

    if allow_scrollable {
        let styles = el.inline_styles();
        let ov = styles
            .get("overflow")
            .or_else(|| styles.get("overflow-y"))
            .map(String::as_str);
        if matches!(ov, Some("auto" | "scroll")) {
            return Some((role, InteractiveKind::ScrollableRegion));
        }
    }

    None
}

fn is_redundant_interactive_wrapper(arena: &DomArena, nid: NodeId, el: &ElementData) -> bool {
    if !matches!(el.tag.as_str(), "div" | "span" | "label") {
        return false;
    }
    // A <label> wrapping an <input>/<select>/<textarea> shouldn't consume a duplicate mark
    if el.tag == "label" {
        return arena.descendants(nid).into_iter().any(|d| {
            matches!(
                arena.tag_name(d),
                Some("input" | "select" | "textarea" | "button")
            )
        });
    }
    false
}

fn is_hidden_or_non_visual(arena: &DomArena, nid: NodeId, el: &ElementData) -> bool {
    if matches!(
        el.tag.as_str(),
        "head" | "script" | "style" | "noscript" | "template" | "meta" | "link"
    ) {
        return true;
    }
    let check_el = |e: &ElementData| -> bool {
        if e.has_attr("hidden")
            || e.get_attr("aria-hidden")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
        {
            return true;
        }
        let st = e.inline_styles();
        st.get("display").map(String::as_str) == Some("none")
            || st.get("visibility").map(String::as_str) == Some("hidden")
    };
    if check_el(el) {
        return true;
    }
    arena
        .ancestors(nid)
        .into_iter()
        .any(|aid| arena.element(aid).is_some_and(check_el))
}

fn is_control_disabled(arena: &DomArena, nid: NodeId, el: &ElementData) -> bool {
    if el.has_attr("disabled")
        || el
            .get_attr("aria-disabled")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        return true;
    }
    arena.ancestors(nid).into_iter().any(|aid| {
        arena
            .element(aid)
            .is_some_and(|ae| ae.tag == "fieldset" && ae.has_attr("disabled"))
    })
}

fn extract_mark_value(arena: &DomArena, nid: NodeId, el: &ElementData) -> Option<String> {
    match el.tag.as_str() {
        "input" => {
            let kind = el.get_attr("type").unwrap_or("text").to_ascii_lowercase();
            if matches!(
                kind.as_str(),
                "button" | "submit" | "reset" | "checkbox" | "radio" | "hidden"
            ) {
                return None;
            }
            if kind == "password" {
                return el
                    .get_attr("value")
                    .filter(|v| !v.is_empty())
                    .map(|_| "••••••••".to_owned());
            }
            el.get_attr("value")
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        }
        "textarea" => {
            let txt = collapse_whitespace(&arena.inner_text_raw(nid));
            (!txt.is_empty()).then_some(txt)
        }
        "select" => {
            let opts = arena.elements_by_tag(nid, "option");
            let sel = opts
                .iter()
                .copied()
                .find(|&oid| arena.element(oid).is_some_and(|oe| oe.has_attr("selected")))
                .or_else(|| opts.first().copied())?;
            let txt = arena.normalized_text(sel);
            (!txt.is_empty()).then_some(txt)
        }
        _ => None,
    }
}

fn resolve_checked_state(el: &ElementData, role: AriaRole) -> Option<CheckedState> {
    if let Some(ac) = el.get_attr("aria-checked") {
        return match ac.to_ascii_lowercase().as_str() {
            "true" => Some(CheckedState::True),
            "false" => Some(CheckedState::False),
            "mixed" => Some(CheckedState::Mixed),
            _ => None,
        };
    }
    if matches!(role, AriaRole::Checkbox | AriaRole::Radio | AriaRole::Switch) {
        Some(if el.has_attr("checked") {
            CheckedState::True
        } else {
            CheckedState::False
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexes_interactive_elements_with_set_of_marks_and_hit_testing() {
        let html = r#"
            <html>
              <head><title>Issue Tracker</title></head>
              <body>
                <nav><a href="/issues" data-bbox="10,10,80,30">Issues</a></nav>
                <main>
                  <h1>Create New Issue</h1>
                  <form>
                    <label for="title-in">Issue Title</label>
                    <input id="title-in" name="title" type="text" placeholder="Short summary" required data-bbox="20,60,300,36" />
                    <select name="priority" aria-label="Priority" data-bbox="20,110,140,36">
                      <option value="p2">Medium</option>
                      <option value="p0" selected>Critical</option>
                    </select>
                    <button type="submit" data-bbox="20,160,120,40">Submit Issue</button>
                  </form>
                </main>
              </body>
            </html>
        "#;
        let dom = DomArena::parse_with_url(html, "https://tracker.example/new");
        let som = SomDocument::from_dom(&dom);

        assert_eq!(som.marks.len(), 4);
        assert_eq!(som.marks[0].mark_id, 1);
        assert_eq!(som.marks[0].label, "Issues");
        assert_eq!(som.marks[1].label, "Issue Title");
        assert!(som.marks[1].required);
        assert_eq!(som.marks[2].value.as_deref(), Some("Critical"));
        assert_eq!(som.marks[3].format_compact_line(), "[4] <button \"Submit Issue\">");

        let hit = som.hit_test_point(50.0, 175.0).expect("hit submit button");
        assert_eq!(hit.mark_id, 4);
        assert!(som.distilled_view.contains("[4] <button \"Submit Issue\">"));
    }
}
