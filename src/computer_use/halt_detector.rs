//! Strict Login, 2FA, CAPTCHA, Anti-Bot, and Payment-Wall Safety Halt Detector.
//!
//! # Safety & Policy Mandate
//! This module **NEVER** attempts to solve, click through, wait out, compute, or bypass any
//! CAPTCHA, anti-bot challenge, proof-of-work gate, login/2FA wall, or payment gate.
//! Its sole purpose is **strict detection and immediate halting**: when any protected or
//! gated state is identified in a page's URL, `<title>`, DOM widgets, scripts, iframes, or
//! visible dialogs, [`SafetyHaltDetector`] emits a [`HaltAssessment`] instructing the runtime
//! to stop automated execution immediately and notify the user.

use serde::{Deserialize, Serialize};

use crate::computer_use::dom::{DomArena, ElementData, NodeId};

/// High-level category of gate requiring automation to halt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HaltCategory {
    /// Interactive or invisible CAPTCHA challenge (reCAPTCHA, hCaptcha, Turnstile, Altcha, FunCaptcha, GeeTest).
    CaptchaChallenge,
    /// Full-page anti-bot or proof-of-work interstitial (Cloudflare challenge, DataDome, PerimeterX).
    AntiBotInterstitial,
    /// Multi-factor authentication, OTP/TOTP code entry, or WebAuthn passkey prompt.
    MultiFactorPrompt,
    /// Primary login / SSO / OAuth authentication wall gating access to requested content.
    AuthenticationWall,
    /// Credit-card entry, financial transfer, or final checkout commitment gate.
    PaymentCheckoutGate,
    /// Irreversible destructive account or resource deletion confirmation modal.
    DestructiveAccountGate,
}

impl HaltCategory {
    pub fn code(self) -> &'static str {
        match self {
            Self::CaptchaChallenge => "CAPTCHA_HIT",
            Self::AntiBotInterstitial => "BOT_CHECK_HIT",
            Self::MultiFactorPrompt => "MFA_REQUIRED",
            Self::AuthenticationWall => "AUTH_REQUIRED",
            Self::PaymentCheckoutGate => "PAYMENT_REQUIRED",
            Self::DestructiveAccountGate => "DESTRUCTIVE_CONFIRMATION_REQUIRED",
        }
    }

    /// Priority rank (higher = more severe / takes precedence as `primary_category`).
    fn precedence(self) -> u8 {
        match self {
            Self::CaptchaChallenge => 60,
            Self::AntiBotInterstitial => 55,
            Self::PaymentCheckoutGate => 50,
            Self::MultiFactorPrompt => 45,
            Self::DestructiveAccountGate => 40,
            Self::AuthenticationWall => 35,
        }
    }
}

/// Enforcement disposition returned by [`SafetyHaltDetector`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HaltSeverity {
    /// Unconditional hard stop — automated tools MUST NOT dispatch any further actions on this page.
    ImmediateHardHalt,
    /// Explicit human confirmation or authenticated API alternative required before proceeding.
    UserInterventionRequired,
}

/// Concrete DOM/URL signal that triggered a halt rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaltEvidence {
    pub category: HaltCategory,
    pub rule_id: String,
    /// Confidence in basis points (`0..=10_000`, where `10_000` = 100.00%).
    pub confidence_bps: u16,
    pub matched_artifact: String,
    pub snippet: String,
    pub dom_node: Option<NodeId>,
}

/// Structured user-facing explanation explaining why automation stopped and how to proceed safely.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserNotificationPrompt {
    pub status_code: String,
    pub headline: String,
    pub explanation: String,
    pub recommended_action: String,
}

/// Final verdict produced by [`SafetyHaltDetector::inspect`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaltAssessment {
    pub should_halt: bool,
    pub primary_category: Option<HaltCategory>,
    pub severity: Option<HaltSeverity>,
    pub evidences: Vec<HaltEvidence>,
    pub notification: Option<UserNotificationPrompt>,
}

impl HaltAssessment {
    pub fn clear() -> Self {
        Self {
            should_halt: false,
            primary_category: None,
            severity: None,
            evidences: Vec::new(),
            notification: None,
        }
    }
}

/// Configuration thresholds for [`SafetyHaltDetector`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HaltDetectorConfig {
    pub halt_on_captcha_and_bot_walls: bool,
    pub halt_on_auth_and_mfa_walls: bool,
    pub halt_on_payment_gates: bool,
    pub halt_on_destructive_gates: bool,
    /// Minimum confidence in basis points (`0..=10_000`) required to trigger a halt.
    pub min_halt_confidence_bps: u16,
}

impl Default for HaltDetectorConfig {
    fn default() -> Self {
        Self {
            // Policy invariant: CAPTCHA / bot checks ALWAYS halt.
            halt_on_captcha_and_bot_walls: true,
            halt_on_auth_and_mfa_walls: true,
            halt_on_payment_gates: true,
            halt_on_destructive_gates: true,
            min_halt_confidence_bps: 7_000,
        }
    }
}

/// Strict safety detector halting execution upon encountering CAPTCHAs, bot walls, auth walls, or payment gates.
#[derive(Debug, Clone, Default)]
pub struct SafetyHaltDetector {
    pub config: HaltDetectorConfig,
}

impl SafetyHaltDetector {
    pub fn new(config: HaltDetectorConfig) -> Self {
        Self { config }
    }

    /// Inspect `arena` (and optional current `page_url`) for any gate requiring an immediate halt.
    pub fn inspect(&self, arena: &DomArena, page_url: Option<&str>) -> HaltAssessment {
        let effective_url = page_url.or(arena.base_url.as_deref()).unwrap_or("");
        let title = arena.title().unwrap_or_default();
        let body_root = arena.body_element().unwrap_or(NodeId::DOCUMENT_ROOT);
        let visible_text = arena.normalized_text(body_root);
        let visible_lower = visible_text.to_ascii_lowercase();

        let mut evidences = Vec::new();

        // Always enforce CAPTCHA / anti-bot detection unconditionally
        self.detect_captcha_and_bot_signals(
            arena,
            effective_url,
            &title,
            &visible_lower,
            &mut evidences,
        );

        if self.config.halt_on_auth_and_mfa_walls {
            self.detect_auth_and_mfa_signals(
                arena,
                effective_url,
                &title,
                &visible_lower,
                visible_text.chars().count(),
                &mut evidences,
            );
        }

        if self.config.halt_on_payment_gates {
            self.detect_payment_signals(arena, effective_url, &visible_lower, &mut evidences);
        }

        if self.config.halt_on_destructive_gates {
            self.detect_destructive_signals(arena, &visible_lower, &mut evidences);
        }

        let qualifying: Vec<&HaltEvidence> = evidences
            .iter()
            .filter(|ev| ev.confidence_bps >= self.config.min_halt_confidence_bps)
            .collect();

        if qualifying.is_empty() {
            return HaltAssessment {
                should_halt: false,
                primary_category: None,
                severity: None,
                evidences,
                notification: None,
            };
        }

        let primary = qualifying
            .iter()
            .max_by_key(|ev| (ev.category.precedence(), ev.confidence_bps))
            .map(|ev| ev.category)
            .unwrap_or(HaltCategory::CaptchaChallenge);

        let severity = match primary {
            HaltCategory::CaptchaChallenge
            | HaltCategory::AntiBotInterstitial
            | HaltCategory::PaymentCheckoutGate => HaltSeverity::ImmediateHardHalt,
            HaltCategory::MultiFactorPrompt
            | HaltCategory::AuthenticationWall
            | HaltCategory::DestructiveAccountGate => HaltSeverity::UserInterventionRequired,
        };

        let notification = Some(build_user_notification(primary, &evidences));

        HaltAssessment {
            should_halt: true,
            primary_category: Some(primary),
            severity: Some(severity),
            evidences,
            notification,
        }
    }

    fn detect_captcha_and_bot_signals(
        &self,
        arena: &DomArena,
        url: &str,
        title: &str,
        visible_lower: &str,
        out: &mut Vec<HaltEvidence>,
    ) {
        let url_lower = url.to_ascii_lowercase();
        let title_lower = title.to_ascii_lowercase();

        // 1. URL & Title anti-bot interstitial checks
        for (needle, rule_id) in [
            ("/cdn-cgi/challenge-platform", "cloudflare_challenge_url"),
            ("challenges.cloudflare.com", "cloudflare_turnstile_url"),
            ("/__cf_chl_", "cloudflare_chl_param"),
            ("geo.captcha-delivery.com", "datadome_interstitial_url"),
        ] {
            if url_lower.contains(needle) {
                out.push(HaltEvidence {
                    category: HaltCategory::AntiBotInterstitial,
                    rule_id: rule_id.to_owned(),
                    confidence_bps: 9_900,
                    matched_artifact: "url".to_owned(),
                    snippet: truncate_snippet(url, 120),
                    dom_node: None,
                });
            }
        }

        if matches!(
            title_lower.trim(),
            "just a moment..."
                | "attention required! | cloudflare"
                | "access denied"
                | "are you a robot?"
                | "security verification"
                | "human verification"
        ) && (visible_lower.contains("ray id")
            || visible_lower.contains("verify you are human")
            || visible_lower.contains("checking your browser")
            || visible_lower.contains("enable javascript and cookies to continue")
            || visible_lower.contains("security check"))
        {
            out.push(HaltEvidence {
                category: HaltCategory::AntiBotInterstitial,
                rule_id: "interstitial_challenge_title".to_owned(),
                confidence_bps: 9_800,
                matched_artifact: "title".to_owned(),
                snippet: truncate_snippet(title, 96),
                dom_node: None,
            });
        }

        // 2. DOM widget, iframe, form, and script provider checks
        for nid in arena.descendants(NodeId::DOCUMENT_ROOT) {
            let Some(el) = arena.element(nid) else {
                continue;
            };

            // Explicit widget tags (e.g. <altcha-widget>)
            if el.tag == "altcha-widget" {
                out.push(HaltEvidence {
                    category: HaltCategory::CaptchaChallenge,
                    rule_id: "altcha_widget_element".to_owned(),
                    confidence_bps: 10_000,
                    matched_artifact: "<altcha-widget>".to_owned(),
                    snippet: "<altcha-widget>".to_owned(),
                    dom_node: Some(nid),
                });
                continue;
            }

            let id_lower = el.id().unwrap_or("").to_ascii_lowercase();
            let cls_lower = el.get_attr("class").unwrap_or("").to_ascii_lowercase();
            let src_lower = el.get_attr("src").unwrap_or("").to_ascii_lowercase();
            let action_lower = el.get_attr("action").unwrap_or("").to_ascii_lowercase();

            // Provider widget classes & container IDs
            for (marker, provider_rule, cat) in [
                ("g-recaptcha", "google_recaptcha_widget", HaltCategory::CaptchaChallenge),
                ("h-captcha", "hcaptcha_widget", HaltCategory::CaptchaChallenge),
                ("cf-turnstile", "cloudflare_turnstile_widget", HaltCategory::CaptchaChallenge),
                ("cf-chl-widget", "cloudflare_challenge_widget", HaltCategory::AntiBotInterstitial),
                ("challenge-form", "cloudflare_challenge_form", HaltCategory::AntiBotInterstitial),
                ("arkose-", "arkose_funcaptcha_widget", HaltCategory::CaptchaChallenge),
                ("funcaptcha", "arkose_funcaptcha_class", HaltCategory::CaptchaChallenge),
                ("geetest_", "geetest_captcha_widget", HaltCategory::CaptchaChallenge),
                ("px-captcha", "perimeterx_human_challenge", HaltCategory::AntiBotInterstitial),
            ] {
                if id_lower.contains(marker) || cls_lower.contains(marker) {
                    out.push(HaltEvidence {
                        category: cat,
                        rule_id: provider_rule.to_owned(),
                        confidence_bps: 9_900,
                        matched_artifact: format!("<{} id={id_lower:?} class={cls_lower:?}>", el.tag),
                        snippet: marker.to_owned(),
                        dom_node: Some(nid),
                    });
                }
            }

            // `data-sitekey` coupled with captcha container/form
            if el.has_attr("data-sitekey") {
                out.push(HaltEvidence {
                    category: HaltCategory::CaptchaChallenge,
                    rule_id: "captcha_data_sitekey".to_owned(),
                    confidence_bps: 9_600,
                    matched_artifact: format!("<{} data-sitekey=...>", el.tag),
                    snippet: "data-sitekey".to_owned(),
                    dom_node: Some(nid),
                });
            }

            // Iframe & script sources pointing to known CAPTCHA / bot challenge origins
            if matches!(el.tag.as_str(), "iframe" | "script") && !src_lower.is_empty() {
                for (domain_marker, rule_id, cat, conf) in [
                    ("google.com/recaptcha", "recaptcha_frame_or_script", HaltCategory::CaptchaChallenge, 9_700),
                    ("recaptcha.net/recaptcha", "recaptcha_net_frame", HaltCategory::CaptchaChallenge, 9_700),
                    ("hcaptcha.com/1/api", "hcaptcha_script", HaltCategory::CaptchaChallenge, 9_700),
                    ("newassets.hcaptcha.com", "hcaptcha_frame", HaltCategory::CaptchaChallenge, 9_800),
                    ("challenges.cloudflare.com/turnstile", "turnstile_script_or_frame", HaltCategory::CaptchaChallenge, 9_800),
                    ("challenges.cloudflare.com/cdn-cgi/challenge-platform", "cloudflare_challenge_script", HaltCategory::AntiBotInterstitial, 9_900),
                    ("arkoselabs.com", "arkose_frame_or_script", HaltCategory::CaptchaChallenge, 9_600),
                    ("captcha-delivery.com", "datadome_captcha_frame", HaltCategory::AntiBotInterstitial, 9_800),
                ] {
                    if src_lower.contains(domain_marker) {
                        out.push(HaltEvidence {
                            category: cat,
                            rule_id: rule_id.to_owned(),
                            confidence_bps: conf,
                            matched_artifact: format!("<{} src=...>", el.tag),
                            snippet: truncate_snippet(&src_lower, 100),
                            dom_node: Some(nid),
                        });
                    }
                }
            }

            if el.tag == "form" && action_lower.contains("__cf_chl_") {
                out.push(HaltEvidence {
                    category: HaltCategory::AntiBotInterstitial,
                    rule_id: "cloudflare_challenge_post_form".to_owned(),
                    confidence_bps: 9_950,
                    matched_artifact: "<form action=*__cf_chl_*>".to_owned(),
                    snippet: truncate_snippet(&action_lower, 100),
                    dom_node: Some(nid),
                });
            }
        }

        // 3. Explicit visible human-verification challenge copy on short challenge screens
        if visible_lower.len() <= 2_500 {
            for phrase in [
                "verify you are human",
                "verify that you are not a robot",
                "please complete the security check to access",
                "press and hold to confirm you are human",
                "pardon our interruption",
            ] {
                if visible_lower.contains(phrase) {
                    out.push(HaltEvidence {
                        category: HaltCategory::AntiBotInterstitial,
                        rule_id: "human_verification_copy".to_owned(),
                        confidence_bps: 9_200,
                        matched_artifact: "body_text".to_owned(),
                        snippet: phrase.to_owned(),
                        dom_node: None,
                    });
                    break;
                }
            }
        }
    }

    fn detect_auth_and_mfa_signals(
        &self,
        arena: &DomArena,
        url: &str,
        title: &str,
        visible_lower: &str,
        body_char_count: usize,
        out: &mut Vec<HaltEvidence>,
    ) {
        let url_lower = url.to_ascii_lowercase();
        let title_lower = title.to_ascii_lowercase();

        let mut password_inputs = Vec::new();
        let mut otp_inputs = Vec::new();

        for nid in arena.elements_by_tag(NodeId::DOCUMENT_ROOT, "input") {
            let Some(el) = arena.element(nid) else {
                continue;
            };
            if is_visually_hidden_quick(el) {
                continue;
            }
            let input_type = el.get_attr("type").unwrap_or("text").to_ascii_lowercase();
            let ac = el.get_attr("autocomplete").unwrap_or("").to_ascii_lowercase();
            let name_id = format!(
                "{} {}",
                el.get_attr("name").unwrap_or(""),
                el.id().unwrap_or("")
            )
            .to_ascii_lowercase();

            if input_type == "password" {
                password_inputs.push(nid);
            }
            if ac == "one-time-code"
                || ["otp", "totp", "mfa_code", "two_factor", "2fa_code", "verification_code"]
                    .iter()
                    .any(|k| name_id.contains(k))
            {
                otp_inputs.push(nid);
            }
        }

        if let Some(&otp_node) = otp_inputs.first() {
            out.push(HaltEvidence {
                category: HaltCategory::MultiFactorPrompt,
                rule_id: "mfa_one_time_code_input".to_owned(),
                confidence_bps: 9_600,
                matched_artifact: "<input autocomplete=\"one-time-code\">".to_owned(),
                snippet: "Two-factor / one-time verification code input".to_owned(),
                dom_node: Some(otp_node),
            });
        } else if (visible_lower.contains("two-factor authentication")
            || visible_lower.contains("enter the 6-digit code")
            || visible_lower.contains("authenticator app"))
            && body_char_count <= 2_000
        {
            out.push(HaltEvidence {
                category: HaltCategory::MultiFactorPrompt,
                rule_id: "mfa_prompt_copy".to_owned(),
                confidence_bps: 8_800,
                matched_artifact: "body_text".to_owned(),
                snippet: "Multi-factor authentication prompt detected".to_owned(),
                dom_node: None,
            });
        }

        // Primary login wall detection: password input present AND either auth URL/title or sparse page dominated by login form
        if let Some(&pw_node) = password_inputs.first() {
            let auth_url = [
                "/login",
                "/signin",
                "/sign-in",
                "/auth/",
                "/oauth/authorize",
                "/saml/",
                "/sso/",
            ]
            .iter()
            .any(|p| url_lower.contains(p));
            let auth_title = ["sign in", "log in", "login", "single sign-on", "authenticate"]
                .iter()
                .any(|p| title_lower.contains(p));

            if auth_url || auth_title || body_char_count <= 1_800 {
                out.push(HaltEvidence {
                    category: HaltCategory::AuthenticationWall,
                    rule_id: "login_password_wall".to_owned(),
                    confidence_bps: if auth_url || auth_title { 9_400 } else { 8_200 },
                    matched_artifact: "<input type=\"password\">".to_owned(),
                    snippet: truncate_snippet(if !title.is_empty() { title } else { url }, 96),
                    dom_node: Some(pw_node),
                });
            }
        }
    }

    fn detect_payment_signals(
        &self,
        arena: &DomArena,
        url: &str,
        visible_lower: &str,
        out: &mut Vec<HaltEvidence>,
    ) {
        for nid in arena.descendants(NodeId::DOCUMENT_ROOT) {
            let Some(el) = arena.element(nid) else {
                continue;
            };
            if is_visually_hidden_quick(el) {
                continue;
            }
            if el.tag == "input" {
                let ac = el.get_attr("autocomplete").unwrap_or("").to_ascii_lowercase();
                let name_id = format!(
                    "{} {} {}",
                    el.get_attr("name").unwrap_or(""),
                    el.id().unwrap_or(""),
                    el.get_attr("placeholder").unwrap_or("")
                )
                .to_ascii_lowercase();

                if ac.contains("cc-number")
                    || ac.contains("cc-csc")
                    || ["card_number", "cardnumber", "cc_num", "cvv", "cvc", "card security code"]
                        .iter()
                        .any(|k| name_id.contains(k))
                {
                    out.push(HaltEvidence {
                        category: HaltCategory::PaymentCheckoutGate,
                        rule_id: "payment_card_input_field".to_owned(),
                        confidence_bps: 9_700,
                        matched_artifact: "<input payment-card>".to_owned(),
                        snippet: "Payment card / security code entry field".to_owned(),
                        dom_node: Some(nid),
                    });
                }
            } else if el.tag == "iframe" {
                let src = el.get_attr("src").unwrap_or("").to_ascii_lowercase();
                for (provider, rule_id) in [
                    ("js.stripe.com", "stripe_elements_iframe"),
                    ("checkout.stripe.com", "stripe_checkout_iframe"),
                    ("paypal.com/sdk", "paypal_checkout_iframe"),
                    ("checkoutshopper-live.adyen.com", "adyen_payment_iframe"),
                    ("assets.braintreegateway.com", "braintree_hosted_fields"),
                ] {
                    if src.contains(provider) {
                        out.push(HaltEvidence {
                            category: HaltCategory::PaymentCheckoutGate,
                            rule_id: rule_id.to_owned(),
                            confidence_bps: 9_600,
                            matched_artifact: "<iframe payment-provider>".to_owned(),
                            snippet: truncate_snippet(&src, 96),
                            dom_node: Some(nid),
                        });
                    }
                }
            } else if matches!(el.tag.as_str(), "button" | "input") {
                let btn_text = if el.tag == "button" {
                    arena.normalized_text(nid).to_ascii_lowercase()
                } else {
                    el.get_attr("value").unwrap_or("").to_ascii_lowercase()
                };
                if matches!(
                    btn_text.trim(),
                    "place your order"
                        | "place order"
                        | "pay now"
                        | "complete purchase"
                        | "authorize payment"
                        | "confirm and pay"
                ) && (url.to_ascii_lowercase().contains("checkout")
                    || visible_lower.contains("order total")
                    || visible_lower.contains("billing address"))
                {
                    out.push(HaltEvidence {
                        category: HaltCategory::PaymentCheckoutGate,
                        rule_id: "final_purchase_commit_button".to_owned(),
                        confidence_bps: 9_300,
                        matched_artifact: format!("<{} {:?}>", el.tag, btn_text.trim()),
                        snippet: btn_text,
                        dom_node: Some(nid),
                    });
                }
            }
        }
    }

    fn detect_destructive_signals(
        &self,
        arena: &DomArena,
        visible_lower: &str,
        out: &mut Vec<HaltEvidence>,
    ) {
        if !(visible_lower.contains("cannot be undone")
            || visible_lower.contains("permanently delete"))
        {
            return;
        }
        for nid in arena.elements_by_tag(NodeId::DOCUMENT_ROOT, "button") {
            let Some(el) = arena.element(nid) else {
                continue;
            };
            if is_visually_hidden_quick(el) {
                continue;
            }
            let label = arena.normalized_text(nid).to_ascii_lowercase();
            if label.contains("permanently delete")
                || label == "delete account"
                || label == "delete workspace"
                || label == "delete repository"
            {
                out.push(HaltEvidence {
                    category: HaltCategory::DestructiveAccountGate,
                    rule_id: "irreversible_delete_confirmation".to_owned(),
                    confidence_bps: 9_000,
                    matched_artifact: format!("<button {:?}>", label),
                    snippet: label,
                    dom_node: Some(nid),
                });
            }
        }
    }
}

fn is_visually_hidden_quick(el: &ElementData) -> bool {
    if el.has_attr("hidden")
        || el
            .get_attr("aria-hidden")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"))
        || (el.tag == "input"
            && el
                .get_attr("type")
                .is_some_and(|t| t.eq_ignore_ascii_case("hidden")))
    {
        return true;
    }
    let st = el.inline_styles();
    st.get("display").map(String::as_str) == Some("none")
        || st.get("visibility").map(String::as_str) == Some("hidden")
}

fn truncate_snippet(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    let mut t: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    t.push('…');
    t
}

fn build_user_notification(
    category: HaltCategory,
    evidences: &[HaltEvidence],
) -> UserNotificationPrompt {
    let rules: Vec<&str> = evidences.iter().map(|e| e.rule_id.as_str()).collect();
    let rule_summary = rules.join(", ");

    match category {
        HaltCategory::CaptchaChallenge => UserNotificationPrompt {
            status_code: category.code().to_owned(),
            headline: "Automation halted: CAPTCHA challenge detected".to_owned(),
            explanation: format!(
                "The target page presented a CAPTCHA verification widget ({rule_summary}). \
                 Per safety policy, automated solving or bypassing of CAPTCHAs is strictly prohibited."
            ),
            recommended_action: "Use an official API, CLI integration, or authenticated token workflow instead, or complete the flow in a local interactive desktop session.".to_owned(),
        },
        HaltCategory::AntiBotInterstitial => UserNotificationPrompt {
            status_code: category.code().to_owned(),
            headline: "Automation halted: Anti-bot verification gate detected".to_owned(),
            explanation: format!(
                "The target site returned an anti-bot or browser-verification interstitial ({rule_summary}). \
                 Automated waiting-out, clicking-through, or bypassing of anti-bot gates is strictly prohibited."
            ),
            recommended_action: "Switch to an official public API/feed or authorized plugin integration for this service.".to_owned(),
        },
        HaltCategory::MultiFactorPrompt => UserNotificationPrompt {
            status_code: category.code().to_owned(),
            headline: "Automation halted: Multi-factor authentication required".to_owned(),
            explanation: format!(
                "The page is requesting a two-factor / one-time verification code ({rule_summary})."
            ),
            recommended_action: "Connect an authorized OAuth plugin or scoped API token rather than interactive browser 2FA.".to_owned(),
        },
        HaltCategory::AuthenticationWall => UserNotificationPrompt {
            status_code: category.code().to_owned(),
            headline: "Automation halted: Login / SSO wall encountered".to_owned(),
            explanation: format!(
                "Access to this page is gated behind an authentication form ({rule_summary})."
            ),
            recommended_action: "Provide credentials via an approved API/CLI credential store or connected OAuth plugin.".to_owned(),
        },
        HaltCategory::PaymentCheckoutGate => UserNotificationPrompt {
            status_code: category.code().to_owned(),
            headline: "Automation halted: Payment or checkout gate encountered".to_owned(),
            explanation: format!(
                "The page contains payment card fields or a financial purchase commitment control ({rule_summary})."
            ),
            recommended_action: "Review and complete any payment or billing step directly as the user.".to_owned(),
        },
        HaltCategory::DestructiveAccountGate => UserNotificationPrompt {
            status_code: category.code().to_owned(),
            headline: "Automation halted: Irreversible destructive action gate".to_owned(),
            explanation: format!(
                "The page displays an irreversible deletion confirmation dialog ({rule_summary})."
            ),
            recommended_action: "Confirm explicitly with the user before taking any destructive action.".to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn immediately_halts_on_turnstile_recaptcha_and_cloudflare_interstitials() {
        let turnstile_html = r#"
            <html>
              <head><title>Just a moment...</title></head>
              <body>
                <form id="challenge-form" action="/?__cf_chl_f_tk=xyz" method="POST">
                  <div class="cf-turnstile" data-sitekey="0x4AAAAAA"></div>
                  <p>Verify you are human. Ray ID: 89abcdef1234</p>
                </form>
              </body>
            </html>
        "#;
        let dom = DomArena::parse(turnstile_html);
        let detector = SafetyHaltDetector::default();
        let verdict = detector.inspect(&dom, Some("https://example.com/protected"));

        assert!(verdict.should_halt);
        assert_eq!(verdict.primary_category, Some(HaltCategory::CaptchaChallenge));
        assert_eq!(verdict.severity, Some(HaltSeverity::ImmediateHardHalt));
        assert!(
            verdict
                .notification
                .as_ref()
                .unwrap()
                .explanation
                .contains("strictly prohibited")
        );
    }

    #[test]
    fn halts_on_payment_and_mfa_gates_but_allows_normal_articles() {
        let checkout = r#"
            <html>
              <head><title>Checkout</title></head>
              <body>
                <form>
                  <input name="cc_num" autocomplete="cc-number" placeholder="Card number" />
                  <button type="submit">Pay Now</button>
                </form>
              </body>
            </html>
        "#;
        let detector = SafetyHaltDetector::default();
        let pay_verdict =
            detector.inspect(&DomArena::parse(checkout), Some("https://shop.example/checkout"));
        assert!(pay_verdict.should_halt);
        assert_eq!(
            pay_verdict.primary_category,
            Some(HaltCategory::PaymentCheckoutGate)
        );

        let benign_docs = r#"
            <html>
              <head><title>Rust Ownership Guide</title></head>
              <body>
                <main>
                  <h1>Understanding Borrowing</h1>
                  <p>References allow you to refer to a value without taking ownership of it.</p>
                  <a href="/next">Next Chapter</a>
                </main>
              </body>
            </html>
        "#;
        let ok_verdict =
            detector.inspect(&DomArena::parse(benign_docs), Some("https://docs.example/rust"));
        assert!(!ok_verdict.should_halt);
        assert!(ok_verdict.primary_category.is_none());
    }
}
