//! DOM noise, script, tracking pixel, and boilerplate sanitizer.
//!
//! Strips non-visual or token-bloating artifacts (`<script>`, `<style>`, `<template>`,
//! inline `data:` base64 blobs, SVG geometry paths, hidden nodes, 1x1 tracking beacons)
//! and scores subtrees using Readability-inspired text/link density heuristics to locate
//! the primary content container.

use serde::{Deserialize, Serialize};

use crate::computer_use::dom::{DomArena, ElementData, ElementNamespace, NodeId, NodeKind};

/// Policy knobs controlling how [`DomCleaner`] prunes a [`DomArena`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleaningConfig {
    pub strip_scripts: bool,
    /// Keep `<script type="application/ld+json">` so structured metadata extractors can inspect it.
    pub preserve_json_ld: bool,
    pub strip_styles: bool,
    pub strip_comments: bool,
    pub strip_noscript_and_template: bool,
    pub strip_hidden_elements: bool,
    /// Preserve `<input type="hidden">` for form state inspection while hiding from visual rendering.
    pub preserve_hidden_form_inputs: bool,
    pub strip_tracking_pixels: bool,
    pub collapse_svg_geometry: bool,
    pub truncate_data_uris: bool,
    pub max_data_uri_chars: usize,
    pub strip_boilerplate_banners: bool,
    pub prune_empty_wrappers: bool,
}

impl Default for CleaningConfig {
    fn default() -> Self {
        Self {
            strip_scripts: true,
            preserve_json_ld: true,
            strip_styles: true,
            strip_comments: true,
            strip_noscript_and_template: true,
            strip_hidden_elements: true,
            preserve_hidden_form_inputs: true,
            strip_tracking_pixels: true,
            collapse_svg_geometry: true,
            truncate_data_uris: true,
            max_data_uri_chars: 96,
            strip_boilerplate_banners: false,
            prune_empty_wrappers: false,
        }
    }
}

/// Telemetry counters returned after cleaning a [`DomArena`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NoiseStats {
    pub removed_scripts: usize,
    pub removed_styles: usize,
    pub removed_comments: usize,
    pub removed_templates: usize,
    pub removed_hidden: usize,
    pub removed_tracking_pixels: usize,
    pub removed_boilerplate: usize,
    pub collapsed_svg_nodes: usize,
    pub truncated_data_uris: usize,
    pub pruned_empty_wrappers: usize,
    pub retained_elements: usize,
}

/// Content density metrics used to distinguish main content from nav/chrome boilerplate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContentDensityScore {
    pub node_id: NodeId,
    pub tag: String,
    pub text_chars: usize,
    pub link_text_chars: usize,
    pub link_density: f64,
    pub paragraph_count: usize,
    pub heading_count: usize,
    pub interactive_count: usize,
    pub comma_count: usize,
    pub readability_score: f64,
}

/// Stateless DOM noise cleaner and main-content scorer.
#[derive(Debug, Clone, Default)]
pub struct DomCleaner {
    pub config: CleaningConfig,
}

impl DomCleaner {
    pub fn new(config: CleaningConfig) -> Self {
        Self { config }
    }

    /// Clean `arena` in place and return detailed [`NoiseStats`].
    pub fn clean_in_place(&self, arena: &mut DomArena) -> NoiseStats {
        let mut stats = NoiseStats::default();
        let all_nodes = arena.descendants(NodeId::DOCUMENT_ROOT);

        for nid in all_nodes {
            // Node may have already been removed as part of an ancestor's subtree
            let Some(node) = arena.get(nid) else {
                continue;
            };

            match &node.kind {
                NodeKind::Comment(_) => {
                    if self.config.strip_comments {
                        arena.remove_subtree(nid);
                        stats.removed_comments += 1;
                    }
                }
                NodeKind::Element(el) => {
                    let tag = el.tag.clone();

                    if tag == "script" && self.config.strip_scripts {
                        let is_json_ld = el
                            .get_attr("type")
                            .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/ld+json"));
                        if !(self.config.preserve_json_ld && is_json_ld) {
                            arena.remove_subtree(nid);
                            stats.removed_scripts += 1;
                            continue;
                        }
                    }

                    if (tag == "style"
                        || (tag == "link"
                            && el
                                .get_attr("rel")
                                .is_some_and(|r| r.eq_ignore_ascii_case("stylesheet"))))
                        && self.config.strip_styles
                    {
                        arena.remove_subtree(nid);
                        stats.removed_styles += 1;
                        continue;
                    }

                    if matches!(tag.as_str(), "noscript" | "template")
                        && self.config.strip_noscript_and_template
                    {
                        arena.remove_subtree(nid);
                        stats.removed_templates += 1;
                        continue;
                    }

                    if self.config.strip_hidden_elements
                        && self.is_element_visually_hidden(el)
                        && !(self.config.preserve_hidden_form_inputs
                            && tag == "input"
                            && el
                                .get_attr("type")
                                .is_some_and(|t| t.eq_ignore_ascii_case("hidden")))
                    {
                        arena.remove_subtree(nid);
                        stats.removed_hidden += 1;
                        continue;
                    }

                    if self.config.strip_tracking_pixels && is_tracking_pixel(el) {
                        arena.remove_subtree(nid);
                        stats.removed_tracking_pixels += 1;
                        continue;
                    }

                    if self.config.collapse_svg_geometry
                        && el.namespace == ElementNamespace::Svg
                        && is_svg_geometry_primitive(&tag)
                    {
                        arena.remove_subtree(nid);
                        stats.collapsed_svg_nodes += 1;
                        continue;
                    }

                    if self.config.strip_boilerplate_banners && is_obvious_ad_or_cookie_banner(el) {
                        arena.remove_subtree(nid);
                        stats.removed_boilerplate += 1;
                        continue;
                    }

                    if self.config.truncate_data_uris {
                        stats.truncated_data_uris +=
                            self.truncate_element_data_uris(arena, nid);
                    }
                }
                _ => {}
            }
        }

        if self.config.prune_empty_wrappers {
            stats.pruned_empty_wrappers = self.prune_empty_containers(arena);
        }

        stats.retained_elements = arena.compute_stats().element_count;
        stats
    }

    /// Return a cleaned clone of `arena` without mutating the original tree.
    pub fn clean_cloned(&self, arena: &DomArena) -> (DomArena, NoiseStats) {
        let mut cloned = arena.clone();
        let stats = self.clean_in_place(&mut cloned);
        (cloned, stats)
    }

    /// Check whether an element is explicitly hidden from visual/accessibility presentation.
    pub fn is_element_visually_hidden(&self, el: &ElementData) -> bool {
        if el.has_attr("hidden") {
            return true;
        }
        if el
            .get_attr("aria-hidden")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
        {
            return true;
        }
        let styles = el.inline_styles();
        if styles.get("display").map(String::as_str) == Some("none") {
            return true;
        }
        if styles.get("visibility").map(String::as_str) == Some("hidden")
            || styles.get("visibility").map(String::as_str) == Some("collapse")
        {
            return true;
        }
        if styles
            .get("opacity")
            .and_then(|v| v.parse::<f64>().ok())
            .is_some_and(|op| op <= 0.0)
        {
            return true;
        }
        false
    }

    fn truncate_element_data_uris(&self, arena: &mut DomArena, nid: NodeId) -> usize {
        let max_len = self.config.max_data_uri_chars;
        let Some(el) = arena.element_mut(nid) else {
            return 0;
        };
        let mut count = 0;
        for (attr_name, attr_val) in &mut el.attrs {
            if matches!(
                attr_name.as_str(),
                "src" | "href" | "srcset" | "poster" | "data"
            ) && attr_val.trim_start().starts_with("data:")
                && attr_val.len() > max_len
            {
                let total_bytes = attr_val.len();
                let header_end = attr_val.find(',').unwrap_or(max_len.min(32)).min(48);
                let header = &attr_val[..header_end];
                *attr_val = format!("{header},[truncated {total_bytes}B]");
                count += 1;
            }
        }
        count
    }

    fn prune_empty_containers(&self, arena: &mut DomArena) -> usize {
        let mut removed = 0;
        // Post-order bottom-up pass
        let nodes = arena.descendants(NodeId::DOCUMENT_ROOT);
        for nid in nodes.into_iter().rev() {
            let Some(el) = arena.element(nid) else {
                continue;
            };
            if !matches!(el.tag.as_str(), "div" | "span" | "section") {
                continue;
            }
            // Keep elements carrying semantic landmarks, aria attributes, IDs, or interactive attrs
            if el.id().is_some()
                || el.has_attr("role")
                || el.has_attr("aria-label")
                || el.has_attr("data-testid")
                || el.has_attr("onclick")
                || el.has_attr("tabindex")
            {
                continue;
            }
            let kids = arena.children(nid);
            let only_blank_text = kids.iter().all(|&cid| match &arena.get(cid).map(|n| &n.kind) {
                Some(NodeKind::Text(t)) => t.chars().all(char::is_whitespace),
                _ => false,
            });
            if only_blank_text {
                arena.remove_subtree(nid);
                removed += 1;
            }
        }
        removed
    }

    /// Compute Readability-inspired content density metrics for a candidate container node.
    pub fn score_container(&self, arena: &DomArena, root: NodeId) -> ContentDensityScore {
        let tag = arena.tag_name(root).unwrap_or("document").to_owned();
        let full_text = arena.normalized_text(root);
        let text_chars = full_text.chars().count();
        let comma_count = full_text.chars().filter(|&c| c == ',' || c == '\u{FF0C}').count();

        let mut link_text_chars = 0usize;
        let mut paragraph_count = 0usize;
        let mut heading_count = 0usize;
        let mut interactive_count = 0usize;

        for nid in arena.descendants(root) {
            let Some(el) = arena.element(nid) else {
                continue;
            };
            match el.tag.as_str() {
                "a" if el.has_attr("href") => {
                    link_text_chars += arena.normalized_text(nid).chars().count();
                    interactive_count += 1;
                }
                "p" => paragraph_count += 1,
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => heading_count += 1,
                "button" | "input" | "select" | "textarea" => interactive_count += 1,
                _ => {}
            }
        }

        let link_density = if text_chars == 0 {
            0.0
        } else {
            (link_text_chars as f64 / text_chars as f64).clamp(0.0, 1.0)
        };

        let semantic_bonus = match tag.as_str() {
            "main" | "article" => 35.0,
            "section" => 12.0,
            "nav" | "footer" | "aside" | "header" => -30.0,
            _ => 0.0,
        };
        let role_bonus = match arena.element(root).and_then(|e| e.get_attr("role")) {
            Some("main") | Some("article") => 30.0,
            Some("navigation") | Some("banner") | Some("contentinfo") => -25.0,
            _ => 0.0,
        };

        let raw_score = (text_chars as f64 / 25.0)
            + (paragraph_count as f64 * 6.0)
            + (comma_count as f64 * 1.5)
            + (heading_count as f64 * 2.0)
            + semantic_bonus
            + role_bonus;
        let readability_score = raw_score * (1.0 - 0.75 * link_density);

        ContentDensityScore {
            node_id: root,
            tag,
            text_chars,
            link_text_chars,
            link_density,
            paragraph_count,
            heading_count,
            interactive_count,
            comma_count,
            readability_score,
        }
    }

    /// Locate the highest-scoring primary content container (`<main>`, `<article>`, or dense `<div>`),
    /// falling back to `<body>` or `DOCUMENT_ROOT`.
    pub fn find_primary_content_root(&self, arena: &DomArena) -> ContentDensityScore {
        let fallback = arena.body_element().unwrap_or(NodeId::DOCUMENT_ROOT);
        let mut best = self.score_container(arena, fallback);

        for nid in arena.descendants(fallback) {
            let Some(el) = arena.element(nid) else {
                continue;
            };
            if !matches!(
                el.tag.as_str(),
                "main" | "article" | "section" | "div" | "td"
            ) {
                continue;
            }
            let candidate = self.score_container(arena, nid);
            if candidate.text_chars >= 80 && candidate.readability_score > best.readability_score {
                best = candidate;
            }
        }
        best
    }
}

fn is_tracking_pixel(el: &ElementData) -> bool {
    if !matches!(el.tag.as_str(), "img" | "iframe") {
        return false;
    }
    let w = el
        .get_attr("width")
        .and_then(|v| v.trim_end_matches("px").parse::<u32>().ok());
    let h = el
        .get_attr("height")
        .and_then(|v| v.trim_end_matches("px").parse::<u32>().ok());
    if let (Some(width), Some(height)) = (w, h) {
        if width <= 1 && height <= 1 {
            return true;
        }
    }
    let styles = el.inline_styles();
    let sw = styles.get("width").map(String::as_str);
    let sh = styles.get("height").map(String::as_str);
    matches!((sw, sh), (Some("0" | "0px" | "1px"), Some("0" | "0px" | "1px")))
}

fn is_svg_geometry_primitive(tag: &str) -> bool {
    matches!(
        tag,
        "path"
            | "polygon"
            | "polyline"
            | "rect"
            | "circle"
            | "ellipse"
            | "line"
            | "defs"
            | "clippath"
            | "lineargradient"
            | "radialgradient"
            | "stop"
            | "mask"
            | "filter"
            | "g"
            | "use"
    )
}

fn is_obvious_ad_or_cookie_banner(el: &ElementData) -> bool {
    let id = el.id().unwrap_or("").to_ascii_lowercase();
    let cls = el.get_attr("class").unwrap_or("").to_ascii_lowercase();
    let combined = format!("{id} {cls}");
    const BANNER_TOKENS: &[&str] = &[
        "onetrust-consent",
        "cookie-banner",
        "cookie-consent",
        "gdpr-banner",
        "ad-slot",
        "google_ads_iframe",
        "dfp-ad",
    ];
    BANNER_TOKENS.iter().any(|tok| combined.contains(tok))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_scripts_hidden_pixels_svg_and_data_uris() {
        let big_b64 = "A".repeat(300);
        let html = format!(
            r#"
            <html>
              <head>
                <script>window.analytics = true;</script>
                <script type="application/ld+json">{{"@type":"Article","headline":"Test"}}</script>
                <style>body {{ margin: 0 }}</style>
              </head>
              <body>
                <!-- tracking comment -->
                <img src="https://track.example/p.gif" width="1" height="1" />
                <img id="hero" src="data:image/png;base64,{big_b64}" alt="Hero" />
                <div style="display: none">Hidden promo</div>
                <input type="hidden" name="csrf" value="tok123" />
                <svg aria-label="Search Icon"><title>Search</title><path d="M0 0 L10 10"/></svg>
                <nav><a href="/a">Home</a> <a href="/b">Docs</a> <a href="/c">Pricing</a></nav>
                <main>
                  <h1>Deep Dive into Rust Systems</h1>
                  <p>Arena allocation eliminates reference cycles, reduces heap fragmentation, and improves cache locality.</p>
                  <p>Combined with tolerant tokenization, agents can parse messy real-world HTML deterministically.</p>
                </main>
              </body>
            </html>
            "#
        );

        let mut dom = DomArena::parse(&html);
        let cleaner = DomCleaner::default();
        let stats = cleaner.clean_in_place(&mut dom);

        assert_eq!(stats.removed_scripts, 1); // ld+json preserved!
        assert_eq!(stats.removed_styles, 1);
        assert_eq!(stats.removed_comments, 1);
        assert_eq!(stats.removed_tracking_pixels, 1);
        assert_eq!(stats.removed_hidden, 1);
        assert_eq!(stats.collapsed_svg_nodes, 1);
        assert_eq!(stats.truncated_data_uris, 1);

        // Hidden CSRF input preserved for FormInspector
        assert_eq!(dom.elements_by_tag(NodeId::DOCUMENT_ROOT, "input").len(), 1);
        // Hero data URI truncated cleanly
        let hero = dom.element_by_id("hero").unwrap();
        assert!(dom
            .element(hero)
            .unwrap()
            .get_attr("src")
            .unwrap()
            .contains("[truncated"));

        let primary = cleaner.find_primary_content_root(&dom);
        assert_eq!(primary.tag, "main");
    }
}
