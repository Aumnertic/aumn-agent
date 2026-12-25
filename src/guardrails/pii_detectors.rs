use regex::Regex;
use serde::{Deserialize, Serialize};

use super::RiskSeverity;
use super::checksum_validators::{
    PaymentCardBrand, classify_payment_card, validate_cn_resident_id, validate_iban,
    validate_us_aba_routing, validate_us_ssn_structure,
};

/// Category of Personally Identifiable Information (PII) or regulated financial identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PiiKind {
    EmailAddress,
    PhoneNumber,
    PaymentCard(PaymentCardBrand),
    IbanAccount,
    UsSocialSecurityNumber,
    UsAbaRoutingNumber,
    CnResidentId,
    Ipv4ClientAddress,
}

/// Verified PII span discovered in text with mathematical checksum and contextual keyword confidence scoring.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiiHit {
    pub kind: PiiKind,
    pub severity: RiskSeverity,
    pub confidence_pct: u8,
    pub start: usize,
    pub end: usize,
    pub matched_text: String,
}

/// Multi-pattern PII recognizer pairing regex candidate extraction with Luhn, ISO-13616 IBAN, SSN, and GB-11643 validators.
pub struct PiiScanner {
    email_re: Regex,
    phone_re: Regex,
    card_re: Regex,
    iban_re: Regex,
    ssn_re: Regex,
    aba_re: Regex,
    cn_id_re: Regex,
}

impl Default for PiiScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl PiiScanner {
    pub fn new() -> Self {
        Self {
            email_re: Regex::new(
                r"(?i)\b[a-z0-9._%+-]{1,64}@(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,24}\b",
            )
            .expect("static email regex must compile"),
            phone_re: Regex::new(
                r"(?:(?:\+|00)[1-9]\d{0,2}[\s.-]?)?(?:\(\d{2,4}\)[\s.-]?|\b\d{3}[\s.-])\d{3,4}[\s.-]\d{4}\b",
            )
            .expect("static phone regex must compile"),
            card_re: Regex::new(r"\b(?:\d[ -]*?){13,19}\b")
                .expect("static payment card regex must compile"),
            iban_re: Regex::new(r"\b[A-Z]{2}\d{2}(?:[ -]?[A-Z0-9]{4}){3,7}(?:[ -]?[A-Z0-9]{1,3})?\b")
                .expect("static IBAN regex must compile"),
            ssn_re: Regex::new(r"\b\d{3}-\d{2}-\d{4}\b")
                .expect("static SSN regex must compile"),
            aba_re: Regex::new(r"\b\d{9}\b").expect("static ABA regex must compile"),
            cn_id_re: Regex::new(r"\b[1-9]\d{5}(?:19|20)\d{2}(?:0[1-9]|1[0-2])(?:0[1-9]|[12]\d|3[01])\d{3}[0-9Xx]\b")
                .expect("static CN ID regex must compile"),
        }
    }

    pub fn scan(&self, text: &str) -> Vec<PiiHit> {
        let mut hits = Vec::new();

        for m in self.email_re.find_iter(text) {
            let email = m.as_str();
            if is_rfc2606_example_email(email) {
                continue;
            }
            hits.push(PiiHit {
                kind: PiiKind::EmailAddress,
                severity: RiskSeverity::Medium,
                confidence_pct: 95,
                start: m.start(),
                end: m.end(),
                matched_text: email.to_string(),
            });
        }

        for m in self.card_re.find_iter(text) {
            let raw = m.as_str().trim();
            if let Some(brand) = classify_payment_card(raw) {
                hits.push(PiiHit {
                    kind: PiiKind::PaymentCard(brand),
                    severity: RiskSeverity::Critical,
                    confidence_pct: 98,
                    start: m.start(),
                    end: m.start() + raw.len(),
                    matched_text: raw.to_string(),
                });
            }
        }

        for m in self.iban_re.find_iter(text) {
            let raw = m.as_str().trim();
            if validate_iban(raw) {
                hits.push(PiiHit {
                    kind: PiiKind::IbanAccount,
                    severity: RiskSeverity::Critical,
                    confidence_pct: 99,
                    start: m.start(),
                    end: m.start() + raw.len(),
                    matched_text: raw.to_string(),
                });
            }
        }

        for m in self.ssn_re.find_iter(text) {
            let raw = m.as_str();
            if validate_us_ssn_structure(raw) {
                let boosted = has_context_cue(text, m.start(), &["ssn", "social security", "tax", "tin"]);
                hits.push(PiiHit {
                    kind: PiiKind::UsSocialSecurityNumber,
                    severity: RiskSeverity::Critical,
                    confidence_pct: if boosted { 97 } else { 82 },
                    start: m.start(),
                    end: m.end(),
                    matched_text: raw.to_string(),
                });
            }
        }

        for m in self.aba_re.find_iter(text) {
            let raw = m.as_str();
            if has_context_cue(text, m.start(), &["routing", "aba", "transit", "ach"])
                && validate_us_aba_routing(raw)
            {
                hits.push(PiiHit {
                    kind: PiiKind::UsAbaRoutingNumber,
                    severity: RiskSeverity::High,
                    confidence_pct: 94,
                    start: m.start(),
                    end: m.end(),
                    matched_text: raw.to_string(),
                });
            }
        }

        for m in self.cn_id_re.find_iter(text) {
            let raw = m.as_str();
            if validate_cn_resident_id(raw) {
                hits.push(PiiHit {
                    kind: PiiKind::CnResidentId,
                    severity: RiskSeverity::Critical,
                    confidence_pct: 99,
                    start: m.start(),
                    end: m.end(),
                    matched_text: raw.to_string(),
                });
            }
        }

        for m in self.phone_re.find_iter(text) {
            let raw = m.as_str().trim();
            let digit_count = raw.chars().filter(|c| c.is_ascii_digit()).count();
            if (10..=15).contains(&digit_count)
                && !overlaps_existing(&hits, m.start(), m.start() + raw.len())
            {
                hits.push(PiiHit {
                    kind: PiiKind::PhoneNumber,
                    severity: RiskSeverity::Medium,
                    confidence_pct: 85,
                    start: m.start(),
                    end: m.start() + raw.len(),
                    matched_text: raw.to_string(),
                });
            }
        }

        hits
    }
}

fn overlaps_existing(hits: &[PiiHit], start: usize, end: usize) -> bool {
    hits.iter().any(|h| h.start < end && start < h.end)
}

fn is_rfc2606_example_email(email: &str) -> bool {
    let lower = email.to_ascii_lowercase();
    lower.ends_with("@example.com")
        || lower.ends_with("@example.org")
        || lower.ends_with("@example.net")
        || lower.ends_with("@test.invalid")
}

fn has_context_cue(text: &str, pos: usize, cues: &[&str]) -> bool {
    let mut start = pos.saturating_sub(48);
    while start < pos && !text.is_char_boundary(start) {
        start += 1;
    }
    let window = text[start..pos].to_ascii_lowercase();
    cues.iter().any(|c| window.contains(c))
}
