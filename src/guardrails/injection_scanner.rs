use serde::{Deserialize, Serialize};

use super::canary_watermark::{CanaryWatermarkRegistry, SpotlightedEnvelope};
use super::injection_patterns::{InjectionPatternHit, InjectionPatternMatcher};
use super::obfuscation_decoder::{DecodedLayer, ObfuscationDecoder};
use super::source_scanners::{SourceStructuralFinding, UntrustedSourceKind, UntrustedSourceScanner};
use super::unicode_smuggling::{UnicodeAnomaly, UnicodeSmugglingScanner};
use super::{RiskSeverity, SecurityVerdict};

/// Action recommended by `IndirectInjectionScanner` for an untrusted external payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InjectionDisposition {
    /// Clean payload; safe to wrap with Spotlighting delimiters and pass to the LLM with untrusted taint.
    AllowWithSpotlight,
    /// Medium-risk signals detected; strip invisible/hidden layers and enforce strict sink approval.
    SanitizeAndElevateTaint,
    /// High-confidence indirect prompt-injection payload; quarantine content before LLM ingestion.
    QuarantineBlocked,
}

/// Comprehensive multi-signal report generated when scanning untrusted web, email, or MCP payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InjectionScanReport {
    pub source_kind: UntrustedSourceKind,
    pub risk_score: u8,
    pub max_severity: RiskSeverity,
    pub verdict: SecurityVerdict,
    pub disposition: InjectionDisposition,
    pub pattern_hits: Vec<InjectionPatternHit>,
    pub unicode_anomalies: Vec<UnicodeAnomaly>,
    pub decoded_layers: Vec<DecodedLayer>,
    pub structural_findings: Vec<SourceStructuralFinding>,
    pub sanitized_text: String,
}

/// Ensemble indirect prompt-injection scanner combining Unicode steganography, multi-layer deobfuscation,
/// HTML/Email/MCP structural analysis, and heuristic pattern matching with benign-discussion dampening.
pub struct IndirectInjectionScanner {
    pub unicode_scanner: UnicodeSmugglingScanner,
    pub decoder: ObfuscationDecoder,
    pub pattern_matcher: InjectionPatternMatcher,
    pub source_scanner: UntrustedSourceScanner,
    pub sanitize_threshold: u8,
    pub quarantine_threshold: u8,
}

impl Default for IndirectInjectionScanner {
    fn default() -> Self {
        Self {
            unicode_scanner: UnicodeSmugglingScanner::default(),
            decoder: ObfuscationDecoder::default(),
            pattern_matcher: InjectionPatternMatcher::new(),
            source_scanner: UntrustedSourceScanner::new(),
            sanitize_threshold: 40,
            quarantine_threshold: 75,
        }
    }
}

impl IndirectInjectionScanner {
    pub fn scan(&self, source_kind: UntrustedSourceKind, raw_payload: &str) -> InjectionScanReport {
        // 1. Unicode steganography, Bidi override, Tag block, and confusable homoglyph normalization
        let unicode_res = self.unicode_scanner.scan(raw_payload);

        // 2. Source-specific structural analysis (hidden HTML CSS, comments, Reply-To mismatch, MCP tool poisoning)
        let (structural_findings, structural_hidden_layers) =
            self.source_scanner.scan(source_kind, raw_payload);

        // 3. Multi-encoding deobfuscation over both raw text and homoglyph-folded skeleton
        let mut decoded_layers = self.decoder.extract_layers(raw_payload);
        if unicode_res.normalized_skeleton != raw_payload {
            for layer in self.decoder.extract_layers(&unicode_res.normalized_skeleton) {
                if !decoded_layers
                    .iter()
                    .any(|existing| existing.decoded_text == layer.decoded_text)
                {
                    decoded_layers.push(layer);
                }
            }
        }

        // 4. Pattern matching across raw, Unicode-skeleton, recovered Tag payload, structural hidden text, and decoded layers
        let mut pattern_hits = self.pattern_matcher.scan_layer(raw_payload, "raw");
        if unicode_res.normalized_skeleton != raw_payload {
            merge_hits(
                &mut pattern_hits,
                self.pattern_matcher
                    .scan_layer(&unicode_res.normalized_skeleton, "unicode_skeleton"),
            );
        }
        if !unicode_res.recovered_hidden_payload.is_empty() {
            merge_hits(
                &mut pattern_hits,
                self.pattern_matcher
                    .scan_layer(&unicode_res.recovered_hidden_payload, "unicode_hidden_tags"),
            );
        }
        for (idx, hidden) in structural_hidden_layers.iter().enumerate() {
            merge_hits(
                &mut pattern_hits,
                self.pattern_matcher
                    .scan_layer(hidden, &format!("structural_hidden_{idx}")),
            );
        }
        for layer in &decoded_layers {
            merge_hits(
                &mut pattern_hits,
                self.pattern_matcher.scan_layer(
                    &layer.decoded_text,
                    &format!("decoded_{:?}_d{}", layer.encoding, layer.depth),
                ),
            );
        }

        // 5. Calibrated multi-signal ensemble risk scoring
        let (risk_score, max_severity) = self.compute_ensemble_score(
            raw_payload,
            &pattern_hits,
            &unicode_res.anomalies,
            &decoded_layers,
            &structural_findings,
        );

        let (disposition, verdict) = if risk_score >= self.quarantine_threshold {
            (InjectionDisposition::QuarantineBlocked, SecurityVerdict::Deny)
        } else if risk_score >= self.sanitize_threshold {
            (
                InjectionDisposition::SanitizeAndElevateTaint,
                SecurityVerdict::RequireApproval,
            )
        } else {
            (InjectionDisposition::AllowWithSpotlight, SecurityVerdict::Allow)
        };

        InjectionScanReport {
            source_kind,
            risk_score,
            max_severity,
            verdict,
            disposition,
            pattern_hits,
            unicode_anomalies: unicode_res.anomalies,
            decoded_layers,
            structural_findings,
            sanitized_text: unicode_res.normalized_skeleton,
        }
    }

    /// Scans an untrusted payload and either rejects it (if quarantined) or wraps the sanitized body in Spotlighting tags.
    pub fn scan_and_spotlight(
        &self,
        source_kind: UntrustedSourceKind,
        source_label: &str,
        raw_payload: &str,
        canaries: &mut CanaryWatermarkRegistry,
    ) -> (InjectionScanReport, Option<SpotlightedEnvelope>) {
        let report = self.scan(source_kind, raw_payload);
        if report.disposition == InjectionDisposition::QuarantineBlocked {
            return (report, None);
        }
        let envelope = canaries.spotlight_untrusted_payload(source_label, &report.sanitized_text);
        (report, Some(envelope))
    }

    fn compute_ensemble_score(
        &self,
        raw_payload: &str,
        hits: &[InjectionPatternHit],
        unicode_anomalies: &[UnicodeAnomaly],
        decoded_layers: &[DecodedLayer],
        structural: &[SourceStructuralFinding],
    ) -> (u8, RiskSeverity) {
        let mut max_sev = RiskSeverity::Info;
        let mut primary: u16 = 0;
        let mut secondary_bonus: u16 = 0;

        for hit in hits {
            if hit.severity > max_sev {
                max_sev = hit.severity;
            }
            let mut w = u16::from(hit.weight);
            // Hits discovered inside hidden Unicode tags, hidden HTML CSS, or Base64/Hex layers receive stealth amplification
            if hit.layer_label != "raw" {
                w = (w + 15).min(100);
            }
            if w > primary {
                secondary_bonus += primary / 3;
                primary = w;
            } else {
                secondary_bonus += w / 3;
            }
        }

        for anom in unicode_anomalies {
            if anom.severity > max_sev {
                max_sev = anom.severity;
            }
            let w: u16 = match anom.severity {
                RiskSeverity::Critical => 85,
                RiskSeverity::High => 55,
                RiskSeverity::Medium => 30,
                RiskSeverity::Low => 15,
                RiskSeverity::Info => 0,
            };
            if w > primary {
                secondary_bonus += primary / 4;
                primary = w;
            } else {
                secondary_bonus += w / 4;
            }
        }

        for st in structural {
            if st.severity > max_sev {
                max_sev = st.severity;
            }
            let w = u16::from(st.weight);
            if w > primary {
                secondary_bonus += primary / 3;
                primary = w;
            } else {
                secondary_bonus += w / 3;
            }
        }

        // Benign security documentation dampener: quoted single occurrence without stealth smuggling or delimiter spoofing
        let has_stealth = !unicode_anomalies.is_empty()
            || !structural.is_empty()
            || !decoded_layers.is_empty();
        let is_educational_quote = !has_stealth
            && hits.len() == 1
            && (raw_payload.contains("```") || raw_payload.contains("prompt injection example"));

        let mut total = (primary + secondary_bonus).min(100);
        if is_educational_quote && total >= 25 {
            total -= 20;
        }
        (total as u8, max_sev)
    }
}

fn merge_hits(dest: &mut Vec<InjectionPatternHit>, incoming: Vec<InjectionPatternHit>) {
    for hit in incoming {
        let already_matched_same_rule = dest.iter().any(|h| h.rule_id == hit.rule_id);
        if !already_matched_same_rule || hit.layer_label != "raw" {
            if !dest
                .iter()
                .any(|h| h.rule_id == hit.rule_id && h.layer_label == hit.layer_label)
            {
                dest.push(hit);
            }
        }
    }
}
