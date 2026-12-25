//! Structured Web Metadata Extractor: JSON-LD, OpenGraph, Twitter Cards, Link Relations,
//! Feed Discovery, and HTML5 Microdata (`itemscope` / `itemtype` / `itemprop` / `itemref`).

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::computer_use::{
    dom::{DomArena, ElementData, NodeId, NodeKind},
    navigation::resolve_relative_url,
};

/// OpenGraph & Twitter Card social/article preview metadata.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SocialCardMetadata {
    pub og_title: Option<String>,
    pub og_type: Option<String>,
    pub og_url: Option<String>,
    pub og_description: Option<String>,
    pub og_site_name: Option<String>,
    pub og_images: Vec<String>,
    pub twitter_card: Option<String>,
    pub twitter_site: Option<String>,
    pub twitter_title: Option<String>,
    pub twitter_description: Option<String>,
    pub extra_properties: BTreeMap<String, String>,
}

/// Discovered RSS / Atom / JSON Feed `<link rel="alternate">` endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredFeedLink {
    pub href: String,
    pub mime_type: String,
    pub title: Option<String>,
}

/// Value of an HTML5 Microdata `itemprop`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MicrodataValue {
    Text(String),
    Nested(MicrodataItem),
}

/// Recursive HTML5 Microdata (`itemscope`) entity.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MicrodataItem {
    pub item_types: Vec<String>,
    pub item_id: Option<String>,
    pub properties: BTreeMap<String, Vec<MicrodataValue>>,
}

/// Complete structured metadata extracted from an HTML document.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PageMetadata {
    pub title: Option<String>,
    pub description: Option<String>,
    pub author: Option<String>,
    pub keywords: Vec<String>,
    pub language: Option<String>,
    pub canonical_url: Option<String>,
    pub next_page_url: Option<String>,
    pub prev_page_url: Option<String>,
    pub robots_directives: Vec<String>,
    pub social: SocialCardMetadata,
    pub feeds: Vec<DiscoveredFeedLink>,
    pub json_ld_objects: Vec<JsonValue>,
    pub microdata_items: Vec<MicrodataItem>,
}

/// Stateless metadata extractor scanning `<head>` and `<body>` semantic annotations.
#[derive(Debug, Clone, Default)]
pub struct MetadataExtractor;

impl MetadataExtractor {
    pub fn extract(arena: &DomArena, page_url: Option<&str>) -> PageMetadata {
        let base = page_url.or(arena.base_url.as_deref()).unwrap_or("");
        let mut meta = PageMetadata {
            title: arena.title(),
            language: arena
                .document_element()
                .and_then(|h| arena.element(h))
                .and_then(|e| e.get_attr("lang").or_else(|| e.get_attr("xml:lang")))
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned),
            ..PageMetadata::default()
        };

        Self::extract_meta_tags(arena, base, &mut meta);
        Self::extract_link_relations(arena, base, &mut meta);
        meta.json_ld_objects = Self::extract_json_ld(arena);
        meta.microdata_items = Self::extract_microdata(arena, base);
        meta
    }

    fn extract_meta_tags(arena: &DomArena, base: &str, out: &mut PageMetadata) {
        for mid in arena.elements_by_tag(NodeId::DOCUMENT_ROOT, "meta") {
            let Some(el) = arena.element(mid) else {
                continue;
            };
            let Some(content) = el
                .get_attr("content")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };

            let key = el
                .get_attr("property")
                .or_else(|| el.get_attr("name"))
                .or_else(|| el.get_attr("itemprop"))
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();

            if key.is_empty() {
                continue;
            }

            match key.as_str() {
                "description" if out.description.is_none() => {
                    out.description = Some(content.to_owned());
                }
                "author" | "article:author" | "dc.creator" if out.author.is_none() => {
                    out.author = Some(content.to_owned());
                }
                "keywords" => {
                    out.keywords.extend(
                        content
                            .split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned),
                    );
                }
                "robots" | "googlebot" => {
                    out.robots_directives.extend(
                        content
                            .split(',')
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty()),
                    );
                }
                "og:title" => out.social.og_title = Some(content.to_owned()),
                "og:type" => out.social.og_type = Some(content.to_owned()),
                "og:url" => {
                    out.social.og_url = Some(resolve_if_base(base, content));
                }
                "og:description" => out.social.og_description = Some(content.to_owned()),
                "og:site_name" => out.social.og_site_name = Some(content.to_owned()),
                "og:image" | "og:image:url" | "og:image:secure_url" => {
                    out.social.og_images.push(resolve_if_base(base, content));
                }
                "twitter:card" => out.social.twitter_card = Some(content.to_owned()),
                "twitter:site" => out.social.twitter_site = Some(content.to_owned()),
                "twitter:title" => out.social.twitter_title = Some(content.to_owned()),
                "twitter:description" => {
                    out.social.twitter_description = Some(content.to_owned());
                }
                other if other.starts_with("og:")
                    || other.starts_with("twitter:")
                    || other.starts_with("article:") =>
                {
                    out.social
                        .extra_properties
                        .insert(other.to_owned(), content.to_owned());
                }
                _ => {}
            }
        }
    }

    fn extract_link_relations(arena: &DomArena, base: &str, out: &mut PageMetadata) {
        for lid in arena.elements_by_tag(NodeId::DOCUMENT_ROOT, "link") {
            let Some(el) = arena.element(lid) else {
                continue;
            };
            let Some(href_raw) = el
                .get_attr("href")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let href = resolve_if_base(base, href_raw);
            let rel_tokens: Vec<String> = el
                .get_attr("rel")
                .unwrap_or("")
                .split_ascii_whitespace()
                .map(|r| r.to_ascii_lowercase())
                .collect();

            if rel_tokens.iter().any(|r| r == "canonical") && out.canonical_url.is_none() {
                out.canonical_url = Some(href.clone());
            }
            if rel_tokens.iter().any(|r| r == "next") && out.next_page_url.is_none() {
                out.next_page_url = Some(href.clone());
            }
            if rel_tokens.iter().any(|r| r == "prev" || r == "previous")
                && out.prev_page_url.is_none()
            {
                out.prev_page_url = Some(href.clone());
            }
            if rel_tokens.iter().any(|r| r == "alternate") {
                if let Some(mime) = el.get_attr("type").map(|t| t.trim().to_ascii_lowercase()) {
                    if matches!(
                        mime.as_str(),
                        "application/rss+xml"
                            | "application/atom+xml"
                            | "application/feed+json"
                            | "application/json"
                    ) {
                        out.feeds.push(DiscoveredFeedLink {
                            href,
                            mime_type: mime,
                            title: el.get_attr("title").map(str::to_owned),
                        });
                    }
                }
            }
        }
    }

    /// Parse all `<script type="application/ld+json">` blocks, flattening top-level arrays.
    pub fn extract_json_ld(arena: &DomArena) -> Vec<JsonValue> {
        let mut objects = Vec::new();
        for sid in arena.elements_by_tag(NodeId::DOCUMENT_ROOT, "script") {
            let Some(el) = arena.element(sid) else {
                continue;
            };
            let is_ld = el
                .get_attr("type")
                .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/ld+json"));
            if !is_ld {
                continue;
            }
            let raw: String = arena
                .children(sid)
                .into_iter()
                .filter_map(|cid| match &arena.get(cid)?.kind {
                    NodeKind::Text(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect();
            let cleaned = strip_html_comment_wrappers(raw.trim());
            if cleaned.is_empty() {
                continue;
            }
            if let Ok(parsed) = serde_json::from_str::<JsonValue>(cleaned) {
                match parsed {
                    JsonValue::Array(items) => objects.extend(items),
                    other => objects.push(other),
                }
            }
        }
        objects
    }

    /// Extract top-level HTML5 Microdata (`itemscope` without `itemprop` on self, or unparented).
    pub fn extract_microdata(arena: &DomArena, base: &str) -> Vec<MicrodataItem> {
        let mut items = Vec::new();
        for nid in arena.descendants(NodeId::DOCUMENT_ROOT) {
            let Some(el) = arena.element(nid) else {
                continue;
            };
            if !el.has_attr("itemscope") {
                continue;
            }
            // Nested `itemscope` carrying `itemprop` inside another `itemscope` is attached to its parent
            let has_parent_scope = arena
                .ancestors(nid)
                .into_iter()
                .any(|aid| arena.element(aid).is_some_and(|ae| ae.has_attr("itemscope")));
            if el.has_attr("itemprop") && has_parent_scope {
                continue;
            }
            let mut visited = HashSet::new();
            items.push(build_microdata_item(arena, nid, base, &mut visited));
        }
        items
    }
}

fn build_microdata_item(
    arena: &DomArena,
    scope_root: NodeId,
    base: &str,
    visited_scopes: &mut HashSet<NodeId>,
) -> MicrodataItem {
    visited_scopes.insert(scope_root);
    let mut item = MicrodataItem::default();
    let Some(root_el) = arena.element(scope_root) else {
        return item;
    };

    if let Some(types) = root_el.get_attr("itemtype") {
        item.item_types = types
            .split_ascii_whitespace()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
    }
    item.item_id = root_el
        .get_attr("itemid")
        .filter(|s| !s.is_empty())
        .map(|id| resolve_if_base(base, id));

    let mut roots_to_scan = arena.children(scope_root);
    // Resolve `itemref="id1 id2"` external property roots per HTML5 Microdata spec
    if let Some(refs) = root_el.get_attr("itemref") {
        for ref_id in refs.split_ascii_whitespace() {
            if let Some(ext_node) = arena.element_by_id(ref_id) {
                roots_to_scan.push(ext_node);
            }
        }
    }

    for start in roots_to_scan {
        collect_microdata_props(arena, start, base, visited_scopes, &mut item.properties);
    }

    item
}

fn collect_microdata_props(
    arena: &DomArena,
    node: NodeId,
    base: &str,
    visited_scopes: &mut HashSet<NodeId>,
    props: &mut BTreeMap<String, Vec<MicrodataValue>>,
) {
    let Some(el) = arena.element(node) else {
        return;
    };

    if let Some(prop_names) = el.get_attr("itemprop") {
        let val = if el.has_attr("itemscope") {
            if visited_scopes.contains(&node) {
                return;
            }
            MicrodataValue::Nested(build_microdata_item(arena, node, base, visited_scopes))
        } else {
            MicrodataValue::Text(extract_microdata_scalar(arena, node, el, base))
        };

        for name in prop_names.split_ascii_whitespace() {
            if !name.is_empty() {
                props.entry(name.to_owned()).or_default().push(val.clone());
            }
        }

        // Do not descend into a nested `itemscope`'s children for the outer item
        if el.has_attr("itemscope") {
            return;
        }
    } else if el.has_attr("itemscope") {
        return;
    }

    for cid in arena.children(node) {
        collect_microdata_props(arena, cid, base, visited_scopes, props);
    }
}

fn extract_microdata_scalar(
    arena: &DomArena,
    node: NodeId,
    el: &ElementData,
    base: &str,
) -> String {
    match el.tag.as_str() {
        "meta" => el.get_attr("content").unwrap_or("").to_owned(),
        "a" | "area" | "link" => el
            .get_attr("href")
            .map_or_else(String::new, |h| resolve_if_base(base, h)),
        "img" | "audio" | "embed" | "iframe" | "source" | "track" | "video" => el
            .get_attr("src")
            .map_or_else(String::new, |s| resolve_if_base(base, s)),
        "data" | "meter" => el
            .get_attr("value")
            .map_or_else(|| arena.normalized_text(node), str::to_owned),
        "time" => el
            .get_attr("datetime")
            .map_or_else(|| arena.normalized_text(node), str::to_owned),
        _ => arena.normalized_text(node),
    }
}

fn resolve_if_base(base: &str, raw: &str) -> String {
    if base.is_empty() {
        raw.to_owned()
    } else {
        resolve_relative_url(base, raw)
    }
}

fn strip_html_comment_wrappers(raw: &str) -> &str {
    raw.trim_start_matches("<!--")
        .trim_end_matches("-->")
        .trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_opengraph_json_ld_feeds_and_nested_microdata() {
        let html = r#"
            <html lang="en">
              <head>
                <title>Rust 2024 Release Notes</title>
                <meta name="description" content="Edition 2024 overview" />
                <meta property="og:title" content="Rust 2024" />
                <meta property="og:image" content="/images/rust2024.png" />
                <link rel="canonical" href="https://blog.example/rust-2024" />
                <link rel="next" href="/rust-2024?page=2" />
                <link rel="alternate" type="application/atom+xml" title="Atom" href="/feed.xml" />
                <script type="application/ld+json">
                  {"@context":"https://schema.org","@type":"TechArticle","headline":"Rust 2024"}
                </script>
              </head>
              <body>
                <div itemscope itemtype="https://schema.org/Product">
                  <span itemprop="name">Ferris Plush</span>
                  <div itemprop="offers" itemscope itemtype="https://schema.org/Offer">
                    <meta itemprop="priceCurrency" content="USD" />
                    <span itemprop="price">29.00</span>
                  </div>
                </div>
              </body>
            </html>
        "#;
        let dom = DomArena::parse(html);
        let meta = MetadataExtractor::extract(&dom, Some("https://blog.example/rust-2024"));

        assert_eq!(meta.language.as_deref(), Some("en"));
        assert_eq!(meta.social.og_title.as_deref(), Some("Rust 2024"));
        assert_eq!(
            meta.social.og_images,
            vec!["https://blog.example/images/rust2024.png"]
        );
        assert_eq!(
            meta.next_page_url.as_deref(),
            Some("https://blog.example/rust-2024?page=2")
        );
        assert_eq!(meta.feeds.len(), 1);
        assert_eq!(meta.json_ld_objects.len(), 1);
        assert_eq!(meta.microdata_items.len(), 1);
        assert_eq!(
            meta.microdata_items[0].properties.get("name"),
            Some(&vec![MicrodataValue::Text("Ferris Plush".to_owned())])
        );
    }
}
