//! OpenTelemetry 128-bit `TraceId`, 64-bit `SpanId`, `TraceFlags`, `SpanContext`,
//! and pluggable ID generators (random, timestamp-prefixed sortable, deterministic).

use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rand::Rng;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

/// Current Unix epoch timestamp in nanoseconds.
pub fn now_unix_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Current Unix epoch timestamp in milliseconds.
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Errors encountered while parsing or validating OpenTelemetry trace and span identifiers.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IdParseError {
    #[error("invalid hex length: expected {expected} hex characters, got {actual}")]
    InvalidLength { expected: usize, actual: usize },
    #[error("invalid lowercase hex character '{ch}' at byte index {index}")]
    InvalidHexChar { ch: char, index: usize },
    #[error("uppercase hex character '{ch}' rejected under strict W3C grammar at index {index}")]
    UppercaseRejected { ch: char, index: usize },
    #[error("all-zero identifier is invalid per OpenTelemetry and W3C Trace Context specification")]
    AllZero,
}

/// 128-bit OpenTelemetry Trace Identifier (16 bytes, rendered as 32 lowercase hex digits).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct TraceId([u8; 16]);

impl TraceId {
    pub const INVALID: Self = Self([0u8; 16]);

    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub fn try_from_bytes(bytes: [u8; 16]) -> Result<Self, IdParseError> {
        let id = Self(bytes);
        if id.is_valid() {
            Ok(id)
        } else {
            Err(IdParseError::AllZero)
        }
    }

    pub const fn from_u128(value: u128) -> Self {
        Self(value.to_be_bytes())
    }

    pub const fn to_u128(self) -> u128 {
        u128::from_be_bytes(self.0)
    }

    pub const fn high_u64(self) -> u64 {
        u64::from_be_bytes([
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5], self.0[6], self.0[7],
        ])
    }

    pub const fn low_u64(self) -> u64 {
        u64::from_be_bytes([
            self.0[8], self.0[9], self.0[10], self.0[11], self.0[12], self.0[13], self.0[14],
            self.0[15],
        ])
    }

    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    pub const fn is_valid(&self) -> bool {
        self.to_u128() != 0
    }

    pub fn parse_hex(input: &str, strict_lowercase: bool) -> Result<Self, IdParseError> {
        if input.len() != 32 {
            return Err(IdParseError::InvalidLength {
                expected: 32,
                actual: input.len(),
            });
        }
        let mut out = [0u8; 16];
        decode_hex_into(input, &mut out, strict_lowercase)?;
        Self::try_from_bytes(out)
    }

    pub fn to_hex(self) -> String {
        encode_lower_hex(&self.0)
    }
}

impl fmt::Display for TraceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = [0u8; 32];
        encode_lower_hex_buf(&self.0, &mut buf);
        f.write_str(std::str::from_utf8(&buf).unwrap_or_default())
    }
}

impl fmt::Debug for TraceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TraceId({self})")
    }
}

impl FromStr for TraceId {
    type Err = IdParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_hex(s, false)
    }
}

impl Serialize for TraceId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for TraceId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        if raw == "00000000000000000000000000000000" {
            return Ok(Self::INVALID);
        }
        Self::parse_hex(&raw, false).map_err(serde::de::Error::custom)
    }
}

/// 64-bit OpenTelemetry Span Identifier (8 bytes, rendered as 16 lowercase hex digits).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct SpanId([u8; 8]);

impl SpanId {
    pub const INVALID: Self = Self([0u8; 8]);

    pub const fn from_bytes(bytes: [u8; 8]) -> Self {
        Self(bytes)
    }

    pub fn try_from_bytes(bytes: [u8; 8]) -> Result<Self, IdParseError> {
        let id = Self(bytes);
        if id.is_valid() {
            Ok(id)
        } else {
            Err(IdParseError::AllZero)
        }
    }

    pub const fn from_u64(value: u64) -> Self {
        Self(value.to_be_bytes())
    }

    pub const fn to_u64(self) -> u64 {
        u64::from_be_bytes(self.0)
    }

    pub const fn as_bytes(&self) -> &[u8; 8] {
        &self.0
    }

    pub const fn is_valid(&self) -> bool {
        self.to_u64() != 0
    }

    pub fn parse_hex(input: &str, strict_lowercase: bool) -> Result<Self, IdParseError> {
        if input.len() != 16 {
            return Err(IdParseError::InvalidLength {
                expected: 16,
                actual: input.len(),
            });
        }
        let mut out = [0u8; 8];
        decode_hex_into(input, &mut out, strict_lowercase)?;
        Self::try_from_bytes(out)
    }

    pub fn to_hex(self) -> String {
        encode_lower_hex(&self.0)
    }
}

impl fmt::Display for SpanId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = [0u8; 16];
        encode_lower_hex_buf(&self.0, &mut buf);
        f.write_str(std::str::from_utf8(&buf).unwrap_or_default())
    }
}

impl fmt::Debug for SpanId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SpanId({self})")
    }
}

impl FromStr for SpanId {
    type Err = IdParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_hex(s, false)
    }
}

impl Serialize for SpanId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for SpanId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        if raw == "0000000000000000" {
            return Ok(Self::INVALID);
        }
        Self::parse_hex(&raw, false).map_err(serde::de::Error::custom)
    }
}

/// 8-bit W3C Trace Context flags (`0x01` = sampled, `0x02` = random trace-id flag in W3C Level 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct TraceFlags(u8);

impl TraceFlags {
    pub const NONE: Self = Self(0x00);
    pub const SAMPLED: Self = Self(0x01);
    pub const RANDOM: Self = Self(0x02);
    pub const SAMPLED_RANDOM: Self = Self(0x03);

    pub const fn new(bits: u8) -> Self {
        Self(bits)
    }
    pub const fn bits(self) -> u8 {
        self.0
    }
    pub const fn is_sampled(self) -> bool {
        (self.0 & 0x01) != 0
    }
    pub const fn is_random(self) -> bool {
        (self.0 & 0x02) != 0
    }
    pub const fn with_sampled(self, sampled: bool) -> Self {
        if sampled {
            Self(self.0 | 0x01)
        } else {
            Self(self.0 & !0x01)
        }
    }
    pub const fn with_random(self, random: bool) -> Self {
        if random {
            Self(self.0 | 0x02)
        } else {
            Self(self.0 & !0x02)
        }
    }

    pub fn parse_hex(input: &str, strict_lowercase: bool) -> Result<Self, IdParseError> {
        if input.len() != 2 {
            return Err(IdParseError::InvalidLength {
                expected: 2,
                actual: input.len(),
            });
        }
        let mut out = [0u8; 1];
        decode_hex_into(input, &mut out, strict_lowercase)?;
        Ok(Self(out[0]))
    }

    pub fn to_hex(self) -> String {
        encode_lower_hex(&[self.0])
    }
}

impl fmt::Display for TraceFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02x}", self.0)
    }
}

/// Immutable OpenTelemetry `SpanContext` propagated across async tasks and HTTP boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanContext {
    pub trace_id: TraceId,
    pub span_id: SpanId,
    pub trace_flags: TraceFlags,
    pub trace_state_header: String,
    pub is_remote: bool,
}

impl SpanContext {
    pub fn new(
        trace_id: TraceId,
        span_id: SpanId,
        trace_flags: TraceFlags,
        trace_state_header: impl Into<String>,
        is_remote: bool,
    ) -> Self {
        Self {
            trace_id,
            span_id,
            trace_flags,
            trace_state_header: trace_state_header.into(),
            is_remote,
        }
    }

    pub const fn is_valid(&self) -> bool {
        self.trace_id.is_valid() && self.span_id.is_valid()
    }

    pub const fn is_sampled(&self) -> bool {
        self.trace_flags.is_sampled()
    }
}

/// Pluggable generator for `TraceId` and `SpanId`.
pub trait IdGenerator: Send + Sync + fmt::Debug {
    fn new_trace_id(&self) -> TraceId;
    fn new_span_id(&self) -> SpanId;
}

/// Standard thread-local CSPRNG OpenTelemetry ID generator.
#[derive(Debug, Clone, Copy, Default)]
pub struct RandomIdGenerator;

impl IdGenerator for RandomIdGenerator {
    fn new_trace_id(&self) -> TraceId {
        let mut rng = rand::rng();
        loop {
            let value: u128 = rng.random();
            if value != 0 {
                return TraceId::from_u128(value);
            }
        }
    }

    fn new_span_id(&self) -> SpanId {
        let mut rng = rand::rng();
        loop {
            let value: u64 = rng.random();
            if value != 0 {
                return SpanId::from_u64(value);
            }
        }
    }
}

/// Time-sortable ID generator embedding 48-bit Unix epoch milliseconds in the upper bits
/// of `TraceId` while keeping 80 random lower bits for uniform `TraceIdRatioBased` sampling.
#[derive(Debug, Clone, Copy, Default)]
pub struct TimestampedIdGenerator;

impl IdGenerator for TimestampedIdGenerator {
    fn new_trace_id(&self) -> TraceId {
        let ms = now_unix_ms() & 0x0000_FFFF_FFFF_FFFF;
        let mut rng = rand::rng();
        let rand_hi16: u16 = rng.random();
        let mut rand_lo64: u64 = rng.random();
        if ms == 0 && rand_hi16 == 0 && rand_lo64 == 0 {
            rand_lo64 = 1;
        }
        let mut bytes = [0u8; 16];
        bytes[0..6].copy_from_slice(&ms.to_be_bytes()[2..8]);
        bytes[6..8].copy_from_slice(&rand_hi16.to_be_bytes());
        bytes[8..16].copy_from_slice(&rand_lo64.to_be_bytes());
        TraceId::from_bytes(bytes)
    }

    fn new_span_id(&self) -> SpanId {
        RandomIdGenerator.new_span_id()
    }
}

/// Deterministic SplitMix64-based ID generator for flight-recorder replay and unit tests.
#[derive(Debug)]
pub struct DeterministicIdGenerator {
    seed: u64,
    trace_seq: AtomicU64,
    span_seq: AtomicU64,
}

impl DeterministicIdGenerator {
    pub const fn new(seed: u64) -> Self {
        Self {
            seed,
            trace_seq: AtomicU64::new(1),
            span_seq: AtomicU64::new(1),
        }
    }

    fn splitmix64(mut x: u64) -> u64 {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^ (x >> 31)
    }
}

impl Default for DeterministicIdGenerator {
    fn default() -> Self {
        Self::new(0xA04E_07E1_2026_0001)
    }
}

impl IdGenerator for DeterministicIdGenerator {
    fn new_trace_id(&self) -> TraceId {
        let seq = self.trace_seq.fetch_add(1, Ordering::Relaxed);
        let hi = Self::splitmix64(self.seed ^ seq);
        let mut lo = Self::splitmix64(hi ^ seq.rotate_left(17));
        if hi == 0 && lo == 0 {
            lo = 1;
        }
        TraceId::from_u128((u128::from(hi) << 64) | u128::from(lo))
    }

    fn new_span_id(&self) -> SpanId {
        let seq = self.span_seq.fetch_add(1, Ordering::Relaxed);
        let mut val = Self::splitmix64(self.seed.wrapping_add(0x517C_C1B7_2722_0A95) ^ seq);
        if val == 0 {
            val = 1;
        }
        SpanId::from_u64(val)
    }
}

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

pub(crate) fn encode_lower_hex_buf(src: &[u8], dst: &mut [u8]) {
    for (idx, &byte) in src.iter().enumerate() {
        dst[idx * 2] = HEX_LOWER[(byte >> 4) as usize];
        dst[idx * 2 + 1] = HEX_LOWER[(byte & 0x0F) as usize];
    }
}

pub(crate) fn encode_lower_hex(src: &[u8]) -> String {
    let mut out = vec![0u8; src.len() * 2];
    encode_lower_hex_buf(src, &mut out);
    String::from_utf8(out).unwrap_or_default()
}

pub(crate) fn decode_hex_into(
    input: &str,
    dst: &mut [u8],
    strict_lowercase: bool,
) -> Result<(), IdParseError> {
    let bytes = input.as_bytes();
    for (pair_idx, slot) in dst.iter_mut().enumerate() {
        let hi = decode_nibble(bytes[pair_idx * 2], pair_idx * 2, strict_lowercase)?;
        let lo = decode_nibble(bytes[pair_idx * 2 + 1], pair_idx * 2 + 1, strict_lowercase)?;
        *slot = (hi << 4) | lo;
    }
    Ok(())
}

fn decode_nibble(byte: u8, index: usize, strict_lowercase: bool) -> Result<u8, IdParseError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' if strict_lowercase => Err(IdParseError::UppercaseRejected {
            ch: char::from(byte),
            index,
        }),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        other => Err(IdParseError::InvalidHexChar {
            ch: char::from(other),
            index,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_and_span_id_roundtrip_and_validation() {
        let hex_trace = "4bf92f3577b34da6a3ce929d0e0e4736";
        let tid = TraceId::parse_hex(hex_trace, true).expect("valid trace id");
        assert_eq!(tid.to_string(), hex_trace);
        assert_eq!(
            TraceId::parse_hex("00000000000000000000000000000000", true),
            Err(IdParseError::AllZero)
        );
        assert!(matches!(
            TraceId::parse_hex("4BF92F3577B34DA6A3CE929D0E0E4736", true),
            Err(IdParseError::UppercaseRejected { .. })
        ));
        let sid = SpanId::parse_hex("00f067aa0ba902b7", true).expect("valid span id");
        assert_eq!(sid.to_hex(), "00f067aa0ba902b7");
    }

    #[test]
    fn deterministic_and_timestamped_generators_produce_valid_ids() {
        let det_a = DeterministicIdGenerator::new(42);
        let det_b = DeterministicIdGenerator::new(42);
        assert_eq!(det_a.new_trace_id(), det_b.new_trace_id());
        assert_eq!(det_a.new_span_id(), det_b.new_span_id());
        assert!(TimestampedIdGenerator.new_trace_id().is_valid());
    }
}
