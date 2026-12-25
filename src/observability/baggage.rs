//! W3C Baggage Specification (`baggage` HTTP header) Parser, Percent-Codec,
//! Limits Enforcement, and GenAI Attribution Context Helpers.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::observability::semconv::{
    AttributeValue, GEN_AI_AGENT_NAME, GEN_AI_CHANNEL_ID, GEN_AI_CONVERSATION_ID,
    GEN_AI_SKILL_NAME, GEN_AI_USER_ID, GEN_AI_WORKFLOW_ID,
};

pub const HEADER_BAGGAGE: &str = "baggage";
pub const MAX_BAGGAGE_MEMBERS: usize = 64;
pub const MAX_BAGGAGE_BYTES: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BaggageError {
    #[error("malformed W3C baggage member '{0}'")]
    MalformedMember(String),
    #[error("W3C baggage exceeds maximum member count ({MAX_BAGGAGE_MEMBERS})")]
    TooManyMembers,
}

/// Single W3C `baggage` item with value and optional semicolon-delimited metadata properties.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaggageItem {
    pub value: String,
    pub properties: BTreeMap<String, Option<String>>,
}

impl BaggageItem {
    pub fn new(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            properties: BTreeMap::new(),
        }
    }

    pub fn with_property(mut self, key: impl Into<String>, value: Option<String>) -> Self {
        self.properties.insert(key.into(), value);
        self
    }
}

/// W3C Baggage key-value map propagated alongside `SpanContext` across HTTP, MCP, and subagent boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct W3cBaggage {
    items: BTreeMap<String, BaggageItem>,
}

impl W3cBaggage {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.items.insert(key.into(), BaggageItem::new(value));
    }

    pub fn insert_with_properties(&mut self, key: impl Into<String>, item: BaggageItem) {
        self.items.insert(key.into(), item);
    }

    pub fn remove(&mut self, key: &str) -> Option<BaggageItem> {
        self.items.remove(key)
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.items.get(key).map(|i| i.value.as_str())
    }

    pub fn get_item(&self, key: &str) -> Option<&BaggageItem> {
        self.items.get(key)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &BaggageItem)> {
        self.items.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Merge another `W3cBaggage` into `self`, overwriting colliding keys with `child` values.
    pub fn merge_from(&mut self, child: &Self) {
        for (k, v) in &child.items {
            if self.items.len() < MAX_BAGGAGE_MEMBERS || self.items.contains_key(k) {
                self.items.insert(k.clone(), v.clone());
            }
        }
    }

    /// Populate standard GenAI attribution dimensions (`user_id`, `channel_id`, `conversation_id`,
    /// `skill_name`, `workflow_id`, `agent_name`) into W3C baggage for cross-service propagation.
    pub fn with_genai_attribution(
        mut self,
        user_id: Option<&str>,
        channel_id: Option<&str>,
        conversation_id: Option<&str>,
        skill_name: Option<&str>,
        workflow_id: Option<&str>,
        agent_name: Option<&str>,
    ) -> Self {
        if let Some(v) = user_id {
            self.insert(GEN_AI_USER_ID, v);
        }
        if let Some(v) = channel_id {
            self.insert(GEN_AI_CHANNEL_ID, v);
        }
        if let Some(v) = conversation_id {
            self.insert(GEN_AI_CONVERSATION_ID, v);
        }
        if let Some(v) = skill_name {
            self.insert(GEN_AI_SKILL_NAME, v);
        }
        if let Some(v) = workflow_id {
            self.insert(GEN_AI_WORKFLOW_ID, v);
        }
        if let Some(v) = agent_name {
            self.insert(GEN_AI_AGENT_NAME, v);
        }
        self
    }

    /// Project GenAI attribution keys from W3C baggage into OpenTelemetry span attributes.
    pub fn to_span_attributes(&self) -> BTreeMap<String, AttributeValue> {
        let mut attrs = BTreeMap::new();
        for key in [
            GEN_AI_USER_ID,
            GEN_AI_CHANNEL_ID,
            GEN_AI_CONVERSATION_ID,
            GEN_AI_SKILL_NAME,
            GEN_AI_WORKFLOW_ID,
            GEN_AI_AGENT_NAME,
        ] {
            if let Some(val) = self.get(key) {
                attrs.insert(key.to_owned(), AttributeValue::from(val));
            }
        }
        attrs
    }

    pub fn parse(raw: &str) -> Result<Self, BaggageError> {
        let mut items = BTreeMap::new();
        for member in raw.split(',') {
            let trimmed = member.trim();
            if trimmed.is_empty() {
                continue;
            }
            if items.len() >= MAX_BAGGAGE_MEMBERS {
                return Err(BaggageError::TooManyMembers);
            }
            let mut segments = trimmed.split(';');
            let first = segments.next().unwrap_or_default().trim();
            let Some((raw_k, raw_v)) = first.split_once('=') else {
                return Err(BaggageError::MalformedMember(trimmed.to_owned()));
            };
            let key = raw_k.trim();
            if key.is_empty() {
                return Err(BaggageError::MalformedMember(trimmed.to_owned()));
            }
            let value = percent_decode(raw_v.trim());
            let mut properties = BTreeMap::new();
            for prop in segments {
                let prop = prop.trim();
                if prop.is_empty() {
                    continue;
                }
                if let Some((pk, pv)) = prop.split_once('=') {
                    properties.insert(pk.trim().to_owned(), Some(percent_decode(pv.trim())));
                } else {
                    properties.insert(prop.to_owned(), None);
                }
            }
            items.insert(key.to_owned(), BaggageItem { value, properties });
        }
        Ok(Self { items })
    }

    pub fn to_header_value(&self) -> String {
        let mut out = String::new();
        for (key, item) in &self.items {
            let mut entry = String::new();
            entry.push_str(key);
            entry.push('=');
            entry.push_str(&percent_encode_baggage_val(&item.value));
            for (pk, pv) in &item.properties {
                entry.push(';');
                entry.push_str(pk);
                if let Some(val) = pv {
                    entry.push('=');
                    entry.push_str(&percent_encode_baggage_val(val));
                }
            }
            let sep_len = usize::from(!out.is_empty());
            if out.len() + sep_len + entry.len() > MAX_BAGGAGE_BYTES {
                break;
            }
            if !out.is_empty() {
                out.push(',');
            }
            out.push_str(&entry);
        }
        out
    }
}

fn percent_encode_baggage_val(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':' | b'/') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baggage_percent_codec_properties_and_genai_projection() {
        let bag = W3cBaggage::new().with_genai_attribution(
            Some("user:alice"),
            Some("telegram:99"),
            Some("conv-1"),
            Some("calendar sync"),
            Some("wf-daily"),
            Some("planner_subagent"),
        );
        let header = bag.to_header_value();
        let parsed = W3cBaggage::parse(&header).expect("valid baggage");
        assert_eq!(parsed.get(GEN_AI_SKILL_NAME), Some("calendar sync"));
        let attrs = parsed.to_span_attributes();
        assert_eq!(attrs.len(), 6);
        assert_eq!(attrs[GEN_AI_USER_ID].as_str(), Some("user:alice"));
    }
}
