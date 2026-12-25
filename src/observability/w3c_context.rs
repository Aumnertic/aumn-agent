//! W3C Trace Context (`traceparent` and `tracestate`) Level 2 Parser, Validator,
//! Mutator, and HTTP Header Carrier Propagator.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::str::FromStr;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::observability::baggage::{BaggageError, HEADER_BAGGAGE, W3cBaggage};
use crate::observability::ids::{IdParseError, SpanContext, SpanId, TraceFlags, TraceId};

pub const HEADER_TRACEPARENT: &str = "traceparent";
pub const HEADER_TRACESTATE: &str = "tracestate";

pub const MAX_TRACESTATE_ENTRIES: usize = 32;
pub const MAX_TRACESTATE_HEADER_BYTES: usize = 512;

/// Errors raised while parsing W3C `traceparent`, `tracestate`, or `baggage` headers.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum W3cContextError {
    #[error("empty or missing traceparent header")]
    EmptyTraceParent,
    #[error("malformed traceparent structure: '{0}'")]
    MalformedTraceParent(String),
    #[error("invalid traceparent version '{0}' (0xff is forbidden by W3C spec)")]
    InvalidVersion(String),
    #[error("invalid traceparent field: {0}")]
    InvalidId(#[from] IdParseError),
    #[error("invalid tracestate key '{0}'")]
    InvalidTraceStateKey(String),
    #[error("invalid tracestate value '{0}'")]
    InvalidTraceStateValue(String),
    #[error("tracestate exceeds maximum of {MAX_TRACESTATE_ENTRIES} entries")]
    TraceStateTooManyEntries,
    #[error("baggage error: {0}")]
    Baggage(#[from] BaggageError),
}

/// Parsed W3C `traceparent` header (`version-trace_id-parent_id-trace_flags`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceParent {
    pub version: u8,
    pub trace_id: TraceId,
    pub parent_id: SpanId,
    pub trace_flags: TraceFlags,
}

impl TraceParent {
    pub const VERSION_00: u8 = 0x00;

    pub const fn new(trace_id: TraceId, parent_id: SpanId, trace_flags: TraceFlags) -> Self {
        Self {
            version: Self::VERSION_00,
            trace_id,
            parent_id,
            trace_flags,
        }
    }

    pub fn from_span_context(ctx: &SpanContext) -> Option<Self> {
        if !ctx.is_valid() {
            return None;
        }
        Some(Self::new(ctx.trace_id, ctx.span_id, ctx.trace_flags))
    }

    /// Parse a W3C `traceparent` string according to W3C Trace Context Level 2 specification.
    pub fn parse(raw: &str) -> Result<Self, W3cContextError> {
        let trimmed = raw.trim_matches(|c| c == ' ' || c == '\t');
        if trimmed.is_empty() {
            return Err(W3cContextError::EmptyTraceParent);
        }
        if trimmed.len() < 55 {
            return Err(W3cContextError::MalformedTraceParent(trimmed.to_owned()));
        }

        let bytes = trimmed.as_bytes();
        if bytes[2] != b'-' || bytes[35] != b'-' || bytes[52] != b'-' {
            return Err(W3cContextError::MalformedTraceParent(trimmed.to_owned()));
        }

        let version_str = &trimmed[0..2];
        let version_flags = TraceFlags::parse_hex(version_str, true)
            .map_err(|_| W3cContextError::InvalidVersion(version_str.to_owned()))?;
        let version = version_flags.bits();
        if version == 0xFF {
            return Err(W3cContextError::InvalidVersion(version_str.to_owned()));
        }

        if version == Self::VERSION_00 && trimmed.len() != 55 {
            return Err(W3cContextError::MalformedTraceParent(trimmed.to_owned()));
        }
        if version > Self::VERSION_00 && trimmed.len() > 55 && bytes[55] != b'-' {
            return Err(W3cContextError::MalformedTraceParent(trimmed.to_owned()));
        }

        let trace_id = TraceId::parse_hex(&trimmed[3..35], true)?;
        let parent_id = SpanId::parse_hex(&trimmed[36..52], true)?;
        let trace_flags = TraceFlags::parse_hex(&trimmed[53..55], true)?;

        Ok(Self {
            version: Self::VERSION_00,
            trace_id,
            parent_id,
            trace_flags,
        })
    }

    pub fn to_header_value(&self) -> String {
        format!(
            "{:02x}-{}-{}-{}",
            self.version, self.trace_id, self.parent_id, self.trace_flags
        )
    }
}

impl fmt::Display for TraceParent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:02x}-{}-{}-{}",
            self.version, self.trace_id, self.parent_id, self.trace_flags
        )
    }
}

impl FromStr for TraceParent {
    type Err = W3cContextError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Ordered list of vendor key-value pairs per W3C `tracestate` specification.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TraceState {
    entries: Vec<(String, String)>,
}

impl TraceState {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn entries(&self) -> &[(String, String)] {
        &self.entries
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn parse(raw: &str) -> Result<Self, W3cContextError> {
        let mut entries: Vec<(String, String)> = Vec::new();
        for member in raw.split(',') {
            let trimmed = member.trim_matches(|c| c == ' ' || c == '\t');
            if trimmed.is_empty() {
                continue;
            }
            let Some((key, value)) = trimmed.split_once('=') else {
                return Err(W3cContextError::InvalidTraceStateKey(trimmed.to_owned()));
            };
            validate_tracestate_key(key)?;
            validate_tracestate_value(value)?;

            if entries.iter().any(|(existing, _)| existing == key) {
                return Err(W3cContextError::InvalidTraceStateKey(format!(
                    "duplicate key '{key}'"
                )));
            }
            if entries.len() >= MAX_TRACESTATE_ENTRIES {
                return Err(W3cContextError::TraceStateTooManyEntries);
            }
            entries.push((key.to_owned(), value.to_owned()));
        }
        Ok(Self { entries })
    }

    pub fn upsert(
        &mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<(), W3cContextError> {
        let key = key.into();
        let value = value.into();
        validate_tracestate_key(&key)?;
        validate_tracestate_value(&value)?;

        self.entries.retain(|(k, _)| k != &key);
        if self.entries.len() >= MAX_TRACESTATE_ENTRIES {
            self.entries.pop();
        }
        self.entries.insert(0, (key, value));
        Ok(())
    }

    pub fn remove(&mut self, key: &str) -> Option<String> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        Some(self.entries.remove(pos).1)
    }

    pub fn to_header_value(&self) -> String {
        if self.entries.is_empty() {
            return String::new();
        }
        let mut working = self.entries.clone();
        loop {
            let rendered = render_tracestate_entries(&working);
            if rendered.len() <= MAX_TRACESTATE_HEADER_BYTES || working.is_empty() {
                return rendered;
            }
            if let Some(pos) = working
                .iter()
                .rposition(|(k, v)| k.len() + 1 + v.len() > 128)
            {
                working.remove(pos);
            } else {
                working.pop();
            }
        }
    }
}

fn render_tracestate_entries(entries: &[(String, String)]) -> String {
    let mut out = String::new();
    for (idx, (k, v)) in entries.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(k);
        out.push('=');
        out.push_str(v);
    }
    out
}

pub fn validate_tracestate_key(key: &str) -> Result<(), W3cContextError> {
    if key.is_empty() || key.len() > 256 {
        return Err(W3cContextError::InvalidTraceStateKey(key.to_owned()));
    }
    if let Some((tenant, system)) = key.split_once('@') {
        if tenant.is_empty()
            || tenant.len() > 241
            || system.is_empty()
            || system.len() > 14
            || system.contains('@')
        {
            return Err(W3cContextError::InvalidTraceStateKey(key.to_owned()));
        }
        let first_t = tenant.as_bytes()[0];
        let first_s = system.as_bytes()[0];
        if !(first_t.is_ascii_lowercase() || first_t.is_ascii_digit())
            || !first_s.is_ascii_lowercase()
            || !tenant.bytes().all(is_valid_key_tail_char)
            || !system.bytes().all(is_valid_key_tail_char)
        {
            return Err(W3cContextError::InvalidTraceStateKey(key.to_owned()));
        }
        Ok(())
    } else {
        let first = key.as_bytes()[0];
        if !(first.is_ascii_lowercase() || first.is_ascii_digit())
            || !key.bytes().all(is_valid_key_tail_char)
        {
            return Err(W3cContextError::InvalidTraceStateKey(key.to_owned()));
        }
        Ok(())
    }
}

const fn is_valid_key_tail_char(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'*' | b'/')
}

pub fn validate_tracestate_value(value: &str) -> Result<(), W3cContextError> {
    if value.is_empty() || value.len() > 256 {
        return Err(W3cContextError::InvalidTraceStateValue(value.to_owned()));
    }
    let bytes = value.as_bytes();
    if bytes[bytes.len() - 1] == b' ' {
        return Err(W3cContextError::InvalidTraceStateValue(value.to_owned()));
    }
    for &b in bytes {
        if !(0x20..=0x7E).contains(&b) || b == b',' || b == b'=' {
            return Err(W3cContextError::InvalidTraceStateValue(value.to_owned()));
        }
    }
    Ok(())
}

/// Abstract carrier for injecting and extracting W3C headers across HTTP/MCP/RPC transports.
pub trait HeaderCarrier {
    fn get_header(&self, key_lowercase: &str) -> Option<String>;
    fn set_header(&mut self, key_lowercase: &str, value: String);
}

impl HeaderCarrier for HashMap<String, String> {
    fn get_header(&self, key_lowercase: &str) -> Option<String> {
        self.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key_lowercase))
            .map(|(_, v)| v.clone())
    }

    fn set_header(&mut self, key_lowercase: &str, value: String) {
        self.retain(|k, _| !k.eq_ignore_ascii_case(key_lowercase));
        self.insert(key_lowercase.to_owned(), value);
    }
}

impl HeaderCarrier for BTreeMap<String, String> {
    fn get_header(&self, key_lowercase: &str) -> Option<String> {
        self.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key_lowercase))
            .map(|(_, v)| v.clone())
    }

    fn set_header(&mut self, key_lowercase: &str, value: String) {
        let existing: Vec<String> = self
            .keys()
            .filter(|k| k.eq_ignore_ascii_case(key_lowercase))
            .cloned()
            .collect();
        for k in existing {
            self.remove(&k);
        }
        self.insert(key_lowercase.to_owned(), value);
    }
}

impl HeaderCarrier for HeaderMap {
    fn get_header(&self, key_lowercase: &str) -> Option<String> {
        let values: Vec<&str> = self
            .get_all(key_lowercase)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        if values.is_empty() {
            None
        } else {
            Some(values.join(","))
        }
    }

    fn set_header(&mut self, key_lowercase: &str, value: String) {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(key_lowercase.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            self.insert(name, val);
        }
    }
}

/// Extracted composite W3C context (`SpanContext` + `TraceState` + `W3cBaggage`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropagatedContext {
    pub span_context: Option<SpanContext>,
    pub trace_state: TraceState,
    pub baggage: W3cBaggage,
}

/// W3C TraceContext + Baggage composite propagator.
#[derive(Debug, Clone, Copy, Default)]
pub struct W3cPropagator {
    pub propagate_baggage: bool,
}

impl W3cPropagator {
    pub const fn new() -> Self {
        Self {
            propagate_baggage: true,
        }
    }

    pub fn inject<C: HeaderCarrier>(
        &self,
        span_context: &SpanContext,
        baggage: Option<&W3cBaggage>,
        carrier: &mut C,
    ) {
        if let Some(tp) = TraceParent::from_span_context(span_context) {
            carrier.set_header(HEADER_TRACEPARENT, tp.to_header_value());
            if !span_context.trace_state_header.is_empty() {
                carrier.set_header(HEADER_TRACESTATE, span_context.trace_state_header.clone());
            }
        }
        if self.propagate_baggage
            && let Some(bag) = baggage
            && !bag.is_empty()
        {
            carrier.set_header(HEADER_BAGGAGE, bag.to_header_value());
        }
    }

    pub fn extract<C: HeaderCarrier>(&self, carrier: &C) -> PropagatedContext {
        let baggage = if self.propagate_baggage {
            carrier
                .get_header(HEADER_BAGGAGE)
                .and_then(|raw| W3cBaggage::parse(&raw).ok())
                .unwrap_or_default()
        } else {
            W3cBaggage::new()
        };

        let Some(raw_tp) = carrier.get_header(HEADER_TRACEPARENT) else {
            return PropagatedContext {
                span_context: None,
                trace_state: TraceState::new(),
                baggage,
            };
        };

        let Ok(tp) = TraceParent::parse(&raw_tp) else {
            return PropagatedContext {
                span_context: None,
                trace_state: TraceState::new(),
                baggage,
            };
        };

        let trace_state = carrier
            .get_header(HEADER_TRACESTATE)
            .and_then(|raw_ts| TraceState::parse(&raw_ts).ok())
            .unwrap_or_default();
        let ts_header = trace_state.to_header_value();

        let span_context =
            SpanContext::new(tp.trace_id, tp.parent_id, tp.trace_flags, ts_header, true);
        PropagatedContext {
            span_context: Some(span_context),
            trace_state,
            baggage,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traceparent_w3c_level2_parsing_and_future_version_compat() {
        let tp = TraceParent::parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
            .expect("valid v00 traceparent");
        assert!(tp.trace_flags.is_sampled());
        assert!(
            TraceParent::parse("02-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-03-extra")
                .is_ok()
        );
        assert!(
            TraceParent::parse("ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01").is_err()
        );
    }

    #[test]
    fn tracestate_and_baggage_roundtrip_via_reqwest_headers() {
        let mut ts = TraceState::parse("rojo=00f067aa0ba902b7").expect("valid tracestate");
        ts.upsert("tenant1@aumn", "run-99").expect("multi-tenant key");

        let mut bag = W3cBaggage::new();
        bag.insert("user.id", "alice@example.com");

        let ctx = SpanContext::new(
            TraceId::parse_hex("4bf92f3577b34da6a3ce929d0e0e4736", true).unwrap(),
            SpanId::parse_hex("00f067aa0ba902b7", true).unwrap(),
            TraceFlags::SAMPLED,
            ts.to_header_value(),
            false,
        );

        let prop = W3cPropagator::new();
        let mut headers = HeaderMap::new();
        prop.inject(&ctx, Some(&bag), &mut headers);

        let extracted = prop.extract(&headers);
        assert_eq!(extracted.trace_state.get("tenant1@aumn"), Some("run-99"));
        assert_eq!(extracted.baggage.get("user.id"), Some("alice@example.com"));
    }
}
