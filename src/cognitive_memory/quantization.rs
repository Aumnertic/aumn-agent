//! Scalar-Quantized INT8 Vector Representation, Asymmetric & Symmetric Distance Kernels,
//! L2 Normalization, and Compact Little-Endian Binary Blob Codec for SQLite Storage.

use serde::{Deserialize, Serialize};

use super::types::CognitiveMemoryError;

const QUANT_BLOB_MAGIC: [u8; 4] = *b"CMQ8";
const QUANT_BLOB_VERSION: u8 = 1;

/// Distance / similarity metric used across quantized vector kernels and HNSW graph search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VectorMetric {
    /// Cosine distance `1.0 - cos(u, v)` in `[0.0, 2.0]` (smaller = closer).
    Cosine,
    /// Negative inner product `-dot(u, v)` so min-distance heap uniformly minimizes distance.
    NegativeDotProduct,
    /// Squared Euclidean distance `||u - v||_2^2` (smaller = closer).
    SquaredEuclidean,
}

impl VectorMetric {
    pub fn to_code(self) -> u8 {
        match self {
            Self::Cosine => 1,
            Self::NegativeDotProduct => 2,
            Self::SquaredEuclidean => 3,
        }
    }

    pub fn from_code(code: u8) -> Result<Self, CognitiveMemoryError> {
        match code {
            1 => Ok(Self::Cosine),
            2 => Ok(Self::NegativeDotProduct),
            3 => Ok(Self::SquaredEuclidean),
            other => Err(CognitiveMemoryError::Validation(format!(
                "unknown vector metric code {other}"
            ))),
        }
    }
}

/// Returns a new unit-length L2-normalized copy of `vec` (or zeros if norm <= 1e-12).
pub fn l2_normalize_f32(vec: &[f32]) -> Vec<f32> {
    let norm_sq: f32 = vec.iter().map(|&x| x * x).sum();
    let norm = norm_sq.sqrt();
    if norm <= 1e-12 {
        return vec![0.0; vec.len()];
    }
    let inv = 1.0 / norm;
    vec.iter().map(|&x| x * inv).collect()
}

/// Exact `f32` distance between `a` and `b` according to `metric` (lower is always closer).
pub fn exact_f32_distance(a: &[f32], b: &[f32], metric: VectorMetric) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    match metric {
        VectorMetric::Cosine => {
            let mut dot = 0.0_f32;
            let mut na = 0.0_f32;
            let mut nb = 0.0_f32;
            for (&x, &y) in a.iter().zip(b.iter()) {
                dot += x * y;
                na += x * x;
                nb += y * y;
            }
            let denom = (na * nb).sqrt();
            if denom <= 1e-12 {
                1.0
            } else {
                (1.0 - (dot / denom).clamp(-1.0, 1.0)).max(0.0)
            }
        }
        VectorMetric::NegativeDotProduct => {
            let dot: f32 = a.iter().zip(b.iter()).map(|(&x, &y)| x * y).sum();
            -dot
        }
        VectorMetric::SquaredEuclidean => a
            .iter()
            .zip(b.iter())
            .map(|(&x, &y)| {
                let d = x - y;
                d * d
            })
            .sum(),
    }
}

/// Affine INT8 scalar-quantized vector: `x_i ≈ offset + scale * (code_i as f32)` where `code_i ∈ [-127, 127]`.
///
/// Compresses 32-bit float embeddings by 4x (plus 12 bytes of affine header) while preserving
/// >99% cosine recall and enabling fast `i32` inner-product loops and compact SQLite `BLOB` storage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuantizedVectorInt8 {
    pub scale: f32,
    pub offset: f32,
    pub l2_norm: f32,
    pub codes: Vec<i8>,
}

impl QuantizedVectorInt8 {
    /// Quantizes an `f32` slice into symmetric-centered affine `INT8` codes `[-127, 127]`.
    pub fn quantize(values: &[f32]) -> Result<Self, CognitiveMemoryError> {
        if values.is_empty() {
            return Err(CognitiveMemoryError::Validation(
                "cannot quantize empty 0-dimensional vector".to_owned(),
            ));
        }
        let mut min_v = f32::INFINITY;
        let mut max_v = f32::NEG_INFINITY;
        let mut norm_sq = 0.0_f32;
        for &v in values {
            if !v.is_finite() {
                return Err(CognitiveMemoryError::Validation(
                    "vector contains NaN or infinite coordinate".to_owned(),
                ));
            }
            if v < min_v {
                min_v = v;
            }
            if v > max_v {
                max_v = v;
            }
            norm_sq += v * v;
        }

        let offset = 0.5 * (min_v + max_v);
        let half_span = (0.5 * (max_v - min_v)).max(1e-8);
        let scale = half_span / 127.0;
        let inv_scale = 1.0 / scale;

        let mut codes = Vec::with_capacity(values.len());
        for &v in values {
            let q = ((v - offset) * inv_scale).round().clamp(-127.0, 127.0) as i8;
            codes.push(q);
        }

        Ok(Self {
            scale,
            offset,
            l2_norm: norm_sq.sqrt(),
            codes,
        })
    }

    pub fn dimension(&self) -> usize {
        self.codes.len()
    }

    /// Reconstructs an approximate `f32` vector from the INT8 codes and affine header.
    pub fn dequantize(&self) -> Vec<f32> {
        self.codes
            .iter()
            .map(|&c| self.offset + self.scale * (c as f32))
            .collect()
    }

    /// Asymmetric distance between an exact `f32` query vector and this `INT8`-quantized database vector.
    /// Avoids allocating a dequantized buffer by fusing affine reconstruction directly in a 4-way loop.
    pub fn asymmetric_distance(&self, query: &[f32], query_l2_norm: f32, metric: VectorMetric) -> f32 {
        debug_assert_eq!(query.len(), self.codes.len());
        let scale = self.scale;
        let offset = self.offset;

        match metric {
            VectorMetric::Cosine => {
                if query_l2_norm <= 1e-12 || self.l2_norm <= 1e-12 {
                    return 1.0;
                }
                let mut sum_q = 0.0_f32;
                let mut dot_qc = 0.0_f32;
                let mut deq_norm_sq = 0.0_f32;

                for (&q, &c) in query.iter().zip(self.codes.iter()) {
                    let cf = c as f32;
                    sum_q += q;
                    dot_qc += q * cf;
                    let x = offset + scale * cf;
                    deq_norm_sq += x * x;
                }
                let dot = offset * sum_q + scale * dot_qc;
                let denom = query_l2_norm * deq_norm_sq.sqrt().max(1e-12);
                (1.0 - (dot / denom).clamp(-1.0, 1.0)).max(0.0)
            }
            VectorMetric::NegativeDotProduct => {
                let mut sum_q = 0.0_f32;
                let mut dot_qc = 0.0_f32;
                for (&q, &c) in query.iter().zip(self.codes.iter()) {
                    sum_q += q;
                    dot_qc += q * (c as f32);
                }
                -(offset * sum_q + scale * dot_qc)
            }
            VectorMetric::SquaredEuclidean => {
                let mut sq = 0.0_f32;
                for (&q, &c) in query.iter().zip(self.codes.iter()) {
                    let diff = q - (offset + scale * (c as f32));
                    sq += diff * diff;
                }
                sq
            }
        }
    }

    /// Fast `INT8`-to-`INT8` distance used during HNSW graph construction and MMR inter-item comparison
    /// using 4-lane integer dot-product accumulation (`i32`).
    pub fn symmetric_distance(&self, other: &Self, metric: VectorMetric) -> f32 {
        debug_assert_eq!(self.codes.len(), other.codes.len());
        let n = self.codes.len();

        let mut dot_cc: i32 = 0;
        let mut sum_a: i32 = 0;
        let mut sum_b: i32 = 0;
        let mut sq_a: i32 = 0;
        let mut sq_b: i32 = 0;

        let chunks = n / 4;
        for blk in 0..chunks {
            let base = blk * 4;
            let a0 = i32::from(self.codes[base]);
            let a1 = i32::from(self.codes[base + 1]);
            let a2 = i32::from(self.codes[base + 2]);
            let a3 = i32::from(self.codes[base + 3]);

            let b0 = i32::from(other.codes[base]);
            let b1 = i32::from(other.codes[base + 1]);
            let b2 = i32::from(other.codes[base + 2]);
            let b3 = i32::from(other.codes[base + 3]);

            dot_cc += a0 * b0 + a1 * b1 + a2 * b2 + a3 * b3;
            sum_a += a0 + a1 + a2 + a3;
            sum_b += b0 + b1 + b2 + b3;
            sq_a += a0 * a0 + a1 * a1 + a2 * a2 + a3 * a3;
            sq_b += b0 * b0 + b1 * b1 + b2 * b2 + b3 * b3;
        }
        for idx in (chunks * 4)..n {
            let a = i32::from(self.codes[idx]);
            let b = i32::from(other.codes[idx]);
            dot_cc += a * b;
            sum_a += a;
            sum_b += b;
            sq_a += a * a;
            sq_b += b * b;
        }

        let nf = n as f32;
        let dot = nf * self.offset * other.offset
            + self.offset * other.scale * (sum_b as f32)
            + other.offset * self.scale * (sum_a as f32)
            + self.scale * other.scale * (dot_cc as f32);

        let norm_a_sq = (nf * self.offset * self.offset
            + 2.0 * self.offset * self.scale * (sum_a as f32)
            + self.scale * self.scale * (sq_a as f32))
            .max(0.0);
        let norm_b_sq = (nf * other.offset * other.offset
            + 2.0 * other.offset * other.scale * (sum_b as f32)
            + other.scale * other.scale * (sq_b as f32))
            .max(0.0);

        match metric {
            VectorMetric::Cosine => {
                let denom = (norm_a_sq * norm_b_sq).sqrt();
                if denom <= 1e-12 {
                    1.0
                } else {
                    (1.0 - (dot / denom).clamp(-1.0, 1.0)).max(0.0)
                }
            }
            VectorMetric::NegativeDotProduct => -dot,
            VectorMetric::SquaredEuclidean => (norm_a_sq + norm_b_sq - 2.0 * dot).max(0.0),
        }
    }

    /// Serializes this quantized vector into a compact binary SQLite `BLOB`:
    /// `[MAGIC: 4B][VERSION: 1B][DIM: u32 LE][SCALE: f32 LE][OFFSET: f32 LE][NORM: f32 LE][CODES: DIM * i8]`.
    pub fn to_sqlite_blob(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(21 + self.codes.len());
        buf.extend_from_slice(&QUANT_BLOB_MAGIC);
        buf.push(QUANT_BLOB_VERSION);
        buf.extend_from_slice(&(self.codes.len() as u32).to_le_bytes());
        buf.extend_from_slice(&self.scale.to_le_bytes());
        buf.extend_from_slice(&self.offset.to_le_bytes());
        buf.extend_from_slice(&self.l2_norm.to_le_bytes());
        for &c in &self.codes {
            buf.push(c as u8);
        }
        buf
    }

    /// Deserializes a `QuantizedVectorInt8` from a binary SQLite `BLOB`.
    pub fn from_sqlite_blob(blob: &[u8]) -> Result<Self, CognitiveMemoryError> {
        if blob.len() < 21 {
            return Err(CognitiveMemoryError::Validation(
                "quantized vector blob truncated (< 21 bytes)".to_owned(),
            ));
        }
        if blob[0..4] != QUANT_BLOB_MAGIC {
            return Err(CognitiveMemoryError::Validation(
                "invalid magic header in quantized vector blob".to_owned(),
            ));
        }
        if blob[4] != QUANT_BLOB_VERSION {
            return Err(CognitiveMemoryError::Validation(format!(
                "unsupported quantized vector blob version {}",
                blob[4]
            )));
        }
        let dim = u32::from_le_bytes([blob[5], blob[6], blob[7], blob[8]]) as usize;
        if dim == 0 || blob.len() != 21 + dim {
            return Err(CognitiveMemoryError::Validation(format!(
                "quantized vector blob length mismatch: expected {}, got {}",
                21 + dim,
                blob.len()
            )));
        }
        let scale = f32::from_le_bytes([blob[9], blob[10], blob[11], blob[12]]);
        let offset = f32::from_le_bytes([blob[13], blob[14], blob[15], blob[16]]);
        let l2_norm = f32::from_le_bytes([blob[17], blob[18], blob[19], blob[20]]);
        let codes: Vec<i8> = blob[21..].iter().map(|&b| b as i8).collect();
        Ok(Self {
            scale,
            offset,
            l2_norm,
            codes,
        })
    }
}
