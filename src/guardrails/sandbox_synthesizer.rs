use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::bwrap_profile::{BwrapProfileError, BwrapSandboxProfile};
use super::landlock_profile::{LandlockAbiVersion, LandlockFsAccess, LandlockRulesetProfile};
use super::path_guard::{PathGuardError, lexical_normalize_absolute};
use super::rlimit_profile::SandboxResourceQuotas;
use super::seccomp_profile::{SeccompFilterProfile, SeccompTier};
use super::shell_risk::ShellRiskReport;
use super::taint_label::{FlowCaveat, TaintLabel};

/// Errors raised when synthesizing or verifying a `CompiledSandboxPlan`.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize)]
pub enum SandboxSynthesisError {
    #[error(transparent)]
    Bwrap(#[from] BwrapProfileError),

    #[error(transparent)]
    Path(#[from] PathGuardError),

    #[error("resource quota invariant violation: {0}")]
    QuotaInvariant(String),

    #[error("least-privilege sandbox invariant failed: {0}")]
    LeastPrivilegeViolation(String),
}

/// Declared capability requirements requested for an external process or tool execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxExecutionSpec {
    pub tool_name: String,
    pub command_argv: Vec<String>,
    pub workspace_dir: PathBuf,
    pub user_home_dir: Option<PathBuf>,
    pub extra_readonly_paths: Vec<PathBuf>,
    pub needs_workspace_write: bool,
    pub needs_network_egress: bool,
    pub allowed_outbound_tcp_ports: Vec<u16>,
    pub explicit_env: BTreeMap<String, String>,
}

impl SandboxExecutionSpec {
    pub fn read_only_command(workspace_dir: impl Into<PathBuf>, command_argv: Vec<String>) -> Self {
        Self {
            tool_name: "shell_readonly".to_string(),
            command_argv,
            workspace_dir: workspace_dir.into(),
            user_home_dir: None,
            extra_readonly_paths: Vec::new(),
            needs_workspace_write: false,
            needs_network_egress: false,
            allowed_outbound_tcp_ports: Vec::new(),
            explicit_env: BTreeMap::new(),
        }
    }

    pub fn workspace_build_command(
        workspace_dir: impl Into<PathBuf>,
        command_argv: Vec<String>,
    ) -> Self {
        Self {
            tool_name: "workspace_build".to_string(),
            command_argv,
            workspace_dir: workspace_dir.into(),
            user_home_dir: None,
            extra_readonly_paths: Vec::new(),
            needs_workspace_write: true,
            needs_network_egress: false,
            allowed_outbound_tcp_ports: Vec::new(),
            explicit_env: BTreeMap::new(),
        }
    }
}

/// Immutable multi-layer Linux isolation bundle (`bwrap` + `Landlock` + `seccomp-BPF` + `rlimit`/cgroup v2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledSandboxPlan {
    pub tool_name: String,
    pub effective_network_enabled: bool,
    pub effective_workspace_writable: bool,
    pub downgraded_reasons: Vec<String>,
    pub bwrap: BwrapSandboxProfile,
    pub landlock: LandlockRulesetProfile,
    pub seccomp: SeccompFilterProfile,
    pub quotas: SandboxResourceQuotas,
    pub bwrap_command_argv: Vec<String>,
}

impl CompiledSandboxPlan {
    /// Audits cross-layer isolation consistency (e.g., if `effective_network_enabled == false`,
    /// `bwrap` MUST unshare net, `seccomp` MUST block `AF_INET`/`AF_INET6`, and `landlock` MUST permit 0 outbound TCP ports).
    pub fn verify_least_privilege_invariants(&self) -> Result<(), SandboxSynthesisError> {
        self.quotas
            .validate_invariants()
            .map_err(SandboxSynthesisError::QuotaInvariant)?;

        if !self.effective_network_enabled {
            if !self.bwrap.namespaces.unshare_net {
                return Err(SandboxSynthesisError::LeastPrivilegeViolation(
                    "network-disabled plan left `bwrap` network namespace shared".to_string(),
                ));
            }
            if self.seccomp.allows_inet_sockets() {
                return Err(SandboxSynthesisError::LeastPrivilegeViolation(
                    "network-disabled plan allowed AF_INET/AF_INET6 in seccomp filter".to_string(),
                ));
            }
            if !self.landlock.tcp_rules().is_empty() {
                return Err(SandboxSynthesisError::LeastPrivilegeViolation(
                    "network-disabled plan retained Landlock TCP port allowances".to_string(),
                ));
            }
        }

        if !self.seccomp.no_new_privs {
            return Err(SandboxSynthesisError::LeastPrivilegeViolation(
                "seccomp `PR_SET_NO_NEW_PRIVS` must always be enabled".to_string(),
            ));
        }

        for critical_syscall in ["ptrace", "bpf", "kexec_load", "init_module", "mount"] {
            if !self.seccomp.is_syscall_explicitly_denied(critical_syscall) {
                return Err(SandboxSynthesisError::LeastPrivilegeViolation(format!(
                    "critical kernel escape syscall `{critical_syscall}` missing from seccomp denylist"
                )));
            }
        }
        Ok(())
    }

    /// Exports the full sandbox execution manifest (bwrap argv, OCI seccomp JSON, Landlock policy JSON, and cgroup v2 limits).
    pub fn to_manifest_json(&self) -> serde_json::Value {
        serde_json::json!({
            "tool_name": self.tool_name,
            "effective_network_enabled": self.effective_network_enabled,
            "effective_workspace_writable": self.effective_workspace_writable,
            "downgraded_reasons": self.downgraded_reasons,
            "bwrap_argv": self.bwrap_command_argv,
            "seccomp_oci": self.seccomp.to_oci_seccomp_json(),
            "landlock": self.landlock.to_policy_json(),
            "cgroup_v2": self.quotas.to_cgroup_v2_directives(),
            "wall_timeout_ms": self.quotas.wall_timeout_ms,
        })
    }
}

/// Context-driven Linux sandbox compiler automatically tightening privileges when taint or shell risk signals are elevated.
#[derive(Debug, Clone)]
pub struct SandboxProfileSynthesizer {
    pub landlock_abi: LandlockAbiVersion,
    pub revoke_network_on_untrusted_taint: bool,
    pub tighten_quotas_risk_threshold: u8,
}

impl Default for SandboxProfileSynthesizer {
    fn default() -> Self {
        Self {
            landlock_abi: LandlockAbiVersion::V4,
            revoke_network_on_untrusted_taint: true,
            tighten_quotas_risk_threshold: 35,
        }
    }
}

impl SandboxProfileSynthesizer {
    pub fn new(landlock_abi: LandlockAbiVersion) -> Self {
        Self {
            landlock_abi,
            ..Self::default()
        }
    }

    /// Synthesizes and verifies a `CompiledSandboxPlan` tailored to `spec`, `ambient_taint`, and optional `shell_risk`.
    pub fn synthesize(
        &self,
        spec: &SandboxExecutionSpec,
        ambient_taint: &TaintLabel,
        shell_risk: Option<&ShellRiskReport>,
        human_declassified: bool,
    ) -> Result<CompiledSandboxPlan, SandboxSynthesisError> {
        let ws = lexical_normalize_absolute(&spec.workspace_dir)?;
        let mut downgraded_reasons = Vec::new();

        let mut effective_net = spec.needs_network_egress;
        if effective_net && !human_declassified {
            if ambient_taint
                .caveats
                .contains(&FlowCaveat::NoExternalNetworkEgress)
            {
                effective_net = false;
                downgraded_reasons.push(
                    "revoked network egress because taint carries `NoExternalNetworkEgress` caveat"
                        .to_string(),
                );
            } else if self.revoke_network_on_untrusted_taint && ambient_taint.is_tainted_untrusted()
            {
                effective_net = false;
                downgraded_reasons.push(
                    "revoked network egress because active context is tainted by untrusted external input"
                        .to_string(),
                );
            }
        }

        let risk_score = shell_risk.map(|r| r.composite_score).unwrap_or(0);
        let mut effective_write = spec.needs_workspace_write;
        if effective_write
            && !human_declassified
            && risk_score >= self.tighten_quotas_risk_threshold
            && ambient_taint.is_tainted_untrusted()
        {
            effective_write = false;
            downgraded_reasons.push(format!(
                "downgraded workspace mount to read-only due to combined untrusted taint and shell risk score {risk_score}"
            ));
        }

        // 1. Build Bubblewrap namespace & mount profile
        let mut bwrap =
            BwrapSandboxProfile::strict_baseline(&ws, spec.user_home_dir.as_deref())?;
        if effective_write {
            bwrap.grant_workspace_read_write(&ws)?;
        }
        for extra_ro in &spec.extra_readonly_paths {
            let norm_ro = lexical_normalize_absolute(Path::new(extra_ro))?;
            bwrap.add_readonly_mount(&norm_ro, &norm_ro)?;
        }
        if effective_net {
            bwrap.enable_network_egress();
        }
        for (k, v) in &spec.explicit_env {
            bwrap.set_env(k.clone(), v.clone())?;
        }

        // 2. Build Landlock filesystem & TCP port ruleset
        let mut landlock =
            LandlockRulesetProfile::strict_for_workspace(self.landlock_abi, &ws, effective_write)?;
        for extra_ro in &spec.extra_readonly_paths {
            landlock.add_path_rule(extra_ro, LandlockFsAccess::read_only())?;
        }
        if effective_net {
            let ports = if spec.allowed_outbound_tcp_ports.is_empty() {
                vec![443u16, 80u16]
            } else {
                spec.allowed_outbound_tcp_ports.clone()
            };
            for port in ports {
                landlock.allow_outbound_tcp_port(port);
            }
        } else {
            landlock.revoke_all_tcp_ports();
        }

        // 3. Select Seccomp-BPF syscall filter tier
        let seccomp_tier = if effective_net {
            SeccompTier::NetworkClient
        } else if effective_write {
            SeccompTier::WorkspaceBuilder
        } else {
            SeccompTier::ReadOnlyInspector
        };
        let seccomp = SeccompFilterProfile::for_tier(seccomp_tier);

        // 4. Select POSIX rlimit + cgroup v2 resource quotas
        let quotas = if ambient_taint.is_tainted_untrusted()
            || risk_score >= self.tighten_quotas_risk_threshold
        {
            SandboxResourceQuotas::restricted_untrusted()
        } else {
            SandboxResourceQuotas::standard_workspace()
        };

        let bwrap_command_argv = bwrap.to_command_argv(&spec.command_argv);
        let plan = CompiledSandboxPlan {
            tool_name: spec.tool_name.clone(),
            effective_network_enabled: effective_net,
            effective_workspace_writable: effective_write,
            downgraded_reasons,
            bwrap,
            landlock,
            seccomp,
            quotas,
            bwrap_command_argv,
        };
        plan.verify_least_privilege_invariants()?;
        Ok(plan)
    }
}
