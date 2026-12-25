//! RFC 9309 `robots.txt` Parser, Domain Politeness Rate Controller, and Pagination Crawler.
//!
//! Enforces strict compliance with `robots.txt` (`Allow`/`Disallow` wildcard `*` and `$`
//! end-anchor longest-match precedence, `Crawl-delay`, `Sitemap`), per-origin politeness delays
//! and HTTP 429/503 backoff, canonical URL deduplication, and automatic next-page link discovery
//! with immediate halting if any crawled page triggers [`SafetyHaltDetector`].

use std::collections::{BTreeMap, HashSet, VecDeque};

use sha2::{Digest, Sha256};
use serde::{Deserialize, Serialize};

use crate::computer_use::{
    ComputerUseError, DistilledPage, DomDistiller,
    dom::{DomArena, NodeId},
    extract_metadata::MetadataExtractor,
    navigation::resolve_relative_url,
};

/// Single `Allow` or `Disallow` path rule inside a `robots.txt` user-agent group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RobotsPathRule {
    pub allow: bool,
    pub pattern: String,
    pub specificity_len: usize,
}

/// Parsed `robots.txt` policy for an origin.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RobotsPolicy {
    pub groups: Vec<(Vec<String>, Vec<RobotsPathRule>, Option<u64>)>,
    pub sitemaps: Vec<String>,
}

impl RobotsPolicy {
    /// Parse a `robots.txt` document according to RFC 9309 grouping and wildcard semantics.
    pub fn parse(content: &str) -> Self {
        let mut policy = Self::default();
        let mut current_agents: Vec<String> = Vec::new();
        let mut current_rules: Vec<RobotsPathRule> = Vec::new();
        let mut current_delay_ms: Option<u64> = None;
        let mut seen_rule_in_group = false;

        for raw_line in content.lines() {
            let without_comment = raw_line.split('#').next().unwrap_or("").trim();
            if without_comment.is_empty() {
                continue;
            }
            let Some((directive_raw, value_raw)) = without_comment.split_once(':') else {
                continue;
            };
            let directive = directive_raw.trim().to_ascii_lowercase();
            let value = value_raw.trim();

            match directive.as_str() {
                "user-agent" => {
                    if seen_rule_in_group && !current_agents.is_empty() {
                        policy.groups.push((
                            std::mem::take(&mut current_agents),
                            std::mem::take(&mut current_rules),
                            current_delay_ms.take(),
                        ));
                        seen_rule_in_group = false;
                    }
                    let ua = value.to_ascii_lowercase();
                    if !ua.is_empty() {
                        current_agents.push(ua);
                    }
                }
                "allow" | "disallow" => {
                    if current_agents.is_empty() {
                        continue;
                    }
                    seen_rule_in_group = true;
                    if directive == "disallow" && value.is_empty() {
                        // Empty `Disallow:` means allow all
                        continue;
                    }
                    current_rules.push(RobotsPathRule {
                        allow: directive == "allow",
                        pattern: value.to_owned(),
                        specificity_len: value.len(),
                    });
                }
                "crawl-delay" => {
                    seen_rule_in_group = true;
                    if let Ok(secs) = value.parse::<f64>() {
                        if secs.is_finite() && secs >= 0.0 {
                            current_delay_ms = Some((secs * 1000.0).round() as u64);
                        }
                    }
                }
                "sitemap" => {
                    if !value.is_empty() {
                        policy.sitemaps.push(value.to_owned());
                    }
                }
                _ => {}
            }
        }

        if !current_agents.is_empty() {
            policy
                .groups
                .push((current_agents, current_rules, current_delay_ms));
        }

        policy
    }

    /// Check whether `user_agent` is permitted to fetch `path_and_query` (e.g. `"/docs/api?v=2"`).
    pub fn is_allowed(&self, user_agent: &str, path_and_query: &str) -> bool {
        let ua_lower = user_agent.to_ascii_lowercase();
        let path = if path_and_query.is_empty() {
            "/"
        } else {
            path_and_query
        };

        let rules = self.matching_rules_for_ua(&ua_lower);
        if rules.is_empty() {
            return true;
        }

        // RFC 9309 §2.2.2: Most specific (longest pattern) matching rule wins; ties go to Allow!
        let mut best: Option<&RobotsPathRule> = None;
        for rule in rules {
            if robots_pattern_matches(&rule.pattern, path) {
                match best {
                    None => best = Some(rule),
                    Some(prev) => {
                        if rule.specificity_len > prev.specificity_len
                            || (rule.specificity_len == prev.specificity_len && rule.allow)
                        {
                            best = Some(rule);
                        }
                    }
                }
            }
        }

        best.map_or(true, |r| r.allow)
    }

    /// Effective `Crawl-delay` in milliseconds for `user_agent`, if specified.
    pub fn crawl_delay_ms(&self, user_agent: &str) -> Option<u64> {
        let ua_lower = user_agent.to_ascii_lowercase();
        // Specific UA match takes priority over `*`
        for (agents, _, delay) in &self.groups {
            if agents.iter().any(|a| a != "*" && ua_lower.contains(a)) && delay.is_some() {
                return *delay;
            }
        }
        for (agents, _, delay) in &self.groups {
            if agents.iter().any(|a| a == "*") && delay.is_some() {
                return *delay;
            }
        }
        None
    }

    fn matching_rules_for_ua<'a>(&'a self, ua_lower: &str) -> Vec<&'a RobotsPathRule> {
        let mut specific = Vec::new();
        let mut wildcard = Vec::new();
        for (agents, rules, _) in &self.groups {
            if agents.iter().any(|a| a != "*" && ua_lower.contains(a)) {
                specific.extend(rules.iter());
            } else if agents.iter().any(|a| a == "*") {
                wildcard.extend(rules.iter());
            }
        }
        if !specific.is_empty() {
            specific
        } else {
            wildcard
        }
    }
}

fn robots_pattern_matches(pattern: &str, path: &str) -> bool {
    let anchored_end = pattern.ends_with('$');
    let core = if anchored_end {
        &pattern[..pattern.len() - 1]
    } else {
        pattern
    };
    let parts: Vec<&str> = core.split('*').collect();

    let mut pos = 0usize;
    for (idx, seg) in parts.iter().enumerate() {
        if seg.is_empty() {
            continue;
        }
        if idx == 0 {
            if !path.starts_with(seg) {
                return false;
            }
            pos = seg.len();
        } else if let Some(found) = path[pos..].find(seg) {
            pos += found + seg.len();
        } else {
            return false;
        }
    }

    if anchored_end {
        if core.ends_with('*') {
            true
        } else {
            pos == path.len()
        }
    } else {
        true
    }
}

/// Per-host politeness state tracking minimum request spacing and HTTP backoff windows.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HostPolitenessBucket {
    policy: Option<RobotsPolicy>,
    next_allowed_epoch_ms: u64,
    consecutive_rate_limits: u32,
}

/// Politeness decision returned before fetching a URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FetchDecision {
    AllowedNow,
    WaitUntil { wait_ms: u64 },
    DisallowedByRobots { host: String, path: String },
}

/// Domain-level `robots.txt` and rate-limit politeness controller.
#[derive(Debug, Clone)]
pub struct PolitenessController {
    pub user_agent: String,
    pub default_min_delay_ms: u64,
    pub max_backoff_ms: u64,
    hosts: BTreeMap<String, HostPolitenessBucket>,
}

impl Default for PolitenessController {
    fn default() -> Self {
        Self {
            user_agent: "aumn-agent/0.4".to_owned(),
            default_min_delay_ms: 1_000,
            max_backoff_ms: 60_000,
            hosts: BTreeMap::new(),
        }
    }
}

impl PolitenessController {
    pub fn register_robots_txt(&mut self, origin_or_url: &str, robots_body: &str) {
        if let Some((host, _)) = split_host_and_path(origin_or_url) {
            let bucket = self.hosts.entry(host).or_default();
            bucket.policy = Some(RobotsPolicy::parse(robots_body));
        }
    }

    /// Evaluate whether `url` may be fetched at `now_epoch_ms`, reserving the slot if allowed.
    pub fn acquire_slot(&mut self, url: &str, now_epoch_ms: u64) -> FetchDecision {
        let Some((host, path)) = split_host_and_path(url) else {
            return FetchDecision::AllowedNow;
        };
        let bucket = self.hosts.entry(host.clone()).or_default();
        if let Some(policy) = &bucket.policy {
            if !policy.is_allowed(&self.user_agent, &path) {
                return FetchDecision::DisallowedByRobots { host, path };
            }
        }
        if now_epoch_ms < bucket.next_allowed_epoch_ms {
            return FetchDecision::WaitUntil {
                wait_ms: bucket.next_allowed_epoch_ms - now_epoch_ms,
            };
        }

        let crawl_delay = bucket
            .policy
            .as_ref()
            .and_then(|p| p.crawl_delay_ms(&self.user_agent))
            .unwrap_or(self.default_min_delay_ms)
            .max(self.default_min_delay_ms);

        bucket.next_allowed_epoch_ms = now_epoch_ms.saturating_add(crawl_delay);
        FetchDecision::AllowedNow
    }

    /// Record HTTP status feedback (backing off exponentially on `429` or `503`).
    pub fn record_response_status(
        &mut self,
        url: &str,
        http_status: u16,
        retry_after_secs: Option<u64>,
        now_epoch_ms: u64,
    ) {
        let Some((host, _)) = split_host_and_path(url) else {
            return;
        };
        let bucket = self.hosts.entry(host).or_default();
        if matches!(http_status, 429 | 503) {
            bucket.consecutive_rate_limits = bucket.consecutive_rate_limits.saturating_add(1);
            let exp_ms = self
                .default_min_delay_ms
                .saturating_mul(1u64 << bucket.consecutive_rate_limits.min(10))
                .min(self.max_backoff_ms);
            let retry_ms = retry_after_secs
                .map(|s| s.saturating_mul(1_000))
                .unwrap_or(0);
            let backoff = exp_ms.max(retry_ms).min(self.max_backoff_ms);
            bucket.next_allowed_epoch_ms = now_epoch_ms.saturating_add(backoff);
        } else if (200..400).contains(&http_status) {
            bucket.consecutive_rate_limits = 0;
        }
    }
}

/// Canonicalize a URL for crawl deduplication (drops `#fragment`, strips `utm_*`/`fbclid`/`gclid`, sorts query parameters).
pub fn canonicalize_crawl_url(url: &str) -> String {
    let without_frag = url.split('#').next().unwrap_or("").trim();
    let Some((base, query)) = without_frag.split_once('?') else {
        return without_frag.to_owned();
    };
    let mut kept_params: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            let key = pair.split('=').next().unwrap_or("").to_ascii_lowercase();
            !key.starts_with("utm_")
                && !matches!(key.as_str(), "fbclid" | "gclid" | "mc_cid" | "mc_eid" | "_hsenc")
        })
        .collect();
    kept_params.sort_unstable();
    if kept_params.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{}", kept_params.join("&"))
    }
}

fn split_host_and_path(url: &str) -> Option<(String, String)> {
    let (_, after_scheme) = url.split_once("://")?;
    let (authority, path) = match after_scheme.find('/') {
        Some(idx) => (&after_scheme[..idx], &after_scheme[idx..]),
        None => (after_scheme, "/"),
    };
    let host = authority.to_ascii_lowercase();
    let clean_path = path.split('#').next().unwrap_or("/");
    Some((host, clean_path.to_owned()))
}

/// Stateful pagination crawler frontier with content-hash deduplication and safety halt propagation.
#[derive(Debug, Clone)]
pub struct PaginationCrawler {
    pub max_pages: usize,
    pub same_host_only: bool,
    seed_host: Option<String>,
    distiller: DomDistiller,
    queue: VecDeque<(String, usize)>,
    visited_urls: HashSet<String>,
    visited_content_hashes: HashSet<String>,
    crawled_count: usize,
}

/// Outcome of ingesting a page in [`PaginationCrawler`].
#[derive(Debug, Clone)]
pub struct PageIngestResult {
    pub canonical_url: String,
    pub depth: usize,
    pub is_duplicate_content: bool,
    pub discovered_next_urls: Vec<String>,
    pub page: DistilledPage,
}

impl PaginationCrawler {
    pub fn new(seed_url: &str, max_pages: usize, same_host_only: bool) -> Self {
        let canon = canonicalize_crawl_url(seed_url);
        let seed_host = split_host_and_path(&canon).map(|(h, _)| h);
        let mut queue = VecDeque::new();
        let mut visited_urls = HashSet::new();
        visited_urls.insert(canon.clone());
        queue.push_back((canon, 0));

        Self {
            max_pages,
            same_host_only,
            seed_host,
            distiller: DomDistiller::default(),
            queue,
            visited_urls,
            visited_content_hashes: HashSet::new(),
            crawled_count: 0,
        }
    }

    /// Pop the next queued `(url, depth)` if under `max_pages` budget.
    pub fn next_url(&mut self) -> Option<(String, usize)> {
        if self.crawled_count >= self.max_pages {
            return None;
        }
        self.queue.pop_front()
    }

    /// Process fetched HTML for `url`, immediately halting on safety gates (`CAPTCHA`, `AUTH`, etc.),
    /// deduplicating near-identical body text via SHA-256, and enqueueing discovered next-page URLs.
    pub fn ingest_page(
        &mut self,
        url: &str,
        depth: usize,
        html: &str,
        politeness: &PolitenessController,
    ) -> Result<PageIngestResult, ComputerUseError> {
        let canonical_url = canonicalize_crawl_url(url);
        let page = self.distiller.distill_html(html, Some(&canonical_url));

        // Strict policy: halt immediately if a crawled page triggers CAPTCHA / anti-bot / auth / payment wall!
        page.ensure_safe_to_act()?;

        self.crawled_count += 1;
        let body_text = page
            .cleaned_dom
            .normalized_text(page.cleaned_dom.document_root());
        let mut hasher = Sha256::new();
        hasher.update(body_text.as_bytes());
        let digest_hex = format!("{:x}", hasher.finalize());
        let is_duplicate_content = !self.visited_content_hashes.insert(digest_hex);

        let mut discovered_next_urls = Vec::new();
        if !is_duplicate_content && self.crawled_count < self.max_pages {
            for next_raw in discover_pagination_links(&page.cleaned_dom, &canonical_url) {
                let next_canon = canonicalize_crawl_url(&next_raw);
                if self.same_host_only {
                    let next_host = split_host_and_path(&next_canon).map(|(h, _)| h);
                    if next_host != self.seed_host {
                        continue;
                    }
                }
                if let Some((host, path)) = split_host_and_path(&next_canon) {
                    if let Some(policy) = politeness.hosts.get(&host).and_then(|b| b.policy.as_ref())
                    {
                        if !policy.is_allowed(&politeness.user_agent, &path) {
                            continue;
                        }
                    }
                }
                if self.visited_urls.insert(next_canon.clone()) {
                    self.queue.push_back((next_canon.clone(), depth + 1));
                    discovered_next_urls.push(next_canon);
                }
            }
        }

        Ok(PageIngestResult {
            canonical_url,
            depth,
            is_duplicate_content,
            discovered_next_urls,
            page,
        })
    }
}

/// Discover pagination next-page links from `<link rel="next">`, `<a rel="next">`, and pagination nav anchors.
pub fn discover_pagination_links(arena: &DomArena, base_url: &str) -> Vec<String> {
    let mut links = Vec::new();
    let meta = MetadataExtractor::extract(arena, Some(base_url));
    if let Some(rel_next) = meta.next_page_url {
        links.push(rel_next);
    }

    for aid in arena.elements_by_tag(NodeId::DOCUMENT_ROOT, "a") {
        let Some(el) = arena.element(aid) else {
            continue;
        };
        let Some(href) = el.get_attr("href").filter(|h| !h.is_empty() && !h.starts_with('#') && !h.starts_with("javascript:")) else {
            continue;
        };
        let rel_is_next = el
            .get_attr("rel")
            .is_some_and(|r| r.split_ascii_whitespace().any(|t| t.eq_ignore_ascii_case("next")));
        let aria_lower = el.get_attr("aria-label").unwrap_or("").to_ascii_lowercase();
        let text_lower = arena.normalized_text(aid).to_ascii_lowercase();
        let clean_txt = text_lower.trim_matches(['›', '»', '→', '>', ' ']);

        let looks_like_next = rel_is_next
            || aria_lower.contains("next page")
            || matches!(clean_txt, "next" | "next page" | "older posts" | "more results")
            || matches!(text_lower.trim(), "next ›" | "next »" | "next →");

        if looks_like_next {
            let resolved = resolve_relative_url(base_url, href);
            if !links.contains(&resolved) {
                links.push(resolved);
            }
        }
    }
    links
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_robots_rfc9309_precedence_politeness_and_pagination() {
        let robots = r#"
            User-agent: *
            Disallow: /admin
            Disallow: /docs/*.pdf$
            Allow: /docs/public
            Disallow: /docs/
            Crawl-delay: 2
        "#;
        let mut politeness = PolitenessController::default();
        politeness.register_robots_txt("https://site.example", robots);

        assert_eq!(
            politeness.acquire_slot("https://site.example/admin/users", 1_000),
            FetchDecision::DisallowedByRobots {
                host: "site.example".to_owned(),
                path: "/admin/users".to_owned()
            }
        );
        // Longest match `/docs/public` overrides shorter `/docs/`
        assert_eq!(
            politeness.acquire_slot("https://site.example/docs/public/guide", 1_000),
            FetchDecision::AllowedNow
        );
        // Subsequent immediate request waits for Crawl-delay (2000ms)
        assert_eq!(
            politeness.acquire_slot("https://site.example/docs/public/p2", 1_500),
            FetchDecision::WaitUntil { wait_ms: 1_500 }
        );

        let mut crawler =
            PaginationCrawler::new("https://site.example/blog?utm_source=x&page=1", 5, true);
        let (first_url, depth) = crawler.next_url().unwrap();
        assert_eq!(first_url, "https://site.example/blog?page=1");
        let res = crawler
            .ingest_page(
                &first_url,
                depth,
                r#"<html><body><article>Post 1</article><a href="/blog?page=2&fbclid=99">Next ›</a><a href="/admin">Next</a></body></html>"#,
                &politeness,
            )
            .unwrap();
        // `/admin` filtered out by robots.txt; `/blog?page=2` canonicalized without `fbclid`!
        assert_eq!(
            res.discovered_next_urls,
            vec!["https://site.example/blog?page=2"]
        );
    }
}
