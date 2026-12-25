//! HDR-Style Logarithmic Sub-Bucket Latency Histogram (`HdrLatencyHistogram`).
//!
//! Pure-Rust High Dynamic Range (HDR) histogram using binary exponent buckets
//! and linear sub-buckets (`2^sub_bucket_bits` per octave, e.g. 64 or 128 sub-buckets)
//! to achieve bounded relative error (`<= 1 / 2^(sub_bucket_bits - 1)`, <0.8% at 7 bits)
//! over 9+ orders of magnitude (`1 us .. 3,600,000,000 us` = 1 hour) in O(1) recording
//! time with fixed ~16 KB memory and lossless multi-node merge!

use serde::{Deserialize, Serialize};

/// Summary of key tail percentiles extracted from an `HdrLatencyHistogram`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct LatencyPercentileSummary {
    pub count: u64,
    pub min: u64,
    pub max: u64,
    pub mean: f64,
    pub stddev: f64,
    pub p50: u64,
    pub p75: u64,
    pub p90: u64,
    pub p95: u64,
    pub p99: u64,
    pub p999: u64,
}

/// HDR-style logarithmic + linear sub-bucket histogram over `u64` integer values (e.g. microseconds).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HdrLatencyHistogram {
    sub_bucket_bits: u32,
    sub_bucket_count: usize,
    sub_bucket_half_count: usize,
    sub_bucket_mask: u64,
    bucket_count: usize,
    max_trackable_value: u64,
    counts: Vec<u64>,
    total_count: u64,
    min_value: u64,
    max_value: u64,
    sum_value: u128,
    sum_sq_value: f64,
}

impl Default for HdrLatencyHistogram {
    fn default() -> Self {
        // 7 sub-bucket bits (128 sub-buckets, 64 per octave -> ~0.78% relative resolution) up to 1 hour in microseconds
        Self::with_precision(7, 3_600_000_000)
    }
}

impl HdrLatencyHistogram {
    /// Create an HDR histogram with `sub_bucket_bits` (`4..=10`) covering `0..=max_trackable_value`.
    pub fn with_precision(sub_bucket_bits: u32, max_trackable_value: u64) -> Self {
        let bits = sub_bucket_bits.clamp(4, 10);
        let sub_bucket_count = 1usize << bits;
        let sub_bucket_half_count = sub_bucket_count >> 1;
        let sub_bucket_mask = (sub_bucket_count as u64) - 1;
        let max_val = max_trackable_value.max(sub_bucket_count as u64);

        let largest_bits = 64u32.saturating_sub(max_val.leading_zeros());
        let bucket_count = (largest_bits.saturating_sub(bits) as usize) + 2;
        let array_len = (bucket_count + 1) * sub_bucket_half_count;

        Self {
            sub_bucket_bits: bits,
            sub_bucket_count,
            sub_bucket_half_count,
            sub_bucket_mask,
            bucket_count,
            max_trackable_value: max_val,
            counts: vec![0u64; array_len],
            total_count: 0,
            min_value: u64::MAX,
            max_value: 0,
            sum_value: 0,
            sum_sq_value: 0.0,
        }
    }

    pub const fn count(&self) -> u64 {
        self.total_count
    }

    pub const fn is_empty(&self) -> bool {
        self.total_count == 0
    }

    pub const fn min(&self) -> u64 {
        if self.total_count == 0 {
            0
        } else {
            self.min_value
        }
    }

    pub const fn max(&self) -> u64 {
        self.max_value
    }

    pub fn mean(&self) -> f64 {
        if self.total_count == 0 {
            0.0
        } else {
            (self.sum_value as f64) / (self.total_count as f64)
        }
    }

    pub fn stddev(&self) -> f64 {
        if self.total_count < 2 {
            return 0.0;
        }
        let n = self.total_count as f64;
        let mean = self.mean();
        let variance = ((self.sum_sq_value / n) - (mean * mean)).max(0.0);
        variance.sqrt()
    }

    pub fn reset(&mut self) {
        self.counts.fill(0);
        self.total_count = 0;
        self.min_value = u64::MAX;
        self.max_value = 0;
        self.sum_value = 0;
        self.sum_sq_value = 0.0;
    }

    /// Record a single latency observation in O(1) time (clamping values above `max_trackable_value` to top bin).
    pub fn record(&mut self, value: u64) {
        self.record_n(value, 1);
    }

    /// Record `n` identical observations of `value` in O(1) time.
    pub fn record_n(&mut self, value: u64, n: u64) {
        if n == 0 {
            return;
        }
        let clamped = value.min(self.max_trackable_value);
        let idx = self.counts_index_for(clamped);
        self.counts[idx] = self.counts[idx].saturating_add(n);
        self.total_count = self.total_count.saturating_add(n);
        if value < self.min_value {
            self.min_value = value;
        }
        if value > self.max_value {
            self.max_value = value;
        }
        self.sum_value = self
            .sum_value
            .saturating_add(u128::from(value).saturating_mul(u128::from(n)));
        let vf = value as f64;
        self.sum_sq_value += (n as f64) * vf * vf;
    }

    /// Merge another compatible `HdrLatencyHistogram` into `self` without precision loss.
    pub fn merge(&mut self, other: &Self) -> Result<(), &'static str> {
        if self.sub_bucket_bits != other.sub_bucket_bits || self.counts.len() != other.counts.len()
        {
            return Err("incompatible HdrLatencyHistogram dimensions");
        }
        if other.total_count == 0 {
            return Ok(());
        }
        for (dst, &src) in self.counts.iter_mut().zip(other.counts.iter()) {
            *dst = dst.saturating_add(src);
        }
        self.total_count = self.total_count.saturating_add(other.total_count);
        self.min_value = self.min_value.min(other.min_value);
        self.max_value = self.max_value.max(other.max_value);
        self.sum_value = self.sum_value.saturating_add(other.sum_value);
        self.sum_sq_value += other.sum_sq_value;
        Ok(())
    }

    /// Compute the value at `quantile` in `[0.0, 1.0]` (e.g. `0.99` for p99, `0.999` for p99.9).
    pub fn value_at_quantile(&self, quantile: f64) -> u64 {
        if self.total_count == 0 {
            return 0;
        }
        let q = quantile.clamp(0.0, 1.0);
        if q <= 0.0 {
            return self.min_value;
        }
        if q >= 1.0 {
            return self.max_value;
        }
        let target_rank = ((q * (self.total_count as f64)).ceil() as u64).max(1);
        let mut cumulative = 0u64;

        for (idx, &cnt) in self.counts.iter().enumerate() {
            if cnt == 0 {
                continue;
            }
            cumulative = cumulative.saturating_add(cnt);
            if cumulative >= target_rank {
                let (low, high) = self.value_bounds_for_index(idx);
                // Midpoint within the sub-bucket interval bounded by observed `[min_value, max_value]`
                let midpoint = low + ((high.saturating_sub(low)) / 2);
                return midpoint.clamp(self.min_value, self.max_value);
            }
        }
        self.max_value
    }

    /// Fraction of recorded observations `<= threshold` in `[0.0, 1.0]`.
    pub fn quantile_below(&self, threshold: u64) -> f64 {
        if self.total_count == 0 {
            return 0.0;
        }
        let max_idx = self.counts_index_for(threshold.min(self.max_trackable_value));
        let below: u64 = self.counts[..=max_idx].iter().sum();
        (below as f64) / (self.total_count as f64)
    }

    pub fn summary(&self) -> LatencyPercentileSummary {
        LatencyPercentileSummary {
            count: self.total_count,
            min: self.min(),
            max: self.max(),
            mean: self.mean(),
            stddev: self.stddev(),
            p50: self.value_at_quantile(0.50),
            p75: self.value_at_quantile(0.75),
            p90: self.value_at_quantile(0.90),
            p95: self.value_at_quantile(0.95),
            p99: self.value_at_quantile(0.99),
            p999: self.value_at_quantile(0.999),
        }
    }

    fn counts_index_for(&self, value: u64) -> usize {
        if value < (self.sub_bucket_count as u64) {
            return value as usize;
        }
        let pow2_ceiling = 64u32 - value.leading_zeros();
        let bucket_idx = (pow2_ceiling - self.sub_bucket_bits) as usize;
        let sub_idx = ((value >> bucket_idx) & self.sub_bucket_mask) as usize;
        let idx = (bucket_idx + 1) * self.sub_bucket_half_count + sub_idx - self.sub_bucket_half_count;
        idx.min(self.counts.len() - 1)
    }

    fn value_bounds_for_index(&self, index: usize) -> (u64, u64) {
        if index < self.sub_bucket_count {
            let v = index as u64;
            return (v, v);
        }
        let shifted = index - self.sub_bucket_half_count;
        let bucket_idx = shifted / self.sub_bucket_half_count;
        let sub_idx = (shifted % self.sub_bucket_half_count) + self.sub_bucket_half_count;
        let low = (sub_idx as u64) << bucket_idx;
        let step = 1u64 << bucket_idx;
        let high = low.saturating_add(step.saturating_sub(1));
        (low, high)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr_histogram_tracks_wide_dynamic_range_percentiles_and_merges() {
        let mut h1 = HdrLatencyHistogram::default();
        let mut h2 = HdrLatencyHistogram::default();

        // Record 1..=500 ms (in microseconds: 1_000..=500_000 us) in h1 and 501..=1000 ms in h2
        for ms in 1..=500u64 {
            h1.record(ms * 1_000);
        }
        for ms in 501..=1_000u64 {
            h2.record(ms * 1_000);
        }
        h1.merge(&h2).expect("compatible merge");

        let sum = h1.summary();
        assert_eq!(sum.count, 1_000);
        assert_eq!(sum.min, 1_000);
        assert_eq!(sum.max, 1_000_000);
        // p50 ~ 500_000 us (+/- 1.5% sub-bucket tolerance), p99 ~ 990_000 us
        assert!((sum.p50 as i64 - 500_000).abs() < 10_000);
        assert!((sum.p99 as i64 - 990_000).abs() < 20_000);
    }
}
