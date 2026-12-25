use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors raised while constructing, parsing, or querying the Cedar-inspired entity store.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum EntityError {
    #[error("invalid entity UID `{input}`: {reason}")]
    InvalidUid { input: String, reason: String },

    #[error("invalid entity type `{input}`: {reason}")]
    InvalidEntityType { input: String, reason: String },

    #[error("duplicate entity `{uid}` registered in hierarchy store")]
    DuplicateEntity { uid: String },

    #[error("cycle detected in entity hierarchy involving `{uid}`")]
    HierarchyCycle { uid: String },

    #[error("invalid decimal literal `{input}`: expected fixed-point 4-digit scale")]
    InvalidDecimal { input: String },

    #[error("invalid IP address literal `{input}`")]
    InvalidIpLiteral { input: String },

    #[error("attribute type mismatch on `{attr}`: expected {expected}, found {actual}")]
    AttributeTypeMismatch {
        attr: String,
        expected: &'static str,
        actual: &'static str,
    },

    #[error("JSON hydration error: {0}")]
    JsonHydration(String),
}

/// Qualified Cedar-style entity type name, such as `Aumn::Agent` or `Action`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EntityTypeName {
    segments: Vec<String>,
}

impl EntityTypeName {
    pub fn new(segments: Vec<String>) -> Result<Self, EntityError> {
        if segments.is_empty() {
            return Err(EntityError::InvalidEntityType {
                input: String::new(),
                reason: "entity type must have at least one identifier segment".to_string(),
            });
        }
        for seg in &segments {
            if !is_valid_ident(seg) {
                return Err(EntityError::InvalidEntityType {
                    input: segments.join("::"),
                    reason: format!("segment `{seg}` is not a valid identifier"),
                });
            }
        }
        Ok(Self { segments })
    }

    pub fn parse(raw: &str) -> Result<Self, EntityError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(EntityError::InvalidEntityType {
                input: raw.to_string(),
                reason: "empty entity type".to_string(),
            });
        }
        let segments: Vec<String> = trimmed.split("::").map(|s| s.trim().to_string()).collect();
        Self::new(segments)
    }

    pub fn segments(&self) -> &[String] {
        &self.segments
    }

    pub fn namespace(&self) -> Option<String> {
        if self.segments.len() <= 1 {
            None
        } else {
            Some(self.segments[..self.segments.len() - 1].join("::"))
        }
    }

    pub fn basename(&self) -> &str {
        self.segments.last().map(String::as_str).unwrap_or_default()
    }
}

impl fmt::Display for EntityTypeName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.segments.join("::"))
    }
}

impl FromStr for EntityTypeName {
    type Err = EntityError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Cedar-style unique entity identifier: `Namespace::Type::"id"`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EntityUid {
    entity_type: EntityTypeName,
    id: String,
}

impl EntityUid {
    pub fn new(entity_type: EntityTypeName, id: impl Into<String>) -> Self {
        Self {
            entity_type,
            id: id.into(),
        }
    }

    pub fn from_parts(type_str: &str, id: impl Into<String>) -> Result<Self, EntityError> {
        let entity_type = EntityTypeName::parse(type_str)?;
        Ok(Self::new(entity_type, id))
    }

    pub fn parse(raw: &str) -> Result<Self, EntityError> {
        let trimmed = raw.trim();
        let Some(quote_start) = trimmed.find("::\"") else {
            return Err(EntityError::InvalidUid {
                input: raw.to_string(),
                reason: "expected `::\"<id>\"` delimiter".to_string(),
            });
        };
        let type_part = &trimmed[..quote_start];
        let id_quoted = &trimmed[quote_start + 2..];
        if !id_quoted.starts_with('"') || !id_quoted.ends_with('"') || id_quoted.len() < 2 {
            return Err(EntityError::InvalidUid {
                input: raw.to_string(),
                reason: "entity ID must be enclosed in double quotes".to_string(),
            });
        }
        let inner = &id_quoted[1..id_quoted.len() - 1];
        let unescaped = unescape_entity_id(inner).map_err(|reason| EntityError::InvalidUid {
            input: raw.to_string(),
            reason,
        })?;
        let entity_type = EntityTypeName::parse(type_part)?;
        Ok(Self {
            entity_type,
            id: unescaped,
        })
    }

    pub fn entity_type(&self) -> &EntityTypeName {
        &self.entity_type
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn has_type(&self, expected: &EntityTypeName) -> bool {
        &self.entity_type == expected
    }
}

impl fmt::Display for EntityUid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let escaped = self
            .id
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t");
        write!(f, "{}::\"{}\"", self.entity_type, escaped)
    }
}

impl FromStr for EntityUid {
    type Err = EntityError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Fixed-point 4-decimal representation matching Cedar's `decimal("12.3400")` extension type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FixedDecimal(i64);

impl FixedDecimal {
    pub const SCALE: i64 = 10_000;

    pub const fn from_scaled(raw: i64) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> i64 {
        self.0
    }

    pub fn parse(input: &str) -> Result<Self, EntityError> {
        let s = input.trim();
        if s.is_empty() {
            return Err(EntityError::InvalidDecimal {
                input: input.to_string(),
            });
        }
        let (negative, rest) = if let Some(stripped) = s.strip_prefix('-') {
            (true, stripped)
        } else if let Some(stripped) = s.strip_prefix('+') {
            (false, stripped)
        } else {
            (false, s)
        };
        let (whole_str, frac_str) = match rest.split_once('.') {
            Some((w, f)) => (w, f),
            None => (rest, "0"),
        };
        if whole_str.is_empty()
            || frac_str.is_empty()
            || frac_str.len() > 4
            || !whole_str.chars().all(|c| c.is_ascii_digit())
            || !frac_str.chars().all(|c| c.is_ascii_digit())
        {
            return Err(EntityError::InvalidDecimal {
                input: input.to_string(),
            });
        }
        let whole: i64 = whole_str.parse().map_err(|_| EntityError::InvalidDecimal {
            input: input.to_string(),
        })?;
        let mut frac: i64 = frac_str.parse().map_err(|_| EntityError::InvalidDecimal {
            input: input.to_string(),
        })?;
        for _ in 0..(4 - frac_str.len()) {
            frac *= 10;
        }
        let scaled = whole
            .checked_mul(Self::SCALE)
            .and_then(|v| v.checked_add(frac))
            .ok_or_else(|| EntityError::InvalidDecimal {
                input: input.to_string(),
            })?;
        let signed = if negative {
            scaled.checked_neg().ok_or_else(|| EntityError::InvalidDecimal {
                input: input.to_string(),
            })?
        } else {
            scaled
        };
        Ok(Self(signed))
    }
}

impl fmt::Display for FixedDecimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.0 < 0 { "-" } else { "" };
        let abs = self.0.unsigned_abs();
        let whole = abs / (Self::SCALE as u64);
        let frac = abs % (Self::SCALE as u64);
        write!(f, "{sign}{whole}.{frac:04}")
    }
}

/// Rich typed attribute value supported in entity attributes and authorization request context.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AttrValue {
    Bool(bool),
    Long(i64),
    String(String),
    EntityRef(EntityUid),
    IpAddr(IpAddr),
    Decimal(FixedDecimal),
    Set(BTreeSet<AttrValue>),
    Record(BTreeMap<String, AttrValue>),
}

impl AttrValue {
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Bool(_) => "Bool",
            Self::Long(_) => "Long",
            Self::String(_) => "String",
            Self::EntityRef(_) => "EntityRef",
            Self::IpAddr(_) => "IpAddr",
            Self::Decimal(_) => "Decimal",
            Self::Set(_) => "Set",
            Self::Record(_) => "Record",
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_long(&self) -> Option<i64> {
        match self {
            Self::Long(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(v) => Some(v.as_str()),
            _ => None,
        }
    }

    pub fn as_entity(&self) -> Option<&EntityUid> {
        match self {
            Self::EntityRef(uid) => Some(uid),
            _ => None,
        }
    }

    pub fn as_ip(&self) -> Option<IpAddr> {
        match self {
            Self::IpAddr(ip) => Some(*ip),
            _ => None,
        }
    }

    pub fn as_decimal(&self) -> Option<FixedDecimal> {
        match self {
            Self::Decimal(d) => Some(*d),
            _ => None,
        }
    }

    pub fn as_set(&self) -> Option<&BTreeSet<AttrValue>> {
        match self {
            Self::Set(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_record(&self) -> Option<&BTreeMap<String, AttrValue>> {
        match self {
            Self::Record(r) => Some(r),
            _ => None,
        }
    }

    pub fn get_path<'a>(&'a self, dotted_path: &str) -> Option<&'a AttrValue> {
        let mut cursor = self;
        for segment in dotted_path.split('.') {
            if segment.is_empty() {
                return None;
            }
            cursor = cursor.as_record()?.get(segment)?;
        }
        Some(cursor)
    }

    pub fn from_json(value: &serde_json::Value) -> Result<Self, EntityError> {
        match value {
            serde_json::Value::Null => Err(EntityError::JsonHydration(
                "null values are not permitted in Cedar attributes".to_string(),
            )),
            serde_json::Value::Bool(b) => Ok(Self::Bool(*b)),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Ok(Self::Long(i))
                } else if let Some(f) = n.as_f64() {
                    Ok(Self::Decimal(FixedDecimal::parse(&format!("{f:.4}"))?))
                } else {
                    Err(EntityError::JsonHydration(format!(
                        "unsupported numeric literal `{n}`"
                    )))
                }
            }
            serde_json::Value::String(s) => Ok(Self::String(s.clone())),
            serde_json::Value::Array(items) => {
                let mut set = BTreeSet::new();
                for item in items {
                    set.insert(Self::from_json(item)?);
                }
                Ok(Self::Set(set))
            }
            serde_json::Value::Object(map) => {
                if map.len() == 1
                    && let Some(ent_obj) = map.get("__entity").and_then(|v| v.as_object())
                {
                    let ty = ent_obj
                        .get("type")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            EntityError::JsonHydration("`__entity` missing `type`".to_string())
                        })?;
                    let id = ent_obj.get("id").and_then(|v| v.as_str()).ok_or_else(|| {
                        EntityError::JsonHydration("`__entity` missing `id`".to_string())
                    })?;
                    return Ok(Self::EntityRef(EntityUid::from_parts(ty, id)?));
                }
                if map.len() == 1
                    && let Some(ext_obj) = map.get("__extn").and_then(|v| v.as_object())
                {
                    let fn_name =
                        ext_obj.get("fn").and_then(|v| v.as_str()).ok_or_else(|| {
                            EntityError::JsonHydration("`__extn` missing `fn`".to_string())
                        })?;
                    let arg = ext_obj.get("arg").and_then(|v| v.as_str()).ok_or_else(|| {
                        EntityError::JsonHydration("`__extn` missing `arg`".to_string())
                    })?;
                    return match fn_name {
                        "ip" => {
                            let ip: IpAddr =
                                arg.parse().map_err(|_| EntityError::InvalidIpLiteral {
                                    input: arg.to_string(),
                                })?;
                            Ok(Self::IpAddr(ip))
                        }
                        "decimal" => Ok(Self::Decimal(FixedDecimal::parse(arg)?)),
                        other => Err(EntityError::JsonHydration(format!(
                            "unknown `__extn` constructor `{other}`"
                        ))),
                    };
                }
                let mut record = BTreeMap::new();
                for (k, v) in map {
                    record.insert(k.clone(), Self::from_json(v)?);
                }
                Ok(Self::Record(record))
            }
        }
    }
}

fn is_valid_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn unescape_entity_id(raw: &str) -> Result<String, String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let Some(esc) = chars.next() else {
                return Err("trailing backslash in entity ID".to_string());
            };
            match esc {
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                '\'' => out.push('\''),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '0' => out.push('\0'),
                other => return Err(format!("unsupported escape sequence `\\{other}`")),
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}
