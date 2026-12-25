//! Source Credibility & Domain Diversity Scorer.
//!
//! Evaluates retrieved source documents across authority tier, methodological
//! rigor, temporal freshness decay, sensationalism/promotional penalties, and
//! cross-corpus echo-chamber / syndication deduplication. Computes corpus-level
//! Shannon domain entropy and Herfindahl-Hirschman concentration (HHI).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{
    TextSpan, char_shingle_similarity, deterministic_digest_hex,
};

/// Canonical authority tier inferred from host, publication metadata, and structural cues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum DomainTier {
    /// Government statistics, standards bodies (IETF/W3C/ISO), statutory registries.
    PrimaryCanonical,
    /// Peer-reviewed journals, arXiv/ACM/IEEE/Nature/PubMed/DOI preprints & proceedings.
    PeerReviewedAcademic,
    /// Official vendor/project technical documentation and specification manuals.
    OfficialDocumentation,
    /// Established editorial or investigative journalism with editorial standards.
    EstablishedJournalism,
    /// Engineering blogs, practitioner benchmarks, and postmortems.
    TechnicalPractitioner,
    /// Q&A forums, social discussions, issue threads, and user commentary.
    CommunityForum,
    /// Affiliate marketing, SEO content farms, or unverified anonymous pages.
    PromotionalOrUnknown,
}

impl DomainTier {
    pub fn prior_authority_score(self) -> f64 {
        match self {
            Self::PrimaryCanonical => 0.94,
            Self::PeerReviewedAcademic => 0.91,
            Self::OfficialDocumentation => 0.87,
            Self::EstablishedJournalism => 0.78,
            Self::TechnicalPractitioner => 0.74,
            Self::CommunityForum => 0.52,
            Self::PromotionalOrUnknown => 0.34,
        }
    }

    pub fn is_primary_or_academic(self) -> bool {
        matches!(
            self,
            Self::PrimaryCanonical | Self::PeerReviewedAcademic | Self::OfficialDocumentation
        )
    }
}

/// Immutable source document ingested during research retrieval.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceDocument {
    pub doc_id: String,
    pub url: String,
    pub title: String,
    pub author: Option<String>,
    /// Publication timestamp as Unix epoch days (e.g., `2026-01-01` ~= 20454).
    pub published_epoch_days: Option<i64>,
    pub raw_text: String,
    /// Optional explicit content type or venue hint (`"rfc"`, `"paper"`, `"docs"`, `"blog"`).
    pub venue_hint: Option<String>,
}

impl SourceDocument {
    pub fn new(url: impl Into<String>, title: impl Into<String>, raw_text: impl Into<String>) -> Self {
        let url_s = url.into();
        let title_s = title.into();
        let text_s = raw_text.into();
        let doc_id = format!(
            "doc-{}",
            deterministic_digest_hex(&format!("{url_s}:{title_s}:{}", text_s.len()), 10)
        );
        Self {
            doc_id,
            url: url_s,
            title: title_s,
            author: None,
            published_epoch_days: None,
            raw_text: text_s,
            venue_hint: None,
        }
    }

    pub fn with_metadata(
        mut self,
        author: Option<String>,
        published_epoch_days: Option<i64>,
        venue_hint: Option<String>,
    ) -> Self {
        self.author = author;
        self.published_epoch_days = published_epoch_days;
        self.venue_hint = venue_hint;
        self
    }

    /// Extracts canonical registrable root domain from `self.url`.
    pub fn root_domain(&self) -> String {
        extract_root_domain(&self.url)
    }
}

/// Verified UTF-8 passage window anchored inside a `SourceDocument`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidencePassage {
    pub passage_id: String,
    pub doc_id: String,
    pub root_domain: String,
    pub span: TextSpan,
    pub quote: String,
    pub relevance_score: f64,
    pub source_credibility: f64,
}

impl EvidencePassage {
    /// Verifies that `self.quote` matches the exact byte slice `self.span` in `doc.raw_text`.
    pub fn verify_against_document(&self, doc: &SourceDocument) -> bool {
        if self.doc_id != doc.doc_id {
            return false;
        }
        match self.span.slice(&doc.raw_text) {
            Some(exact) => exact == self.quote,
            None => false,
        }
    }
}

/// Detailed multi-factor credibility breakdown for one `SourceDocument`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredibilityProfile {
    pub doc_id: String,
    pub root_domain: String,
    pub tier: DomainTier,
    pub domain_authority: f64,
    pub methodological_rigor: f64,
    pub freshness_score: f64,
    pub promotional_penalty: f64,
    /// Cluster identifier grouping near-duplicate / syndicated copies of the same text.
    pub syndication_cluster_id: String,
    /// `true` if another higher-credibility document in the same syndication cluster supersedes this copy.
    pub is_syndicated_echo: bool,
    /// Composite credibility score in `[0.05, 0.99]`.
    pub composite_score: f64,
}

/// Corpus-level diversity & independence diagnostics across all retrieved sources.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainDiversityReport {
    pub total_documents: usize,
    pub unique_root_domains: usize,
    pub independent_syndication_clusters: usize,
    /// Herfindahl-Hirschman Index in `(0.0, 1.0]` (`1.0` = monopoly single domain, `< 0.25` = diversified).
    pub domain_hhi: f64,
    /// Normalized Shannon evenness across root domains in `[0.0, 1.0]`.
    pub domain_shannon_evenness: f64,
    /// Normalized Shannon diversity across `DomainTier` categories in `[0.0, 1.0]`.
    pub tier_diversity_score: f64,
    pub tier_distribution: BTreeMap<String, usize>,
    pub has_primary_or_academic_anchor: bool,
    /// Overall independence multiplier in `[0.20, 1.0]` penalizing monoculture echo chambers.
    pub effective_diversity_score: f64,
}

/// Configuration for credibility & diversity evaluation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredibilityConfig {
    /// Reference current date in Unix epoch days for freshness decay calculations.
    pub reference_epoch_days: i64,
    /// Freshness half-life in days (e.g., 730 days = 2 years).
    pub freshness_half_life_days: f64,
    /// Character 5-shingle similarity threshold above which two documents are marked syndicated echoes.
    pub syndication_shingle_threshold: f64,
    /// Custom domain tier overrides (`"internal.corp" -> OfficialDocumentation`).
    pub domain_overrides: BTreeMap<String, DomainTier>,
}

impl Default for CredibilityConfig {
    fn default() -> Self {
        Self {
            reference_epoch_days: 20_812, // ~Late 2026
            freshness_half_life_days: 900.0,
            syndication_shingle_threshold: 0.76,
            domain_overrides: BTreeMap::new(),
        }
    }
}

/// Multi-signal source credibility and corpus diversity analyzer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceCredibilityScorer {
    pub config: CredibilityConfig,
}

impl SourceCredibilityScorer {
    pub fn new(config: CredibilityConfig) -> Self {
        Self { config }
    }

    /// Evaluates a single document's intrinsic credibility (prior to cross-doc syndication clustering).
    pub fn score_single(&self, doc: &SourceDocument) -> CredibilityProfile {
        let root_domain = doc.root_domain();
        let tier = self.classify_domain_tier(&root_domain, &doc.url, doc.venue_hint.as_deref());
        let domain_authority = tier.prior_authority_score();
        let methodological_rigor = assess_methodological_rigor(doc);
        let freshness_score = self.compute_freshness(doc.published_epoch_days, tier);
        let promotional_penalty = assess_promotional_and_sensational_penalty(doc);

        let raw = 0.48 * domain_authority
            + 0.28 * methodological_rigor
            + 0.16 * freshness_score
            + 0.08 * if doc.author.is_some() { 0.85 } else { 0.45 }
            - promotional_penalty;

        CredibilityProfile {
            doc_id: doc.doc_id.clone(),
            root_domain,
            tier,
            domain_authority,
            methodological_rigor,
            freshness_score,
            promotional_penalty,
            syndication_cluster_id: doc.doc_id.clone(),
            is_syndicated_echo: false,
            composite_score: raw.clamp(0.05, 0.99),
        }
    }

    /// Evaluates an entire corpus, detecting near-duplicate syndicated echoes and computing diversity indices.
    pub fn evaluate_corpus(
        &self,
        docs: &[SourceDocument],
    ) -> (BTreeMap<String, CredibilityProfile>, DomainDiversityReport) {
        let mut profiles: Vec<CredibilityProfile> =
            docs.iter().map(|d| self.score_single(d)).collect();

        // Cluster near-duplicate syndicated texts via single-linkage over char 5-shingles
        let n = docs.len();
        let mut parent: Vec<usize> = (0..n).collect();
        for i in 0..n {
            for j in (i + 1)..n {
                let sim = char_shingle_similarity(&docs[i].raw_text, &docs[j].raw_text, 5);
                if sim >= self.config.syndication_shingle_threshold {
                    union_indices(&mut parent, i, j);
                }
            }
        }

        let mut clusters: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for idx in 0..n {
            let root = find_root(&mut parent, idx);
            clusters.entry(root).or_default().push(idx);
        }

        for members in clusters.values() {
            // Canonical representative is the member with highest intrinsic composite_score
            let mut best_idx = members[0];
            for &m in &members[1..] {
                if profiles[m].composite_score > profiles[best_idx].composite_score {
                    best_idx = m;
                }
            }
            let cluster_id = format!("syn-{}", profiles[best_idx].doc_id);
            for &m in members {
                profiles[m].syndication_cluster_id = cluster_id.clone();
                if m != best_idx {
                    profiles[m].is_syndicated_echo = true;
                    // Discount echoed copies so downstream Bayesian pooling cannot double-count press releases
                    profiles[m].composite_score = (profiles[m].composite_score * 0.35).max(0.05);
                }
            }
        }

        let diversity = compute_diversity_report(&profiles, clusters.len());
        let profile_map = profiles
            .into_iter()
            .map(|p| (p.doc_id.clone(), p))
            .collect();
        (profile_map, diversity)
    }

    pub fn classify_domain_tier(
        &self,
        root_domain: &str,
        full_url: &str,
        venue_hint: Option<&str>,
    ) -> DomainTier {
        if let Some(&override_tier) = self.config.domain_overrides.get(root_domain) {
            return override_tier;
        }
        let lower_url = full_url.to_lowercase();
        if let Some(hint) = venue_hint {
            match hint.to_lowercase().as_str() {
                "rfc" | "standard" | "gov" | "statute" => return DomainTier::PrimaryCanonical,
                "paper" | "journal" | "academic" | "preprint" => {
                    return DomainTier::PeerReviewedAcademic;
                }
                "docs" | "documentation" | "manual" | "spec" => {
                    return DomainTier::OfficialDocumentation;
                }
                "news" | "journalism" => return DomainTier::EstablishedJournalism,
                "forum" | "community" => return DomainTier::CommunityForum,
                _ => {}
            }
        }

        if root_domain.ends_with(".gov")
            || root_domain.ends_with(".mil")
            || matches!(
                root_domain,
                "ietf.org" | "rfc-editor.org" | "w3.org" | "iso.org" | "nist.gov" | "who.int"
            )
        {
            return DomainTier::PrimaryCanonical;
        }

        if root_domain.ends_with(".edu")
            || root_domain.ends_with(".ac.uk")
            || matches!(
                root_domain,
                "arxiv.org"
                    | "acm.org"
                    | "ieee.org"
                    | "usenix.org"
                    | "vldb.org"
                    | "nature.com"
                    | "science.org"
                    | "doi.org"
                    | "nih.gov"
                    | "springer.com"
            )
        {
            return DomainTier::PeerReviewedAcademic;
        }

        if lower_url.contains("://docs.")
            || lower_url.contains("/docs/")
            || lower_url.contains("/manual/")
            || lower_url.contains("/reference/")
            || matches!(
                root_domain,
                "rust-lang.org"
                    | "postgresql.org"
                    | "sqlite.org"
                    | "kubernetes.io"
                    | "kernel.org"
                    | "duckdb.org"
            )
        {
            return DomainTier::OfficialDocumentation;
        }

        if matches!(
            root_domain,
            "reuters.com"
                | "apnews.com"
                | "ft.com"
                | "bloomberg.com"
                | "economist.com"
                | "nytimes.com"
                | "wsj.com"
                | "arstechnica.com"
                | "lwn.net"
        ) {
            return DomainTier::EstablishedJournalism;
        }

        if matches!(
            root_domain,
            "reddit.com"
                | "news.ycombinator.com"
                | "stackoverflow.com"
                | "stackexchange.com"
                | "quora.com"
                | "discourse.org"
        ) || lower_url.contains("/issues/")
            || lower_url.contains("/discussions/")
        {
            return DomainTier::CommunityForum;
        }

        if lower_url.contains("utm_source=")
            || lower_url.contains("affiliate")
            || lower_url.contains("/sponsored/")
            || root_domain.contains("top10")
            || root_domain.contains("bestreviews")
        {
            return DomainTier::PromotionalOrUnknown;
        }

        if lower_url.contains("engineering")
            || lower_url.contains("/blog/")
            || lower_url.contains("github.com")
        {
            return DomainTier::TechnicalPractitioner;
        }

        DomainTier::TechnicalPractitioner
    }

    fn compute_freshness(&self, published_epoch_days: Option<i64>, tier: DomainTier) -> f64 {
        let Some(pub_days) = published_epoch_days else {
            return if tier.is_primary_or_academic() {
                0.70
            } else {
                0.50
            };
        };
        let age_days = (self.config.reference_epoch_days - pub_days).max(0) as f64;
        let half_life = if matches!(tier, DomainTier::PrimaryCanonical | DomainTier::PeerReviewedAcademic) {
            self.config.freshness_half_life_days * 1.6
        } else {
            self.config.freshness_half_life_days
        };
        if half_life <= 1.0 {
            return 0.5;
        }
        // Exponential half-life decay floored at 0.25 so foundational papers retain baseline credit
        let decay = (-std::f64::consts::LN_2 * (age_days / half_life)).exp();
        (0.25 + 0.75 * decay).clamp(0.25, 1.0)
    }
}

fn assess_methodological_rigor(doc: &SourceDocument) -> f64 {
    let text = &doc.raw_text;
    if text.is_empty() {
        return 0.1;
    }
    let lower = text.to_lowercase();
    let word_count = text.split_whitespace().count();

    let mut score: f64 = 0.35;
    // Depth of content
    if word_count >= 120 {
        score += 0.15;
    } else if word_count >= 40 {
        score += 0.08;
    }

    // Quantitative evidence density (numbers with units, percentages, intervals)
    let numeric_tokens = text
        .split_whitespace()
        .filter(|w| w.chars().any(|c| c.is_ascii_digit()))
        .count();
    if numeric_tokens >= 4 {
        score += 0.18;
    } else if numeric_tokens >= 1 {
        score += 0.10;
    }

    // Empirical / methodological markers
    let rigor_markers = [
        "methodology",
        "benchmark",
        "dataset",
        "confidence interval",
        "p99",
        "median",
        "latency",
        "sample size",
        "experiment",
        "measured",
        "specification",
        "rfc ",
        "doi:",
        "table ",
    ];
    let marker_hits = rigor_markers
        .iter()
        .filter(|&&m| lower.contains(m))
        .count();
    score += (marker_hits as f64 * 0.07).min(0.28);

    score.clamp(0.10, 0.98)
}

fn assess_promotional_and_sensational_penalty(doc: &SourceDocument) -> f64 {
    let combined = format!("{} {}", doc.title, doc.raw_text).to_lowercase();
    let spam_markers = [
        "buy now",
        "limited time offer",
        "guaranteed 100x",
        "shocking secret",
        "click here to subscribe",
        "promo code",
        "sponsored post",
        "revolutionary game-changer",
        "destroy the competition",
    ];
    let hits = spam_markers
        .iter()
        .filter(|&&m| combined.contains(m))
        .count();
    let exclamations = doc.raw_text.chars().filter(|&c| c == '!').count();
    let exclaim_penalty = if exclamations >= 4 { 0.08 } else { 0.0 };

    ((hits as f64 * 0.11) + exclaim_penalty).min(0.45)
}

fn compute_diversity_report(
    profiles: &[CredibilityProfile],
    cluster_count: usize,
) -> DomainDiversityReport {
    if profiles.is_empty() {
        return DomainDiversityReport {
            total_documents: 0,
            unique_root_domains: 0,
            independent_syndication_clusters: 0,
            domain_hhi: 1.0,
            domain_shannon_evenness: 0.0,
            tier_diversity_score: 0.0,
            tier_distribution: BTreeMap::new(),
            has_primary_or_academic_anchor: false,
            effective_diversity_score: 0.0,
        };
    }

    let mut domain_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut tier_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut has_anchor = false;

    for p in profiles {
        *domain_counts.entry(p.root_domain.clone()).or_insert(0) += 1;
        *tier_counts.entry(format!("{:?}", p.tier)).or_insert(0) += 1;
        if p.tier.is_primary_or_academic() && !p.is_syndicated_echo {
            has_anchor = true;
        }
    }

    let total = profiles.len() as f64;
    let unique_domains = domain_counts.len();

    let mut hhi = 0.0;
    let mut shannon_h = 0.0;
    for &cnt in domain_counts.values() {
        let share = (cnt as f64) / total;
        hhi += share * share;
        if share > 0.0 {
            shannon_h -= share * share.ln();
        }
    }

    let evenness = if unique_domains <= 1 {
        0.0
    } else {
        (shannon_h / (unique_domains as f64).ln()).clamp(0.0, 1.0)
    };

    let mut tier_h = 0.0;
    for &cnt in tier_counts.values() {
        let share = (cnt as f64) / total;
        if share > 0.0 {
            tier_h -= share * share.ln();
        }
    }
    let max_tier_h = (7.0_f64).ln();
    let tier_div = (tier_h / max_tier_h).clamp(0.0, 1.0);

    let echo_ratio = (cluster_count as f64) / total;
    let anchor_bonus = if has_anchor { 0.12 } else { 0.0 };
    let effective = (0.45 * (1.0 - hhi) + 0.30 * echo_ratio + 0.15 * tier_div + anchor_bonus)
        .clamp(0.20, 1.0);

    DomainDiversityReport {
        total_documents: profiles.len(),
        unique_root_domains: unique_domains,
        independent_syndication_clusters: cluster_count,
        domain_hhi: hhi.clamp(0.0, 1.0),
        domain_shannon_evenness: evenness,
        tier_diversity_score: tier_div,
        tier_distribution: tier_counts,
        has_primary_or_academic_anchor: has_anchor,
        effective_diversity_score: effective,
    }
}

/// Extracts registrable root domain (e.g., `https://docs.subdomain.postgresql.org/v17` -> `postgresql.org`).
pub fn extract_root_domain(url: &str) -> String {
    let stripped = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))
        .unwrap_or(url.trim());
    let host_port = stripped.split('/').next().unwrap_or("");
    let host = host_port
        .split('@')
        .next_back()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .trim_matches('.')
        .to_lowercase();

    if host.is_empty() {
        return "unknown.local".to_string();
    }
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() <= 2 {
        return host;
    }
    // Handle multi-part public suffixes like .ac.uk, .co.uk, .gov.uk, .org.au
    let penult = parts[parts.len() - 2];
    let tld = parts[parts.len() - 1];
    let is_compound_tld = tld.len() == 2 && matches!(penult, "ac" | "co" | "gov" | "org" | "edu");
    let keep = if is_compound_tld && parts.len() >= 3 {
        3
    } else {
        2
    };
    parts[parts.len() - keep..].join(".")
}

fn find_root(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

fn union_indices(parent: &mut [usize], a: usize, b: usize) {
    let ra = find_root(parent, a);
    let rb = find_root(parent, b);
    if ra != rb {
        parent[rb] = ra;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scores_academic_higher_than_promotional_and_detects_syndicated_echoes() {
        let scorer = SourceCredibilityScorer::default();
        let paper = SourceDocument::new(
            "https://dl.acm.org/doi/10.1145/raft-benchmark",
            "Geo-Distributed Consensus Benchmark",
            "Our experiment measured median commit latency of 42 ms and p99 latency of 118 ms across a dataset of 50,000 transactions.",
        )
        .with_metadata(Some("Ongaro et al.".into()), Some(20_750), Some("paper".into()));

        let promo = SourceDocument::new(
            "https://top10bestreviews.biz/consensus?utm_source=ads",
            "Shocking Secret Cloud Engine!!",
            "Buy now with promo code FAST!! Guaranteed 100x revolutionary game-changer! Click here to subscribe!!",
        );

        // Two syndicated copies of the exact same press release on different blogs
        let pr_body = "VendorCorp today announced Release 4.2 achieving 185,000 requests per second in internal cluster testing across three availability zones.";
        let blog_a = SourceDocument::new("https://techmirror-a.io/blog/pr", "VendorCorp 4.2", pr_body);
        let blog_b = SourceDocument::new("https://cloudnews-b.net/blog/pr", "VendorCorp 4.2 Copy", pr_body);

        let (profiles, diversity) = scorer.evaluate_corpus(&[paper.clone(), promo.clone(), blog_a.clone(), blog_b.clone()]);
        assert!(profiles[&paper.doc_id].composite_score > 0.80);
        assert!(profiles[&promo.doc_id].composite_score < 0.35);
        assert_eq!(diversity.independent_syndication_clusters, 3);
        let echo_flags = [
            profiles[&blog_a.doc_id].is_syndicated_echo,
            profiles[&blog_b.doc_id].is_syndicated_echo,
        ];
        assert_eq!(echo_flags.iter().filter(|&&b| b).count(), 1);
    }
}
