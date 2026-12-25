use std::collections::BTreeMap;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::eval_suite::error::{EvalErrorCode, EvalResult, EvalSuiteError};
use crate::eval_suite::grader::{EvidenceSpan, GradeResult, Grader, GradingContext};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TextNormalization {
    None,
    Trim,
    #[default]
    CaseAndWhitespace,
    AlphanumericOnly,
}

impl TextNormalization {
    pub fn apply(self, text: &str) -> String {
        match self {
            Self::None => text.to_owned(),
            Self::Trim => text.trim().to_owned(),
            Self::CaseAndWhitespace => text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase(),
            Self::AlphanumericOnly => text
                .chars()
                .filter(|c| c.is_alphanumeric() || c.is_whitespace())
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FuzzyMetric {
    #[default]
    Levenshtein,
    JaroWinkler,
    TokenCosine,
    CharTrigramJaccard,
}

/// Normalized Levenshtein edit similarity in `[0.0, 1.0]` over Unicode scalar values.
pub fn levenshtein_similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let m = a_chars.len();
    let n = b_chars.len();
    if m == 0 || n == 0 {
        return 0.0;
    }
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];

    for i in 1..=m {
        curr[0] = i;
        for j in 1..=n {
            let cost = usize::from(a_chars[i - 1] != b_chars[j - 1]);
            curr[j] = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    let dist = prev[n];
    let max_len = m.max(n) as f64;
    (1.0 - (dist as f64 / max_len)).clamp(0.0, 1.0)
}

/// Jaro-Winkler string similarity in `[0.0, 1.0]` rewarding matching prefixes (`p = 0.1`, max prefix 4).
pub fn jaro_winkler_similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    let s1: Vec<char> = a.chars().collect();
    let s2: Vec<char> = b.chars().collect();
    let len1 = s1.len();
    let len2 = s2.len();
    if len1 == 0 || len2 == 0 {
        return 0.0;
    }

    let match_distance = (len1.max(len2) / 2).saturating_sub(1);
    let mut s1_matches = vec![false; len1];
    let mut s2_matches = vec![false; len2];

    let mut matches = 0usize;
    for i in 0..len1 {
        let start = i.saturating_sub(match_distance);
        let end = (i + match_distance + 1).min(len2);
        for j in start..end {
            if !s2_matches[j] && s1[i] == s2[j] {
                s1_matches[i] = true;
                s2_matches[j] = true;
                matches += 1;
                break;
            }
        }
    }
    if matches == 0 {
        return 0.0;
    }

    let mut transpositions = 0usize;
    let mut k = 0usize;
    for i in 0..len1 {
        if !s1_matches[i] {
            continue;
        }
        while !s2_matches[k] {
            k += 1;
        }
        if s1[i] != s2[k] {
            transpositions += 1;
        }
        k += 1;
    }

    let m = matches as f64;
    let t = (transpositions as f64) / 2.0;
    let jaro = ((m / len1 as f64) + (m / len2 as f64) + ((m - t) / m)) / 3.0;

    let prefix_len = s1
        .iter()
        .zip(s2.iter())
        .take(4)
        .take_while(|(c1, c2)| c1 == c2)
        .count() as f64;

    (jaro + prefix_len * 0.1 * (1.0 - jaro)).clamp(0.0, 1.0)
}

/// Bag-of-tokens term-frequency cosine similarity in `[0.0, 1.0]`.
pub fn token_cosine_similarity(a: &str, b: &str) -> f64 {
    let tf_a = tokenize_tf(a);
    let tf_b = tokenize_tf(b);
    if tf_a.is_empty() || tf_b.is_empty() {
        return usize::from(tf_a.is_empty() && tf_b.is_empty()) as f64;
    }
    let mut dot = 0.0;
    for (tok, &ca) in &tf_a {
        if let Some(&cb) = tf_b.get(tok) {
            dot += (ca as f64) * (cb as f64);
        }
    }
    let norm_a: f64 = tf_a.values().map(|&c| (c as f64).powi(2)).sum::<f64>().sqrt();
    let norm_b: f64 = tf_b.values().map(|&c| (c as f64).powi(2)).sum::<f64>().sqrt();
    if norm_a == 0.0 || norm_b == 0.0 {
        0.0
    } else {
        (dot / (norm_a * norm_b)).clamp(0.0, 1.0)
    }
}

/// Character 3-gram Jaccard similarity handling morphological variants and CJK text cleanly.
pub fn char_trigram_jaccard(a: &str, b: &str) -> f64 {
    let ga = char_ngrams(a, 3);
    let gb = char_ngrams(b, 3);
    if ga.is_empty() && gb.is_empty() {
        return 1.0;
    }
    if ga.is_empty() || gb.is_empty() {
        return 0.0;
    }
    let mut inter = 0usize;
    let mut union = 0usize;
    for (gram, &ca) in &ga {
        let cb = gb.get(gram).copied().unwrap_or(0);
        inter += ca.min(cb);
        union += ca.max(cb);
    }
    for (gram, &cb) in &gb {
        if !ga.contains_key(gram) {
            union += cb;
        }
    }
    if union == 0 {
        0.0
    } else {
        (inter as f64 / union as f64).clamp(0.0, 1.0)
    }
}

fn tokenize_tf(text: &str) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for tok in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        *counts.entry(tok.to_lowercase()).or_insert(0) += 1;
    }
    counts
}

fn char_ngrams(text: &str, n: usize) -> BTreeMap<String, usize> {
    let chars: Vec<char> = text.chars().collect();
    let mut grams = BTreeMap::new();
    if chars.is_empty() {
        return grams;
    }
    if chars.len() <= n {
        *grams.entry(text.to_owned()).or_insert(0) += 1;
        return grams;
    }
    for win in chars.windows(n) {
        let s: String = win.iter().collect();
        *grams.entry(s).or_insert(0) += 1;
    }
    grams
}

/// Exact or normalized text match assertion against either an explicit target or `ctx.reference_answer`.
#[derive(Debug, Clone)]
pub struct ExactMatchAssertion {
    pub name: String,
    pub expected: Option<String>,
    pub normalization: TextNormalization,
}

impl ExactMatchAssertion {
    pub fn against_reference(normalization: TextNormalization) -> Self {
        Self {
            name: "exact_match".to_string(),
            expected: None,
            normalization,
        }
    }

    pub fn literal(expected: impl Into<String>, normalization: TextNormalization) -> Self {
        Self {
            name: "exact_match".to_string(),
            expected: Some(expected.into()),
            normalization,
        }
    }
}

impl Grader for ExactMatchAssertion {
    fn name(&self) -> &str {
        &self.name
    }

    fn grade(&self, ctx: &GradingContext) -> EvalResult<GradeResult> {
        let target = self
            .expected
            .as_deref()
            .or(ctx.reference_answer.as_deref())
            .ok_or_else(|| EvalSuiteError::Grader {
                grader: self.name.clone(),
                code: EvalErrorCode::GraderInvalidConfig,
                reason: "ExactMatchAssertion requires `expected` or `ctx.reference_answer`".to_string(),
            })?;
        let norm_cand = self.normalization.apply(&ctx.candidate_output);
        let norm_exp = self.normalization.apply(target);
        if norm_cand == norm_exp {
            Ok(GradeResult::pass(&self.name, 1.0, "normalized output matched exactly"))
        } else {
            let sim = levenshtein_similarity(&norm_cand, &norm_exp);
            Ok(GradeResult::fail(
                &self.name,
                0.0,
                format!("exact match failed (edit similarity={sim:.3})"),
            ))
        }
    }
}

/// Fuzzy similarity assertion supporting Levenshtein, Jaro-Winkler, token cosine, and character 3-gram Jaccard.
#[derive(Debug, Clone)]
pub struct FuzzyMatchAssertion {
    pub name: String,
    pub expected: Option<String>,
    pub metric: FuzzyMetric,
    pub normalization: TextNormalization,
    pub threshold: f64,
}

impl FuzzyMatchAssertion {
    pub fn new(metric: FuzzyMetric, threshold: f64) -> Self {
        Self {
            name: format!("fuzzy_{metric:?}").to_lowercase(),
            expected: None,
            metric,
            normalization: TextNormalization::CaseAndWhitespace,
            threshold: threshold.clamp(0.0, 1.0),
        }
    }

    pub fn with_expected(mut self, expected: impl Into<String>) -> Self {
        self.expected = Some(expected.into());
        self
    }
}

impl Grader for FuzzyMatchAssertion {
    fn name(&self) -> &str {
        &self.name
    }

    fn grade(&self, ctx: &GradingContext) -> EvalResult<GradeResult> {
        let target = self
            .expected
            .as_deref()
            .or(ctx.reference_answer.as_deref())
            .ok_or_else(|| EvalSuiteError::Grader {
                grader: self.name.clone(),
                code: EvalErrorCode::GraderInvalidConfig,
                reason: "FuzzyMatchAssertion requires `expected` or `ctx.reference_answer`".to_string(),
            })?;
        let cand = self.normalization.apply(&ctx.candidate_output);
        let exp = self.normalization.apply(target);
        let score = match self.metric {
            FuzzyMetric::Levenshtein => levenshtein_similarity(&cand, &exp),
            FuzzyMetric::JaroWinkler => jaro_winkler_similarity(&cand, &exp),
            FuzzyMetric::TokenCosine => token_cosine_similarity(&cand, &exp),
            FuzzyMetric::CharTrigramJaccard => char_trigram_jaccard(&cand, &exp),
        };
        if score + 1e-9 >= self.threshold {
            Ok(GradeResult::pass(
                &self.name,
                score,
                format!("{:?} similarity {score:.3} >= {:.3}", self.metric, self.threshold),
            ))
        } else {
            Ok(GradeResult::fail(
                &self.name,
                score,
                format!("{:?} similarity {score:.3} < {:.3}", self.metric, self.threshold),
            ))
        }
    }
}

/// Regex assertion supporting pattern matching and optional capture-group value validation.
#[derive(Debug, Clone)]
pub struct RegexAssertion {
    pub name: String,
    pattern_raw: String,
    compiled: Regex,
    expected_group_1: Option<String>,
}

impl RegexAssertion {
    pub fn new(pattern: &str) -> EvalResult<Self> {
        let compiled = Regex::new(pattern).map_err(|err| EvalSuiteError::Grader {
            grader: "regex_assertion".to_string(),
            code: EvalErrorCode::GraderInvalidConfig,
            reason: format!("invalid regex `{pattern}`: {err}"),
        })?;
        Ok(Self {
            name: "regex_assertion".to_string(),
            pattern_raw: pattern.to_owned(),
            compiled,
            expected_group_1: None,
        })
    }

    pub fn expecting_capture_group_1(mut self, expected: impl Into<String>) -> Self {
        self.expected_group_1 = Some(expected.into());
        self
    }
}

impl Grader for RegexAssertion {
    fn name(&self) -> &str {
        &self.name
    }

    fn grade(&self, ctx: &GradingContext) -> EvalResult<GradeResult> {
        let Some(caps) = self.compiled.captures(&ctx.candidate_output) else {
            return Ok(GradeResult::fail(
                &self.name,
                0.0,
                format!("output did not match /{}/", self.pattern_raw),
            ));
        };
        let full = caps.get(0).unwrap();
        let span = EvidenceSpan {
            source: "candidate_output".to_string(),
            snippet: full.as_str().to_owned(),
            start_offset: Some(full.start()),
            end_offset: Some(full.end()),
        };

        if let Some(want_g1) = &self.expected_group_1 {
            let actual_g1 = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            if actual_g1 != want_g1 {
                return Ok(GradeResult::fail(
                    &self.name,
                    0.5,
                    format!("capture group 1 expected {want_g1:?}, got {actual_g1:?}"),
                )
                .with_evidence(span));
            }
        }
        Ok(
            GradeResult::pass(&self.name, 1.0, format!("matched /{}/", self.pattern_raw))
                .with_evidence(span),
        )
    }
}

/// Extracts the last numeric literal from output and verifies `|actual - target| <= abs_tol + rel_tol * |target|`.
#[derive(Debug, Clone)]
pub struct NumericToleranceAssertion {
    pub name: String,
    pub target: f64,
    pub abs_tolerance: f64,
    pub rel_tolerance: f64,
}

impl NumericToleranceAssertion {
    pub fn new(target: f64, abs_tolerance: f64, rel_tolerance: f64) -> Self {
        Self {
            name: "numeric_tolerance".to_string(),
            target,
            abs_tolerance: abs_tolerance.max(0.0),
            rel_tolerance: rel_tolerance.max(0.0),
        }
    }
}

impl Grader for NumericToleranceAssertion {
    fn name(&self) -> &str {
        &self.name
    }

    fn grade(&self, ctx: &GradingContext) -> EvalResult<GradeResult> {
        let numbers = extract_numbers(&ctx.candidate_output);
        let Some(&actual) = numbers.last() else {
            return Ok(GradeResult::fail(
                &self.name,
                0.0,
                "no numeric value found in candidate output",
            ));
        };
        let allowed = self.abs_tolerance + self.rel_tolerance * self.target.abs();
        let diff = (actual - self.target).abs();
        if diff <= allowed + 1e-12 {
            Ok(GradeResult::pass(
                &self.name,
                1.0,
                format!("numeric value {actual} within {allowed} of {}", self.target),
            ))
        } else {
            let decay = (1.0 / (1.0 + diff / allowed.max(1e-6))).clamp(0.0, 0.99);
            Ok(GradeResult::fail(
                &self.name,
                decay,
                format!("numeric value {actual} differed from {} by {diff} (> {allowed})", self.target),
            ))
        }
    }
}

pub(crate) fn extract_numbers(text: &str) -> Vec<f64> {
    let re = Regex::new(r"[-+]?(?:\d+\.?\d*|\.\d+)(?:[eE][-+]?\d+)?").expect("valid numeric regex");
    re.find_iter(text)
        .filter_map(|m| m.as_str().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .collect()
}
