//! Portable 100% Pure-Rust SemVer 2.0.0 & Version Constraint Engine.
//! Supports `major.minor.patch-pre+build` precedence ordering and Cargo/npm
//! version requirement ranges (`^`, `~`, `=`, `>`, `>=`, `<`, `<=`, `*`,
//! `1.2.x`, hyphen `1.0.0 - 2.0.0`, `,` conjunctions, and `||` disjunctions).

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrereleaseId {
    Numeric(u64),
    AlphaNumeric(String),
}

impl Ord for PrereleaseId {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            // Per SemVer 2.0.0 §11.4.1: numeric identifiers always have lower precedence than non-numeric:
            (Self::Numeric(_), Self::AlphaNumeric(_)) => Ordering::Less,
            (Self::AlphaNumeric(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::AlphaNumeric(a), Self::AlphaNumeric(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PrereleaseId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for PrereleaseId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Numeric(n) => write!(f, "{n}"),
            Self::AlphaNumeric(s) => f.write_str(s),
        }
    }
}

/// Semantic Version 2.0.0 identifier.
#[derive(Debug, Clone, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<PrereleaseId>,
    pub build: Vec<String>,
}

impl SemVer {
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
            pre: Vec::new(),
            build: Vec::new(),
        }
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
        let (without_build, build_vec) = match trimmed.split_once('+') {
            Some((lhs, b)) => {
                if b.is_empty() {
                    return Err(format!("empty build metadata in `{raw}`"));
                }
                (lhs, b.split('.').map(str::to_owned).collect())
            }
            None => (trimmed, Vec::new()),
        };

        let (core, pre_vec) = match without_build.split_once('-') {
            Some((lhs, p)) => {
                if p.is_empty() {
                    return Err(format!("empty prerelease in `{raw}`"));
                }
                let mut ids = Vec::new();
                for seg in p.split('.') {
                    if seg.is_empty() {
                        return Err(format!("empty prerelease segment in `{raw}`"));
                    }
                    if seg.bytes().all(|b| b.is_ascii_digit()) {
                        if seg.len() > 1 && seg.starts_with('0') {
                            return Err(format!("leading zero in numeric prerelease `{seg}`"));
                        }
                        let n = seg
                            .parse::<u64>()
                            .map_err(|e| format!("invalid prerelease integer `{seg}`: {e}"))?;
                        ids.push(PrereleaseId::Numeric(n));
                    } else if seg
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    {
                        ids.push(PrereleaseId::AlphaNumeric(seg.to_owned()));
                    } else {
                        return Err(format!("invalid prerelease segment `{seg}`"));
                    }
                }
                (lhs, ids)
            }
            None => (without_build, Vec::new()),
        };

        let mut parts = core.split('.');
        let major = parse_num_part(parts.next(), "major", raw)?;
        let minor = parse_num_part(parts.next(), "minor", raw)?;
        let patch = parse_num_part(parts.next(), "patch", raw)?;
        if parts.next().is_some() {
            return Err(format!("too many version components in `{raw}`"));
        }

        Ok(Self {
            major,
            minor,
            patch,
            pre: pre_vec,
            build: build_vec,
        })
    }
}

fn parse_num_part(part: Option<&str>, label: &str, full: &str) -> Result<u64, String> {
    let s = part.ok_or_else(|| format!("missing {label} component in `{full}`"))?;
    if s.len() > 1 && s.starts_with('0') {
        return Err(format!("leading zero not allowed in {label} of `{full}`"));
    }
    s.parse::<u64>()
        .map_err(|_| format!("invalid {label} number `{s}` in `{full}`"))
}

impl PartialEq for SemVer {
    fn eq(&self, other: &Self) -> bool {
        // SemVer 2.0.0 §10: build metadata MUST be ignored when determining version precedence/equality.
        self.major == other.major
            && self.minor == other.minor
            && self.patch == other.patch
            && self.pre == other.pre
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        match self
            .major
            .cmp(&other.major)
            .then(self.minor.cmp(&other.minor))
            .then(self.patch.cmp(&other.patch))
        {
            Ordering::Equal => {}
            non_eq => return non_eq,
        }
        match (self.pre.is_empty(), other.pre.is_empty()) {
            (true, true) => Ordering::Equal,
            // Normal release has higher precedence than a pre-release:
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => self.pre.cmp(&other.pre),
        }
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            f.write_str("-")?;
            for (i, p) in self.pre.iter().enumerate() {
                if i > 0 {
                    f.write_str(".")?;
                }
                write!(f, "{p}")?;
            }
        }
        if !self.build.is_empty() {
            write!(f, "+{}", self.build.join("."))?;
        }
        Ok(())
    }
}

impl FromStr for SemVer {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for SemVer {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for SemVer {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Comparator {
    Any,
    Exact(SemVer),
    Gt(SemVer),
    Ge(SemVer),
    Lt(SemVer),
    Le(SemVer),
}

impl Comparator {
    fn matches(&self, v: &SemVer) -> bool {
        match self {
            Self::Any => !v.is_prerelease(),
            Self::Exact(t) => v == t,
            Self::Gt(t) => v > t && (!v.is_prerelease() || same_core(v, t)),
            Self::Ge(t) => v >= t && (!v.is_prerelease() || same_core(v, t)),
            Self::Lt(t) => v < t && (!v.is_prerelease() || same_core(v, t)),
            Self::Le(t) => v <= t && (!v.is_prerelease() || same_core(v, t)),
        }
    }
}

fn same_core(a: &SemVer, b: &SemVer) -> bool {
    a.major == b.major && a.minor == b.minor && a.patch == b.patch && !b.pre.is_empty()
}

/// Disjunction (`||`) of conjunctions (`,`) of SemVer comparators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionReq {
    raw: String,
    disjunctions: Vec<Vec<Comparator>>,
}

impl VersionReq {
    pub fn any() -> Self {
        Self {
            raw: "*".to_owned(),
            disjunctions: vec![vec![Comparator::Any]],
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "*" {
            return Ok(Self::any());
        }

        let mut disjunctions = Vec::new();
        for or_branch in trimmed.split("||") {
            let mut conj = Vec::new();
            let branch = or_branch.trim();
            if let Some((lo_s, hi_s)) = branch.split_once(" - ") {
                let lo = parse_partial_floor(lo_s.trim())?;
                let hi = parse_partial_ceil_inclusive(hi_s.trim())?;
                conj.push(Comparator::Ge(lo));
                conj.push(hi);
            } else {
                for piece in branch.split(|c| c == ',') {
                    for ws_tok in piece.split_whitespace() {
                        parse_single_constraint(ws_tok, &mut conj)?;
                    }
                }
            }
            if conj.is_empty() {
                return Err(format!("empty version requirement branch in `{raw}`"));
            }
            disjunctions.push(conj);
        }

        Ok(Self {
            raw: trimmed.to_owned(),
            disjunctions,
        })
    }

    pub fn matches(&self, version: &SemVer) -> bool {
        self.disjunctions
            .iter()
            .any(|conj| conj.iter().all(|c| c.matches(version)))
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }
}

fn parse_single_constraint(tok: &str, out: &mut Vec<Comparator>) -> Result<(), String> {
    let t = tok.trim();
    if t == "*" || t.eq_ignore_ascii_case("x") {
        out.push(Comparator::Any);
        return Ok(());
    }
    if let Some(rest) = t.strip_prefix(">=") {
        out.push(Comparator::Ge(parse_partial_floor(rest)?));
    } else if let Some(rest) = t.strip_prefix("<=") {
        out.push(parse_partial_ceil_inclusive(rest)?);
    } else if let Some(rest) = t.strip_prefix('>') {
        out.push(Comparator::Gt(parse_partial_floor(rest)?));
    } else if let Some(rest) = t.strip_prefix('<') {
        out.push(Comparator::Lt(parse_partial_floor(rest)?));
    } else if let Some(rest) = t.strip_prefix('=') {
        out.push(Comparator::Exact(SemVer::parse(rest)?));
    } else if let Some(rest) = t.strip_prefix('~') {
        let (maj, min_opt, pat_opt, pre) = parse_partial_tuple(rest)?;
        let floor = SemVer {
            major: maj,
            minor: min_opt.unwrap_or(0),
            patch: pat_opt.unwrap_or(0),
            pre,
            build: Vec::new(),
        };
        let ceil = match min_opt {
            Some(m) => SemVer::new(maj, m + 1, 0),
            None => SemVer::new(maj + 1, 0, 0),
        };
        out.push(Comparator::Ge(floor));
        out.push(Comparator::Lt(ceil));
    } else {
        // Default Cargo caret semantics (`^1.2.3` or bare `1.2.3` or wildcard `1.2.*`):
        let clean = t.strip_prefix('^').unwrap_or(t);
        if clean.contains('*') || clean.contains('x') || clean.contains('X') {
            let (maj, min_opt, _, _) = parse_partial_tuple(clean)?;
            let floor = SemVer::new(maj, min_opt.unwrap_or(0), 0);
            let ceil = match min_opt {
                Some(m) => SemVer::new(maj, m + 1, 0),
                None => SemVer::new(maj + 1, 0, 0),
            };
            out.push(Comparator::Ge(floor));
            out.push(Comparator::Lt(ceil));
        } else {
            let (maj, min_opt, pat_opt, pre) = parse_partial_tuple(clean)?;
            let min = min_opt.unwrap_or(0);
            let pat = pat_opt.unwrap_or(0);
            let floor = SemVer {
                major: maj,
                minor: min,
                patch: pat,
                pre,
                build: Vec::new(),
            };
            let ceil = if maj > 0 {
                SemVer::new(maj + 1, 0, 0)
            } else if min > 0 || min_opt.is_none() {
                SemVer::new(0, min + 1, 0)
            } else if pat_opt.is_some() {
                SemVer::new(0, 0, pat + 1)
            } else {
                SemVer::new(0, 1, 0)
            };
            out.push(Comparator::Ge(floor));
            out.push(Comparator::Lt(ceil));
        }
    }
    Ok(())
}

fn parse_partial_floor(s: &str) -> Result<SemVer, String> {
    let (maj, min, pat, pre) = parse_partial_tuple(s)?;
    Ok(SemVer {
        major: maj,
        minor: min.unwrap_or(0),
        patch: pat.unwrap_or(0),
        pre,
        build: Vec::new(),
    })
}

fn parse_partial_ceil_inclusive(s: &str) -> Result<Comparator, String> {
    let (maj, min, pat, pre) = parse_partial_tuple(s)?;
    match (min, pat) {
        (Some(m), Some(p)) => Ok(Comparator::Le(SemVer {
            major: maj,
            minor: m,
            patch: p,
            pre,
            build: Vec::new(),
        })),
        (Some(m), None) => Ok(Comparator::Lt(SemVer::new(maj, m + 1, 0))),
        (None, _) => Ok(Comparator::Lt(SemVer::new(maj + 1, 0, 0))),
    }
}

fn parse_partial_tuple(
    raw: &str,
) -> Result<(u64, Option<u64>, Option<u64>, Vec<PrereleaseId>), String> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    if trimmed.contains('-') || trimmed.contains('+') {
        let full = SemVer::parse(trimmed)?;
        return Ok((Some(full.major).unwrap(), Some(full.minor), Some(full.patch), full.pre));
    }
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return Err(format!("invalid version pattern `{raw}`"));
    }
    let maj = parts[0]
        .parse::<u64>()
        .map_err(|_| format!("invalid major in `{raw}`"))?;
    let min = match parts.get(1).copied() {
        None | Some("*") | Some("x") | Some("X") => None,
        Some(s) => Some(s.parse::<u64>().map_err(|_| format!("invalid minor `{s}`"))?),
    };
    let pat = match parts.get(2).copied() {
        None | Some("*") | Some("x") | Some("X") => None,
        Some(s) => Some(s.parse::<u64>().map_err(|_| format!("invalid patch `{s}`"))?),
    };
    Ok((maj, min, pat, Vec::new()))
}

impl Serialize for VersionReq {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.raw)
    }
}

impl<'de> Deserialize<'de> for VersionReq {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_precedence_and_caret_tilde_disjunction_matching() {
        let v_alpha = SemVer::parse("1.2.0-alpha.2").unwrap();
        let v_alpha10 = SemVer::parse("1.2.0-alpha.10").unwrap();
        let v_rel = SemVer::parse("1.2.0+20261225").unwrap();
        assert!(v_alpha < v_alpha10);
        assert!(v_alpha10 < v_rel);

        let req = VersionReq::parse("^0.2.3 || >=1.2.0, <2.0.0").unwrap();
        assert!(req.matches(&SemVer::parse("0.2.9").unwrap()));
        assert!(!req.matches(&SemVer::parse("0.3.0").unwrap()));
        assert!(req.matches(&SemVer::parse("1.9.4").unwrap()));
        assert!(!req.matches(&v_alpha));
    }
}
