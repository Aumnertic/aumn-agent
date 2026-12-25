//! Browser-Use style WAI-ARIA Accessibility Tree builder and outline renderer.
//!
//! Maps HTML5 elements and explicit `role="..."` / `aria-*` attributes into a compact,
//! hierarchical [`A11yTree`]. Implements accessible name and description resolution
//! (`aria-labelledby`, `aria-label`, `<label for="...">`, wrapping `<label>`, `<legend>`,
//! `alt`, `placeholder`, `title`, and name-from-content rules) while collapsing redundant
//! generic wrapper containers.

use std::collections::HashMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::computer_use::dom::{collapse_whitespace, DomArena, ElementData, NodeId, NodeKind};

/// Canonical WAI-ARIA 1.2 role taxonomy used for LLM accessibility distillation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AriaRole {
    Document,
    Main,
    Navigation,
    Banner,
    ContentInfo,
    Complementary,
    Search,
    Region,
    Form,
    Article,
    Section,
    Heading,
    Paragraph,
    Blockquote,
    Code,
    Button,
    Link,
    Textbox,
    Searchbox,
    Spinbutton,
    Checkbox,
    Radio,
    Switch,
    Combobox,
    Listbox,
    Option,
    Menu,
    MenuBar,
    MenuItem,
    MenuItemCheckbox,
    MenuItemRadio,
    TabList,
    Tab,
    TabPanel,
    Dialog,
    AlertDialog,
    Alert,
    Status,
    Log,
    ProgressBar,
    Slider,
    Table,
    RowGroup,
    Row,
    ColumnHeader,
    RowHeader,
    Cell,
    List,
    ListItem,
    DefinitionList,
    Term,
    Definition,
    Figure,
    Img,
    Group,
    Summary,
    Separator,
    Tooltip,
    Tree,
    TreeItem,
    Iframe,
    StaticText,
    Generic,
    Presentation,
}

impl AriaRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Document => "document",
            Self::Main => "main",
            Self::Navigation => "navigation",
            Self::Banner => "banner",
            Self::ContentInfo => "contentinfo",
            Self::Complementary => "complementary",
            Self::Search => "search",
            Self::Region => "region",
            Self::Form => "form",
            Self::Article => "article",
            Self::Section => "section",
            Self::Heading => "heading",
            Self::Paragraph => "paragraph",
            Self::Blockquote => "blockquote",
            Self::Code => "code",
            Self::Button => "button",
            Self::Link => "link",
            Self::Textbox => "textbox",
            Self::Searchbox => "searchbox",
            Self::Spinbutton => "spinbutton",
            Self::Checkbox => "checkbox",
            Self::Radio => "radio",
            Self::Switch => "switch",
            Self::Combobox => "combobox",
            Self::Listbox => "listbox",
            Self::Option => "option",
            Self::Menu => "menu",
            Self::MenuBar => "menubar",
            Self::MenuItem => "menuitem",
            Self::MenuItemCheckbox => "menuitemcheckbox",
            Self::MenuItemRadio => "menuitemradio",
            Self::TabList => "tablist",
            Self::Tab => "tab",
            Self::TabPanel => "tabpanel",
            Self::Dialog => "dialog",
            Self::AlertDialog => "alertdialog",
            Self::Alert => "alert",
            Self::Status => "status",
            Self::Log => "log",
            Self::ProgressBar => "progressbar",
            Self::Slider => "slider",
            Self::Table => "table",
            Self::RowGroup => "rowgroup",
            Self::Row => "row",
            Self::ColumnHeader => "columnheader",
            Self::RowHeader => "rowheader",
            Self::Cell => "cell",
            Self::List => "list",
            Self::ListItem => "listitem",
            Self::DefinitionList => "definitionlist",
            Self::Term => "term",
            Self::Definition => "definition",
            Self::Figure => "figure",
            Self::Img => "img",
            Self::Group => "group",
            Self::Summary => "summary",
            Self::Separator => "separator",
            Self::Tooltip => "tooltip",
            Self::Tree => "tree",
            Self::TreeItem => "treeitem",
            Self::Iframe => "iframe",
            Self::StaticText => "text",
            Self::Generic => "generic",
            Self::Presentation => "presentation",
        }
    }

    /// Parse an explicit `role="..."` attribute token list (first recognized WAI-ARIA role wins).
    pub fn from_role_attr(raw: &str) -> Option<Self> {
        for token in raw.split_ascii_whitespace() {
            let role = match token.to_ascii_lowercase().as_str() {
                "document" | "application" => Some(Self::Document),
                "main" => Some(Self::Main),
                "navigation" => Some(Self::Navigation),
                "banner" => Some(Self::Banner),
                "contentinfo" => Some(Self::ContentInfo),
                "complementary" => Some(Self::Complementary),
                "search" => Some(Self::Search),
                "region" => Some(Self::Region),
                "form" => Some(Self::Form),
                "article" => Some(Self::Article),
                "heading" => Some(Self::Heading),
                "button" => Some(Self::Button),
                "link" => Some(Self::Link),
                "textbox" => Some(Self::Textbox),
                "searchbox" => Some(Self::Searchbox),
                "spinbutton" => Some(Self::Spinbutton),
                "checkbox" => Some(Self::Checkbox),
                "radio" => Some(Self::Radio),
                "switch" => Some(Self::Switch),
                "combobox" => Some(Self::Combobox),
                "listbox" => Some(Self::Listbox),
                "option" => Some(Self::Option),
                "menu" => Some(Self::Menu),
                "menubar" => Some(Self::MenuBar),
                "menuitem" => Some(Self::MenuItem),
                "menuitemcheckbox" => Some(Self::MenuItemCheckbox),
                "menuitemradio" => Some(Self::MenuItemRadio),
                "tablist" => Some(Self::TabList),
                "tab" => Some(Self::Tab),
                "tabpanel" => Some(Self::TabPanel),
                "dialog" => Some(Self::Dialog),
                "alertdialog" => Some(Self::AlertDialog),
                "alert" => Some(Self::Alert),
                "status" => Some(Self::Status),
                "log" => Some(Self::Log),
                "progressbar" => Some(Self::ProgressBar),
                "slider" => Some(Self::Slider),
                "table" | "grid" | "treegrid" => Some(Self::Table),
                "rowgroup" => Some(Self::RowGroup),
                "row" => Some(Self::Row),
                "columnheader" => Some(Self::ColumnHeader),
                "rowheader" => Some(Self::RowHeader),
                "cell" | "gridcell" => Some(Self::Cell),
                "list" => Some(Self::List),
                "listitem" => Some(Self::ListItem),
                "img" | "image" => Some(Self::Img),
                "figure" => Some(Self::Figure),
                "group" | "radiogroup" | "toolbar" => Some(Self::Group),
                "separator" => Some(Self::Separator),
                "tooltip" => Some(Self::Tooltip),
                "tree" => Some(Self::Tree),
                "treeitem" => Some(Self::TreeItem),
                "none" | "presentation" => Some(Self::Presentation),
                "generic" => Some(Self::Generic),
                _ => None,
            };
            if role.is_some() {
                return role;
            }
        }
        None
    }

    /// Whether this role derives its accessible name from descendant text content when unlabeled.
    pub fn supports_name_from_content(self) -> bool {
        matches!(
            self,
            Self::Button
                | Self::Link
                | Self::Heading
                | Self::Option
                | Self::MenuItem
                | Self::MenuItemCheckbox
                | Self::MenuItemRadio
                | Self::Tab
                | Self::ColumnHeader
                | Self::RowHeader
                | Self::Cell
                | Self::Summary
                | Self::Tooltip
                | Self::TreeItem
                | Self::Term
        )
    }

    pub fn is_interactive_widget(self) -> bool {
        matches!(
            self,
            Self::Button
                | Self::Link
                | Self::Textbox
                | Self::Searchbox
                | Self::Spinbutton
                | Self::Checkbox
                | Self::Radio
                | Self::Switch
                | Self::Combobox
                | Self::Listbox
                | Self::Option
                | Self::MenuItem
                | Self::MenuItemCheckbox
                | Self::MenuItemRadio
                | Self::Tab
                | Self::Slider
                | Self::Summary
                | Self::TreeItem
        )
    }
}

/// Tri-state checked value for checkboxes, switches, and menu items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckedState {
    True,
    False,
    Mixed,
}

/// State & property bag attached to an [`A11yNode`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct A11yStates {
    pub level: Option<u8>,
    pub disabled: bool,
    pub readonly: bool,
    pub required: bool,
    pub invalid: bool,
    pub modal: bool,
    pub checked: Option<CheckedState>,
    pub expanded: Option<bool>,
    pub selected: Option<bool>,
    pub pressed: Option<bool>,
    pub live: Option<String>,
}

impl A11yStates {
    pub fn is_empty(&self) -> bool {
        self.level.is_none()
            && !self.disabled
            && !self.readonly
            && !self.required
            && !self.invalid
            && !self.modal
            && self.checked.is_none()
            && self.expanded.is_none()
            && self.selected.is_none()
            && self.pressed.is_none()
            && self.live.is_none()
    }
}

/// A distilled node inside an [`A11yTree`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct A11yNode {
    pub a11y_id: usize,
    pub dom_node: NodeId,
    pub role: AriaRole,
    pub name: String,
    pub description: Option<String>,
    pub value: Option<String>,
    pub placeholder: Option<String>,
    pub href: Option<String>,
    pub states: A11yStates,
    pub mark_id: Option<u32>,
    pub children: Vec<A11yNode>,
}

/// Complete distilled Accessibility Tree for a document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct A11yTree {
    pub title: Option<String>,
    pub url: Option<String>,
    pub root: A11yNode,
    pub total_nodes: usize,
}

impl A11yTree {
    /// Build an accessibility tree from a [`DomArena`].
    pub fn from_dom(arena: &DomArena) -> Self {
        A11yTreeBuilder::default().build(arena, &HashMap::new())
    }

    /// Build an accessibility tree annotated with Set-of-Marks `[mark_id]` indices.
    pub fn from_dom_with_marks(arena: &DomArena, node_to_mark: &HashMap<NodeId, u32>) -> Self {
        A11yTreeBuilder::default().build(arena, node_to_mark)
    }

    /// Render a compact, indented accessibility snapshot suitable for LLM prompts.
    pub fn render_outline(&self, max_lines: usize) -> String {
        let mut lines = Vec::new();
        if let Some(title) = &self.title {
            lines.push(format!("Page Title: {title}"));
        }
        if let Some(url) = &self.url {
            lines.push(format!("URL: {url}"));
        }
        self.format_node_lines(&self.root, 0, max_lines, &mut lines);
        lines.join("\n")
    }

    fn format_node_lines(
        &self,
        node: &A11yNode,
        depth: usize,
        max_lines: usize,
        lines: &mut Vec<String>,
    ) {
        if lines.len() >= max_lines {
            return;
        }
        let skip_self = depth == 0 && node.role == AriaRole::Document && node.name.is_empty();
        let child_depth = if skip_self { depth } else { depth + 1 };

        if !skip_self {
            let indent = "  ".repeat(depth);
            let mut line = String::with_capacity(64);
            line.push_str(&indent);
            if let Some(mark) = node.mark_id {
                let _ = write!(line, "[{mark}] ");
            }
            line.push_str(node.role.as_str());
            if let Some(lvl) = node.states.level {
                let _ = write!(line, "(h{lvl})");
            }
            if !node.name.is_empty() {
                let _ = write!(line, " {:?}", truncate_label(&node.name, 120));
            }
            if let Some(val) = &node.value {
                if !val.is_empty() && Some(val.as_str()) != Some(node.name.as_str()) {
                    let _ = write!(line, " value={:?}", truncate_label(val, 64));
                }
            }
            if let Some(ph) = &node.placeholder {
                if !ph.is_empty() && node.name != *ph {
                    let _ = write!(line, " placeholder={:?}", truncate_label(ph, 48));
                }
            }
            append_state_badges(&node.states, &mut line);
            lines.push(line);
        }

        for child in &node.children {
            if lines.len() >= max_lines {
                lines.push("  ... [accessibility tree truncated]".to_owned());
                break;
            }
            self.format_node_lines(child, child_depth, max_lines, lines);
        }
    }
}

fn append_state_badges(states: &A11yStates, out: &mut String) {
    if let Some(chk) = states.checked {
        match chk {
            CheckedState::True => out.push_str(" [checked]"),
            CheckedState::False => out.push_str(" [unchecked]"),
            CheckedState::Mixed => out.push_str(" [mixed]"),
        }
    }
    if let Some(exp) = states.expanded {
        out.push_str(if exp { " [expanded]" } else { " [collapsed]" });
    }
    if states.selected == Some(true) {
        out.push_str(" [selected]");
    }
    if states.pressed == Some(true) {
        out.push_str(" [pressed]");
    }
    if states.required {
        out.push_str(" [required]");
    }
    if states.invalid {
        out.push_str(" [invalid]");
    }
    if states.readonly {
        out.push_str(" [readonly]");
    }
    if states.disabled {
        out.push_str(" [disabled]");
    }
    if states.modal {
        out.push_str(" [modal]");
    }
}

/// Builder configuring accessibility tree distillation.
#[derive(Debug, Clone)]
pub struct A11yTreeBuilder {
    pub flatten_generic_containers: bool,
    pub include_static_text_leaves: bool,
    pub max_name_chars: usize,
}

impl Default for A11yTreeBuilder {
    fn default() -> Self {
        Self {
            flatten_generic_containers: true,
            include_static_text_leaves: true,
            max_name_chars: 180,
        }
    }
}

impl A11yTreeBuilder {
    pub fn build(&self, arena: &DomArena, node_to_mark: &HashMap<NodeId, u32>) -> A11yTree {
        let label_for_map = index_explicit_labels(arena);
        let entry = arena.body_element().unwrap_or(NodeId::DOCUMENT_ROOT);
        let mut next_id = 1usize;

        let children = self.build_children(arena, entry, &label_for_map, node_to_mark, &mut next_id);
        let title = arena.title();
        let root = A11yNode {
            a11y_id: 0,
            dom_node: entry,
            role: AriaRole::Document,
            name: title.clone().unwrap_or_default(),
            description: None,
            value: None,
            placeholder: None,
            href: None,
            states: A11yStates::default(),
            mark_id: None,
            children,
        };

        A11yTree {
            title,
            url: arena.base_url.clone(),
            root,
            total_nodes: next_id,
        }
    }

    fn build_children(
        &self,
        arena: &DomArena,
        parent: NodeId,
        label_for_map: &HashMap<String, String>,
        node_to_mark: &HashMap<NodeId, u32>,
        next_id: &mut usize,
    ) -> Vec<A11yNode> {
        let mut out = Vec::new();
        for cid in arena.children(parent) {
            self.visit_node(arena, cid, label_for_map, node_to_mark, next_id, &mut out);
        }
        out
    }

    fn visit_node(
        &self,
        arena: &DomArena,
        nid: NodeId,
        label_for_map: &HashMap<String, String>,
        node_to_mark: &HashMap<NodeId, u32>,
        next_id: &mut usize,
        out: &mut Vec<A11yNode>,
    ) {
        let Some(dom_node) = arena.get(nid) else {
            return;
        };

        match &dom_node.kind {
            NodeKind::Text(raw) => {
                if !self.include_static_text_leaves {
                    return;
                }
                let text = collapse_whitespace(raw);
                if text.is_empty() {
                    return;
                }
                let id = *next_id;
                *next_id += 1;
                out.push(A11yNode {
                    a11y_id: id,
                    dom_node: nid,
                    role: AriaRole::StaticText,
                    name: truncate_label(&text, self.max_name_chars * 2),
                    description: None,
                    value: None,
                    placeholder: None,
                    href: None,
                    states: A11yStates::default(),
                    mark_id: None,
                    children: Vec::new(),
                });
            }
            NodeKind::Element(el) => {
                if is_excluded_from_a11y(el) {
                    return;
                }

                let (role, implicit_level) = infer_aria_role(arena, nid, el);
                let mark_id = node_to_mark.get(&nid).copied();
                let states = extract_a11y_states(arena, nid, el, role, implicit_level);
                let name = compute_accessible_name(arena, nid, el, role, label_for_map, self.max_name_chars);
                let description = compute_accessible_description(arena, el, self.max_name_chars);
                let value = extract_control_value(arena, nid, el, role);
                let placeholder = el
                    .get_attr("placeholder")
                    .map(collapse_whitespace)
                    .filter(|s| !s.is_empty());
                let href = (el.tag == "a")
                    .then(|| el.get_attr("href").map(str::to_owned))
                    .flatten();

                // Presentation / flattened generic wrapper with no mark, name, or states
                if role == AriaRole::Presentation
                    || (self.flatten_generic_containers
                        && role == AriaRole::Generic
                        && mark_id.is_none()
                        && name.is_empty()
                        && states.is_empty())
                {
                    for child_id in arena.children(nid) {
                        self.visit_node(arena, child_id, label_for_map, node_to_mark, next_id, out);
                    }
                    return;
                }

                // Leaf roles whose children were already folded into `name` (e.g. button, heading, option)
                let suppress_redundant_text_kids = role.supports_name_from_content()
                    && !name.is_empty()
                    && arena
                        .descendants(nid)
                        .into_iter()
                        .all(|d| arena.element(d).is_none_or(|de| !infer_aria_role(arena, d, de).0.is_interactive_widget()));

                let children = if suppress_redundant_text_kids || matches!(el.tag.as_str(), "select" | "textarea") {
                    if el.tag == "select" {
                        // Keep <option> children for combobox/listbox visibility
                        self.build_children(arena, nid, label_for_map, node_to_mark, next_id)
                    } else {
                        Vec::new()
                    }
                } else {
                    self.build_children(arena, nid, label_for_map, node_to_mark, next_id)
                };

                let id = *next_id;
                *next_id += 1;
                out.push(A11yNode {
                    a11y_id: id,
                    dom_node: nid,
                    role,
                    name,
                    description,
                    value,
                    placeholder,
                    href,
                    states,
                    mark_id,
                    children,
                });
            }
            _ => {}
        }
    }
}

fn is_excluded_from_a11y(el: &ElementData) -> bool {
    if matches!(
        el.tag.as_str(),
        "head" | "script" | "style" | "noscript" | "template" | "meta" | "link" | "base"
    ) {
        return true;
    }
    if el.tag == "input"
        && el
            .get_attr("type")
            .is_some_and(|t| t.eq_ignore_ascii_case("hidden"))
    {
        return true;
    }
    if el.has_attr("hidden")
        || el
            .get_attr("aria-hidden")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
    {
        return true;
    }
    let styles = el.inline_styles();
    styles.get("display").map(String::as_str) == Some("none")
        || styles.get("visibility").map(String::as_str) == Some("hidden")
}

/// Infer WAI-ARIA role and optional heading level from an element's tag, attributes, and context.
pub fn infer_aria_role(arena: &DomArena, nid: NodeId, el: &ElementData) -> (AriaRole, Option<u8>) {
    if let Some(role_attr) = el.get_attr("role") {
        if let Some(explicit) = AriaRole::from_role_attr(role_attr) {
            let lvl = el
                .get_attr("aria-level")
                .and_then(|v| v.parse::<u8>().ok());
            return (explicit, lvl);
        }
    }

    match el.tag.as_str() {
        "main" => (AriaRole::Main, None),
        "nav" => (AriaRole::Navigation, None),
        "aside" => (AriaRole::Complementary, None),
        "search" => (AriaRole::Search, None),
        "header" => {
            let in_sectioning = arena.ancestors(nid).into_iter().any(|aid| {
                matches!(
                    arena.tag_name(aid),
                    Some("article" | "aside" | "main" | "nav" | "section")
                )
            });
            (
                if in_sectioning {
                    AriaRole::Generic
                } else {
                    AriaRole::Banner
                },
                None,
            )
        }
        "footer" => {
            let in_sectioning = arena.ancestors(nid).into_iter().any(|aid| {
                matches!(
                    arena.tag_name(aid),
                    Some("article" | "aside" | "main" | "nav" | "section")
                )
            });
            (
                if in_sectioning {
                    AriaRole::Generic
                } else {
                    AriaRole::ContentInfo
                },
                None,
            )
        }
        "article" => (AriaRole::Article, None),
        "section" => {
            if el.has_attr("aria-label") || el.has_attr("aria-labelledby") {
                (AriaRole::Region, None)
            } else {
                (AriaRole::Section, None)
            }
        }
        "form" => (AriaRole::Form, None),
        "h1" => (AriaRole::Heading, Some(1)),
        "h2" => (AriaRole::Heading, Some(2)),
        "h3" => (AriaRole::Heading, Some(3)),
        "h4" => (AriaRole::Heading, Some(4)),
        "h5" => (AriaRole::Heading, Some(5)),
        "h6" => (AriaRole::Heading, Some(6)),
        "p" => (AriaRole::Paragraph, None),
        "blockquote" => (AriaRole::Blockquote, None),
        "pre" | "code" => (AriaRole::Code, None),
        "a" | "area" if el.has_attr("href") => (AriaRole::Link, None),
        "button" => (AriaRole::Button, None),
        "summary" => (AriaRole::Summary, None),
        "textarea" => (AriaRole::Textbox, None),
        "select" => {
            let is_listbox = el.has_attr("multiple")
                || el
                    .get_attr("size")
                    .and_then(|s| s.parse::<u32>().ok())
                    .is_some_and(|sz| sz > 1);
            (
                if is_listbox {
                    AriaRole::Listbox
                } else {
                    AriaRole::Combobox
                },
                None,
            )
        }
        "option" => (AriaRole::Option, None),
        "input" => {
            let kind = el
                .get_attr("type")
                .unwrap_or("text")
                .to_ascii_lowercase();
            let role = match kind.as_str() {
                "button" | "submit" | "reset" | "image" => AriaRole::Button,
                "checkbox" => AriaRole::Checkbox,
                "radio" => AriaRole::Radio,
                "range" => AriaRole::Slider,
                "number" => AriaRole::Spinbutton,
                "search" => AriaRole::Searchbox,
                _ => AriaRole::Textbox,
            };
            (role, None)
        }
        "dialog" => (AriaRole::Dialog, None),
        "progress" => (AriaRole::ProgressBar, None),
        "output" => (AriaRole::Status, None),
        "table" => (AriaRole::Table, None),
        "thead" | "tbody" | "tfoot" => (AriaRole::RowGroup, None),
        "tr" => (AriaRole::Row, None),
        "th" => {
            if el.get_attr("scope") == Some("row") {
                (AriaRole::RowHeader, None)
            } else {
                (AriaRole::ColumnHeader, None)
            }
        }
        "td" => (AriaRole::Cell, None),
        "ul" | "ol" | "menu" => (AriaRole::List, None),
        "li" => (AriaRole::ListItem, None),
        "dl" => (AriaRole::DefinitionList, None),
        "dt" => (AriaRole::Term, None),
        "dd" => (AriaRole::Definition, None),
        "figure" => (AriaRole::Figure, None),
        "img" | "svg" => (AriaRole::Img, None),
        "fieldset" | "details" | "optgroup" => (AriaRole::Group, None),
        "hr" => (AriaRole::Separator, None),
        "iframe" => (AriaRole::Iframe, None),
        _ => (AriaRole::Generic, None),
    }
}

/// Map `id -> normalized label text` for all `<label for="id">` elements in `arena`.
pub fn index_explicit_labels(arena: &DomArena) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for lid in arena.elements_by_tag(NodeId::DOCUMENT_ROOT, "label") {
        let Some(el) = arena.element(lid) else {
            continue;
        };
        let Some(target_id) = el.get_attr("for").map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let txt = arena.normalized_text(lid);
        if !txt.is_empty() {
            map.insert(target_id.to_owned(), txt);
        }
    }
    map
}

/// Compute accessible name for `nid` per WAI-ARIA Accessible Name Computation priority order.
pub fn compute_accessible_name(
    arena: &DomArena,
    nid: NodeId,
    el: &ElementData,
    role: AriaRole,
    label_for_map: &HashMap<String, String>,
    max_chars: usize,
) -> String {
    // 1. aria-labelledby (space-separated ID list)
    if let Some(ids) = el.get_attr("aria-labelledby") {
        let mut parts = Vec::new();
        for ref_id in ids.split_ascii_whitespace() {
            if let Some(ref_node) = arena.element_by_id(ref_id) {
                let txt = arena.normalized_text(ref_node);
                if !txt.is_empty() {
                    parts.push(txt);
                }
            }
        }
        if !parts.is_empty() {
            return truncate_label(&parts.join(" "), max_chars);
        }
    }

    // 2. aria-label
    if let Some(label) = el.get_attr("aria-label") {
        let norm = collapse_whitespace(label);
        if !norm.is_empty() {
            return truncate_label(&norm, max_chars);
        }
    }

    // 3. Explicit <label for="id"> or wrapping <label> for form controls
    if matches!(el.tag.as_str(), "input" | "select" | "textarea" | "output" | "progress") {
        if let Some(id) = el.id() {
            if let Some(lbl) = label_for_map.get(id) {
                return truncate_label(lbl, max_chars);
            }
        }
        // Check ancestor <label>
        for anc in arena.ancestors(nid) {
            if arena.tag_name(anc) == Some("label") {
                let lbl = extract_label_text_excluding_control(arena, anc, nid);
                if !lbl.is_empty() {
                    return truncate_label(&lbl, max_chars);
                }
            }
        }
    }

    // 4. Tag-specific native labeling attributes
    match el.tag.as_str() {
        "img" | "area" => {
            if let Some(alt) = el.get_attr("alt") {
                let norm = collapse_whitespace(alt);
                if !norm.is_empty() {
                    return truncate_label(&norm, max_chars);
                }
            }
        }
        "svg" => {
            if let Some(title_id) = arena.elements_by_tag(nid, "title").into_iter().next() {
                let txt = arena.normalized_text(title_id);
                if !txt.is_empty() {
                    return truncate_label(&txt, max_chars);
                }
            }
        }
        "fieldset" => {
            for cid in arena.children(nid) {
                if arena.tag_name(cid) == Some("legend") {
                    let txt = arena.normalized_text(cid);
                    if !txt.is_empty() {
                        return truncate_label(&txt, max_chars);
                    }
                }
            }
        }
        "table" => {
            for cid in arena.children(nid) {
                if arena.tag_name(cid) == Some("caption") {
                    let txt = arena.normalized_text(cid);
                    if !txt.is_empty() {
                        return truncate_label(&txt, max_chars);
                    }
                }
            }
        }
        "input" => {
            let input_type = el.get_attr("type").unwrap_or("text").to_ascii_lowercase();
            if matches!(input_type.as_str(), "submit" | "reset" | "button") {
                if let Some(val) = el.get_attr("value") {
                    let norm = collapse_whitespace(val);
                    if !norm.is_empty() {
                        return truncate_label(&norm, max_chars);
                    }
                }
                let default_lbl = match input_type.as_str() {
                    "submit" => "Submit",
                    "reset" => "Reset",
                    _ => "",
                };
                if !default_lbl.is_empty() {
                    return default_lbl.to_owned();
                }
            }
            if input_type == "image" {
                if let Some(alt) = el.get_attr("alt") {
                    let norm = collapse_whitespace(alt);
                    if !norm.is_empty() {
                        return truncate_label(&norm, max_chars);
                    }
                }
            }
        }
        "optgroup" => {
            if let Some(lbl) = el.get_attr("label") {
                let norm = collapse_whitespace(lbl);
                if !norm.is_empty() {
                    return truncate_label(&norm, max_chars);
                }
            }
        }
        _ => {}
    }

    // 5. Name from descendant content for eligible roles
    if role.supports_name_from_content() {
        let mut txt = arena.normalized_text(nid);
        if txt.is_empty() {
            // Check child <img alt="..."> inside icon buttons/links
            for img_id in arena.elements_by_tag(nid, "img") {
                if let Some(alt) = arena.element(img_id).and_then(|e| e.get_attr("alt")) {
                    let norm = collapse_whitespace(alt);
                    if !norm.is_empty() {
                        txt = norm;
                        break;
                    }
                }
            }
        }
        if !txt.is_empty() {
            return truncate_label(&txt, max_chars);
        }
    }

    // 6. Fallback to `title` or `placeholder`
    if let Some(title) = el.get_attr("title") {
        let norm = collapse_whitespace(title);
        if !norm.is_empty() {
            return truncate_label(&norm, max_chars);
        }
    }
    if let Some(ph) = el.get_attr("placeholder") {
        let norm = collapse_whitespace(ph);
        if !norm.is_empty() {
            return truncate_label(&norm, max_chars);
        }
    }

    String::new()
}

fn extract_label_text_excluding_control(
    arena: &DomArena,
    label_id: NodeId,
    excluded_control: NodeId,
) -> String {
    let mut raw = String::new();
    for cid in arena.children(label_id) {
        if cid == excluded_control {
            continue;
        }
        raw.push(' ');
        raw.push_str(&arena.normalized_text(cid));
    }
    collapse_whitespace(&raw)
}

fn compute_accessible_description(
    arena: &DomArena,
    el: &ElementData,
    max_chars: usize,
) -> Option<String> {
    if let Some(ids) = el.get_attr("aria-describedby") {
        let mut parts = Vec::new();
        for ref_id in ids.split_ascii_whitespace() {
            if let Some(ref_node) = arena.element_by_id(ref_id) {
                let txt = arena.normalized_text(ref_node);
                if !txt.is_empty() {
                    parts.push(txt);
                }
            }
        }
        if !parts.is_empty() {
            return Some(truncate_label(&parts.join(" "), max_chars));
        }
    }
    el.get_attr("aria-description")
        .map(collapse_whitespace)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_label(&s, max_chars))
}

fn extract_control_value(
    arena: &DomArena,
    nid: NodeId,
    el: &ElementData,
    role: AriaRole,
) -> Option<String> {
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
            el.get_attr("value").map(str::to_owned)
        }
        "textarea" => {
            let txt = arena.inner_text_raw(nid);
            (!txt.is_empty()).then_some(txt)
        }
        "select" => {
            let options = arena.elements_by_tag(nid, "option");
            let selected = options
                .iter()
                .copied()
                .find(|&oid| arena.element(oid).is_some_and(|oe| oe.has_attr("selected")))
                .or_else(|| {
                    (!el.has_attr("multiple"))
                        .then(|| options.first().copied())
                        .flatten()
                })?;
            let opt_el = arena.element(selected)?;
            let txt = arena.normalized_text(selected);
            if !txt.is_empty() {
                Some(txt)
            } else {
                opt_el.get_attr("value").map(str::to_owned)
            }
        }
        _ => {
            if matches!(role, AriaRole::Slider | AriaRole::ProgressBar | AriaRole::Spinbutton) {
                el.get_attr("aria-valuetext")
                    .or_else(|| el.get_attr("aria-valuenow"))
                    .map(str::to_owned)
            } else {
                None
            }
        }
    }
}

fn extract_a11y_states(
    arena: &DomArena,
    nid: NodeId,
    el: &ElementData,
    role: AriaRole,
    implicit_level: Option<u8>,
) -> A11yStates {
    let level = el
        .get_attr("aria-level")
        .and_then(|v| v.parse::<u8>().ok())
        .or(implicit_level);

    let ancestor_fieldset_disabled = arena
        .ancestors(nid)
        .into_iter()
        .any(|aid| arena.element(aid).is_some_and(|ae| ae.tag == "fieldset" && ae.has_attr("disabled")));

    let disabled = el.has_attr("disabled")
        || ancestor_fieldset_disabled
        || parse_aria_bool(el.get_attr("aria-disabled")) == Some(true);
    let readonly =
        el.has_attr("readonly") || parse_aria_bool(el.get_attr("aria-readonly")) == Some(true);
    let required =
        el.has_attr("required") || parse_aria_bool(el.get_attr("aria-required")) == Some(true);
    let invalid = el
        .get_attr("aria-invalid")
        .is_some_and(|v| !v.eq_ignore_ascii_case("false") && !v.trim().is_empty());
    let modal = parse_aria_bool(el.get_attr("aria-modal")) == Some(true);

    let checked = if let Some(aria_chk) = el.get_attr("aria-checked") {
        match aria_chk.trim().to_ascii_lowercase().as_str() {
            "true" => Some(CheckedState::True),
            "false" => Some(CheckedState::False),
            "mixed" => Some(CheckedState::Mixed),
            _ => None,
        }
    } else if matches!(role, AriaRole::Checkbox | AriaRole::Radio | AriaRole::Switch) {
        Some(if el.has_attr("checked") {
            CheckedState::True
        } else {
            CheckedState::False
        })
    } else {
        None
    };

    let expanded = parse_aria_bool(el.get_attr("aria-expanded")).or_else(|| {
        if el.tag == "summary" {
            arena
                .get(nid)
                .and_then(|n| n.parent)
                .and_then(|pid| arena.element(pid))
                .filter(|pe| pe.tag == "details")
                .map(|pe| pe.has_attr("open"))
        } else {
            None
        }
    });

    let selected = parse_aria_bool(el.get_attr("aria-selected")).or_else(|| {
        (el.tag == "option").then(|| el.has_attr("selected"))
    });
    let pressed = parse_aria_bool(el.get_attr("aria-pressed"));
    let live = el
        .get_attr("aria-live")
        .filter(|v| !v.eq_ignore_ascii_case("off"))
        .map(str::to_owned)
        .or_else(|| match role {
            AriaRole::Alert => Some("assertive".to_owned()),
            AriaRole::Status => Some("polite".to_owned()),
            _ => None,
        });

    A11yStates {
        level,
        disabled,
        readonly,
        required,
        invalid,
        modal,
        checked,
        expanded,
        selected,
        pressed,
        live,
    }
}

fn parse_aria_bool(val: Option<&str>) -> Option<bool> {
    match val?.trim().to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Safely truncate a UTF-8 string on character boundaries with an ellipsis.
pub fn truncate_label(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    let keep = max_chars.saturating_sub(1);
    let mut truncated: String = s.chars().take(keep).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_accessible_names_and_renders_outline() {
        let html = r#"
            <main>
              <h1>Account Settings</h1>
              <label for="email-in">Email Address</label>
              <input id="email-in" type="email" value="ada@lovelace.org" required />
              <label><input type="checkbox" checked /> Enable dark mode</label>
              <button aria-label="Save preferences" aria-pressed="false">💾</button>
            </main>
        "#;
        let dom = DomArena::parse(html);
        let tree = A11yTree::from_dom(&dom);
        let outline = tree.render_outline(100);

        assert!(outline.contains("heading(h1) \"Account Settings\""));
        assert!(outline.contains("textbox \"Email Address\" value=\"ada@lovelace.org\" [required]"));
        assert!(outline.contains("checkbox \"Enable dark mode\" [checked]"));
        assert!(outline.contains("button \"Save preferences\""));
    }
}
