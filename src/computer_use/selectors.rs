//! Resilient CSS selector & XPath generator and pure-Rust CSS selector query engine.
//!
//! Generates stable, unique CSS and XPath locators for arbitrary [`NodeId`] targets in a
//! [`DomArena`] while filtering out volatile framework-generated IDs/classes (e.g. React `:r1:`,
//! UUIDs, CSS-in-JS hashes). Verifies selector uniqueness against an embedded [`DomQuery`]
//! CSS selector parser and matcher.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::computer_use::a11y::{
    compute_accessible_name, index_explicit_labels, infer_aria_role,
};
use crate::computer_use::dom::{DomArena, ElementData, NodeId};

/// Complete bundle of resilient locators pointing to a single DOM element.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectorBundle {
    pub primary_css: String,
    pub structural_css: String,
    pub canonical_xpath: String,
    pub robust_xpath: String,
    pub test_id: Option<String>,
    pub aria_locator: Option<String>,
    pub is_unique: bool,
}

/// Priority attributes treated as stable test/automation hooks.
const TEST_ID_ATTRS: &[&str] = &[
    "data-testid",
    "data-test-id",
    "data-test",
    "data-qa",
    "data-cy",
    "data-automation-id",
];

/// Escape a raw string as a valid CSS identifier per CSSOM `CSS.escape()`.
pub fn escape_css_ident(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(raw.len() + 4);
    let chars: Vec<char> = raw.chars().collect();

    for (idx, &ch) in chars.iter().enumerate() {
        if ch == '\0' {
            out.push('\u{FFFD}');
            continue;
        }
        let code = ch as u32;
        if (0x01..=0x1F).contains(&code) || code == 0x7F {
            let _ = write!(out, "\\{:x} ", code);
        } else if (idx == 0 && ch.is_ascii_digit())
            || (idx == 1 && chars[0] == '-' && ch.is_ascii_digit())
        {
            let _ = write!(out, "\\{:x} ", code);
        } else if idx == 0 && ch == '-' && chars.len() == 1 {
            out.push_str("\\-");
        } else if ch >= '\u{0080}' || ch == '-' || ch == '_' || ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else {
            out.push('\\');
            out.push(ch);
        }
    }
    out
}

/// Escape a string value for double-quoted CSS attribute selectors `[attr="..."]`.
pub fn escape_css_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\a "),
            '\r' => out.push_str("\\d "),
            other => out.push(other),
        }
    }
    out
}

/// Format an arbitrary string as a valid XPath 1.0 string literal (`'...'`, `"..."`, or `concat(...)`).
pub fn format_xpath_literal(raw: &str) -> String {
    if !raw.contains('\'') {
        return format!("'{raw}'");
    }
    if !raw.contains('"') {
        return format!("\"{raw}\"");
    }
    let mut parts = Vec::new();
    for (idx, piece) in raw.split('\'').enumerate() {
        if idx > 0 {
            parts.push("\"'\"");
        }
        if !piece.is_empty() {
            // `piece` contains no single quotes, so wrap in '...'
            parts.push("");
        }
    }
    // Build `concat('part1', "'", 'part2')` explicitly
    let mut expr = String::from("concat(");
    let mut first = true;
    for (idx, piece) in raw.split('\'').enumerate() {
        if idx > 0 {
            if !first {
                expr.push_str(", ");
            }
            expr.push_str("\"'\"");
            first = false;
        }
        if !piece.is_empty() {
            if !first {
                expr.push_str(", ");
            }
            expr.push('\'');
            expr.push_str(piece);
            expr.push('\'');
            first = false;
        }
    }
    expr.push(')');
    expr
}

/// Heuristic filter rejecting dynamic/auto-generated IDs and CSS-in-JS hashes.
pub fn is_stable_identifier(ident: &str) -> bool {
    let trimmed = ident.trim();
    if trimmed.is_empty() || trimmed.len() > 72 {
        return false;
    }
    // React useId() colons like `:r1:` or `radix-:r4:`
    if trimmed.contains(":r") || trimmed.starts_with(':') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    for volatile_prefix in [
        "ember",
        "react-select-",
        "mui-",
        "headlessui-",
        "downshift-",
        "select2-",
        "yui_",
        "ext-gen",
        "css-",
        "sc-",
    ] {
        if let Some(rest) = lower.strip_prefix(volatile_prefix) {
            if rest
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            {
                // `css-19bb58m` or `ember412`
                let digits = rest.chars().filter(char::is_ascii_digit).count();
                if digits >= 1 || rest.len() <= 10 {
                    return false;
                }
            }
        }
    }
    // Reject UUID-like or long hex/random digit suffixes (>= 6 consecutive digits or >= 8 hex chars)
    let mut consecutive_digits = 0usize;
    for ch in lower.chars() {
        if ch.is_ascii_digit() {
            consecutive_digits += 1;
            if consecutive_digits >= 5 {
                return false;
            }
        } else {
            consecutive_digits = 0;
        }
    }
    let hex_like = lower
        .chars()
        .all(|c| c.is_ascii_hexdigit() || c == '-')
        && lower.len() >= 12;
    !hex_like
}

/// Generator producing verified unique CSS & XPath selectors for elements in a [`DomArena`].
#[derive(Debug, Clone, Default)]
pub struct SelectorGenerator {
    pub max_ancestor_hops: usize,
}

impl SelectorGenerator {
    pub const fn new() -> Self {
        Self {
            max_ancestor_hops: 8,
        }
    }

    /// Generate a complete [`SelectorBundle`] for `target`.
    pub fn generate(&self, arena: &DomArena, target: NodeId) -> Option<SelectorBundle> {
        let el = arena.element(target)?;
        let structural_css = self.build_structural_css(arena, target);
        let canonical_xpath = self.build_canonical_xpath(arena, target);

        let mut test_id = None;
        for &attr in TEST_ID_ATTRS {
            if let Some(val) = el.get_attr(attr).filter(|s| !s.trim().is_empty()) {
                test_id = Some(format!("{attr}={val}"));
                break;
            }
        }

        let label_map = index_explicit_labels(arena);
        let (role, _) = infer_aria_role(arena, target, el);
        let acc_name = compute_accessible_name(arena, target, el, role, &label_map, 96);
        let aria_locator = (!acc_name.is_empty())
            .then(|| format!("role={} [name={:?}]", role.as_str(), acc_name));

        let primary_css = self
            .find_concise_unique_css(arena, target, el)
            .unwrap_or_else(|| structural_css.clone());
        let is_unique = DomQuery::query_all(arena, &primary_css) == vec![target];
        let robust_xpath = self.build_robust_xpath(arena, target, el, &acc_name, &canonical_xpath);

        Some(SelectorBundle {
            primary_css,
            structural_css,
            canonical_xpath,
            robust_xpath,
            test_id,
            aria_locator,
            is_unique,
        })
    }

    fn find_concise_unique_css(
        &self,
        arena: &DomArena,
        target: NodeId,
        el: &ElementData,
    ) -> Option<String> {
        // 1. Stable test ID hook
        for &attr in TEST_ID_ATTRS {
            if let Some(val) = el.get_attr(attr).filter(|s| !s.trim().is_empty()) {
                let candidate = format!("[{attr}=\"{}\"]", escape_css_string(val));
                if Self::matches_uniquely(arena, &candidate, target) {
                    return Some(candidate);
                }
            }
        }

        // 2. Stable `#id`
        if let Some(id) = el.id().filter(|id| is_stable_identifier(id)) {
            let candidate = format!("#{}", escape_css_ident(id));
            if Self::matches_uniquely(arena, &candidate, target) {
                return Some(candidate);
            }
        }

        // 3. Semantic attribute selectors on the element itself
        for attr in ["name", "aria-label", "placeholder", "href", "alt", "title"] {
            if let Some(val) = el
                .get_attr(attr)
                .filter(|v| !v.trim().is_empty() && v.len() <= 80 && !v.starts_with("data:"))
            {
                let candidate = format!("{}[{attr}=\"{}\"]", el.tag, escape_css_string(val));
                if Self::matches_uniquely(arena, &candidate, target) {
                    return Some(candidate);
                }
            }
        }

        // 4. Tag + stable semantic classes
        let stable_classes: Vec<&str> = el
            .classes()
            .filter(|c| is_stable_identifier(c))
            .take(3)
            .collect();
        if !stable_classes.is_empty() {
            let mut candidate = el.tag.clone();
            for cls in &stable_classes {
                candidate.push('.');
                candidate.push_str(&escape_css_ident(cls));
            }
            if Self::matches_uniquely(arena, &candidate, target) {
                return Some(candidate);
            }
        }

        // 5. Climb ancestors up to `max_ancestor_hops`, anchoring on nearest unique ancestor
        let mut chain = vec![self.step_selector(arena, target)];
        let ancestors = arena.ancestors(target);
        for (hops, anc) in ancestors.into_iter().enumerate() {
            if hops >= self.max_ancestor_hops {
                break;
            }
            let Some(anc_el) = arena.element(anc) else {
                break;
            };
            if anc_el.tag == "html" {
                break;
            }

            if let Some(id) = anc_el.id().filter(|id| is_stable_identifier(id)) {
                let mut anchored = vec![format!("#{}", escape_css_ident(id))];
                anchored.extend(chain.iter().rev().cloned());
                let sel = anchored.join(" > ");
                if Self::matches_uniquely(arena, &sel, target) {
                    return Some(sel);
                }
            }

            for &attr in TEST_ID_ATTRS {
                if let Some(val) = anc_el.get_attr(attr).filter(|v| !v.trim().is_empty()) {
                    let mut anchored =
                        vec![format!("[{attr}=\"{}\"]", escape_css_string(val))];
                    anchored.extend(chain.iter().rev().cloned());
                    let sel = anchored.join(" > ");
                    if Self::matches_uniquely(arena, &sel, target) {
                        return Some(sel);
                    }
                }
            }

            chain.push(self.step_selector(arena, anc));
            let candidate: String = chain.iter().rev().cloned().collect::<Vec<_>>().join(" > ");
            if Self::matches_uniquely(arena, &candidate, target) {
                return Some(candidate);
            }
        }

        None
    }

    fn matches_uniquely(arena: &DomArena, selector: &str, expected: NodeId) -> bool {
        let matches = DomQuery::query_all(arena, selector);
        matches.len() == 1 && matches[0] == expected
    }

    fn step_selector(&self, arena: &DomArena, node: NodeId) -> String {
        let Some(el) = arena.element(node) else {
            return "*".to_owned();
        };
        if let Some(name) = el.get_attr("name").filter(|n| !n.is_empty() && n.len() <= 40) {
            let named = format!("{}[name=\"{}\"]", el.tag, escape_css_string(name));
            if let Some(parent) = arena.get(node).and_then(|n| n.parent) {
                let same_named_siblings = arena
                    .children(parent)
                    .into_iter()
                    .filter(|&cid| {
                        arena
                            .element(cid)
                            .is_some_and(|ce| ce.tag == el.tag && ce.get_attr("name") == Some(name))
                    })
                    .count();
                if same_named_siblings == 1 {
                    return named;
                }
            }
        }

        let (idx, total_same_tag) = nth_of_type_index(arena, node, &el.tag);
        if total_same_tag <= 1 {
            el.tag.clone()
        } else {
            format!("{}:nth-of-type({idx})", el.tag)
        }
    }

    /// Build a full root-anchored `:nth-of-type` structural CSS selector.
    pub fn build_structural_css(&self, arena: &DomArena, target: NodeId) -> String {
        let mut segments = Vec::new();
        let mut cur = Some(target);
        while let Some(nid) = cur {
            let Some(el) = arena.element(nid) else {
                break;
            };
            let (idx, total) = nth_of_type_index(arena, nid, &el.tag);
            if total <= 1 || matches!(el.tag.as_str(), "html" | "body" | "head") {
                segments.push(el.tag.clone());
            } else {
                segments.push(format!("{}:nth-of-type({idx})", el.tag));
            }
            cur = arena.get(nid).and_then(|n| n.parent);
        }
        segments.reverse();
        segments.join(" > ")
    }

    /// Build an absolute `/html/body/.../tag[k]` XPath 1.0 expression.
    pub fn build_canonical_xpath(&self, arena: &DomArena, target: NodeId) -> String {
        let mut parts = Vec::new();
        let mut cur = Some(target);
        while let Some(nid) = cur {
            let Some(el) = arena.element(nid) else {
                break;
            };
            let (idx, total) = nth_of_type_index(arena, nid, &el.tag);
            if total <= 1 {
                parts.push(format!("/{}", el.tag));
            } else {
                parts.push(format!("/{}[{idx}]", el.tag));
            }
            cur = arena.get(nid).and_then(|n| n.parent);
        }
        parts.reverse();
        parts.concat()
    }

    fn build_robust_xpath(
        &self,
        arena: &DomArena,
        _target: NodeId,
        el: &ElementData,
        accessible_name: &str,
        fallback_canonical: &str,
    ) -> String {
        for &attr in TEST_ID_ATTRS {
            if let Some(val) = el.get_attr(attr).filter(|v| !v.trim().is_empty()) {
                return format!("//{}[@{attr}={}]", el.tag, format_xpath_literal(val));
            }
        }
        if let Some(id) = el.id().filter(|id| is_stable_identifier(id)) {
            return format!("//{}[@id={}]", el.tag, format_xpath_literal(id));
        }
        if let Some(aria) = el.get_attr("aria-label").filter(|v| !v.trim().is_empty()) {
            return format!(
                "//{}[@aria-label={}]",
                el.tag,
                format_xpath_literal(aria)
            );
        }
        if let Some(name) = el.get_attr("name").filter(|v| !v.trim().is_empty()) {
            let same_name = arena
                .elements_by_tag(NodeId::DOCUMENT_ROOT, &el.tag)
                .into_iter()
                .filter(|&nid| {
                    arena
                        .element(nid)
                        .and_then(|e| e.get_attr("name"))
                        == Some(name)
                })
                .count();
            if same_name == 1 {
                return format!("//{}[@name={}]", el.tag, format_xpath_literal(name));
            }
        }
        if matches!(el.tag.as_str(), "button" | "a" | "summary" | "h1" | "h2" | "h3")
            && !accessible_name.is_empty()
            && accessible_name.len() <= 64
        {
            let same_text = arena
                .elements_by_tag(NodeId::DOCUMENT_ROOT, &el.tag)
                .into_iter()
                .filter(|&nid| arena.normalized_text(nid) == accessible_name)
                .count();
            if same_text == 1 {
                return format!(
                    "//{}[normalize-space(.)={}]",
                    el.tag,
                    format_xpath_literal(accessible_name)
                );
            }
        }
        fallback_canonical.to_owned()
    }
}

/// Returns `(1-based index among same-tag siblings, total same-tag siblings)`.
pub fn nth_of_type_index(arena: &DomArena, node: NodeId, tag: &str) -> (usize, usize) {
    let Some(parent) = arena.get(node).and_then(|n| n.parent) else {
        return (1, 1);
    };
    let mut index = 1usize;
    let mut total = 0usize;
    for sib in arena.children(parent) {
        if arena.tag_name(sib) == Some(tag) {
            total += 1;
            if sib == node {
                index = total;
            }
        }
    }
    (index, total.max(1))
}

// ============================================================================
// Pure-Rust CSS Selector Query Engine (`DomQuery`)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Combinator {
    Descendant,
    Child,
    AdjacentSibling,
    GeneralSibling,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AttrOp {
    Exists,
    Equals(String),
    Prefix(String),
    Suffix(String),
    Substring(String),
    WordIncludes(String),
    DashPrefix(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PseudoFilter {
    FirstChild,
    LastChild,
    NthChild(usize),
    NthOfType(usize),
    Disabled,
    Enabled,
    Checked,
    Empty,
    NotTagOrClass(String),
}

#[derive(Debug, Clone, Default)]
struct CompoundSelector {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
    attrs: Vec<(String, AttrOp)>,
    pseudos: Vec<PseudoFilter>,
}

#[derive(Debug, Clone)]
struct SelectorChain {
    /// Right-to-left or left-to-right segments: `first`, followed by `(combinator, next_compound)`.
    head: CompoundSelector,
    tail: Vec<(Combinator, CompoundSelector)>,
}

/// Lightweight CSS selector engine for querying elements inside a [`DomArena`].
pub struct DomQuery;

impl DomQuery {
    /// Query all elements in `arena` matching `selector_list` in document order.
    pub fn query_all(arena: &DomArena, selector_list: &str) -> Vec<NodeId> {
        Self::query_within(arena, NodeId::DOCUMENT_ROOT, selector_list)
    }

    /// Return the first element matching `selector_list` in document order.
    pub fn query_first(arena: &DomArena, selector_list: &str) -> Option<NodeId> {
        Self::query_all(arena, selector_list).into_iter().next()
    }

    /// Query all descendants of `scope_root` matching `selector_list`.
    pub fn query_within(arena: &DomArena, scope_root: NodeId, selector_list: &str) -> Vec<NodeId> {
        let chains = parse_selector_list(selector_list);
        if chains.is_empty() {
            return Vec::new();
        }
        arena
            .descendants(scope_root)
            .into_iter()
            .filter(|&nid| {
                arena.element(nid).is_some()
                    && chains.iter().any(|chain| matches_chain(arena, nid, chain))
            })
            .collect()
    }

    /// Test whether a single `node` matches `selector_list`.
    pub fn matches(arena: &DomArena, node: NodeId, selector_list: &str) -> bool {
        if arena.element(node).is_none() {
            return false;
        }
        let chains = parse_selector_list(selector_list);
        chains.iter().any(|chain| matches_chain(arena, node, chain))
    }
}

fn matches_chain(arena: &DomArena, candidate: NodeId, chain: &SelectorChain) -> bool {
    // Match right-to-left starting from the rightmost compound selector
    let mut compounds: Vec<&CompoundSelector> = Vec::with_capacity(1 + chain.tail.len());
    compounds.push(&chain.head);
    for (_, comp) in &chain.tail {
        compounds.push(comp);
    }

    let last_idx = compounds.len() - 1;
    if !matches_compound(arena, candidate, compounds[last_idx]) {
        return false;
    }
    match_chain_step_rev(arena, candidate, &chain.tail, last_idx, &compounds)
}

fn match_chain_step_rev(
    arena: &DomArena,
    current_node: NodeId,
    tail: &[(Combinator, CompoundSelector)],
    step_idx: usize,
    compounds: &[&CompoundSelector],
) -> bool {
    if step_idx == 0 {
        return true;
    }
    let (combinator, _) = &tail[step_idx - 1];
    let target_compound = compounds[step_idx - 1];

    match combinator {
        Combinator::Child => {
            let Some(parent) = arena.get(current_node).and_then(|n| n.parent) else {
                return false;
            };
            matches_compound(arena, parent, target_compound)
                && match_chain_step_rev(arena, parent, tail, step_idx - 1, compounds)
        }
        Combinator::Descendant => {
            for anc in arena.ancestors(current_node) {
                if matches_compound(arena, anc, target_compound)
                    && match_chain_step_rev(arena, anc, tail, step_idx - 1, compounds)
                {
                    return true;
                }
            }
            false
        }
        Combinator::AdjacentSibling => {
            let Some(prev_el) = previous_element_sibling(arena, current_node) else {
                return false;
            };
            matches_compound(arena, prev_el, target_compound)
                && match_chain_step_rev(arena, prev_el, tail, step_idx - 1, compounds)
        }
        Combinator::GeneralSibling => {
            let mut cur = previous_element_sibling(arena, current_node);
            while let Some(sib) = cur {
                if matches_compound(arena, sib, target_compound)
                    && match_chain_step_rev(arena, sib, tail, step_idx - 1, compounds)
                {
                    return true;
                }
                cur = previous_element_sibling(arena, sib);
            }
            false
        }
    }
}

fn previous_element_sibling(arena: &DomArena, node: NodeId) -> Option<NodeId> {
    let mut cur = arena.get(node)?.prev_sibling;
    while let Some(sid) = cur {
        if arena.element(sid).is_some() {
            return Some(sid);
        }
        cur = arena.get(sid)?.prev_sibling;
    }
    None
}

fn matches_compound(arena: &DomArena, node: NodeId, comp: &CompoundSelector) -> bool {
    let Some(el) = arena.element(node) else {
        return false;
    };
    if let Some(tag) = &comp.tag {
        if tag != "*" && !el.tag.eq_ignore_ascii_case(tag) {
            return false;
        }
    }
    if let Some(expected_id) = &comp.id {
        if el.id() != Some(expected_id.as_str()) {
            return false;
        }
    }
    for cls in &comp.classes {
        if !el.has_class(cls) {
            return false;
        }
    }
    for (attr_name, op) in &comp.attrs {
        let Some(actual) = el.get_attr(attr_name) else {
            return false;
        };
        let ok = match op {
            AttrOp::Exists => true,
            AttrOp::Equals(v) => actual == v,
            AttrOp::Prefix(v) => !v.is_empty() && actual.starts_with(v),
            AttrOp::Suffix(v) => !v.is_empty() && actual.ends_with(v),
            AttrOp::Substring(v) => !v.is_empty() && actual.contains(v),
            AttrOp::WordIncludes(v) => !v.is_empty() && actual.split_ascii_whitespace().any(|w| w == v),
            AttrOp::DashPrefix(v) => actual == v || actual.starts_with(&format!("{v}-")),
        };
        if !ok {
            return false;
        }
    }
    for pseudo in &comp.pseudos {
        let ok = match pseudo {
            PseudoFilter::FirstChild => element_child_position(arena, node).0 == 1,
            PseudoFilter::LastChild => {
                let (pos, total) = element_child_position(arena, node);
                pos == total
            }
            PseudoFilter::NthChild(n) => element_child_position(arena, node).0 == *n,
            PseudoFilter::NthOfType(n) => nth_of_type_index(arena, node, &el.tag).0 == *n,
            PseudoFilter::Disabled => el.has_attr("disabled"),
            PseudoFilter::Enabled => !el.has_attr("disabled"),
            PseudoFilter::Checked => el.has_attr("checked"),
            PseudoFilter::Empty => arena.normalized_text(node).is_empty() && arena.children(node).is_empty(),
            PseudoFilter::NotTagOrClass(inner) => {
                if let Some(cls) = inner.strip_prefix('.') {
                    !el.has_class(cls)
                } else if let Some(id) = inner.strip_prefix('#') {
                    el.id() != Some(id)
                } else {
                    !el.tag.eq_ignore_ascii_case(inner)
                }
            }
        };
        if !ok {
            return false;
        }
    }
    true
}

fn element_child_position(arena: &DomArena, node: NodeId) -> (usize, usize) {
    let Some(parent) = arena.get(node).and_then(|n| n.parent) else {
        return (1, 1);
    };
    let el_kids: Vec<NodeId> = arena
        .children(parent)
        .into_iter()
        .filter(|&cid| arena.element(cid).is_some())
        .collect();
    let pos = el_kids
        .iter()
        .position(|&cid| cid == node)
        .map_or(1, |i| i + 1);
    (pos, el_kids.len().max(1))
}

fn parse_selector_list(input: &str) -> Vec<SelectorChain> {
    split_top_level_commas(input)
        .into_iter()
        .filter_map(|part| parse_single_chain(part.trim()))
        .collect()
}

fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut quote: Option<char> = None;
    let mut bracket_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut escaped = false;

    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            ',' if bracket_depth == 0 && paren_depth == 0 => {
                parts.push(&input[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);
    parts
}

fn parse_single_chain(input: &str) -> Option<SelectorChain> {
    if input.is_empty() {
        return None;
    }
    let mut cursor = 0usize;
    let head = parse_compound(input, &mut cursor)?;
    let mut tail = Vec::new();

    while cursor < input.len() {
        let before_ws = cursor;
        while cursor < input.len() && input[cursor..].starts_with(char::is_whitespace) {
            cursor += input[cursor..].chars().next().map_or(1, char::len_utf8);
        }
        if cursor >= input.len() {
            break;
        }
        let combinator = match input[cursor..].chars().next()? {
            '>' => {
                cursor += 1;
                Combinator::Child
            }
            '+' => {
                cursor += 1;
                Combinator::AdjacentSibling
            }
            '~' => {
                cursor += 1;
                Combinator::GeneralSibling
            }
            _ if cursor > before_ws => Combinator::Descendant,
            _ => return None,
        };
        while cursor < input.len() && input[cursor..].starts_with(char::is_whitespace) {
            cursor += input[cursor..].chars().next().map_or(1, char::len_utf8);
        }
        let next_comp = parse_compound(input, &mut cursor)?;
        tail.push((combinator, next_comp));
    }

    Some(SelectorChain { head, tail })
}

fn parse_compound(input: &str, cursor: &mut usize) -> Option<CompoundSelector> {
    let start = *cursor;
    let mut comp = CompoundSelector::default();

    // Optional leading `*` or tag identifier
    if input[*cursor..].starts_with('*') {
        *cursor += 1;
        comp.tag = Some("*".to_owned());
    } else if input[*cursor..]
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '\\')
    {
        let tag = consume_css_ident(input, cursor);
        if !tag.is_empty() {
            comp.tag = Some(tag.to_ascii_lowercase());
        }
    }

    while *cursor < input.len() {
        let next = input[*cursor..].chars().next()?;
        if next.is_whitespace() || matches!(next, '>' | '+' | '~' | ',') {
            break;
        }
        match next {
            '#' => {
                *cursor += 1;
                let id = consume_css_ident(input, cursor);
                if id.is_empty() {
                    return None;
                }
                comp.id = Some(id);
            }
            '.' => {
                *cursor += 1;
                let cls = consume_css_ident(input, cursor);
                if cls.is_empty() {
                    return None;
                }
                comp.classes.push(cls);
            }
            '[' => {
                *cursor += 1;
                let (name, op) = parse_attr_clause(input, cursor)?;
                comp.attrs.push((name, op));
            }
            ':' => {
                *cursor += 1;
                let pseudo = parse_pseudo_clause(input, cursor)?;
                comp.pseudos.push(pseudo);
            }
            _ => return None,
        }
    }

    (*cursor > start).then_some(comp)
}

fn consume_css_ident(input: &str, cursor: &mut usize) -> String {
    let mut out = String::new();
    while *cursor < input.len() {
        let rem = &input[*cursor..];
        let Some(ch) = rem.chars().next() else {
            break;
        };
        if ch == '\\' {
            *cursor += 1;
            let hex_part: String = input[*cursor..]
                .chars()
                .take_while(|c| c.is_ascii_hexdigit())
                .take(6)
                .collect();
            if !hex_part.is_empty() {
                *cursor += hex_part.len();
                if input[*cursor..].starts_with(' ') {
                    *cursor += 1;
                }
                if let Ok(code) = u32::from_str_radix(&hex_part, 16) {
                    if let Some(decoded) = char::from_u32(code) {
                        out.push(decoded);
                        continue;
                    }
                }
            } else if let Some(escaped_ch) = input[*cursor..].chars().next() {
                *cursor += escaped_ch.len_utf8();
                out.push(escaped_ch);
                continue;
            }
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch >= '\u{0080}' {
            *cursor += ch.len_utf8();
            out.push(ch);
        } else {
            break;
        }
    }
    out
}

fn parse_attr_clause(input: &str, cursor: &mut usize) -> Option<(String, AttrOp)> {
    skip_ws(input, cursor);
    let attr_name = consume_css_ident(input, cursor).to_ascii_lowercase();
    if attr_name.is_empty() {
        return None;
    }
    skip_ws(input, cursor);
    if input[*cursor..].starts_with(']') {
        *cursor += 1;
        return Some((attr_name, AttrOp::Exists));
    }

    let op_kind = if input[*cursor..].starts_with("^=") {
        *cursor += 2;
        "^"
    } else if input[*cursor..].starts_with("$=") {
        *cursor += 2;
        "$"
    } else if input[*cursor..].starts_with("*=") {
        *cursor += 2;
        "*"
    } else if input[*cursor..].starts_with("~=") {
        *cursor += 2;
        "~"
    } else if input[*cursor..].starts_with("|=") {
        *cursor += 2;
        "|"
    } else if input[*cursor..].starts_with('=') {
        *cursor += 1;
        "="
    } else {
        return None;
    };

    skip_ws(input, cursor);
    let val = parse_attr_value(input, cursor)?;
    skip_ws(input, cursor);
    if !input[*cursor..].starts_with(']') {
        return None;
    }
    *cursor += 1;

    let op = match op_kind {
        "=" => AttrOp::Equals(val),
        "^" => AttrOp::Prefix(val),
        "$" => AttrOp::Suffix(val),
        "*" => AttrOp::Substring(val),
        "~" => AttrOp::WordIncludes(val),
        "|" => AttrOp::DashPrefix(val),
        _ => return None,
    };
    Some((attr_name, op))
}

fn parse_attr_value(input: &str, cursor: &mut usize) -> Option<String> {
    let first = input[*cursor..].chars().next()?;
    if first == '"' || first == '\'' {
        *cursor += 1;
        let mut out = String::new();
        while *cursor < input.len() {
            let ch = input[*cursor..].chars().next()?;
            *cursor += ch.len_utf8();
            if ch == '\\' {
                if let Some(esc) = input[*cursor..].chars().next() {
                    *cursor += esc.len_utf8();
                    out.push(esc);
                }
            } else if ch == first {
                return Some(out);
            } else {
                out.push(ch);
            }
        }
        None
    } else {
        Some(consume_css_ident(input, cursor))
    }
}

fn parse_pseudo_clause(input: &str, cursor: &mut usize) -> Option<PseudoFilter> {
    let name = consume_css_ident(input, cursor).to_ascii_lowercase();
    match name.as_str() {
        "first-child" => Some(PseudoFilter::FirstChild),
        "last-child" => Some(PseudoFilter::LastChild),
        "disabled" => Some(PseudoFilter::Disabled),
        "enabled" => Some(PseudoFilter::Enabled),
        "checked" => Some(PseudoFilter::Checked),
        "empty" => Some(PseudoFilter::Empty),
        "nth-child" | "nth-of-type" => {
            if !input[*cursor..].starts_with('(') {
                return None;
            }
            *cursor += 1;
            let close = input[*cursor..].find(')')?;
            let arg = input[*cursor..*cursor + close].trim();
            let idx = arg.parse::<usize>().ok()?;
            *cursor += close + 1;
            if name == "nth-child" {
                Some(PseudoFilter::NthChild(idx))
            } else {
                Some(PseudoFilter::NthOfType(idx))
            }
        }
        "not" => {
            if !input[*cursor..].starts_with('(') {
                return None;
            }
            *cursor += 1;
            let close = input[*cursor..].find(')')?;
            let arg = input[*cursor..*cursor + close].trim().to_owned();
            *cursor += close + 1;
            Some(PseudoFilter::NotTagOrClass(arg))
        }
        _ => None,
    }
}

fn skip_ws(input: &str, cursor: &mut usize) {
    while *cursor < input.len() {
        let Some(ch) = input[*cursor..].chars().next() else {
            break;
        };
        if ch.is_whitespace() {
            *cursor += ch.len_utf8();
        } else {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_unique_selectors_and_avoids_volatile_ids() {
        let html = r#"
            <div id=":r1:">
              <form id="checkout-form">
                <input id="ember49281" name="coupon" type="text" />
                <button class="hover:bg-blue-600 btn-primary" data-testid="apply-coupon">Apply</button>
                <button class="btn-secondary">Cancel</button>
              </form>
            </div>
        "#;
        let dom = DomArena::parse(html);
        let sel_builder = SelectorGenerator::new();

        let buttons = dom.elements_by_tag(NodeId::DOCUMENT_ROOT, "button");
        let b0 = sel_builder.generate(&dom, buttons[0]).unwrap();
        assert_eq!(b0.primary_css, "[data-testid=\"apply-coupon\"]");
        assert!(b0.is_unique);

        let inputs = dom.elements_by_tag(NodeId::DOCUMENT_ROOT, "input");
        let inp = sel_builder.generate(&dom, inputs[0]).unwrap();
        // Volatile id="ember49281" skipped in favor of input[name="coupon"]
        assert_eq!(inp.primary_css, "input[name=\"coupon\"]");
        assert!(inp.is_unique);
    }

    #[test]
    fn css_query_engine_supports_combinators_and_escaped_tailwind_classes() {
        let html = r#"
            <ul id="nav">
              <li class="hover:bg-blue-500 active"><a href="/docs/intro">Intro</a></li>
              <li class="hover:bg-blue-500"><a href="/docs/api">API</a></li>
            </ul>
        "#;
        let dom = DomArena::parse(html);
        let escaped = format!("ul#nav > li.{}:nth-of-type(2) > a[href^=\"/docs\"]", escape_css_ident("hover:bg-blue-500"));
        let hits = DomQuery::query_all(&dom, &escaped);
        assert_eq!(hits.len(), 1);
        assert_eq!(dom.normalized_text(hits[0]), "API");

        assert_eq!(
            format_xpath_literal("He said \"don't\""),
            "concat('He said \"don', \"'\", 't\"')"
        );
    }
}
