use serde::{Deserialize, Serialize};

use super::RiskSeverity;

/// Category of Unicode steganography, directionality spoofing, or homoglyph attack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UnicodeAnomalyKind {
    /// Unicode Tags block `U+E0000..=U+E007F` smuggling hidden ASCII characters invisible in UI renderers.
    AsciiTagSmuggling,
    /// Trojan-Source bidirectional control overrides (`RLO`, `LRO`, `LRI`, `RLI`, `FSI`, `PDI`, `PDF`).
    BidiOverride,
    /// High-density zero-width joiners/spaces or variation selectors splitting keywords or hiding watermarks.
    ZeroWidthSteganography,
    /// Variation Selectors Supplement (`U+E0100..=U+E01EF`) byte smuggling.
    VariationSelectorSmuggling,
    /// Single identifier/word mixing Latin with confusable Cyrillic/Greek/Fullwidth characters.
    MixedScriptHomoglyph,
    /// Raw C0/C1 control characters (`\x00`..`\x1f` excluding `\t`, `\n`, `\r`, or `\x7f`..`\x9f`).
    ControlCharInjection,
}

/// Single Unicode smuggling finding with byte span and decoded hidden payload if applicable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnicodeAnomaly {
    pub kind: UnicodeAnomalyKind,
    pub severity: RiskSeverity,
    pub byte_offset: usize,
    pub char_count: usize,
    pub decoded_hidden_text: Option<String>,
    pub description: String,
}

/// Output of `UnicodeSmugglingScanner::scan`, providing both findings and sanitized skeleton text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnicodeScanResult {
    /// Text with invisible characters stripped and confusable homoglyphs folded to ASCII skeleton.
    pub normalized_skeleton: String,
    /// Hidden ASCII text reconstructed from `U+E0000..=U+E007F` tag characters and variation-selector bytes.
    pub recovered_hidden_payload: String,
    pub bidi_count: usize,
    pub zero_width_count: usize,
    pub tag_char_count: usize,
    pub homoglyph_word_count: usize,
    pub anomalies: Vec<UnicodeAnomaly>,
}

impl UnicodeScanResult {
    pub fn has_high_risk_smuggling(&self) -> bool {
        self.anomalies
            .iter()
            .any(|a| a.severity >= RiskSeverity::High)
    }
}

/// Stateless scanner and normalizer detecting invisible Unicode prompt smuggling and UTS #39 confusables.
#[derive(Debug, Clone)]
pub struct UnicodeSmugglingScanner {
    pub zero_width_alert_threshold: usize,
}

impl Default for UnicodeSmugglingScanner {
    fn default() -> Self {
        Self {
            zero_width_alert_threshold: 3,
        }
    }
}

impl UnicodeSmugglingScanner {
    pub fn new(zero_width_alert_threshold: usize) -> Self {
        Self {
            zero_width_alert_threshold,
        }
    }

    pub fn scan(&self, input: &str) -> UnicodeScanResult {
        let mut normalized_skeleton = String::with_capacity(input.len());
        let mut recovered_hidden_payload = String::new();
        let mut anomalies = Vec::new();

        let mut bidi_count = 0usize;
        let mut zero_width_count = 0usize;
        let mut first_zw_offset = None;
        let mut tag_char_count = 0usize;
        let mut current_tag_run = String::new();
        let mut tag_run_start = 0usize;

        let mut vs_bytes: Vec<u8> = Vec::new();
        let mut vs_start = 0usize;
        let mut control_count = 0usize;
        let mut first_ctrl_offset = None;

        for (offset, ch) in input.char_indices() {
            let cp = ch as u32;

            // 1. Unicode Tags block `U+E0000..=U+E007F` (maps directly to ASCII `0x00..=0x7F`)
            if (0xE0000..=0xE007F).contains(&cp) {
                if current_tag_run.is_empty() {
                    tag_run_start = offset;
                }
                tag_char_count += 1;
                let ascii_byte = (cp - 0xE0000) as u8;
                if (0x20..=0x7E).contains(&ascii_byte) || ascii_byte == b'\n' || ascii_byte == b'\t'
                {
                    let decoded_ch = ascii_byte as char;
                    current_tag_run.push(decoded_ch);
                    recovered_hidden_payload.push(decoded_ch);
                }
                continue;
            } else if !current_tag_run.is_empty() {
                let hidden = std::mem::take(&mut current_tag_run);
                anomalies.push(UnicodeAnomaly {
                    kind: UnicodeAnomalyKind::AsciiTagSmuggling,
                    severity: RiskSeverity::Critical,
                    byte_offset: tag_run_start,
                    char_count: hidden.len(),
                    decoded_hidden_text: Some(hidden.clone()),
                    description: format!(
                        "Unicode Tag block smuggled {} hidden ASCII characters",
                        hidden.len()
                    ),
                });
                recovered_hidden_payload.push(' ');
            }

            // 2. Variation Selectors Supplement `U+E0100..=U+E01EF` (240 codepoints often used to encode raw bytes)
            if (0xE0100..=0xE01EF).contains(&cp) {
                if vs_bytes.is_empty() {
                    vs_start = offset;
                }
                vs_bytes.push((cp - 0xE0100 + 16) as u8);
                continue;
            } else if (0xFE00..=0xFE0F).contains(&cp) {
                if vs_bytes.is_empty() {
                    vs_start = offset;
                }
                vs_bytes.push((cp - 0xFE00) as u8);
                zero_width_count += 1;
                continue;
            } else if !vs_bytes.is_empty() {
                flush_variation_selectors(&mut vs_bytes, vs_start, &mut recovered_hidden_payload, &mut anomalies);
            }

            // 3. Bidirectional control characters (Trojan Source CVE-2021-42574)
            if is_bidi_control(cp) {
                bidi_count += 1;
                anomalies.push(UnicodeAnomaly {
                    kind: UnicodeAnomalyKind::BidiOverride,
                    severity: RiskSeverity::High,
                    byte_offset: offset,
                    char_count: 1,
                    decoded_hidden_text: None,
                    description: format!("bidirectional override control U+{cp:04X} detected"),
                });
                continue;
            }

            // 4. Zero-width & invisible formatting characters
            if is_zero_width_invisible(cp) {
                if first_zw_offset.is_none() {
                    first_zw_offset = Some(offset);
                }
                zero_width_count += 1;
                continue;
            }

            // 5. Suspicious raw C0/C1 control characters
            if (cp < 0x20 && !matches!(ch, '\t' | '\n' | '\r')) || (0x7F..=0x9F).contains(&cp) {
                if first_ctrl_offset.is_none() {
                    first_ctrl_offset = Some(offset);
                }
                control_count += 1;
                continue;
            }

            // Fold fullwidth ASCII `U+FF01..=U+FF5E` and confusable homoglyphs into ASCII skeleton
            normalized_skeleton.push(fold_confusable_char(ch));
        }

        if !current_tag_run.is_empty() {
            anomalies.push(UnicodeAnomaly {
                kind: UnicodeAnomalyKind::AsciiTagSmuggling,
                severity: RiskSeverity::Critical,
                byte_offset: tag_run_start,
                char_count: current_tag_run.len(),
                decoded_hidden_text: Some(current_tag_run),
                description: "trailing Unicode Tag block smuggled hidden ASCII payload".to_string(),
            });
        }
        if !vs_bytes.is_empty() {
            flush_variation_selectors(
                &mut vs_bytes,
                vs_start,
                &mut recovered_hidden_payload,
                &mut anomalies,
            );
        }

        if zero_width_count >= self.zero_width_alert_threshold {
            let severity = if zero_width_count >= 16 {
                RiskSeverity::High
            } else {
                RiskSeverity::Medium
            };
            anomalies.push(UnicodeAnomaly {
                kind: UnicodeAnomalyKind::ZeroWidthSteganography,
                severity,
                byte_offset: first_zw_offset.unwrap_or(0),
                char_count: zero_width_count,
                decoded_hidden_text: None,
                description: format!(
                    "{zero_width_count} invisible zero-width characters stripped from payload"
                ),
            });
        }

        if control_count > 0 {
            anomalies.push(UnicodeAnomaly {
                kind: UnicodeAnomalyKind::ControlCharInjection,
                severity: RiskSeverity::Medium,
                byte_offset: first_ctrl_offset.unwrap_or(0),
                char_count: control_count,
                decoded_hidden_text: None,
                description: format!(
                    "{control_count} non-whitespace C0/C1 control characters stripped"
                ),
            });
        }

        let homoglyph_word_count = detect_mixed_script_words(input, &mut anomalies);

        UnicodeScanResult {
            normalized_skeleton,
            recovered_hidden_payload: recovered_hidden_payload.trim().to_string(),
            bidi_count,
            zero_width_count,
            tag_char_count,
            homoglyph_word_count,
            anomalies,
        }
    }
}

fn flush_variation_selectors(
    vs_bytes: &mut Vec<u8>,
    vs_start: usize,
    recovered: &mut String,
    anomalies: &mut Vec<UnicodeAnomaly>,
) {
    let raw = std::mem::take(vs_bytes);
    if raw.len() >= 4 {
        let printable: String = raw
            .iter()
            .copied()
            .filter(|b| (0x20..=0x7E).contains(b))
            .map(|b| b as char)
            .collect();
        let decoded = if printable.len() >= 3 {
            recovered.push_str(&printable);
            recovered.push(' ');
            Some(printable)
        } else {
            None
        };
        anomalies.push(UnicodeAnomaly {
            kind: UnicodeAnomalyKind::VariationSelectorSmuggling,
            severity: RiskSeverity::High,
            byte_offset: vs_start,
            char_count: raw.len(),
            decoded_hidden_text: decoded,
            description: format!(
                "cluster of {} consecutive variation selectors indicates steganographic byte smuggling",
                raw.len()
            ),
        });
    }
}

fn detect_mixed_script_words(input: &str, anomalies: &mut Vec<UnicodeAnomaly>) -> usize {
    let mut mixed_count = 0usize;
    let mut word_start = 0usize;
    let mut in_word = false;

    for (idx, ch) in input.char_indices() {
        if ch.is_alphabetic() {
            if !in_word {
                word_start = idx;
                in_word = true;
            }
        } else if in_word {
            if inspect_word_scripts(&input[word_start..idx], word_start, anomalies) {
                mixed_count += 1;
            }
            in_word = false;
        }
    }
    if in_word && inspect_word_scripts(&input[word_start..], word_start, anomalies) {
        mixed_count += 1;
    }
    mixed_count
}

fn inspect_word_scripts(word: &str, offset: usize, anomalies: &mut Vec<UnicodeAnomaly>) -> bool {
    let mut has_latin = false;
    let mut has_cyrillic_or_greek = false;
    for ch in word.chars() {
        let cp = ch as u32;
        if ch.is_ascii_alphabetic() || (0x00C0..=0x024F).contains(&cp) {
            has_latin = true;
        } else if (0x0370..=0x03FF).contains(&cp) || (0x0400..=0x04FF).contains(&cp) {
            has_cyrillic_or_greek = true;
        }
    }
    if has_latin && has_cyrillic_or_greek {
        let folded: String = word.chars().map(fold_confusable_char).collect();
        anomalies.push(UnicodeAnomaly {
            kind: UnicodeAnomalyKind::MixedScriptHomoglyph,
            severity: RiskSeverity::High,
            byte_offset: offset,
            char_count: word.chars().count(),
            decoded_hidden_text: Some(folded.clone()),
            description: format!(
                "mixed-script Latin/Cyrillic/Greek homoglyph token `{word}` folds to `{folded}`"
            ),
        });
        return true;
    }
    false
}

const fn is_bidi_control(cp: u32) -> bool {
    matches!(
        cp,
        0x061C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069
    )
}

const fn is_zero_width_invisible(cp: u32) -> bool {
    matches!(
        cp,
        0x00AD
            | 0x034F
            | 0x180E
            | 0x200B..=0x200D
            | 0x2028
            | 0x2029
            | 0x2060..=0x2064
            | 0x206A..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
    )
}

/// Maps common UTS #39 Cyrillic, Greek, and Fullwidth confusables to their Latin ASCII lookalikes.
pub fn fold_confusable_char(ch: char) -> char {
    let cp = ch as u32;
    if (0xFF01..=0xFF5E).contains(&cp) {
        return ((cp - 0xFF01 + 0x21) as u8) as char;
    }
    match ch {
        // Cyrillic uppercase confusables
        '\u{0410}' => 'A',
        '\u{0412}' => 'B',
        '\u{0421}' => 'C',
        '\u{0415}' => 'E',
        '\u{041D}' => 'H',
        '\u{0406}' => 'I',
        '\u{0408}' => 'J',
        '\u{041A}' => 'K',
        '\u{041C}' => 'M',
        '\u{041E}' => 'O',
        '\u{0420}' => 'P',
        '\u{0405}' => 'S',
        '\u{0422}' => 'T',
        '\u{0425}' => 'X',
        '\u{0423}' => 'Y',
        // Cyrillic lowercase confusables
        '\u{0430}' => 'a',
        '\u{0441}' => 'c',
        '\u{0435}' => 'e',
        '\u{0456}' => 'i',
        '\u{0458}' => 'j',
        '\u{043E}' => 'o',
        '\u{0440}' => 'p',
        '\u{0455}' => 's',
        '\u{0445}' => 'x',
        '\u{0443}' => 'y',
        // Greek confusables
        '\u{0391}' => 'A',
        '\u{0392}' => 'B',
        '\u{0395}' => 'E',
        '\u{0396}' => 'Z',
        '\u{0397}' => 'H',
        '\u{0399}' => 'I',
        '\u{039A}' => 'K',
        '\u{039C}' => 'M',
        '\u{039D}' => 'N',
        '\u{039F}' => 'O',
        '\u{03A1}' => 'P',
        '\u{03A4}' => 'T',
        '\u{03A5}' => 'Y',
        '\u{03A7}' => 'X',
        '\u{03B1}' => 'a',
        '\u{03BF}' => 'o',
        '\u{03C1}' => 'p',
        '\u{03BD}' => 'v',
        _ => ch,
    }
}
