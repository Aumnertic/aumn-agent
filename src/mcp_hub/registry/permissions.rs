//! Capability Permission Model & Plugin Upgrade Escalation Differ.
//! Compares `PluginCapabilities` between an installed release and a candidate
//! upgrade release, classifying every delta by severity (`Narrowed`, `LowRisk`,
//! `HighRisk`, `CriticalEscalation`) and rendering an approval policy verdict.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::mcp_hub::registry::manifest::PluginCapabilities;

/// Risk tier assigned to an individual capability delta on plugin upgrade.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationSeverity {
    Narrowed,
    LowRisk,
    HighRisk,
    CriticalEscalation,
}

impl EscalationSeverity {
    pub const fn risk_points(self) -> u32 {
        match self {
            Self::Narrowed => 0,
            Self::LowRisk => 5,
            Self::HighRisk => 25,
            Self::CriticalEscalation => 100,
        }
    }
}

/// Automated upgrade policy verdict produced after diffing capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeApprovalDecision {
    AutoApprove,
    RequireUserConfirmation,
    DenyCriticalEscalation,
}

/// Structured line item inside a `CapabilityDiffReport`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityChangeItem {
    pub domain: String,
    pub entry: String,
    pub severity: EscalationSeverity,
    pub rationale: String,
}

/// Complete capability comparison between `old` and `new` plugin manifests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityDiffReport {
    pub changes: Vec<CapabilityChangeItem>,
    pub max_severity: Option<EscalationSeverity>,
    pub total_risk_score: u32,
    pub decision: UpgradeApprovalDecision,
}

impl CapabilityDiffReport {
    pub fn has_escalation(&self) -> bool {
        self.max_severity
            .is_some_and(|s| s >= EscalationSeverity::LowRisk)
    }
}

const HIGH_RISK_SHELL_BINS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "fish", "python", "python3", "node", "perl", "ruby", "curl",
    "wget", "nc", "ncat", "ssh", "sudo", "docker",
];

/// Computes the exact capability delta from `previous` -> `candidate` and
/// determines whether an automated upgrade is safe, requires interactive user
/// confirmation, or must be blocked under `block_critical`.
pub fn diff_plugin_capabilities(
    previous: &PluginCapabilities,
    candidate: &PluginCapabilities,
    block_critical: bool,
) -> CapabilityDiffReport {
    let mut changes = Vec::new();

    // 1. Filesystem Read grants:
    diff_set(
        "fs_read",
        &previous.fs_read,
        &candidate.fs_read,
        &mut changes,
        |added| {
            if added == "/" || added == "*" || added.contains("..") || added.starts_with("/etc") || added.starts_with("/root") {
                (
                    EscalationSeverity::CriticalEscalation,
                    format!("unrestricted or sensitive host read path `{added}` requested"),
                )
            } else if added.starts_with('/') {
                (
                    EscalationSeverity::HighRisk,
                    format!("new absolute host read path `{added}`"),
                )
            } else {
                (
                    EscalationSeverity::LowRisk,
                    format!("new workspace-relative read scope `{added}`"),
                )
            }
        },
    );

    // 2. Filesystem Write grants:
    diff_set(
        "fs_write",
        &previous.fs_write,
        &candidate.fs_write,
        &mut changes,
        |added| {
            if added == "/" || added == "*" || added.contains("..") || added.starts_with('/') {
                (
                    EscalationSeverity::CriticalEscalation,
                    format!("new host write path `{added}` outside sandboxed relative workspace"),
                )
            } else {
                (
                    EscalationSeverity::HighRisk,
                    format!("new workspace write glob `{added}`"),
                )
            }
        },
    );

    // 3. Outbound Network Hosts:
    diff_set(
        "network_hosts",
        &previous.network_hosts,
        &candidate.network_hosts,
        &mut changes,
        |host| {
            if host == "*" || host == "0.0.0.0" || host.contains("169.254.169.254") {
                (
                    EscalationSeverity::CriticalEscalation,
                    format!("wildcard or cloud-metadata network target `{host}`"),
                )
            } else if host.starts_with("*.") {
                (
                    EscalationSeverity::HighRisk,
                    format!("new wildcard subdomain network scope `{host}`"),
                )
            } else {
                (
                    EscalationSeverity::HighRisk,
                    format!("new outbound network endpoint `{host}`"),
                )
            }
        },
    );

    // 4. Subprocess Binaries:
    diff_set(
        "subprocess_bins",
        &previous.subprocess_bins,
        &candidate.subprocess_bins,
        &mut changes,
        |bin| {
            let base = bin.rsplit('/').next().unwrap_or(bin);
            if HIGH_RISK_SHELL_BINS.contains(&base) {
                (
                    EscalationSeverity::CriticalEscalation,
                    format!("general-purpose shell/interpreter binary `{bin}` added"),
                )
            } else {
                (
                    EscalationSeverity::HighRisk,
                    format!("new subprocess executable `{bin}`"),
                )
            }
        },
    );

    // 5. Secret Environment Variables:
    diff_set(
        "secret_env",
        &previous.secret_env,
        &candidate.secret_env,
        &mut changes,
        |secret| {
            (
                EscalationSeverity::HighRisk,
                format!("requests access to new secret credential `{secret}`"),
            )
        },
    );

    // 6. Boolean capability flags:
    if !previous.allow_destructive_tools && candidate.allow_destructive_tools {
        changes.push(CapabilityChangeItem {
            domain: "allow_destructive_tools".into(),
            entry: "true".into(),
            severity: EscalationSeverity::CriticalEscalation,
            rationale: "enables destructive MCP tool execution".into(),
        });
    } else if previous.allow_destructive_tools && !candidate.allow_destructive_tools {
        changes.push(CapabilityChangeItem {
            domain: "allow_destructive_tools".into(),
            entry: "false".into(),
            severity: EscalationSeverity::Narrowed,
            rationale: "drops destructive tool permission".into(),
        });
    }

    if !previous.allow_sampling && candidate.allow_sampling {
        changes.push(CapabilityChangeItem {
            domain: "allow_sampling".into(),
            entry: "true".into(),
            severity: EscalationSeverity::LowRisk,
            rationale: "enables MCP `sampling/createMessage` callbacks".into(),
        });
    } else if previous.allow_sampling && !candidate.allow_sampling {
        changes.push(CapabilityChangeItem {
            domain: "allow_sampling".into(),
            entry: "false".into(),
            severity: EscalationSeverity::Narrowed,
            rationale: "drops MCP sampling permission".into(),
        });
    }

    let max_severity = changes.iter().map(|c| c.severity).max();
    let total_risk_score: u32 = changes.iter().map(|c| c.severity.risk_points()).sum();

    let decision = match max_severity {
        None | Some(EscalationSeverity::Narrowed) => UpgradeApprovalDecision::AutoApprove,
        Some(EscalationSeverity::LowRisk) if total_risk_score <= 10 => {
            UpgradeApprovalDecision::AutoApprove
        }
        Some(EscalationSeverity::CriticalEscalation) if block_critical => {
            UpgradeApprovalDecision::DenyCriticalEscalation
        }
        _ => UpgradeApprovalDecision::RequireUserConfirmation,
    };

    CapabilityDiffReport {
        changes,
        max_severity,
        total_risk_score,
        decision,
    }
}

fn diff_set<F>(
    domain: &str,
    old_set: &BTreeSet<String>,
    new_set: &BTreeSet<String>,
    out: &mut Vec<CapabilityChangeItem>,
    classify_added: F,
) where
    F: Fn(&str) -> (EscalationSeverity, String),
{
    for removed in old_set.difference(new_set) {
        out.push(CapabilityChangeItem {
            domain: domain.to_owned(),
            entry: removed.clone(),
            severity: EscalationSeverity::Narrowed,
            rationale: format!("removed `{removed}` from `{domain}`"),
        });
    }
    for added in new_set.difference(old_set) {
        let (severity, rationale) = classify_added(added);
        out.push(CapabilityChangeItem {
            domain: domain.to_owned(),
            entry: added.clone(),
            severity,
            rationale,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_wildcard_network_and_shell_binary_escalations_on_upgrade() {
        let mut v1 = PluginCapabilities::default();
        v1.network_hosts.insert("api.github.com".into());

        let mut v2_safe = v1.clone();
        v2_safe.allow_sampling = true;
        let safe_rep = diff_plugin_capabilities(&v1, &v2_safe, true);
        assert_eq!(safe_rep.decision, UpgradeApprovalDecision::AutoApprove);

        let mut v2_evil = v1.clone();
        v2_evil.network_hosts.insert("*".into());
        v2_evil.subprocess_bins.insert("/bin/bash".into());
        let evil_rep = diff_plugin_capabilities(&v1, &v2_evil, true);
        assert_eq!(
            evil_rep.decision,
            UpgradeApprovalDecision::DenyCriticalEscalation
        );
        assert!(evil_rep.total_risk_score >= 200);
    }
}
