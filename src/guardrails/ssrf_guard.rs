use std::collections::BTreeSet;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors raised by SSRF network target validation and CIDR parsing.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SsrfError {
    #[error("invalid CIDR block `{input}`: {reason}")]
    InvalidCidr { input: String, reason: String },

    #[error("malformed URL `{url}`: {reason}")]
    MalformedUrl { url: String, reason: String },

    #[error("disallowed URL scheme `{scheme}` (only allowlisted HTTP/HTTPS schemes permitted)")]
    DisallowedScheme { scheme: String },

    #[error("URL userinfo credentials (`user:pass@host`) are forbidden for SSRF protection")]
    UserInfoForbidden,

    #[error("disallowed target port {port}")]
    DisallowedPort { port: u16 },

    #[error("blocked internal/metadata hostname `{host}` ({reason})")]
    BlockedHostname { host: String, reason: &'static str },

    #[error("blocked target IP `{ip}` matched restricted range `{cidr}` ({category})")]
    BlockedIpRange {
        ip: IpAddr,
        cidr: String,
        category: &'static str,
    },
}

/// Pure-Rust IPv4 and IPv6 CIDR prefix matcher (`addr/prefix_len`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IpCidr {
    V4 { network: u32, prefix_len: u8 },
    V6 { network: u128, prefix_len: u8 },
}

impl IpCidr {
    pub fn new_v4(addr: Ipv4Addr, prefix_len: u8) -> Result<Self, SsrfError> {
        if prefix_len > 32 {
            return Err(SsrfError::InvalidCidr {
                input: format!("{addr}/{prefix_len}"),
                reason: "IPv4 prefix length must be <= 32".to_string(),
            });
        }
        let mask = v4_mask(prefix_len);
        Ok(Self::V4 {
            network: u32::from(addr) & mask,
            prefix_len,
        })
    }

    pub fn new_v6(addr: Ipv6Addr, prefix_len: u8) -> Result<Self, SsrfError> {
        if prefix_len > 128 {
            return Err(SsrfError::InvalidCidr {
                input: format!("{addr}/{prefix_len}"),
                reason: "IPv6 prefix length must be <= 128".to_string(),
            });
        }
        let mask = v6_mask(prefix_len);
        Ok(Self::V6 {
            network: u128::from(addr) & mask,
            prefix_len,
        })
    }

    pub fn from_single_ip(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => Self::V4 {
                network: u32::from(v4),
                prefix_len: 32,
            },
            IpAddr::V6(v6) => Self::V6 {
                network: u128::from(v6),
                prefix_len: 128,
            },
        }
    }

    pub fn parse(raw: &str) -> Result<Self, SsrfError> {
        let trimmed = raw.trim();
        if let Some((addr_part, prefix_part)) = trimmed.split_once('/') {
            let ip: IpAddr = addr_part.parse().map_err(|_| SsrfError::InvalidCidr {
                input: raw.to_string(),
                reason: "invalid base IP address".to_string(),
            })?;
            let prefix: u8 = prefix_part.parse().map_err(|_| SsrfError::InvalidCidr {
                input: raw.to_string(),
                reason: "invalid prefix length".to_string(),
            })?;
            match ip {
                IpAddr::V4(v4) => Self::new_v4(v4, prefix),
                IpAddr::V6(v6) => Self::new_v6(v6, prefix),
            }
        } else {
            let ip: IpAddr = trimmed.parse().map_err(|_| SsrfError::InvalidCidr {
                input: raw.to_string(),
                reason: "invalid IP address".to_string(),
            })?;
            Ok(Self::from_single_ip(ip))
        }
    }

    pub fn is_host_address(self) -> bool {
        matches!(
            self,
            Self::V4 { prefix_len: 32, .. } | Self::V6 { prefix_len: 128, .. }
        )
    }

    pub fn network_addr(self) -> IpAddr {
        match self {
            Self::V4 { network, .. } => IpAddr::V4(Ipv4Addr::from(network)),
            Self::V6 { network, .. } => IpAddr::V6(Ipv6Addr::from(network)),
        }
    }

    pub fn contains(self, candidate: IpAddr) -> bool {
        match (self, canonicalize_ip(candidate)) {
            (Self::V4 { network, prefix_len }, IpAddr::V4(v4)) => {
                (u32::from(v4) & v4_mask(prefix_len)) == network
            }
            (Self::V6 { network, prefix_len }, IpAddr::V6(v6)) => {
                (u128::from(v6) & v6_mask(prefix_len)) == network
            }
            _ => false,
        }
    }
}

impl fmt::Display for IpCidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V4 { network, prefix_len } => {
                write!(f, "{}/{}", Ipv4Addr::from(*network), prefix_len)
            }
            Self::V6 { network, prefix_len } => {
                write!(f, "{}/{}", Ipv6Addr::from(*network), prefix_len)
            }
        }
    }
}

/// Named CIDR entry inside the SSRF blocklist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestrictedCidrRule {
    pub cidr: IpCidr,
    pub category: &'static str,
}

/// Parsed URL components used by `SsrfGuard`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedTargetUrl {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
    pub resolved_ip_literal: Option<IpAddr>,
}

/// Zero-trust SSRF & cloud-metadata egress blocker handling obfuscated IPv4/IPv6 encodings.
#[derive(Debug, Clone)]
pub struct SsrfGuard {
    pub allowed_schemes: BTreeSet<String>,
    pub blocked_ports: BTreeSet<u16>,
    pub restricted_cidrs: Vec<RestrictedCidrRule>,
    pub allowed_host_exceptions: BTreeSet<String>,
}

impl Default for SsrfGuard {
    fn default() -> Self {
        let mut allowed_schemes = BTreeSet::new();
        allowed_schemes.insert("https".to_string());
        allowed_schemes.insert("http".to_string());

        // Block common internal RPC/DB/daemon ports over HTTP SSRF smuggling
        let blocked_ports: BTreeSet<u16> = [
            22, 23, 25, 111, 135, 137, 139, 445, 1433, 1521, 2049, 2375, 2379, 3306, 3389, 5432,
            5900, 6379, 9200, 11211, 27017,
        ]
        .into_iter()
        .collect();

        Self {
            allowed_schemes,
            blocked_ports,
            restricted_cidrs: default_restricted_cidrs(),
            allowed_host_exceptions: BTreeSet::new(),
        }
    }
}

impl SsrfGuard {
    pub fn allow_host(mut self, host: impl Into<String>) -> Self {
        self.allowed_host_exceptions
            .insert(host.into().to_ascii_lowercase());
        self
    }

    /// Validates a raw IP (including IPv4-mapped IPv6, 6to4, and Teredo embedded addresses) against all restricted CIDRs.
    pub fn validate_ip(&self, ip: IpAddr) -> Result<(), SsrfError> {
        let mut candidates = vec![canonicalize_ip(ip)];
        if let IpAddr::V6(v6) = ip {
            for embedded in extract_embedded_ipv4(v6) {
                let v4_ip = IpAddr::V4(embedded);
                if !candidates.contains(&v4_ip) {
                    candidates.push(v4_ip);
                }
            }
            if !candidates.contains(&IpAddr::V6(v6)) {
                candidates.push(IpAddr::V6(v6));
            }
        }
        for candidate in candidates {
            for rule in &self.restricted_cidrs {
                if rule.cidr.contains(candidate) {
                    return Err(SsrfError::BlockedIpRange {
                        ip,
                        cidr: rule.cidr.to_string(),
                        category: rule.category,
                    });
                }
            }
        }
        Ok(())
    }

    /// Parses and validates an outbound URL for scheme, userinfo, port, metadata hostname, and obfuscated IP literals.
    pub fn validate_url(&self, raw_url: &str) -> Result<ParsedTargetUrl, SsrfError> {
        let parsed = parse_target_url(raw_url)?;
        if !self.allowed_schemes.contains(&parsed.scheme) {
            return Err(SsrfError::DisallowedScheme {
                scheme: parsed.scheme,
            });
        }

        let lower_host = parsed.host.trim_end_matches('.').to_ascii_lowercase();
        if self.allowed_host_exceptions.contains(&lower_host) {
            return Ok(parsed);
        }

        if self.blocked_ports.contains(&parsed.port) {
            return Err(SsrfError::DisallowedPort { port: parsed.port });
        }

        if let Some(reason) = classify_blocked_hostname(&lower_host) {
            return Err(SsrfError::BlockedHostname {
                host: parsed.host,
                reason,
            });
        }

        if let Some(ip) = parsed.resolved_ip_literal {
            self.validate_ip(ip)?;
        }

        Ok(parsed)
    }
}

/// Normalizes IPv4-mapped (`::ffff:a.b.c.d`) and IPv4-compatible IPv6 addresses to canonical IPv4.
pub fn canonicalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return IpAddr::V4(mapped);
            }
            IpAddr::V6(v6)
        }
    }
}

/// Extracts embedded IPv4 addresses from IPv4-compatible, NAT64 (`64:ff9b::/96`), 6to4 (`2002::/16`), and Teredo (`2001:0000::/32`) IPv6 addresses.
pub fn extract_embedded_ipv4(v6: Ipv6Addr) -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    if let Some(mapped) = v6.to_ipv4_mapped() {
        out.push(mapped);
    }
    let segs = v6.segments();
    // IPv4-compatible `::a.b.c.d` (excluding `::` and `::1`)
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && (segs[6] != 0 || segs[7] > 1) {
        out.push(Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            segs[6] as u8,
            (segs[7] >> 8) as u8,
            segs[7] as u8,
        ));
    }
    // Well-known NAT64 prefix `64:ff9b::/96`
    if segs[0..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
        out.push(Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            segs[6] as u8,
            (segs[7] >> 8) as u8,
            segs[7] as u8,
        ));
    }
    // 6to4 `2002:AABB:CCDD::/48`
    if segs[0] == 0x2002 {
        out.push(Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            segs[1] as u8,
            (segs[2] >> 8) as u8,
            segs[2] as u8,
        ));
    }
    // Teredo `2001:0000:.../32` -> last 32 bits XOR 0xffff_ffff encode client IPv4
    if segs[0] == 0x2001 && segs[1] == 0x0000 {
        let obfuscated = ((segs[6] as u32) << 16) | (segs[7] as u32);
        out.push(Ipv4Addr::from(obfuscated ^ 0xffff_ffff));
    }
    out
}

/// Decodes standard and obfuscated IPv4 host literals (octal `0177.0.0.1`, hex `0x7f.0x0.0x0.0x1` or `0x7f000001`, single-integer `2130706433`, shorthand `127.1`).
pub fn parse_obfuscated_ip_host(host: &str) -> Option<IpAddr> {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    let without_zone = trimmed.split('%').next().unwrap_or(trimmed);
    if let Ok(ip) = without_zone.parse::<IpAddr>() {
        return Some(ip);
    }

    let parts: Vec<&str> = without_zone.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut nums = Vec::with_capacity(parts.len());
    for part in &parts {
        if part.is_empty() {
            return None;
        }
        let val = if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            u32::from_str_radix(hex, 16).ok()?
        } else if part.len() > 1 && part.starts_with('0') && part.chars().all(|c| ('0'..='7').contains(&c)) {
            u32::from_str_radix(part, 8).ok()?
        } else if part.chars().all(|c| c.is_ascii_digit()) {
            part.parse::<u32>().ok()?
        } else {
            return None;
        };
        nums.push(val);
    }

    let packed = match nums.as_slice() {
        [a] => *a,
        [a, b] if *a <= 0xff && *b <= 0x00ff_ffff => (*a << 24) | *b,
        [a, b, c] if *a <= 0xff && *b <= 0xff && *c <= 0xffff => (*a << 24) | (*b << 16) | *c,
        [a, b, c, d] if *a <= 0xff && *b <= 0xff && *c <= 0xff && *d <= 0xff => {
            (*a << 24) | (*b << 16) | (*c << 8) | *d
        }
        _ => return None,
    };
    Some(IpAddr::V4(Ipv4Addr::from(packed)))
}

fn parse_target_url(raw_url: &str) -> Result<ParsedTargetUrl, SsrfError> {
    let s = raw_url.trim();
    let Some((scheme_raw, rest)) = s.split_once("://") else {
        return Err(SsrfError::MalformedUrl {
            url: raw_url.to_string(),
            reason: "missing `://` scheme delimiter".to_string(),
        });
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    let split_idx = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..split_idx];
    let path_and_query = if split_idx < rest.len() {
        rest[split_idx..].to_string()
    } else {
        "/".to_string()
    };

    if authority.is_empty() {
        return Err(SsrfError::MalformedUrl {
            url: raw_url.to_string(),
            reason: "empty host authority".to_string(),
        });
    }
    if authority.contains('@') || authority.contains('\\') {
        return Err(SsrfError::UserInfoForbidden);
    }

    let default_port = match scheme.as_str() {
        "https" => 443,
        "http" => 80,
        _ => 0,
    };

    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some(end_bracket) = after_bracket.find(']') else {
            return Err(SsrfError::MalformedUrl {
                url: raw_url.to_string(),
                reason: "unclosed IPv6 `[` bracket".to_string(),
            });
        };
        let ipv6_str = &after_bracket[..end_bracket];
        let tail = &after_bracket[end_bracket + 1..];
        let port = if let Some(port_str) = tail.strip_prefix(':') {
            port_str.parse::<u16>().map_err(|_| SsrfError::MalformedUrl {
                url: raw_url.to_string(),
                reason: format!("invalid port `{port_str}`"),
            })?
        } else if tail.is_empty() {
            default_port
        } else {
            return Err(SsrfError::MalformedUrl {
                url: raw_url.to_string(),
                reason: "unexpected trailing characters after IPv6 literal".to_string(),
            });
        };
        (ipv6_str.to_string(), port)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let port = p_str.parse::<u16>().map_err(|_| SsrfError::MalformedUrl {
            url: raw_url.to_string(),
            reason: format!("invalid port `{p_str}`"),
        })?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), default_port)
    };

    if host.is_empty() {
        return Err(SsrfError::MalformedUrl {
            url: raw_url.to_string(),
            reason: "empty hostname".to_string(),
        });
    }

    let resolved_ip_literal = parse_obfuscated_ip_host(&host);
    Ok(ParsedTargetUrl {
        scheme,
        host,
        port,
        path_and_query,
        resolved_ip_literal,
    })
}

fn classify_blocked_hostname(lower_host: &str) -> Option<&'static str> {
    if matches!(
        lower_host,
        "localhost"
            | "ip6-localhost"
            | "ip6-loopback"
            | "0.0.0.0"
            | "broadcasthost"
    ) || lower_host.ends_with(".localhost")
    {
        return Some("loopback hostname");
    }
    if matches!(
        lower_host,
        "metadata"
            | "metadata.google.internal"
            | "metadata.goog"
            | "instance-data"
            | "instance-data.ec2.internal"
            | "metadata.azure.com"
            | "metadata.tencentyun.com"
    ) {
        return Some("cloud instance metadata service");
    }
    if lower_host.ends_with(".internal")
        || lower_host.ends_with(".local")
        || lower_host.ends_with(".svc.cluster.local")
        || lower_host == "kubernetes.default"
        || lower_host == "kubernetes.default.svc"
    {
        return Some("private internal or cluster DNS domain");
    }
    // Wildcard DNS rebinding services (nip.io / sslip.io / xip.io) embedding private IPs
    for rebind_suffix in [".nip.io", ".sslip.io", ".xip.io"] {
        if let Some(prefix) = lower_host.strip_suffix(rebind_suffix) {
            let normalized = prefix.replace('-', ".");
            if parse_obfuscated_ip_host(&normalized).is_some() {
                return Some("wildcard DNS rebinding domain");
            }
        }
    }
    None
}

fn default_restricted_cidrs() -> Vec<RestrictedCidrRule> {
    let specs: &[(&str, &'static str)] = &[
        ("0.0.0.0/8", "RFC1122 unspecified this-network"),
        ("10.0.0.0/8", "RFC1918 private network"),
        ("100.64.0.0/10", "RFC6598 carrier-grade NAT / cloud metadata"),
        ("100.100.100.200/32", "Alibaba Cloud IMDS"),
        ("127.0.0.0/8", "RFC1122 IPv4 loopback"),
        ("169.254.169.254/32", "AWS/GCP/Azure cloud IMDS"),
        ("169.254.170.2/32", "AWS ECS task credentials endpoint"),
        ("169.254.0.0/16", "RFC3927 IPv4 link-local"),
        ("172.16.0.0/12", "RFC1918 private network"),
        ("192.0.0.0/24", "IETF protocol assignments"),
        ("192.0.2.0/24", "TEST-NET-1 documentation"),
        ("192.168.0.0/16", "RFC1918 private network"),
        ("198.18.0.0/15", "RFC2544 benchmark network"),
        ("198.51.100.0/24", "TEST-NET-2 documentation"),
        ("203.0.113.0/24", "TEST-NET-3 documentation"),
        ("224.0.0.0/4", "IPv4 multicast"),
        ("240.0.0.0/4", "IPv4 reserved/broadcast"),
        ("::/128", "IPv6 unspecified"),
        ("::1/128", "IPv6 loopback"),
        ("fd00:ec2::254/128", "AWS EC2 IPv6 IMDS"),
        ("fc00::/7", "RFC4193 IPv6 unique local"),
        ("fe80::/10", "IPv6 link-local"),
        ("ff00::/8", "IPv6 multicast"),
        ("2001:db8::/32", "IPv6 documentation"),
    ];
    specs
        .iter()
        .map(|(raw, category)| RestrictedCidrRule {
            cidr: IpCidr::parse(raw).expect("static CIDR must parse"),
            category,
        })
        .collect()
}

const fn v4_mask(prefix_len: u8) -> u32 {
    if prefix_len == 0 {
        0
    } else {
        u32::MAX << (32 - prefix_len)
    }
}

const fn v6_mask(prefix_len: u8) -> u128 {
    if prefix_len == 0 {
        0
    } else {
        u128::MAX << (128 - prefix_len)
    }
}
