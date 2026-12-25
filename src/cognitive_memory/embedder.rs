//! Pure-Rust Deterministic Multilingual Feature-Hashing & Subword N-Gram Vector Embedder
//! plus Pluggable `TextEmbedder` Trait for Offline and External Vector Indexing.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::lexical_bm25f::extract_character_ngrams;
use super::quantization::l2_normalize_f32;
use super::types::tokenize_multilingual;

/// Pluggable dense embedding provider converting natural-language or code text into fixed-dimension
/// L2-normalized `f32` vectors.
pub trait TextEmbedder: Send + Sync {
    fn dimension(&self) -> usize;

    fn embed_text(&self, text: &str) -> Vec<f32>;

    fn embed_batch(&self, texts: &[&str]) -> Vec<Vec<f32>> {
        texts.iter().map(|t| self.embed_text(t)).collect()
    }
}

/// Configuration for `MultilingualFeatureHashEmbedder`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeatureHashEmbedderConfig {
    pub dimension: usize,
    pub word_unigram_weight: f32,
    pub word_bigram_weight: f32,
    pub char_ngram_weight: f32,
    pub num_projections_per_feature: usize,
    pub seed: u64,
}

impl Default for FeatureHashEmbedderConfig {
    fn default() -> Self {
        Self {
            dimension: 128,
            word_unigram_weight: 1.0,
            word_bigram_weight: 0.72,
            char_ngram_weight: 0.42,
            num_projections_per_feature: 2,
            seed: 0x517C_C1B7_2722_0A95,
        }
    }
}

/// Pure-Rust signed count-sketch / random-projection feature-hashing embedder over Jieba CJK +
/// English word unigrams, word bigrams, and character 2/3-grams with sublinear `1 + ln(tf)` scaling
/// and unit L2 normalization.
///
/// Produces high-recall semantic/morphological vectors deterministically in pure Rust without
/// requiring external network calls or model weights.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultilingualFeatureHashEmbedder {
    config: FeatureHashEmbedderConfig,
}

impl Default for MultilingualFeatureHashEmbedder {
    fn default() -> Self {
        Self::new(FeatureHashEmbedderConfig::default())
    }
}

impl MultilingualFeatureHashEmbedder {
    pub fn new(mut config: FeatureHashEmbedderConfig) -> Self {
        config.dimension = config.dimension.max(16);
        config.num_projections_per_feature = config.num_projections_per_feature.clamp(1, 4);
        Self { config }
    }

    pub fn with_dimension(dimension: usize) -> Self {
        Self::new(FeatureHashEmbedderConfig {
            dimension: dimension.max(16),
            ..FeatureHashEmbedderConfig::default()
        })
    }

    pub fn config(&self) -> &FeatureHashEmbedderConfig {
        &self.config
    }

    fn accumulate_feature_map(
        &self,
        acc: &mut [f32],
        feature_counts: &BTreeMap<String, u32>,
        channel_salt: u64,
        channel_weight: f32,
    ) {
        if channel_weight <= 0.0 || feature_counts.is_empty() {
            return;
        }
        let dim = acc.len();
        let projs = self.config.num_projections_per_feature;

        for (feat, &count) in feature_counts {
            let sublinear_tf = 1.0 + (count as f32).ln();
            let magnitude = channel_weight * sublinear_tf / (projs as f32).sqrt();

            for p in 0..projs {
                let salt = self
                    .config
                    .seed
                    .wrapping_add(channel_salt)
                    .wrapping_add((p as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
                let h = splitmix_hash_bytes(feat.as_bytes(), salt);
                let bucket = ((h >> 8) as usize) % dim;
                let sign = if (h & 1) == 0 { 1.0_f32 } else { -1.0_f32 };
                acc[bucket] += sign * magnitude;
            }
        }
    }
}

impl TextEmbedder for MultilingualFeatureHashEmbedder {
    fn dimension(&self) -> usize {
        self.config.dimension
    }

    fn embed_text(&self, text: &str) -> Vec<f32> {
        let dim = self.config.dimension;
        let mut vec = vec![0.0_f32; dim];
        if text.trim().is_empty() {
            return vec;
        }

        let words = tokenize_multilingual(text);
        let mut unigram_counts: BTreeMap<String, u32> = BTreeMap::new();
        for w in &words {
            *unigram_counts.entry(w.clone()).or_insert(0) += 1;
        }

        let mut bigram_counts: BTreeMap<String, u32> = BTreeMap::new();
        for pair in words.windows(2) {
            let bg = format!("{}\u{1f}{}", pair[0], pair[1]);
            *bigram_counts.entry(bg).or_insert(0) += 1;
        }

        let mut ngram_counts: BTreeMap<String, u32> = BTreeMap::new();
        for ng in extract_character_ngrams(text) {
            *ngram_counts.entry(ng).or_insert(0) += 1;
        }

        self.accumulate_feature_map(
            &mut vec,
            &unigram_counts,
            0x1111_2222_3333_4444,
            self.config.word_unigram_weight,
        );
        self.accumulate_feature_map(
            &mut vec,
            &bigram_counts,
            0x5555_6666_7777_8888,
            self.config.word_bigram_weight,
        );
        self.accumulate_feature_map(
            &mut vec,
            &ngram_counts,
            0x9999_AAAA_BBBB_CCCC,
            self.config.char_ngram_weight,
        );

        l2_normalize_f32(&vec)
    }
}

/// Deterministic 64-bit FNV-1a + SplitMix64 finalizer over arbitrary UTF-8 feature bytes.
fn splitmix_hash_bytes(bytes: &[u8], seed: u64) -> u64 {
    let mut h: u64 = 0xCBF2_9CE4_8422_2325 ^ seed;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01B3);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^ (h >> 31)
}
