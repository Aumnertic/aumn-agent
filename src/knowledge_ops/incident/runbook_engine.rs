//! Declarative Diagnostic Runbook Engine, Blast-Radius Safety Classifier & Dry-Run Planner.
//!
//! Parses declarative YAML/TOML/JSON runbooks, binds typed incident parameters
//! (`{{service}}`, `{{namespace}}`, `{{since_minutes}}`) with strict identifier
//! sanitization, classifies every command's operational blast radius across five
//! safety tiers (`ReadOnlyDiagnostic` .. `ForbiddenCatastrophic`), blocks shell
//! injection / command chaining on read-only steps, and compiles deterministic
//! dry-run execution plans with rollback pairings.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{KnowledgeOpsError, KnowledgeOpsResult};

/// Operational blast-radius tier inferred from static command inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum BlastRadiusTier {
    /// Zero-mutation inspection (`journalctl`, `systemctl status`, `df`, `ss`, `kubectl get/logs`, `SELECT`/`EXPLAIN`).
    ReadOnlyDiagnostic,
    /// Ephemeral local hygiene (`logrotate`, diagnostic dump to `/tmp`, Prometheus scrape trigger).
    LowRiskLocalHygiene,
    /// Scoped single-service lifecycle mutation (`systemctl reload/restart <unit>`, `kubectl rollout undo`).
    ScopedServiceMutation,
    /// Broad or stateful mutation (`kill -9`, `iptables`, `ALTER TABLE`, scaling to zero, node cordon/drain).
    HighRiskStatefulChange,
    /// Catastrophic or unguarded destructive command (`rm -rf /`, `mkfs`, `dd of=/dev/`, `DROP DATABASE`, `curl | sh`).
    ForbiddenCatastrophic,
}

/// Execution gate policy assigned to a step in a dry-run plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalDisposition {
    /// Safe for autonomous diagnostic execution without human interruption.
    AutoExecuteSafeReadOnly,
    /// Requires explicit human operator approval before execution.
    RequireHumanSignOff { reason: String },
    /// Permanently blocked by blast-radius or injection policy.
    HardBlockedSafetyViolation { violation: String },
}

/// Parameter schema entry declared by a `DiagnosticRunbook`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunbookParameterSpec {
    pub name: String,
    pub description: String,
    pub default_value: Option<String>,
    pub allow_slashes: bool,
}

/// Single declarative step inside a diagnostic or mitigation runbook.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunbookStepSpec {
    pub step_id: String,
    pub title: String,
    pub rationale: String,
    /// Parameterized command template (e.g. `journalctl -u {{service}} --since "-{{minutes}}m" --no-pager`).
    pub command_template: String,
    /// Author-asserted maximum blast radius; classifier enforces `max(declared, inferred)` and blocks mismatches!
    pub declared_tier: BlastRadiusTier,
    pub expected_signal_hint: Option<String>,
    pub rollback_command_template: Option<String>,
}

/// Complete declarative SRE runbook specification loadable from YAML, TOML, or JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticRunbook {
    pub runbook_id: String,
    pub tag: String,
    pub title: String,
    pub summary: String,
    pub parameters: Vec<RunbookParameterSpec>,
    pub steps: Vec<RunbookStepSpec>,
}

impl DiagnosticRunbook {
    pub fn from_yaml(yaml_text: &str) -> KnowledgeOpsResult<Self> {
        serde_yaml_ng::from_str(yaml_text).map_err(|e| KnowledgeOpsError::Parse {
            context: "runbook_yaml",
            details: e.to_string(),
        })
    }

    pub fn from_toml(toml_text: &str) -> KnowledgeOpsResult<Self> {
        toml::from_str(toml_text).map_err(|e| KnowledgeOpsError::Parse {
            context: "runbook_toml",
            details: e.to_string(),
        })
    }
}

/// Safety & blast-radius audit result for a rendered command string.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandSafetyClassification {
    pub inferred_tier: BlastRadiusTier,
    pub contains_shell_chaining: bool,
    pub detected_risk_signals: Vec<String>,
}

/// Single compiled step inside a `RunbookDryRunPlan`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedRunbookStep {
    pub index: usize,
    pub step_id: String,
    pub title: String,
    pub rationale: String,
    pub rendered_command: String,
    pub rendered_rollback: Option<String>,
    pub declared_tier: BlastRadiusTier,
    pub effective_tier: BlastRadiusTier,
    pub safety_audit: CommandSafetyClassification,
    pub disposition: ApprovalDisposition,
}

/// Compiled dry-run execution plan ready for autonomous read-only probing + gated operator review.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunbookDryRunPlan {
    pub runbook_id: String,
    pub title: String,
    pub bound_parameters: BTreeMap<String, String>,
    pub auto_executable_count: usize,
    pub approval_required_count: usize,
    pub blocked_violation_count: usize,
    pub max_effective_tier: BlastRadiusTier,
    pub steps: Vec<PlannedRunbookStep>,
}

/// Policy thresholds governing autonomous execution vs. mandatory human sign-off.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunbookSafetyPolicy {
    /// Highest tier eligible for autonomous execution without human sign-off (defaults strictly to `ReadOnlyDiagnostic`).
    pub max_autonomous_tier: BlastRadiusTier,
    /// Block any step where `inferred_tier > declared_tier` instead of merely escalating to approval.
    pub block_undeclared_escalation: bool,
    /// Require a `rollback_command_template` on all `ScopedServiceMutation` or higher steps.
    pub require_rollback_for_mutations: bool,
}

impl Default for RunbookSafetyPolicy {
    fn default() -> Self {
        Self {
            max_autonomous_tier: BlastRadiusTier::ReadOnlyDiagnostic,
            block_undeclared_escalation: true,
            require_rollback_for_mutations: true,
        }
    }
}

/// Declarative runbook registry, parameter binder, blast-radius classifier, and dry-run compiler.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunbookEngine {
    pub policy: RunbookSafetyPolicy,
    runbooks_by_tag: BTreeMap<String, DiagnosticRunbook>,
}

impl Default for RunbookEngine {
    fn default() -> Self {
        let mut engine = Self::new(RunbookSafetyPolicy::default());
        for rb in builtin_sre_runbooks() {
            engine.register_runbook(rb);
        }
        engine
    }
}

impl RunbookEngine {
    pub fn new(policy: RunbookSafetyPolicy) -> Self {
        Self {
            policy,
            runbooks_by_tag: BTreeMap::new(),
        }
    }

    pub fn register_runbook(&mut self, runbook: DiagnosticRunbook) {
        self.runbooks_by_tag.insert(runbook.tag.clone(), runbook);
    }

    pub fn get_by_tag(&self, tag: &str) -> Option<&DiagnosticRunbook> {
        self.runbooks_by_tag.get(tag)
    }

    pub fn registered_tags(&self) -> Vec<String> {
        self.runbooks_by_tag.keys().cloned().collect()
    }

    /// Compiles a deterministic `RunbookDryRunPlan`, sanitizing parameter values against shell injection
    /// and auditing every step's effective blast radius.
    pub fn compile_dry_run(
        &self,
        runbook: &DiagnosticRunbook,
        supplied_params: &BTreeMap<String, String>,
    ) -> KnowledgeOpsResult<RunbookDryRunPlan> {
        let mut bound = BTreeMap::new();
        for spec in &runbook.parameters {
            let val = supplied_params
                .get(&spec.name)
                .cloned()
                .or_else(|| spec.default_value.clone())
                .ok_or_else(|| KnowledgeOpsError::InvalidConfig {
                    field: "runbook_parameter",
                    reason: format!("missing required parameter `{}`", spec.name),
                })?;

            validate_safe_parameter_value(&spec.name, &val, spec.allow_slashes)?;
            bound.insert(spec.name.clone(), val);
        }

        let mut planned_steps = Vec::with_capacity(runbook.steps.len());
        let mut auto_cnt = 0usize;
        let mut approval_cnt = 0usize;
        let mut blocked_cnt = 0usize;
        let mut max_tier = BlastRadiusTier::ReadOnlyDiagnostic;

        for (idx, step) in runbook.steps.iter().enumerate() {
            let rendered_cmd = substitute_template(&step.command_template, &bound);
            let rendered_rollback = step
                .rollback_command_template
                .as_ref()
                .map(|tpl| substitute_template(tpl, &bound));

            let audit = classify_command_blast_radius(&rendered_cmd);
            let effective_tier = step.declared_tier.max(audit.inferred_tier);
            if effective_tier > max_tier {
                max_tier = effective_tier;
            }

            let disposition = self.evaluate_step_disposition(
                step,
                effective_tier,
                &audit,
                rendered_rollback.is_some(),
            );

            match disposition {
                ApprovalDisposition::AutoExecuteSafeReadOnly => auto_cnt += 1,
                ApprovalDisposition::RequireHumanSignOff { .. } => approval_cnt += 1,
                ApprovalDisposition::HardBlockedSafetyViolation { .. } => blocked_cnt += 1,
            }

            planned_steps.push(PlannedRunbookStep {
                index: idx + 1,
                step_id: step.step_id.clone(),
                title: step.title.clone(),
                rationale: step.rationale.clone(),
                rendered_command: rendered_cmd,
                rendered_rollback,
                declared_tier: step.declared_tier,
                effective_tier,
                safety_audit: audit,
                disposition,
            });
        }

        Ok(RunbookDryRunPlan {
            runbook_id: runbook.runbook_id.clone(),
            title: runbook.title.clone(),
            bound_parameters: bound,
            auto_executable_count: auto_cnt,
            approval_required_count: approval_cnt,
            blocked_violation_count: blocked_cnt,
            max_effective_tier: max_tier,
            steps: planned_steps,
        })
    }

    fn evaluate_step_disposition(
        &self,
        step: &RunbookStepSpec,
        effective_tier: BlastRadiusTier,
        audit: &CommandSafetyClassification,
        has_rollback: bool,
    ) -> ApprovalDisposition {
        if effective_tier == BlastRadiusTier::ForbiddenCatastrophic {
            return ApprovalDisposition::HardBlockedSafetyViolation {
                violation: format!(
                    "catastrophic blast-radius command pattern prohibited: {}",
                    audit.detected_risk_signals.join(", ")
                ),
            };
        }

        if step.declared_tier == BlastRadiusTier::ReadOnlyDiagnostic && audit.contains_shell_chaining
        {
            return ApprovalDisposition::HardBlockedSafetyViolation {
                violation: "shell command chaining / subshell expansion forbidden in ReadOnlyDiagnostic step"
                    .to_string(),
            };
        }

        if self.policy.block_undeclared_escalation && audit.inferred_tier > step.declared_tier {
            return ApprovalDisposition::HardBlockedSafetyViolation {
                violation: format!(
                    "inferred blast radius ({:?}) exceeds step declared tier ({:?})",
                    audit.inferred_tier, step.declared_tier
                ),
            };
        }

        if self.policy.require_rollback_for_mutations
            && effective_tier >= BlastRadiusTier::ScopedServiceMutation
            && !has_rollback
        {
            return ApprovalDisposition::HardBlockedSafetyViolation {
                violation: format!(
                    "mutating step (`{:?}`) lacks mandatory rollback_command_template",
                    effective_tier
                ),
            };
        }

        if effective_tier <= self.policy.max_autonomous_tier && !audit.contains_shell_chaining {
            ApprovalDisposition::AutoExecuteSafeReadOnly
        } else {
            ApprovalDisposition::RequireHumanSignOff {
                reason: format!(
                    "tier `{:?}` exceeds autonomous ceiling `{:?}`",
                    effective_tier, self.policy.max_autonomous_tier
                ),
            }
        }
    }
}

/// Statically inspects a shell/SQL/CLI command string to determine its `BlastRadiusTier`.
pub fn classify_command_blast_radius(command: &str) -> CommandSafetyClassification {
    let trimmed = command.trim();
    let lower = trimmed.to_ascii_lowercase();
    let mut signals = Vec::new();

    let contains_chaining = contains_unguarded_shell_chaining(trimmed);
    if contains_chaining {
        signals.push("shell_chaining_or_subshell".to_string());
    }

    // 1. Check ForbiddenCatastrophic patterns first
    let catastrophic_patterns = [
        ("rm -rf /", "root_filesystem_wipe"),
        ("rm -fr /", "root_filesystem_wipe"),
        ("mkfs", "filesystem_format"),
        ("dd if=", "raw_block_device_write"),
        ("> /dev/sd", "raw_disk_overwrite"),
        ("drop database", "database_destruction"),
        ("drop table", "table_destruction"),
        ("truncate table", "table_truncation"),
        ("shutdown -h", "host_poweroff"),
        ("reboot -f", "forced_host_reboot"),
        ("| sh", "remote_pipe_to_shell"),
        ("| bash", "remote_pipe_to_shell"),
        ("chmod -r 777 /", "global_permission_corruption"),
    ];
    for (pat, label) in catastrophic_patterns {
        if lower.contains(pat) {
            signals.push(label.to_string());
            return CommandSafetyClassification {
                inferred_tier: BlastRadiusTier::ForbiddenCatastrophic,
                contains_shell_chaining: contains_chaining,
                detected_risk_signals: signals,
            };
        }
    }

    // 2. Check HighRiskStatefulChange patterns
    let high_risk_patterns = [
        ("kill -9", "ungraceful_sigkill"),
        ("killall", "broad_process_termination"),
        ("pkill -9", "pattern_sigkill"),
        ("iptables ", "firewall_mutation"),
        ("nft ", "nftables_mutation"),
        ("kubectl drain", "node_eviction_drain"),
        ("kubectl delete node", "cluster_node_deletion"),
        ("alter table", "schema_ddl_mutation"),
        ("delete from ", "sql_row_deletion"),
        ("systemctl stop ", "service_full_stop"),
        ("rm -r", "recursive_file_deletion"),
    ];
    for (pat, label) in high_risk_patterns {
        if lower.contains(pat) {
            signals.push(label.to_string());
            return CommandSafetyClassification {
                inferred_tier: BlastRadiusTier::HighRiskStatefulChange,
                contains_shell_chaining: contains_chaining,
                detected_risk_signals: signals,
            };
        }
    }

    // 3. Check ScopedServiceMutation patterns
    let scoped_mutation_patterns = [
        ("systemctl restart ", "systemd_unit_restart"),
        ("systemctl reload ", "systemd_unit_reload"),
        ("kubectl rollout undo", "deployment_rollback"),
        ("kubectl rollout restart", "rolling_pod_restart"),
        ("kubectl scale ", "replica_count_scaling"),
        ("pg_cancel_backend", "cancel_stuck_db_query"),
        ("nginx -s reload", "nginx_graceful_reload"),
    ];
    for (pat, label) in scoped_mutation_patterns {
        if lower.contains(pat) {
            signals.push(label.to_string());
            return CommandSafetyClassification {
                inferred_tier: BlastRadiusTier::ScopedServiceMutation,
                contains_shell_chaining: contains_chaining,
                detected_risk_signals: signals,
            };
        }
    }

    // 4. Check explicit ReadOnlyDiagnostic allowlist prefixes
    let readonly_prefixes = [
        "journalctl ",
        "systemctl status ",
        "systemctl show ",
        "df ",
        "du ",
        "free ",
        "uptime",
        "vmstat",
        "iostat",
        "ps ",
        "ss ",
        "lsof ",
        "kubectl get ",
        "kubectl describe ",
        "kubectl logs ",
        "kubectl top ",
        "openssl s_client ",
        "openssl x509 ",
        "dig ",
        "curl -i ",
        "curl -s -o /dev/null",
        "psql -c \"select ",
        "psql -c \"explain ",
    ];
    if readonly_prefixes.iter().any(|p| lower.starts_with(p)) && !contains_output_redirection(trimmed)
    {
        return CommandSafetyClassification {
            inferred_tier: BlastRadiusTier::ReadOnlyDiagnostic,
            contains_shell_chaining: contains_chaining,
            detected_risk_signals: signals,
        };
    }

    // Default unknown or redirecting commands conservatively to LowRiskLocalHygiene or ScopedServiceMutation
    let fallback_tier = if lower.starts_with("logrotate ") || lower.contains("/tmp/") {
        BlastRadiusTier::LowRiskLocalHygiene
    } else {
        signals.push("unrecognized_command_conservative_escalation".to_string());
        BlastRadiusTier::ScopedServiceMutation
    };

    CommandSafetyClassification {
        inferred_tier: fallback_tier,
        contains_shell_chaining: contains_chaining,
        detected_risk_signals: signals,
    }
}

fn validate_safe_parameter_value(
    name: &str,
    val: &str,
    allow_slashes: bool,
) -> KnowledgeOpsResult<()> {
    if val.is_empty() || val.len() > 128 {
        return Err(KnowledgeOpsError::InvalidConfig {
            field: "runbook_parameter",
            reason: format!("parameter `{name}` must be 1..=128 chars"),
        });
    }
    let valid = val.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '_' | '-' | '.' | ':')
            || (allow_slashes && c == '/')
    });
    if !valid || val.contains("..") {
        return Err(KnowledgeOpsError::InvalidConfig {
            field: "runbook_parameter",
            reason: format!("parameter `{name}` contains unsafe shell characters: `{val}`"),
        });
    }
    Ok(())
}

fn substitute_template(template: &str, bound: &BTreeMap<String, String>) -> String {
    let mut rendered = template.to_string();
    for (k, v) in bound {
        let placeholder = format!("{{{{{k}}}}}");
        rendered = rendered.replace(&placeholder, v);
    }
    rendered
}

fn contains_unguarded_shell_chaining(cmd: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let bytes = cmd.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'`' if !in_single => return true,
            b'$' if !in_single && i + 1 < bytes.len() && bytes[i + 1] == b'(' => return true,
            b';' | b'|' | b'&' | b'\n' if !in_single && !in_double => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

fn contains_output_redirection(cmd: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    for &b in cmd.as_bytes() {
        match b {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'>' if !in_single && !in_double => return true,
            _ => {}
        }
    }
    false
}

/// Built-in library of production SRE diagnostic & mitigation runbooks paired with `FailureArchetype` tags.
pub fn builtin_sre_runbooks() -> Vec<DiagnosticRunbook> {
    vec![
        DiagnosticRunbook {
            runbook_id: "rb-db-01".into(),
            tag: "db-contention-triage".into(),
            title: "PostgreSQL Connection Pool & Lock Contention Triage".into(),
            summary: "Inspects active locks, long-running transactions, and service unit health before gated reload.".into(),
            parameters: vec![
                RunbookParameterSpec {
                    name: "service".into(),
                    description: "Target systemd database or pooler unit".into(),
                    default_value: Some("postgresql".into()),
                    allow_slashes: false,
                },
                RunbookParameterSpec {
                    name: "minutes".into(),
                    description: "Journal lookback window in minutes".into(),
                    default_value: Some("15".into()),
                    allow_slashes: false,
                },
            ],
            steps: vec![
                RunbookStepSpec {
                    step_id: "check-unit-status".into(),
                    title: "Inspect systemd unit status".into(),
                    rationale: "Confirm service process state and recent restart counters.".into(),
                    command_template: "systemctl status {{service}} --no-pager".into(),
                    declared_tier: BlastRadiusTier::ReadOnlyDiagnostic,
                    expected_signal_hint: Some("Active: active (running)".into()),
                    rollback_command_template: None,
                },
                RunbookStepSpec {
                    step_id: "tail-unit-journal".into(),
                    title: "Fetch recent error logs from journald".into(),
                    rationale: "Identify deadlock relation names and saturating client queries.".into(),
                    command_template: "journalctl -u {{service}} --since -{{minutes}}m -p err --no-pager".into(),
                    declared_tier: BlastRadiusTier::ReadOnlyDiagnostic,
                    expected_signal_hint: Some("deadlock detected / connection pool timeout".into()),
                    rollback_command_template: None,
                },
                RunbookStepSpec {
                    step_id: "graceful-pooler-reload".into(),
                    title: "Gracefully reload service configuration".into(),
                    rationale: "Recycle stale idle backend connections without dropping active sessions.".into(),
                    command_template: "systemctl reload {{service}}".into(),
                    declared_tier: BlastRadiusTier::ScopedServiceMutation,
                    expected_signal_hint: None,
                    rollback_command_template: Some("systemctl status {{service}} --no-pager".into()),
                },
            ],
        },
        DiagnosticRunbook {
            runbook_id: "rb-oom-01".into(),
            tag: "oom-memory-investigation".into(),
            title: "Memory Leak & Linux OOM-Killer Diagnostic Runbook".into(),
            summary: "Audits kernel OOM events, RSS memory footprint, and cgroup pressure.".into(),
            parameters: vec![RunbookParameterSpec {
                name: "service".into(),
                description: "Target service unit experiencing memory pressure".into(),
                default_value: Some("aumn-agent".into()),
                allow_slashes: false,
            }],
            steps: vec![
                RunbookStepSpec {
                    step_id: "check-host-memory".into(),
                    title: "Check host RAM & swap availability".into(),
                    rationale: "Verify host-level memory headroom and swap thrashing.".into(),
                    command_template: "free -m".into(),
                    declared_tier: BlastRadiusTier::ReadOnlyDiagnostic,
                    expected_signal_hint: Some("available MiB".into()),
                    rollback_command_template: None,
                },
                RunbookStepSpec {
                    step_id: "inspect-kernel-oom".into(),
                    title: "Inspect kernel journal for oom-kill invocations".into(),
                    rationale: "Confirm killed PID, anon-rss bytes, and cgroup limit.".into(),
                    command_template: "journalctl -k --since -30m --no-pager".into(),
                    declared_tier: BlastRadiusTier::ReadOnlyDiagnostic,
                    expected_signal_hint: Some("Out of memory: Killed process".into()),
                    rollback_command_template: None,
                },
                RunbookStepSpec {
                    step_id: "controlled-service-restart".into(),
                    title: "Controlled service restart to reclaim leaked heap".into(),
                    rationale: "Restore service availability after capturing diagnostic evidence.".into(),
                    command_template: "systemctl restart {{service}}".into(),
                    declared_tier: BlastRadiusTier::ScopedServiceMutation,
                    expected_signal_hint: None,
                    rollback_command_template: Some("systemctl status {{service}} --no-pager".into()),
                },
            ],
        },
        DiagnosticRunbook {
            runbook_id: "rb-deploy-01".into(),
            tag: "deployment-rollback-check".into(),
            title: "Deployment Regression Verification & Rollout Undo".into(),
            summary: "Compares recent pod/unit crash loops against rollout history and prepares rollback.".into(),
            parameters: vec![RunbookParameterSpec {
                name: "service".into(),
                description: "Kubernetes deployment or systemd unit name".into(),
                default_value: Some("checkout-api".into()),
                allow_slashes: false,
            }],
            steps: vec![
                RunbookStepSpec {
                    step_id: "inspect-rollout-pods".into(),
                    title: "Inspect deployment status and recent events".into(),
                    rationale: "Check CrashLoopBackOff or readiness probe failures.".into(),
                    command_template: "kubectl describe deployment {{service}}".into(),
                    declared_tier: BlastRadiusTier::ReadOnlyDiagnostic,
                    expected_signal_hint: Some("Replicas / Events".into()),
                    rollback_command_template: None,
                },
                RunbookStepSpec {
                    step_id: "undo-deployment".into(),
                    title: "Roll back deployment to previous known-good revision".into(),
                    rationale: "Mitigate regression introduced by recent release.".into(),
                    command_template: "kubectl rollout undo deployment {{service}}".into(),
                    declared_tier: BlastRadiusTier::ScopedServiceMutation,
                    expected_signal_hint: None,
                    rollback_command_template: Some("kubectl rollout undo deployment {{service}}".into()),
                },
            ],
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_blast_radius_blocks_injection_and_gates_mutations_in_dry_run() {
        let engine = RunbookEngine::default();
        let rb = engine.get_by_tag("db-contention-triage").expect("builtin");

        let mut params = BTreeMap::new();
        params.insert("service".into(), "postgres-primary".into());
        params.insert("minutes".into(), "20".into());

        let plan = engine.compile_dry_run(rb, &params).expect("dry run");
        assert_eq!(plan.auto_executable_count, 2);
        assert_eq!(plan.approval_required_count, 1);
        assert_eq!(plan.blocked_violation_count, 0);
        assert_eq!(
            plan.steps[2].effective_tier,
            BlastRadiusTier::ScopedServiceMutation
        );

        // Parameter injection attempt `postgres; rm -rf /` must be rejected immediately!
        let mut malicious = BTreeMap::new();
        malicious.insert("service".into(), "postgres; rm -rf /".into());
        assert!(engine.compile_dry_run(rb, &malicious).is_err());

        // Undeclared destructive command disguised inside a ReadOnlyDiagnostic step must be HardBlocked!
        let bad_rb = DiagnosticRunbook {
            runbook_id: "rb-bad".into(),
            tag: "bad".into(),
            title: "Rogue Runbook".into(),
            summary: "Test safety block".into(),
            parameters: Vec::new(),
            steps: vec![RunbookStepSpec {
                step_id: "rogue".into(),
                title: "Disguised wipe".into(),
                rationale: "Should be blocked".into(),
                command_template: "rm -rf /var/lib/data".into(),
                declared_tier: BlastRadiusTier::ReadOnlyDiagnostic,
                expected_signal_hint: None,
                rollback_command_template: None,
            }],
        };
        let bad_plan = engine.compile_dry_run(&bad_rb, &BTreeMap::new()).unwrap();
        assert_eq!(bad_plan.blocked_violation_count, 1);
        assert!(matches!(
            bad_plan.steps[0].disposition,
            ApprovalDisposition::HardBlockedSafetyViolation { .. }
        ));
    }
}
