use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

/// Integrity / provenance trust level in the CaMeL-inspired information-flow lattice.
/// Ordered from lowest integrity (`AdversarialQuarantined`) to highest (`SystemTrusted`),
/// so lattice `join` across combined inputs takes `min(a.trust, b.trust)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum TrustLevel {
    AdversarialQuarantined = 0,
    UntrustedExternal = 1,
    SemiTrustedPartner = 2,
    VerifiedInternal = 3,
    UserAuthenticated = 4,
    SystemTrusted = 5,
}

impl TrustLevel {
    pub fn is_untrusted(self) -> bool {
        self <= Self::UntrustedExternal
    }

    pub fn can_control_privileged_sink(self) -> bool {
        self >= Self::UserAuthenticated
    }
}

impl fmt::Display for TrustLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::AdversarialQuarantined => "adversarial_quarantined",
            Self::UntrustedExternal => "untrusted_external",
            Self::SemiTrustedPartner => "semi_trusted_partner",
            Self::VerifiedInternal => "verified_internal",
            Self::UserAuthenticated => "user_authenticated",
            Self::SystemTrusted => "system_trusted",
        };
        write!(f, "{name}")
    }
}

/// Confidentiality classification in the dual lattice.
/// Ordered from least sensitive (`Public`) to most sensitive (`RestrictedSecret`),
/// so lattice `join` across combined inputs takes `max(a.confidentiality, b.confidentiality)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ConfidentialityClass {
    Public = 0,
    Internal = 1,
    Confidential = 2,
    RestrictedSecret = 3,
}

impl fmt::Display for ConfidentialityClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Public => "public",
            Self::Internal => "internal",
            Self::Confidential => "confidential",
            Self::RestrictedSecret => "restricted_secret",
        };
        write!(f, "{name}")
    }
}

/// Fine-grained origin descriptor attached to tainted values for lineage auditing.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ProvenanceOrigin {
    pub source_kind: String,
    pub identifier: String,
    pub tool_call_id: Option<String>,
}

impl ProvenanceOrigin {
    pub fn new(source_kind: impl Into<String>, identifier: impl Into<String>) -> Self {
        Self {
            source_kind: source_kind.into(),
            identifier: identifier.into(),
            tool_call_id: None,
        }
    }

    pub fn with_tool_call(mut self, call_id: impl Into<String>) -> Self {
        self.tool_call_id = Some(call_id.into());
        self
    }
}

impl fmt::Display for ProvenanceOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.tool_call_id {
            Some(cid) => write!(f, "{}:{}@{}", self.source_kind, self.identifier, cid),
            None => write!(f, "{}:{}", self.source_kind, self.identifier),
        }
    }
}

/// Mandatory handling caveat propagated alongside a tainted value (e.g. `"no_external_egress"`, `"allowed_host:api.github.com"`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum FlowCaveat {
    NoExternalNetworkEgress,
    NoShellExecution,
    NoCrossUserForwarding,
    AllowedEgressDomains(BTreeSet<String>),
    RequireExplicitHumanApproval,
}

/// CaMeL-inspired dual security label `(TrustLevel, ConfidentialityClass, Origins, Caveats)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaintLabel {
    pub trust: TrustLevel,
    pub confidentiality: ConfidentialityClass,
    pub origins: BTreeSet<ProvenanceOrigin>,
    pub caveats: BTreeSet<FlowCaveat>,
    pub injection_score: u8,
}

impl Default for TaintLabel {
    fn default() -> Self {
        Self::system_clean()
    }
}

impl TaintLabel {
    /// Bottom of taint lattice: system-originated, public, zero caveats.
    pub fn system_clean() -> Self {
        Self {
            trust: TrustLevel::SystemTrusted,
            confidentiality: ConfidentialityClass::Public,
            origins: BTreeSet::new(),
            caveats: BTreeSet::new(),
            injection_score: 0,
        }
    }

    /// Direct authenticated human prompt label.
    pub fn user_prompt(user_id: impl Into<String>) -> Self {
        let mut origins = BTreeSet::new();
        origins.insert(ProvenanceOrigin::new("user", user_id));
        Self {
            trust: TrustLevel::UserAuthenticated,
            confidentiality: ConfidentialityClass::Internal,
            origins,
            caveats: BTreeSet::new(),
            injection_score: 0,
        }
    }

    /// Untrusted external web, email, or MCP payload label.
    pub fn untrusted_external(
        source_kind: impl Into<String>,
        identifier: impl Into<String>,
        injection_score: u8,
    ) -> Self {
        let mut origins = BTreeSet::new();
        origins.insert(ProvenanceOrigin::new(source_kind, identifier));
        let mut caveats = BTreeSet::new();
        caveats.insert(FlowCaveat::NoShellExecution);
        if injection_score >= 40 {
            caveats.insert(FlowCaveat::RequireExplicitHumanApproval);
            caveats.insert(FlowCaveat::NoExternalNetworkEgress);
        }
        let trust = if injection_score >= 75 {
            TrustLevel::AdversarialQuarantined
        } else {
            TrustLevel::UntrustedExternal
        };
        Self {
            trust,
            confidentiality: ConfidentialityClass::Public,
            origins,
            caveats,
            injection_score,
        }
    }

    /// Confidential internal store/secret label that must not leak to external untrusted hosts.
    pub fn confidential_secret(secret_name: impl Into<String>, allowed_hosts: BTreeSet<String>) -> Self {
        let mut origins = BTreeSet::new();
        origins.insert(ProvenanceOrigin::new("secret_vault", secret_name));
        let mut caveats = BTreeSet::new();
        if allowed_hosts.is_empty() {
            caveats.insert(FlowCaveat::NoExternalNetworkEgress);
        } else {
            caveats.insert(FlowCaveat::AllowedEgressDomains(allowed_hosts));
        }
        Self {
            trust: TrustLevel::VerifiedInternal,
            confidentiality: ConfidentialityClass::RestrictedSecret,
            origins,
            caveats,
            injection_score: 0,
        }
    }

    pub fn with_origin(mut self, origin: ProvenanceOrigin) -> Self {
        self.origins.insert(origin);
        self
    }

    pub fn with_caveat(mut self, caveat: FlowCaveat) -> Self {
        self.caveats.insert(caveat);
        self
    }

    /// Mathematical lattice join (`self ⊔ other`) when two values are combined into a derived output:
    /// - Integrity/trust drops to `min(self.trust, other.trust)`
    /// - Confidentiality rises to `max(self.confidentiality, other.confidentiality)`
    /// - Provenance origins union together
    /// - AllowedEgressDomains caveats intersect, while restrictive caveats union
    pub fn join(&self, other: &Self) -> Self {
        let trust = self.trust.min(other.trust);
        let confidentiality = self.confidentiality.max(other.confidentiality);
        let origins: BTreeSet<ProvenanceOrigin> =
            self.origins.union(&other.origins).cloned().collect();
        let injection_score = self.injection_score.max(other.injection_score);
        let caveats = merge_caveats(&self.caveats, &other.caveats);

        Self {
            trust,
            confidentiality,
            origins,
            caveats,
            injection_score,
        }
    }

    /// Joins an arbitrary slice of labels, returning `system_clean()` if empty.
    pub fn join_all<'a, I>(labels: I) -> Self
    where
        I: IntoIterator<Item = &'a Self>,
    {
        let mut acc = Self::system_clean();
        for lbl in labels {
            acc = acc.join(lbl);
        }
        acc
    }

    /// Standard information-flow partial order `self ⊑ target_clearance`:
    /// data labeled `self` may flow into a sink with `min_required_trust` and `max_allowed_confidentiality`
    /// iff `self.trust >= min_required_trust` AND `self.confidentiality <= max_allowed_confidentiality`.
    pub fn flows_to(
        &self,
        min_required_trust: TrustLevel,
        max_allowed_confidentiality: ConfidentialityClass,
    ) -> bool {
        self.trust >= min_required_trust && self.confidentiality <= max_allowed_confidentiality
    }

    pub fn is_tainted_untrusted(&self) -> bool {
        self.trust.is_untrusted()
    }

    /// Checks whether external egress to `host` is permitted by all `FlowCaveat` entries on this label.
    pub fn permits_egress_to_host(&self, host: &str) -> bool {
        let lower_host = host.trim_end_matches('.').to_ascii_lowercase();
        for caveat in &self.caveats {
            match caveat {
                FlowCaveat::NoExternalNetworkEgress => return false,
                FlowCaveat::AllowedEgressDomains(allowed) => {
                    let matched = allowed.iter().any(|pattern| {
                        let p = pattern.to_ascii_lowercase();
                        if let Some(suffix) = p.strip_prefix("*.") {
                            lower_host == suffix || lower_host.ends_with(&format!(".{suffix}"))
                        } else {
                            lower_host == p
                        }
                    });
                    if !matched {
                        return false;
                    }
                }
                _ => {}
            }
        }
        true
    }
}

fn merge_caveats(a: &BTreeSet<FlowCaveat>, b: &BTreeSet<FlowCaveat>) -> BTreeSet<FlowCaveat> {
    let mut out = BTreeSet::new();
    let mut domain_sets: Vec<&BTreeSet<String>> = Vec::new();

    for c in a.iter().chain(b.iter()) {
        match c {
            FlowCaveat::AllowedEgressDomains(domains) => domain_sets.push(domains),
            other => {
                out.insert(other.clone());
            }
        }
    }

    if domain_sets.len() == 1 {
        out.insert(FlowCaveat::AllowedEgressDomains(domain_sets[0].clone()));
    } else if domain_sets.len() >= 2 {
        let mut intersection = domain_sets[0].clone();
        for ds in &domain_sets[1..] {
            intersection = intersection.intersection(ds).cloned().collect();
        }
        if intersection.is_empty() {
            out.insert(FlowCaveat::NoExternalNetworkEgress);
        } else {
            out.insert(FlowCaveat::AllowedEgressDomains(intersection));
        }
    }
    out
}
