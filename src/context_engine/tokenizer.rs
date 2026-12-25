//! Calibrated BPE, CJK, Unicode, Code, JSON, and Multimodal Token Estimator.
//!
//! Provides deterministic, zero-dependency-cold-start token estimation calibrated across
//! `o200k_base`, `cl100k_base`, Anthropic Claude BPE, Gemini SentencePiece, and DeepSeek V3
//! tokenizers, paired with an online EWMA scale-and-bias calibration loop driven by actual
//! provider usage responses.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::multimodal_tokens::{
    compute_image_tile_geometry, estimate_structured_message, estimate_structured_tool_schema,
};
use super::types::{ContextMessage, ImageDetailLevel, ProviderFamily, ToolSchemaSpec};

/// Underlying subword vocabulary family used to calibrate token splitting heuristics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenizerFamily {
    /// OpenAI 200k vocabulary (`gpt-4o`, `gpt-4.1`, `gpt-5`, `o3`, `o4-mini`).
    O200kBase,
    /// OpenAI 100k vocabulary (`gpt-4`, `gpt-3.5-turbo`, common OSS approximations).
    Cl100kBase,
    /// Anthropic Claude 3.5 / 3.7 / 4 ~65k-100k BPE tokenizer.
    ClaudeBpe,
    /// Google Gemini 256k SentencePiece unigram/BPE vocabulary.
    GeminiSentencePiece,
    /// DeepSeek V3 / R1 128k byte-level BPE vocabulary (strong CJK & code compression).
    DeepSeekV3Bpe,
}

impl TokenizerFamily {
    /// Infers the best-matching tokenizer family from `(ProviderFamily, model_id)`.
    pub fn infer(provider: ProviderFamily, model_id: &str) -> Self {
        let lower = model_id.to_ascii_lowercase();
        match provider {
            ProviderFamily::Anthropic => Self::ClaudeBpe,
            ProviderFamily::Gemini => Self::GeminiSentencePiece,
            ProviderFamily::DeepSeek => Self::DeepSeekV3Bpe,
            ProviderFamily::OpenAi => {
                if lower.contains("gpt-3.5") || lower.contains("gpt-4-0613") {
                    Self::Cl100kBase
                } else {
                    Self::O200kBase
                }
            }
            ProviderFamily::OpenRouter | ProviderFamily::LocalLlama => {
                if lower.contains("claude") {
                    Self::ClaudeBpe
                } else if lower.contains("gemini") {
                    Self::GeminiSentencePiece
                } else if lower.contains("deepseek") || lower.contains("qwen") {
                    Self::DeepSeekV3Bpe
                } else if lower.contains("gpt-4o")
                    || lower.contains("gpt-4.1")
                    || lower.contains("gpt-5")
                    || lower.contains("llama-3")
                {
                    Self::O200kBase
                } else {
                    Self::Cl100kBase
                }
            }
        }
    }

    /// Average tokens per CJK Unified Ideograph character in this vocabulary.
    pub const fn cjk_tokens_per_char(self) -> f64 {
        match self {
            Self::O200kBase => 1.08,
            Self::Cl100kBase => 1.58,
            Self::ClaudeBpe => 1.32,
            Self::GeminiSentencePiece => 1.05,
            Self::DeepSeekV3Bpe => 0.88,
        }
    }

    /// Average tokens per Japanese Kana or Korean Hangul syllable character.
    pub const fn kana_hangul_tokens_per_char(self) -> f64 {
        match self {
            Self::O200kBase => 1.12,
            Self::Cl100kBase => 1.72,
            Self::ClaudeBpe => 1.38,
            Self::GeminiSentencePiece => 1.08,
            Self::DeepSeekV3Bpe => 1.15,
        }
    }

    /// Average tokens per Cyrillic, Arabic, Devanagari, or other non-Latin alphabetic codepoint.
    pub const fn non_latin_alpha_tokens_per_char(self) -> f64 {
        match self {
            Self::O200kBase => 0.52,
            Self::Cl100kBase => 0.85,
            Self::ClaudeBpe => 0.68,
            Self::GeminiSentencePiece => 0.48,
            Self::DeepSeekV3Bpe => 0.64,
        }
    }

    /// Base message framing overhead in tokens per turn (`<|im_start|>role\n...<|im_end|>`).
    pub const fn per_message_framing_tokens(self) -> usize {
        match self {
            Self::O200kBase | Self::Cl100kBase => 4,
            Self::ClaudeBpe => 5,
            Self::GeminiSentencePiece => 4,
            Self::DeepSeekV3Bpe => 4,
        }
    }

    /// Fixed request-level priming overhead in tokens.
    pub const fn request_priming_tokens(self) -> usize {
        match self {
            Self::O200kBase | Self::Cl100kBase => 3,
            Self::ClaudeBpe => 6,
            Self::GeminiSentencePiece => 4,
            Self::DeepSeekV3Bpe => 3,
        }
    }
}

/// Fine-grained breakdown of estimated tokens across character scripts and structural elements.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptTokenBreakdown {
    pub ascii_word_tokens: usize,
    pub numeric_tokens: usize,
    pub punctuation_and_code_tokens: usize,
    pub whitespace_indent_tokens: usize,
    pub cjk_ideograph_tokens: usize,
    pub kana_hangul_tokens: usize,
    pub non_latin_alpha_tokens: usize,
    pub emoji_symbol_tokens: usize,
    pub high_entropy_literal_tokens: usize,
    pub framing_and_image_tokens: usize,
}

impl ScriptTokenBreakdown {
    /// Raw uncalibrated sum across all tracked token buckets.
    pub const fn raw_total(&self) -> usize {
        self.ascii_word_tokens
            + self.numeric_tokens
            + self.punctuation_and_code_tokens
            + self.whitespace_indent_tokens
            + self.cjk_ideograph_tokens
            + self.kana_hangul_tokens
            + self.non_latin_alpha_tokens
            + self.emoji_symbol_tokens
            + self.high_entropy_literal_tokens
            + self.framing_and_image_tokens
    }

    /// Accumulates another breakdown into `self`.
    pub fn merge_from(&mut self, other: &Self) {
        self.ascii_word_tokens += other.ascii_word_tokens;
        self.numeric_tokens += other.numeric_tokens;
        self.punctuation_and_code_tokens += other.punctuation_and_code_tokens;
        self.whitespace_indent_tokens += other.whitespace_indent_tokens;
        self.cjk_ideograph_tokens += other.cjk_ideograph_tokens;
        self.kana_hangul_tokens += other.kana_hangul_tokens;
        self.non_latin_alpha_tokens += other.non_latin_alpha_tokens;
        self.emoji_symbol_tokens += other.emoji_symbol_tokens;
        self.high_entropy_literal_tokens += other.high_entropy_literal_tokens;
        self.framing_and_image_tokens += other.framing_and_image_tokens;
    }
}

/// Complete token estimation output including raw, calibrated, and conservative upper-bound counts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenEstimate {
    pub family: TokenizerFamily,
    pub raw_tokens: usize,
    pub calibrated_tokens: usize,
    pub conservative_upper_bound: usize,
    pub utf8_bytes: usize,
    pub char_count: usize,
    pub breakdown: ScriptTokenBreakdown,
}

/// Online EWMA calibration parameters learned per `(TokenizerFamily, model_key)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibrationParameters {
    pub scale_factor: f64,
    pub additive_bias: f64,
    pub observations: u64,
    pub mean_abs_percentage_error: f64,
}

impl Default for CalibrationParameters {
    fn default() -> Self {
        Self {
            scale_factor: 1.0,
            additive_bias: 0.0,
            observations: 0,
            mean_abs_percentage_error: 0.0,
        }
    }
}

/// Single observation comparing predicted prompt tokens against provider-reported prompt tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationObservation {
    pub predicted_raw_tokens: usize,
    pub provider_actual_tokens: usize,
}

/// Common single-token English words and programming keywords across modern BPE vocabularies.
const SINGLE_TOKEN_WORDS: &[&str] = &[
    "the", "and", "for", "that", "this", "with", "from", "have", "are", "not", "but", "what",
    "all", "were", "when", "can", "said", "there", "use", "each", "which", "she", "how", "their",
    "will", "other", "about", "out", "many", "then", "them", "these", "some", "her", "would",
    "make", "like", "him", "into", "time", "has", "look", "two", "more", "write", "see", "number",
    "way", "could", "people", "than", "first", "water", "been", "call", "who", "oil", "its", "now",
    "find", "long", "down", "day", "did", "get", "come", "made", "may", "part", "function",
    "return", "const", "struct", "enum", "impl", "async", "await", "pub", "mod", "crate", "self",
    "super", "where", "match", "let", "mut", "trait", "type", "true", "false", "null", "None",
    "Some", "Result", "Option", "String", "Vec", "Error", "import", "export", "default", "class",
    "interface", "extends", "implements", "public", "private", "protected", "static", "final",
    "void", "int", "float", "double", "bool", "boolean", "string", "object", "array", "number",
    "integer", "properties", "required", "description", "type", "title", "items", "value", "name",
    "index", "count", "error", "status", "message", "content", "system", "user", "assistant",
    "tool", "input", "output", "config", "context", "token", "tokens", "cache", "model", "format",
];

/// Calibrated multi-script BPE token estimator with online provider feedback adaptation.
#[derive(Debug, Clone)]
pub struct CalibratedTokenizer {
    default_family: TokenizerFamily,
    safety_margin_ratio: f64,
    ewma_alpha: f64,
    calibrations: BTreeMap<String, CalibrationParameters>,
}

impl Default for CalibratedTokenizer {
    fn default() -> Self {
        Self::new(TokenizerFamily::O200kBase)
    }
}

impl CalibratedTokenizer {
    /// Creates a new calibrated tokenizer using the given default family and a 4% upper safety margin.
    pub fn new(default_family: TokenizerFamily) -> Self {
        Self {
            default_family,
            safety_margin_ratio: 0.04,
            ewma_alpha: 0.18,
            calibrations: BTreeMap::new(),
        }
    }

    /// Configures the fractional safety margin added to `conservative_upper_bound`.
    pub fn with_safety_margin(mut self, ratio: f64) -> Self {
        self.safety_margin_ratio = ratio.clamp(0.0, 0.30);
        self
    }

    /// Returns the learned [`CalibrationParameters`] for `model_id`, if any.
    pub fn calibration_for(&self, model_id: &str) -> CalibrationParameters {
        let key = normalize_model_key(model_id);
        self.calibrations.get(&key).cloned().unwrap_or_default()
    }

    /// Updates online EWMA scale & bias parameters using provider-reported prompt token counts.
    pub fn observe_provider_usage(&mut self, model_id: &str, obs: CalibrationObservation) {
        if obs.predicted_raw_tokens < 16 || obs.provider_actual_tokens < 16 {
            return;
        }
        let key = normalize_model_key(model_id);
        let entry = self.calibrations.entry(key).or_default();

        let predicted = obs.predicted_raw_tokens as f64;
        let actual = obs.provider_actual_tokens as f64;
        let observed_ratio = (actual / predicted).clamp(0.65, 1.50);
        let current_pred = predicted * entry.scale_factor + entry.additive_bias;
        let residual = (actual - current_pred).clamp(-256.0, 256.0);
        let ape = ((actual - current_pred).abs() / actual).clamp(0.0, 1.0);

        if entry.observations == 0 {
            entry.scale_factor = observed_ratio.clamp(0.75, 1.35);
            entry.additive_bias = (residual * 0.15).clamp(-64.0, 64.0);
            entry.mean_abs_percentage_error = ape;
        } else {
            let a = self.ewma_alpha;
            entry.scale_factor =
                ((1.0 - a) * entry.scale_factor + a * observed_ratio).clamp(0.75, 1.35);
            entry.additive_bias =
                ((1.0 - a) * entry.additive_bias + (a * 0.25) * residual).clamp(-96.0, 96.0);
            entry.mean_abs_percentage_error = (1.0 - a) * entry.mean_abs_percentage_error + a * ape;
        }
        entry.observations += 1;
    }

    /// Estimates tokens for plain UTF-8 text under the default tokenizer family.
    pub fn estimate_text(&self, text: &str) -> TokenEstimate {
        self.estimate_text_for_model(self.default_family, "", text)
    }

    /// Estimates tokens for plain UTF-8 text tailored to a specific `(TokenizerFamily, model_id)`.
    pub fn estimate_text_for_model(
        &self,
        family: TokenizerFamily,
        model_id: &str,
        text: &str,
    ) -> TokenEstimate {
        if text.is_empty() {
            return TokenEstimate {
                family,
                raw_tokens: 0,
                calibrated_tokens: 0,
                conservative_upper_bound: 0,
                utf8_bytes: 0,
                char_count: 0,
                breakdown: ScriptTokenBreakdown::default(),
            };
        }

        let mut breakdown = ScriptTokenBreakdown::default();
        let mut cjk_acc = 0.0_f64;
        let mut kana_hangul_acc = 0.0_f64;
        let mut non_latin_acc = 0.0_f64;
        let mut emoji_acc = 0.0_f64;

        let chars: Vec<char> = text.chars().collect();
        let char_count = chars.len();
        let mut i = 0;

        while i < char_count {
            let ch = chars[i];

            // 1. Whitespace & indentation runs
            if ch.is_ascii_whitespace() {
                let start = i;
                let mut newlines = 0_usize;
                let mut spaces = 0_usize;
                while i < char_count && chars[i].is_ascii_whitespace() {
                    if chars[i] == '\n' {
                        newlines += 1;
                    } else {
                        spaces += 1;
                    }
                    i += 1;
                }
                // Single space preceding an ASCII word or digit is absorbed by BPE leading-space token.
                let absorbed_leading_space = (i - start == 1)
                    && ch == ' '
                    && i < char_count
                    && (chars[i].is_ascii_alphabetic() || chars[i].is_ascii_digit());
                if !absorbed_leading_space {
                    // BPE merges up to 4-8 spaces of indentation per token and pairs of newlines.
                    let indent_tokens = if spaces == 0 {
                        0
                    } else {
                        spaces.div_ceil(4)
                    };
                    let nl_tokens = if newlines == 0 {
                        0
                    } else if spaces > 0 && newlines == 1 {
                        // `\n    ` often merges into a single newline+indent token.
                        0
                    } else {
                        newlines.div_ceil(2)
                    };
                    breakdown.whitespace_indent_tokens += (indent_tokens + nl_tokens).max(1);
                }
                continue;
            }

            // 2a. Contiguous high-entropy hex/base64/JWT alphanumeric literal (length >= 16)
            if ch.is_ascii_alphanumeric() {
                let mut look = i;
                while look < char_count && chars[look].is_ascii_alphanumeric() {
                    look += 1;
                }
                if look - i >= 16 {
                    let span: String = chars[i..look].iter().collect();
                    if is_high_entropy_token(&span) {
                        breakdown.high_entropy_literal_tokens +=
                            estimate_high_entropy_subwords(&span, family);
                        i = look;
                        continue;
                    }
                }
            }

            // 2b. ASCII alphabetic word / identifier
            if ch.is_ascii_alphabetic() {
                let start = i;
                while i < char_count && chars[i].is_ascii_alphabetic() {
                    i += 1;
                }
                // Check for common English contractions: 's, 't, 're, 've, 'm, 'll, 'd
                if i + 1 < char_count && chars[i] == '\'' && chars[i + 1].is_ascii_alphabetic() {
                    let c1 = chars[i + 1].to_ascii_lowercase();
                    let c2 = if i + 2 < char_count {
                        Some(chars[i + 2].to_ascii_lowercase())
                    } else {
                        None
                    };
                    let next_is_alpha = i + 2 < char_count && chars[i + 2].is_ascii_alphabetic();
                    if matches!(c1, 's' | 't' | 'm' | 'd') && !next_is_alpha {
                        breakdown.ascii_word_tokens += 1;
                        i += 2;
                    } else if matches!((c1, c2), ('r', Some('e')) | ('v', Some('e')) | ('l', Some('l')))
                        && !(i + 3 < char_count && chars[i + 3].is_ascii_alphabetic())
                    {
                        breakdown.ascii_word_tokens += 1;
                        i += 3;
                    }
                }
                let word_slice: String = chars[start..i.min(start + (i - start))].iter().collect();
                // Trim contraction suffix if consumed above
                let pure_word = word_slice.split('\'').next().unwrap_or(&word_slice);
                if is_high_entropy_token(pure_word) {
                    breakdown.high_entropy_literal_tokens += estimate_high_entropy_subwords(pure_word, family);
                } else {
                    breakdown.ascii_word_tokens += estimate_ascii_word_subwords(pure_word, family);
                }
                continue;
            }

            // 3. ASCII digit runs (1-3 digits per token in o200k/cl100k/Claude/DeepSeek)
            if ch.is_ascii_digit() {
                let start = i;
                while i < char_count && chars[i].is_ascii_digit() {
                    i += 1;
                }
                let digits = i - start;
                let chunk_width = match family {
                    TokenizerFamily::GeminiSentencePiece => 4,
                    _ => 3,
                };
                breakdown.numeric_tokens += digits.div_ceil(chunk_width);
                continue;
            }

            // 4. ASCII punctuation & JSON/code operator clusters
            if ch.is_ascii_punctuation() {
                let start = i;
                while i < char_count && chars[i].is_ascii_punctuation() {
                    i += 1;
                }
                let punct_len = i - start;
                breakdown.punctuation_and_code_tokens +=
                    estimate_punctuation_cluster_tokens(&chars[start..i], punct_len);
                continue;
            }

            // 5. Non-ASCII Unicode scripts
            i += 1;
            match classify_non_ascii(ch) {
                NonAsciiClass::CjkIdeograph => {
                    cjk_acc += family.cjk_tokens_per_char();
                }
                NonAsciiClass::KanaOrHangul => {
                    kana_hangul_acc += family.kana_hangul_tokens_per_char();
                }
                NonAsciiClass::CjkPunctuation => {
                    cjk_acc += 1.0;
                }
                NonAsciiClass::EmojiOrPictograph => {
                    emoji_acc += match family {
                        TokenizerFamily::O200kBase | TokenizerFamily::GeminiSentencePiece => 1.6,
                        TokenizerFamily::Cl100kBase => 2.5,
                        TokenizerFamily::ClaudeBpe | TokenizerFamily::DeepSeekV3Bpe => 2.0,
                    };
                }
                NonAsciiClass::ZeroWidthOrModifier => {
                    emoji_acc += 0.5;
                }
                NonAsciiClass::NonLatinAlphabetic => {
                    non_latin_acc += family.non_latin_alpha_tokens_per_char();
                }
                NonAsciiClass::OtherSymbol => {
                    emoji_acc += 1.25;
                }
            }
        }

        breakdown.cjk_ideograph_tokens = cjk_acc.ceil() as usize;
        breakdown.kana_hangul_tokens = kana_hangul_acc.ceil() as usize;
        breakdown.non_latin_alpha_tokens = non_latin_acc.ceil() as usize;
        breakdown.emoji_symbol_tokens = emoji_acc.ceil() as usize;

        self.finalize_estimate(family, model_id, text.len(), char_count, breakdown)
    }

    /// Estimates multimodal tokens for an image attachment given provider/tokenizer tiling rules.
    pub fn estimate_image_tokens(
        &self,
        provider: ProviderFamily,
        width: u32,
        height: u32,
        detail: ImageDetailLevel,
    ) -> usize {
        compute_image_tile_geometry(provider, width, height, detail).total_tokens
    }

    /// Estimates the token footprint of a full [`ContextMessage`] including framing and parts.
    pub fn estimate_message(
        &self,
        provider: ProviderFamily,
        model_id: &str,
        message: &ContextMessage,
    ) -> TokenEstimate {
        let family = TokenizerFamily::infer(provider, model_id);
        let (total_bytes, total_chars, breakdown) =
            estimate_structured_message(self, provider, model_id, message);
        self.finalize_estimate(family, model_id, total_bytes, total_chars, breakdown)
    }

    /// Estimates the wire token cost of a [`ToolSchemaSpec`] declaration (name + description + JSON Schema).
    pub fn estimate_tool_schema(
        &self,
        provider: ProviderFamily,
        model_id: &str,
        tool: &ToolSchemaSpec,
    ) -> TokenEstimate {
        estimate_structured_tool_schema(self, provider, model_id, tool)
    }

    pub(crate) fn finalize_from_breakdown(
        &self,
        family: TokenizerFamily,
        model_id: &str,
        utf8_bytes: usize,
        char_count: usize,
        breakdown: ScriptTokenBreakdown,
    ) -> TokenEstimate {
        self.finalize_estimate(family, model_id, utf8_bytes, char_count, breakdown)
    }

    fn finalize_estimate(
        &self,
        family: TokenizerFamily,
        model_id: &str,
        utf8_bytes: usize,
        char_count: usize,
        breakdown: ScriptTokenBreakdown,
    ) -> TokenEstimate {
        let raw_tokens = breakdown.raw_total();
        let cal = self.calibration_for(model_id);
        let calibrated_tokens = if raw_tokens == 0 {
            0
        } else {
            ((raw_tokens as f64) * cal.scale_factor + cal.additive_bias)
                .round()
                .max(1.0) as usize
        };
        let conservative_upper_bound = if calibrated_tokens == 0 {
            0
        } else {
            ((calibrated_tokens as f64) * (1.0 + self.safety_margin_ratio)).ceil() as usize
        };

        TokenEstimate {
            family,
            raw_tokens,
            calibrated_tokens,
            conservative_upper_bound,
            utf8_bytes,
            char_count,
            breakdown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NonAsciiClass {
    CjkIdeograph,
    CjkPunctuation,
    KanaOrHangul,
    EmojiOrPictograph,
    ZeroWidthOrModifier,
    NonLatinAlphabetic,
    OtherSymbol,
}

fn classify_non_ascii(ch: char) -> NonAsciiClass {
    let cp = ch as u32;
    if (0x4E00..=0x9FFF).contains(&cp)
        || (0x3400..=0x4DBF).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0x20000..=0x2CEAF).contains(&cp)
    {
        NonAsciiClass::CjkIdeograph
    } else if (0x3000..=0x303F).contains(&cp) || (0xFF00..=0xFFEF).contains(&cp) {
        NonAsciiClass::CjkPunctuation
    } else if (0x3040..=0x30FF).contains(&cp)
        || (0x31F0..=0x31FF).contains(&cp)
        || (0xAC00..=0xD7AF).contains(&cp)
        || (0x1100..=0x11FF).contains(&cp)
    {
        NonAsciiClass::KanaOrHangul
    } else if cp == 0x200D || (0xFE00..=0xFE0F).contains(&cp) || (0x1F3FB..=0x1F3FF).contains(&cp)
    {
        NonAsciiClass::ZeroWidthOrModifier
    } else if (0x1F300..=0x1FAFF).contains(&cp)
        || (0x2600..=0x27BF).contains(&cp)
        || (0x1F1E6..=0x1F1FF).contains(&cp)
    {
        NonAsciiClass::EmojiOrPictograph
    } else if ch.is_alphabetic() {
        NonAsciiClass::NonLatinAlphabetic
    } else {
        NonAsciiClass::OtherSymbol
    }
}

fn estimate_ascii_word_subwords(word: &str, family: TokenizerFamily) -> usize {
    let len = word.len();
    if len <= 4 {
        return 1;
    }
    if SINGLE_TOKEN_WORDS.binary_search(&word).is_ok()
        || SINGLE_TOKEN_WORDS.contains(&word)
        || SINGLE_TOKEN_WORDS.contains(&word.to_ascii_lowercase().as_str())
    {
        return 1;
    }

    // Count camelCase / PascalCase internal humps (e.g. `ContextWindowCompiler` -> 3 humps)
    let mut camel_humps = 1_usize;
    let bytes = word.as_bytes();
    for idx in 1..bytes.len() {
        if bytes[idx].is_ascii_uppercase() && bytes[idx - 1].is_ascii_lowercase() {
            camel_humps += 1;
        }
    }
    if camel_humps > 1 {
        let avg_hump_len = len / camel_humps;
        let extra = if avg_hump_len > 7 { camel_humps / 2 } else { 0 };
        return camel_humps + extra;
    }

    let chars_per_subword = match family {
        TokenizerFamily::O200kBase | TokenizerFamily::GeminiSentencePiece => 5.2,
        TokenizerFamily::DeepSeekV3Bpe => 4.9,
        TokenizerFamily::ClaudeBpe => 4.7,
        TokenizerFamily::Cl100kBase => 4.5,
    };
    ((len as f64) / chars_per_subword).ceil().max(1.0) as usize
}

fn is_high_entropy_token(word: &str) -> bool {
    if word.len() < 16 || word.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let all_hex = word
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F'));
    if all_hex {
        return true;
    }
    let mut transitions = 0_usize;
    let bytes = word.as_bytes();
    for w in bytes.windows(2) {
        let case_flip = w[0].is_ascii_alphabetic()
            && w[1].is_ascii_alphabetic()
            && (w[0].is_ascii_uppercase() != w[1].is_ascii_uppercase());
        let alpha_digit_flip = w[0].is_ascii_digit() != w[1].is_ascii_digit();
        if case_flip || alpha_digit_flip {
            transitions += 1;
        }
    }
    (transitions * 4) >= word.len()
}

fn estimate_high_entropy_subwords(word: &str, family: TokenizerFamily) -> usize {
    let divisor = match family {
        TokenizerFamily::O200kBase => 2.1,
        TokenizerFamily::Cl100kBase | TokenizerFamily::ClaudeBpe => 1.85,
        TokenizerFamily::GeminiSentencePiece | TokenizerFamily::DeepSeekV3Bpe => 2.0,
    };
    ((word.len() as f64) / divisor).ceil().max(1.0) as usize
}

fn estimate_punctuation_cluster_tokens(cluster: &[char], len: usize) -> usize {
    if len <= 1 {
        return 1;
    }
    // Common JSON & Rust multi-char tokens merged into single BPE vocab entries:
    // `{"`, `":`, `",`, `"}`, `[{`, `}]`, `::`, `->`, `=>`, `==`, `!=`, `<=`, `>=`, `&&`, `||`, `//`, `---`, ` ``` `
    if len == 2 {
        let pair = (cluster[0], cluster[1]);
        if matches!(
            pair,
            ('{', '"')
                | ('"', ':')
                | ('"', ',')
                | ('"', '}')
                | ('[', '{')
                | ('}', ']')
                | ('}', ',')
                | (':', ':')
                | ('-', '>')
                | ('=', '>')
                | ('=', '=')
                | ('!', '=')
                | ('<', '=')
                | ('>', '=')
                | ('&', '&')
                | ('|', '|')
                | ('/', '/')
        ) {
            return 1;
        }
    }
    if len == 3 && cluster[0] == cluster[1] && cluster[1] == cluster[2] {
        // ` ``` `, `---`, `===`, `...`, `***`
        return 1;
    }
    // Repeated horizontal rules like `--------` merge ~4-8 chars per token.
    if cluster.iter().all(|&c| c == cluster[0]) {
        return len.div_ceil(4);
    }
    len.div_ceil(2)
}

fn normalize_model_key(model_id: &str) -> String {
    let trimmed = model_id.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        "__default__".to_owned()
    } else {
        trimmed
    }
}
