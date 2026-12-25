//! Browser-Use / Computer-Use DOM Distiller, Web Playbook Engine, Universal Document
//! Ingestion, and GUI Action Safety Runtime.
//!
//! # Safety Policy
//! All modules in `computer_use` operate in 100% safe Rust (`#![forbid(unsafe_code)]`) and
//! enforce strict halt-only behavior upon encountering CAPTCHAs, anti-bot interstitials,
//! login/MFA walls, or payment gates via [`halt_detector::SafetyHaltDetector`].

#![forbid(unsafe_code)]

pub mod a11y;
pub mod confirmation_policy;
pub mod display_coords;
pub mod dom;
pub mod dom_diff;
pub mod entities;
pub mod extract_metadata;
pub mod extract_tables;
pub mod forms;
pub mod gui_protocol;
pub mod halt_detector;
pub mod ingest_calendar_contacts;
pub mod ingest_email;
pub mod ingest_html_xml;
pub mod ingest_notebook_latex;
pub mod ingest_tabular_json;
pub mod ingest_transcripts_code;
pub mod ingest_types;
pub mod macros;
pub mod navigation;
pub mod politeness;
pub mod safety_zones;
pub mod sanitizer;
pub mod schema_extract;
pub mod selectors;
pub mod semantic_chunker;
pub mod som;
pub mod tokenizer;
pub mod trajectory_runtime;
pub mod window_guard;

pub use ingest_types::UniversalIngestor;
pub use navigation::BrowserSession;
pub use trajectory_runtime::ComputerUseRuntime;

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::computer_use::a11y::{A11yTree, A11yTreeBuilder};
use crate::computer_use::dom::{DomArena, DomStats, NodeId};
use crate::computer_use::forms::{FormInspector, FormInspectorConfig, FormSnapshot};
use crate::computer_use::halt_detector::{
    HaltAssessment, HaltCategory, HaltDetectorConfig, SafetyHaltDetector,
};
use crate::computer_use::sanitizer::{CleaningConfig, ContentDensityScore, DomCleaner, NoiseStats};
use crate::computer_use::som::{BoundingRect, SomConfig, SomDocument, SomIndexer};

/// Unified error type for `computer_use` distillation, extraction, ingestion, and runtime checks.
#[derive(Debug, Error)]
pub enum ComputerUseError {
    #[error("safety halt triggered ({category:?}): {headline}")]
    SafetyHaltTriggered {
        category: HaltCategory,
        headline: String,
    },
    #[error("Set-of-Marks index [{0}] does not exist in current snapshot")]
    UnknownMarkId(u32),
    #[error("invalid CSS selector or locator: {0}")]
    InvalidSelector(String),
    #[error("HTML/DOM distillation error: {0}")]
    DistillationError(String),
}

/// Configuration for the end-to-end [`DomDistiller`] pipeline.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DistillerConfig {
    pub cleaning: CleaningConfig,
    pub som: SomConfig,
    pub forms: FormInspectorConfig,
    pub halt_detector: HaltDetectorConfig,
    pub max_a11y_outline_lines: usize,
}

impl DistillerConfig {
    pub fn standard() -> Self {
        Self {
            cleaning: CleaningConfig::default(),
            som: SomConfig::default(),
            forms: FormInspectorConfig::default(),
            halt_detector: HaltDetectorConfig::default(),
            max_a11y_outline_lines: 400,
        }
    }
}

/// Complete distilled representation of a web page produced by [`DomDistiller`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DistilledPage {
    pub url: Option<String>,
    pub title: Option<String>,
    pub halt_assessment: HaltAssessment,
    pub noise_stats: NoiseStats,
    pub dom_stats: DomStats,
    pub primary_content: ContentDensityScore,
    pub som: SomDocument,
    pub a11y_tree: A11yTree,
    pub a11y_outline: String,
    pub forms: Vec<FormSnapshot>,
    pub cleaned_dom: DomArena,
}

impl DistilledPage {
    /// Returns `Err(ComputerUseError::SafetyHaltTriggered)` if `halt_assessment.should_halt` is true.
    pub fn ensure_safe_to_act(&self) -> Result<(), ComputerUseError> {
        if self.halt_assessment.should_halt {
            let category = self
                .halt_assessment
                .primary_category
                .unwrap_or(HaltCategory::CaptchaChallenge);
            let headline = self
                .halt_assessment
                .notification
                .as_ref()
                .map_or_else(|| "Safety gate encountered".to_owned(), |n| n.headline.clone());
            return Err(ComputerUseError::SafetyHaltTriggered { category, headline });
        }
        Ok(())
    }
}

/// High-level Browser-Use DOM distillation pipeline.
///
/// Runs tolerant HTML5 parsing -> pre-sanitization [`SafetyHaltDetector`] check (so script/iframe
/// challenge markers are inspected before `<script>` tags are stripped) -> [`DomCleaner`] ->
/// [`SomIndexer`] -> [`A11yTreeBuilder`] -> [`FormInspector`].
#[derive(Debug, Clone)]
pub struct DomDistiller {
    pub config: DistillerConfig,
}

impl Default for DomDistiller {
    fn default() -> Self {
        Self::new(DistillerConfig::standard())
    }
}

impl DomDistiller {
    pub fn new(config: DistillerConfig) -> Self {
        Self { config }
    }

    pub fn distill_html(&self, html: &str, page_url: Option<&str>) -> DistilledPage {
        self.distill_html_with_bboxes(html, page_url, HashMap::new())
    }

    pub fn distill_html_with_bboxes(
        &self,
        html: &str,
        page_url: Option<&str>,
        bboxes: HashMap<NodeId, BoundingRect>,
    ) -> DistilledPage {
        let mut arena = match page_url {
            Some(u) => DomArena::parse_with_url(html, u),
            None => DomArena::parse(html),
        };

        // 1. Run safety halt inspection BEFORE script/iframe cleaning so challenge script URLs
        //    (e.g. challenges.cloudflare.com/turnstile or recaptcha/api.js) are never missed.
        let detector = SafetyHaltDetector::new(self.config.halt_detector.clone());
        let halt_assessment = detector.inspect(&arena, page_url);

        // 2. Strip scripts, styles, hidden beacons, SVG path noise, and giant data URIs.
        let cleaner = DomCleaner::new(self.config.cleaning.clone());
        let noise_stats = cleaner.clean_in_place(&mut arena);
        let dom_stats = arena.compute_stats();
        let primary_content = cleaner.find_primary_content_root(&arena);

        // 3. Index interactive elements with Set-of-Marks [1]..[N].
        let som_indexer = SomIndexer::new(self.config.som.clone()).with_bboxes(bboxes);
        let som = som_indexer.index(&arena);

        // 4. Build WAI-ARIA Accessibility Tree cross-referenced with Set-of-Marks IDs.
        let a11y_tree = A11yTreeBuilder::default().build(&arena, &som.node_to_mark);
        let max_lines = if self.config.max_a11y_outline_lines == 0 {
            400
        } else {
            self.config.max_a11y_outline_lines
        };
        let a11y_outline = a11y_tree.render_outline(max_lines);

        // 5. Inspect all form controls, constraints, and redacted submission previews.
        let forms = FormInspector::new(self.config.forms.clone())
            .inspect_all(&arena, &som.node_to_mark);

        DistilledPage {
            url: arena.base_url.clone(),
            title: arena.title(),
            halt_assessment,
            noise_stats,
            dom_stats,
            primary_content,
            som,
            a11y_tree,
            a11y_outline,
            forms,
            cleaned_dom: arena,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_to_end_distiller_indexes_som_forms_and_detects_pre_clean_captcha_scripts() {
        let normal_page = r#"
            <!DOCTYPE html>
            <html>
              <head>
                <title>Search Portal</title>
                <script>console.log("noise");</script>
              </head>
              <body>
                <main>
                  <h1>Knowledge Search</h1>
                  <form action="/search" method="get">
                    <label for="q">Search Query</label>
                    <input id="q" name="q" type="search" value="rust arena dom" required />
                    <button type="submit">Run Search</button>
                  </form>
                </main>
              </body>
            </html>
        "#;
        let distiller = DomDistiller::default();
        let page = distiller.distill_html(normal_page, Some("https://portal.example/"));
        assert!(page.ensure_safe_to_act().is_ok());
        assert_eq!(page.noise_stats.removed_scripts, 1);
        assert_eq!(page.som.marks.len(), 2);
        assert_eq!(page.forms.len(), 1);
        assert!(page.forms[0].is_ready_to_submit);
        assert!(page.a11y_outline.contains("[1] searchbox \"Search Query\""));

        // Page where ONLY a `<script src="https://challenges.cloudflare.com/turnstile/v0/api.js">`
        // exists: pre-clean halt check MUST still catch it even though DomCleaner strips `<script>`!
        let script_captcha = r#"
            <html>
              <head>
                <script src="https://challenges.cloudflare.com/turnstile/v0/api.js"></script>
              </head>
              <body><div>Loading verification...</div></body>
            </html>
        "#;
        let gated = distiller.distill_html(script_captcha, Some("https://gated.example/"));
        assert!(gated.halt_assessment.should_halt);
        assert!(matches!(
            gated.ensure_safe_to_act(),
            Err(ComputerUseError::SafetyHaltTriggered {
                category: HaltCategory::CaptchaChallenge,
                ..
            })
        ));
    }
}
