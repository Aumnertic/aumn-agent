use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::RiskSeverity;

/// Structured cryptographic artifact kind discovered inside text or JSON payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CryptoMaterialKind {
    JsonWebToken,
    PemPrivateKey,
    OpenSshPrivateKey,
    PgpPrivateKeyBlock,
    AgeSecretKey,
    Pkcs12OrKeystoreInline,
}

/// Verified cryptographic credential finding with parsed structural metadata (never exposing raw key material in summary).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CryptoMaterialHit {
    pub kind: CryptoMaterialKind,
    pub severity: RiskSeverity,
    pub start: usize,
    pub end: usize,
    pub metadata_summary: String,
}

/// Structural detector and parser for JWTs, PEM/PKCS#8/RSA/EC/OpenSSH/PGP private keys, and Age secret keys.
pub struct CryptoMaterialScanner {
    jwt_re: Regex,
    pem_re: Regex,
    age_re: Regex,
}

impl Default for CryptoMaterialScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl CryptoMaterialScanner {
    pub fn new() -> Self {
        Self {
            jwt_re: Regex::new(
                r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b",
            )
            .expect("static JWT regex must compile"),
            pem_re: Regex::new(
                r"(?s)-----BEGIN ((?:RSA |EC |DSA |ENCRYPTED |OPENSSH |PGP )?PRIVATE KEY(?: BLOCK)?)-----(.*?)-----END [A-Z0-9 ]+-----",
            )
            .expect("static PEM regex must compile"),
            age_re: Regex::new(r"\bAGE-SECRET-KEY-1[QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7L]{58}\b")
                .expect("static Age key regex must compile"),
        }
    }

    pub fn scan(&self, text: &str) -> Vec<CryptoMaterialHit> {
        let mut hits = Vec::new();
        self.scan_jwts(text, &mut hits);
        self.scan_pem_blocks(text, &mut hits);
        self.scan_age_keys(text, &mut hits);
        hits
    }

    fn scan_jwts(&self, text: &str, hits: &mut Vec<CryptoMaterialHit>) {
        for m in self.jwt_re.find_iter(text) {
            let candidate = m.as_str();
            if let Some(summary) = verify_jwt_structure(candidate) {
                hits.push(CryptoMaterialHit {
                    kind: CryptoMaterialKind::JsonWebToken,
                    severity: RiskSeverity::High,
                    start: m.start(),
                    end: m.end(),
                    metadata_summary: summary,
                });
            }
        }
    }

    fn scan_pem_blocks(&self, text: &str, hits: &mut Vec<CryptoMaterialHit>) {
        for caps in self.pem_re.captures_iter(text) {
            let Some(whole) = caps.get(0) else {
                continue;
            };
            let label = caps.get(1).map(|m| m.as_str()).unwrap_or("PRIVATE KEY");
            let body = caps.get(2).map(|m| m.as_str()).unwrap_or_default();

            let kind = if label.contains("OPENSSH") {
                CryptoMaterialKind::OpenSshPrivateKey
            } else if label.contains("PGP") {
                CryptoMaterialKind::PgpPrivateKeyBlock
            } else {
                CryptoMaterialKind::PemPrivateKey
            };

            let compact_b64: String = body
                .lines()
                .filter(|line| !line.contains(':'))
                .flat_map(|line| line.chars())
                .filter(|c| !c.is_ascii_whitespace() && *c != '=')
                .collect();

            if compact_b64.len() < 32 {
                continue;
            }

            // Sanity-check base64 decoding of initial key block header
            let sample_len = (compact_b64.len() / 4) * 4;
            if sample_len >= 24 {
                let sample = &compact_b64[..sample_len.min(64)];
                if STANDARD.decode(sample).is_err() {
                    continue;
                }
            }

            hits.push(CryptoMaterialHit {
                kind,
                severity: RiskSeverity::Critical,
                start: whole.start(),
                end: whole.end(),
                metadata_summary: format!("{label} ({} base64 body chars)", compact_b64.len()),
            });
        }
    }

    fn scan_age_keys(&self, text: &str, hits: &mut Vec<CryptoMaterialHit>) {
        for m in self.age_re.find_iter(text) {
            hits.push(CryptoMaterialHit {
                kind: CryptoMaterialKind::AgeSecretKey,
                severity: RiskSeverity::Critical,
                start: m.start(),
                end: m.end(),
                metadata_summary: "age Bech32 X25519 secret key".to_string(),
            });
        }
    }
}

/// Decodes and validates a 3-part `header.payload.signature` JWT, verifying JSON header `alg` and claim object structure.
pub fn verify_jwt_structure(token: &str) -> Option<String> {
    let mut parts = token.split('.');
    let header_b64 = parts.next()?;
    let payload_b64 = parts.next()?;
    let sig_b64 = parts.next()?;
    if parts.next().is_some() || sig_b64.len() < 8 {
        return None;
    }

    let header_bytes = decode_b64url_flexible(header_b64)?;
    let payload_bytes = decode_b64url_flexible(payload_b64)?;

    let header_json: serde_json::Value = serde_json::from_slice(&header_bytes).ok()?;
    let payload_json: serde_json::Value = serde_json::from_slice(&payload_bytes).ok()?;

    let hdr_obj = header_json.as_object()?;
    let alg = hdr_obj.get("alg")?.as_str()?;
    let claim_obj = payload_json.as_object()?;

    let mut claim_keys: Vec<&str> = claim_obj
        .keys()
        .map(String::as_str)
        .filter(|k| matches!(*k, "iss" | "sub" | "aud" | "exp" | "iat" | "nbf" | "jti" | "scope"))
        .collect();
    claim_keys.sort_unstable();

    Some(format!(
        "JWT(alg={alg}, standard_claims=[{}])",
        claim_keys.join(",")
    ))
}

fn decode_b64url_flexible(segment: &str) -> Option<Vec<u8>> {
    let trimmed = segment.trim_end_matches('=');
    URL_SAFE_NO_PAD.decode(trimmed).ok()
}
