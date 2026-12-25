//! Browser-Use / Computer-Use DOM Distiller, Web Playbook Engine, Universal Document
//! Ingestion, and GUI Action Safety Runtime.
//!
//! # Safety Policy
//! All modules in `computer_use` operate in 100% safe Rust (`#![forbid(unsafe_code)]`) and
//! enforce strict halt-only behavior upon encountering CAPTCHAs, anti-bot interstitials,
//! login/MFA walls, or payment gates via [`halt_detector::SafetyHaltDetector`].

#![forbid(unsafe_code)]

pub mod dom;
pub mod entities;
pub mod halt_detector;
pub mod sanitizer;
pub mod tokenizer;

use thiserror::Error;

use crate::computer_use::halt_detector::HaltCategory;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer_use::dom::DomArena;
    use crate::computer_use::halt_detector::SafetyHaltDetector;
    use crate::computer_use::sanitizer::DomCleaner;

    #[test]
    fn pre_clean_halt_detector_catches_captcha_scripts_before_sanitizer_strips_them() {
        let html = r#"
            <html>
              <head>
                <script src="https://challenges.cloudflare.com/turnstile/v0/api.js"></script>
              </head>
              <body><main><p>Loading verification...</p></main></body>
            </html>
        "#;
        let mut dom = DomArena::parse_with_url(html, "https://gated.example/");
        let assessment = SafetyHaltDetector::default().inspect(&dom, Some("https://gated.example/"));
        assert!(assessment.should_halt);
        assert_eq!(assessment.primary_category, Some(HaltCategory::CaptchaChallenge));

        let stats = DomCleaner::default().clean_in_place(&mut dom);
        assert_eq!(stats.removed_scripts, 1);
    }
}
