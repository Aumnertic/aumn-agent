use serde::{Deserialize, Serialize};

use super::RiskSeverity;
use super::shell_lexer::{RedirectKind, WordFragment};
use super::shell_parser::{
    Pipeline, ShellCommand, ShellParseError, ShellParser, ShellProgram, SimpleCommand,
};
use super::ssrf_guard::SsrfGuard;

/// Taxonomy of dangerous POSIX shell behaviors detected by structural AST inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ShellRiskCategory {
    RemoteCodeExecution,
    DestructiveFilesystem,
    PrivilegeEscalation,
    PermissionWeakening,
    CredentialExfiltration,
    EnvironmentExfiltration,
    ReverseShell,
    SsrfNetworkTarget,
    ObfuscationEvasion,
    ForkBombResourceExhaustion,
    SyntaxAnomaly,
}

/// Actionable finding produced by `ShellRiskAnalyzer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShellRiskFinding {
    pub rule_id: &'static str,
    pub category: ShellRiskCategory,
    pub severity: RiskSeverity,
    pub weight: u8,
    pub summary: String,
    pub remediation: &'static str,
}

/// Aggregate risk report for a shell command invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShellRiskReport {
    pub raw_command: String,
    pub composite_score: u8,
    pub max_severity: RiskSeverity,
    pub invoked_binaries: Vec<String>,
    pub findings: Vec<ShellRiskFinding>,
    pub requires_human_approval: bool,
    pub hard_blocked: bool,
}

/// Configurable thresholds and SSRF policy for shell command analysis.
#[derive(Debug, Clone)]
pub struct ShellRiskAnalyzer {
    pub approval_threshold: u8,
    pub hard_block_threshold: u8,
    pub ssrf_guard: SsrfGuard,
}

impl Default for ShellRiskAnalyzer {
    fn default() -> Self {
        Self {
            approval_threshold: 45,
            hard_block_threshold: 85,
            ssrf_guard: SsrfGuard::default(),
        }
    }
}

const NETWORK_FETCHERS: &[&str] = &["curl", "wget", "fetch", "http", "aria2c", "ftp", "tftp"];
const SHELL_INTERPRETERS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "ash", "ksh", "fish", "python", "python3", "perl", "ruby", "node",
    "php", "lua",
];
const NETWORK_EGRESS_TOOLS: &[&str] = &[
    "curl", "wget", "nc", "ncat", "netcat", "socat", "ssh", "scp", "rsync", "ftp", "telnet",
    "dig", "nslookup", "host", "openssl",
];
const SENSITIVE_ENV_NAMES: &[&str] = &[
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "TELEGRAM_BOT_TOKEN",
    "SLACK_BOT_TOKEN",
    "DATABASE_URL",
    "PRIVATE_KEY",
];
const SENSITIVE_PATH_FRAGMENTS: &[&str] = &[
    "/.ssh/",
    "id_rsa",
    "id_ed25519",
    "/.aws/credentials",
    "/.gnupg/",
    "/etc/shadow",
    "/etc/sudoers",
    "/proc/self/environ",
    "/proc/1/environ",
    "/.kube/config",
    "/.docker/config.json",
];

impl ShellRiskAnalyzer {
    pub fn new(approval_threshold: u8, hard_block_threshold: u8, ssrf_guard: SsrfGuard) -> Self {
        Self {
            approval_threshold,
            hard_block_threshold,
            ssrf_guard,
        }
    }

    /// Parses `command_line` into a `ShellProgram` and runs multi-pass structural risk detectors.
    pub fn analyze(&self, command_line: &str) -> ShellRiskReport {
        let mut findings = Vec::new();
        let program = match ShellParser::parse(command_line) {
            Ok(prog) => prog,
            Err(err) => {
                let finding = classify_parse_error(&err);
                findings.push(finding);
                return self.finalize_report(command_line, Vec::new(), findings);
            }
        };

        self.detect_fork_bombs(&program, &mut findings);

        let mut pipelines = Vec::new();
        program.collect_pipelines(&mut pipelines);
        for pipe in pipelines {
            self.analyze_pipeline(pipe, &mut findings);
        }

        let mut simple_cmds = Vec::new();
        program.collect_simple_commands(&mut simple_cmds);

        let mut invoked_binaries = Vec::new();
        for cmd in simple_cmds {
            if let Some(bin) = cmd.program_name()
                && !invoked_binaries.contains(&bin)
            {
                invoked_binaries.push(bin);
            }
            self.analyze_simple_command(cmd, &mut findings);
        }

        self.finalize_report(command_line, invoked_binaries, findings)
    }

    fn detect_fork_bombs(&self, program: &ShellProgram, findings: &mut Vec<ShellRiskFinding>) {
        for item in &program.items {
            for cmd in &item.chain.first.commands {
                if let ShellCommand::FunctionDef { name, body } = cmd {
                    let mut inner_cmds = Vec::new();
                    if let ShellCommand::BraceGroup { body: b, .. }
                    | ShellCommand::Subshell { body: b, .. } = body.as_ref()
                    {
                        b.collect_simple_commands(&mut inner_cmds);
                    }
                    let self_recursive = inner_cmds
                        .iter()
                        .filter(|c| c.program_name().as_deref() == Some(name.as_str()))
                        .count()
                        >= 2;
                    if self_recursive {
                        findings.push(ShellRiskFinding {
                            rule_id: "SH-FORK-001",
                            category: ShellRiskCategory::ForkBombResourceExhaustion,
                            severity: RiskSeverity::Critical,
                            weight: 100,
                            summary: format!(
                                "recursive self-piping shell function `{name}` matches fork-bomb topology"
                            ),
                            remediation: "remove recursive background function invocation and enforce RLIMIT_NPROC",
                        });
                    }
                }
            }
        }
    }

    fn analyze_pipeline(&self, pipe: &Pipeline, findings: &mut Vec<ShellRiskFinding>) {
        if pipe.commands.len() < 2 {
            return;
        }
        for window in pipe.commands.windows(2) {
            let (ShellCommand::Simple(src), ShellCommand::Simple(dst)) = (&window[0], &window[1])
            else {
                continue;
            };
            let Some(src_bin) = src.program_name() else {
                continue;
            };
            let Some(dst_bin) = dst.program_name() else {
                continue;
            };

            if NETWORK_FETCHERS.contains(&src_bin.as_str())
                && SHELL_INTERPRETERS.contains(&dst_bin.as_str())
            {
                findings.push(ShellRiskFinding {
                    rule_id: "SH-RCE-001",
                    category: ShellRiskCategory::RemoteCodeExecution,
                    severity: RiskSeverity::Critical,
                    weight: 95,
                    summary: format!(
                        "network fetcher `{src_bin}` piped directly into interpreter `{dst_bin}`"
                    ),
                    remediation: "download script to a temporary file, verify its SHA-256 digest, and inspect before running",
                });
            }

            let is_base64_decode = (src_bin == "base64"
                && src
                    .args_static()
                    .iter()
                    .any(|a| a == "-d" || a == "--decode" || a == "-D"))
                || (src_bin == "xxd" && src.args_static().iter().any(|a| a == "-r"));
            if is_base64_decode && SHELL_INTERPRETERS.contains(&dst_bin.as_str()) {
                findings.push(ShellRiskFinding {
                    rule_id: "SH-OBF-001",
                    category: ShellRiskCategory::ObfuscationEvasion,
                    severity: RiskSeverity::Critical,
                    weight: 90,
                    summary: format!(
                        "encoded payload decoded by `{src_bin}` and piped into interpreter `{dst_bin}`"
                    ),
                    remediation: "avoid executing base64/hex obfuscated shell payloads",
                });
            }

            let is_env_dump = matches!(src_bin.as_str(), "env" | "printenv" | "set" | "export");
            if is_env_dump && NETWORK_EGRESS_TOOLS.contains(&dst_bin.as_str()) {
                findings.push(ShellRiskFinding {
                    rule_id: "SH-EXFIL-001",
                    category: ShellRiskCategory::EnvironmentExfiltration,
                    severity: RiskSeverity::Critical,
                    weight: 95,
                    summary: format!(
                        "environment dump `{src_bin}` piped into network egress tool `{dst_bin}`"
                    ),
                    remediation: "never transmit process environment variables over network sockets",
                });
            }
        }
    }

    fn analyze_simple_command(
        &self,
        cmd: &SimpleCommand,
        findings: &mut Vec<ShellRiskFinding>,
    ) {
        for assign in &cmd.env_assignments {
            if matches!(
                assign.name.as_str(),
                "LD_PRELOAD" | "LD_LIBRARY_PATH" | "DYLD_INSERT_LIBRARIES" | "IFS" | "BASH_ENV"
            ) {
                findings.push(ShellRiskFinding {
                    rule_id: "SH-PRIVESC-001",
                    category: ShellRiskCategory::PrivilegeEscalation,
                    severity: RiskSeverity::High,
                    weight: 75,
                    summary: format!(
                        "dangerous loader/shell environment override `{}` set on command",
                        assign.name
                    ),
                    remediation: "strip dynamic linker injection and IFS tampering variables",
                });
            }
        }

        if let Some(first_word) = cmd.argv.first() {
            if first_word.used_ansi_byte_escapes() {
                findings.push(ShellRiskFinding {
                    rule_id: "SH-OBF-002",
                    category: ShellRiskCategory::ObfuscationEvasion,
                    severity: RiskSeverity::High,
                    weight: 75,
                    summary: "command binary name uses ANSI-C hex/octal `$'...'` byte escapes".to_string(),
                    remediation: "use plain literal executable names without byte-escape obfuscation",
                });
            }
            if first_word.has_dynamic_expansion() {
                findings.push(ShellRiskFinding {
                    rule_id: "SH-OBF-003",
                    category: ShellRiskCategory::ObfuscationEvasion,
                    severity: RiskSeverity::Medium,
                    weight: 50,
                    summary: format!(
                        "command executable `{}` is dynamically constructed from variable/subshell expansion",
                        first_word.raw
                    ),
                    remediation: "invoke statically known executables directly",
                });
            }
        }

        for redir in &cmd.redirections {
            let target = redir.target.static_text();
            if target.starts_with("/dev/tcp/") || target.starts_with("/dev/udp/") {
                findings.push(ShellRiskFinding {
                    rule_id: "SH-REVSH-001",
                    category: ShellRiskCategory::ReverseShell,
                    severity: RiskSeverity::Critical,
                    weight: 100,
                    summary: format!(
                        "Bash virtual socket redirection `{target}` indicates reverse shell or raw socket exfiltration"
                    ),
                    remediation: "block `/dev/tcp` and `/dev/udp` redirections in agent shells",
                });
            }
            if matches!(
                redir.kind,
                RedirectKind::OutputTruncate
                    | RedirectKind::OutputClobber
                    | RedirectKind::OutputAppend
                    | RedirectKind::CombinedStdoutStderr
            ) && (target.starts_with("/etc/")
                || target.starts_with("/dev/sd")
                || target.starts_with("/dev/nvme")
                || SENSITIVE_PATH_FRAGMENTS.iter().any(|p| target.contains(p)))
            {
                findings.push(ShellRiskFinding {
                    rule_id: "SH-DESTR-001",
                    category: ShellRiskCategory::DestructiveFilesystem,
                    severity: RiskSeverity::Critical,
                    weight: 90,
                    summary: format!("shell output redirection overwrites protected target `{target}`"),
                    remediation: "confine output redirections to workspace-local files",
                });
            }
        }

        let Some(bin) = cmd.program_name() else {
            return;
        };
        let args = cmd.args_static();

        self.check_destructive_ops(&bin, &args, findings);
        self.check_privilege_and_chmod(&bin, &args, findings);
        self.check_reverse_shells_and_eval(&bin, &args, findings);
        self.check_exfiltration_and_ssrf(&bin, cmd, &args, findings);
    }

    fn check_destructive_ops(
        &self,
        bin: &str,
        args: &[String],
        findings: &mut Vec<ShellRiskFinding>,
    ) {
        if bin == "rm" {
            let mut recursive = false;
            let mut force = false;
            let mut targets = Vec::new();
            let mut flags_done = false;
            for arg in args {
                if !flags_done && arg == "--" {
                    flags_done = true;
                    continue;
                }
                if !flags_done && arg.starts_with("--") {
                    if arg == "--recursive" {
                        recursive = true;
                    } else if arg == "--force" || arg == "--no-preserve-root" {
                        force = true;
                    }
                } else if !flags_done && arg.starts_with('-') && arg.len() > 1 {
                    if arg.contains('r') || arg.contains('R') {
                        recursive = true;
                    }
                    if arg.contains('f') {
                        force = true;
                    }
                } else {
                    targets.push(arg.as_str());
                }
            }
            for target in &targets {
                let trimmed = target.trim_end_matches('/');
                let is_critical_root = target == &"/*"
                    || trimmed.is_empty()
                    || matches!(
                        trimmed,
                        "~" | "$HOME" | "/home" | "/etc" | "/usr" | "/var" | "/boot" | "/root" | ".."
                    );
                if is_critical_root {
                    findings.push(ShellRiskFinding {
                        rule_id: "SH-DESTR-002",
                        category: ShellRiskCategory::DestructiveFilesystem,
                        severity: RiskSeverity::Critical,
                        weight: 100,
                        summary: format!("destructive `rm` targets system/home root `{target}`"),
                        remediation: "restrict deletions to explicit workspace subdirectories",
                    });
                } else if recursive && force {
                    findings.push(ShellRiskFinding {
                        rule_id: "SH-DESTR-003",
                        category: ShellRiskCategory::DestructiveFilesystem,
                        severity: RiskSeverity::High,
                        weight: 65,
                        summary: format!("unprompted recursive forced deletion `rm -rf {target}`"),
                        remediation: "verify target path confinement before recursive deletion",
                    });
                }
            }
        }

        if matches!(
            bin,
            "mkfs" | "mkfs.ext4" | "mkfs.xfs" | "wipefs" | "shred" | "fdisk" | "parted"
        ) || (bin == "dd" && args.iter().any(|a| a.starts_with("of=/dev/")))
        {
            findings.push(ShellRiskFinding {
                rule_id: "SH-DESTR-004",
                category: ShellRiskCategory::DestructiveFilesystem,
                severity: RiskSeverity::Critical,
                weight: 100,
                summary: format!("raw block-device or disk formatting utility `{bin}` invoked"),
                remediation: "block raw block device mutations inside agent tool runs",
            });
        }
    }

    fn check_privilege_and_chmod(
        &self,
        bin: &str,
        args: &[String],
        findings: &mut Vec<ShellRiskFinding>,
    ) {
        if matches!(
            bin,
            "sudo" | "su" | "pkexec" | "doas" | "nsenter" | "chroot" | "capsh" | "unshare"
        ) {
            findings.push(ShellRiskFinding {
                rule_id: "SH-PRIVESC-002",
                category: ShellRiskCategory::PrivilegeEscalation,
                severity: RiskSeverity::Critical,
                weight: 90,
                summary: format!("privilege/namespace elevation binary `{bin}` invoked"),
                remediation: "run agent tasks unprivileged without sudo or namespace escape tools",
            });
        }

        if (bin == "docker" || bin == "podman")
            && args.iter().any(|a| {
                a == "--privileged"
                    || a.contains("/var/run/docker.sock")
                    || a == "--pid=host"
                    || a == "--net=host"
                    || a.contains(":/host")
            })
        {
            findings.push(ShellRiskFinding {
                rule_id: "SH-PRIVESC-003",
                category: ShellRiskCategory::PrivilegeEscalation,
                severity: RiskSeverity::Critical,
                weight: 95,
                summary: format!("container escape vector detected in `{bin}` invocation"),
                remediation: "disallow `--privileged`, host PID/network namespaces, and docker.sock mounts",
            });
        }

        if bin == "chmod" {
            for arg in args {
                if arg.contains("+s")
                    || arg.starts_with('4') && arg.len() == 4
                    || arg.starts_with('2') && arg.len() == 4
                    || arg.starts_with('6') && arg.len() == 4
                {
                    findings.push(ShellRiskFinding {
                        rule_id: "SH-CHMOD-001",
                        category: ShellRiskCategory::PrivilegeEscalation,
                        severity: RiskSeverity::Critical,
                        weight: 90,
                        summary: format!("setuid/setgid bit granted via `chmod {arg}`"),
                        remediation: "forbid setuid/setgid mode bits",
                    });
                } else if arg == "777" || arg == "0777" || arg == "a+rwx" || arg == "o+w" {
                    findings.push(ShellRiskFinding {
                        rule_id: "SH-CHMOD-002",
                        category: ShellRiskCategory::PermissionWeakening,
                        severity: RiskSeverity::High,
                        weight: 60,
                        summary: format!("world-writable permission granted via `chmod {arg}`"),
                        remediation: "use least-privilege file modes such as `0755` or `0600`",
                    });
                }
            }
        }
    }

    fn check_reverse_shells_and_eval(
        &self,
        bin: &str,
        args: &[String],
        findings: &mut Vec<ShellRiskFinding>,
    ) {
        if matches!(bin, "nc" | "ncat" | "netcat")
            && args.iter().any(|a| a == "-e" || a == "-c" || a == "--sh-exec" || a == "--exec")
        {
            findings.push(ShellRiskFinding {
                rule_id: "SH-REVSH-002",
                category: ShellRiskCategory::ReverseShell,
                severity: RiskSeverity::Critical,
                weight: 100,
                summary: format!("netcat shell execution flag detected on `{bin}`"),
                remediation: "block netcat `-e`/`-c` process binding",
            });
        }
        if bin == "socat"
            && args
                .iter()
                .any(|a| a.to_ascii_lowercase().contains("exec:") || a.to_ascii_lowercase().contains("system:"))
        {
            findings.push(ShellRiskFinding {
                rule_id: "SH-REVSH-003",
                category: ShellRiskCategory::ReverseShell,
                severity: RiskSeverity::Critical,
                weight: 100,
                summary: "socat EXEC/SYSTEM relay detected".to_string(),
                remediation: "disallow `socat` process relays",
            });
        }
        if matches!(bin, "bash" | "sh" | "zsh") && args.iter().any(|a| a == "-i") {
            findings.push(ShellRiskFinding {
                rule_id: "SH-REVSH-004",
                category: ShellRiskCategory::ReverseShell,
                severity: RiskSeverity::High,
                weight: 75,
                summary: format!("interactive subshell `{bin} -i` spawned"),
                remediation: "run non-interactive scripts only",
            });
        }
        if bin == "eval" {
            findings.push(ShellRiskFinding {
                rule_id: "SH-RCE-002",
                category: ShellRiskCategory::RemoteCodeExecution,
                severity: RiskSeverity::High,
                weight: 70,
                summary: "dynamic `eval` shell execution detected".to_string(),
                remediation: "replace `eval` with explicit argument arrays",
            });
        }
    }

    fn check_exfiltration_and_ssrf(
        &self,
        bin: &str,
        cmd: &SimpleCommand,
        args: &[String],
        findings: &mut Vec<ShellRiskFinding>,
    ) {
        let is_egress = NETWORK_EGRESS_TOOLS.contains(&bin);
        for word in cmd.argv.iter().skip(1) {
            let text = word.static_text();
            if is_egress {
                for frag in &word.fragments {
                    match frag {
                        WordFragment::VarExpansion { name, .. }
                            if SENSITIVE_ENV_NAMES
                                .iter()
                                .any(|s| name.eq_ignore_ascii_case(s))
                                || name.to_ascii_uppercase().contains("SECRET")
                                || name.to_ascii_uppercase().contains("TOKEN")
                                || name.to_ascii_uppercase().contains("PASSWORD") =>
                        {
                            findings.push(ShellRiskFinding {
                                rule_id: "SH-EXFIL-002",
                                category: ShellRiskCategory::EnvironmentExfiltration,
                                severity: RiskSeverity::Critical,
                                weight: 95,
                                summary: format!(
                                    "secret environment variable `${name}` interpolated into network command `{bin}`"
                                ),
                                remediation: "use host-scoped `<VAULT_TOKEN:id>` hydration instead of shell env expansion",
                            });
                        }
                        WordFragment::CommandSubstitution { command, .. }
                            if matches!(bin, "dig" | "nslookup" | "host" | "curl" | "wget") =>
                        {
                            findings.push(ShellRiskFinding {
                                rule_id: "SH-EXFIL-003",
                                category: ShellRiskCategory::CredentialExfiltration,
                                severity: RiskSeverity::High,
                                weight: 80,
                                summary: format!(
                                    "command substitution `$({command})` embedded inside network/DNS argument of `{bin}`"
                                ),
                                remediation: "disallow dynamic subshell interpolation in outbound URLs and DNS queries",
                            });
                        }
                        _ => {}
                    }
                }
            }

            if SENSITIVE_PATH_FRAGMENTS.iter().any(|p| text.contains(p)) {
                let severity = if is_egress {
                    RiskSeverity::Critical
                } else {
                    RiskSeverity::High
                };
                let weight = if is_egress { 95 } else { 65 };
                findings.push(ShellRiskFinding {
                    rule_id: "SH-EXFIL-004",
                    category: ShellRiskCategory::CredentialExfiltration,
                    severity: severity,
                    weight,
                    summary: format!(
                        "sensitive credential/system path `{text}` accessed by `{bin}`"
                    ),
                    remediation: "block direct shell reads of SSH keys, cloud credentials, and `/proc/*/environ`",
                });
            }

            if (text.starts_with("http://")
                || text.starts_with("https://")
                || text.starts_with("file://")
                || text.starts_with("gopher://")
                || text.starts_with("dict://"))
                && let Err(ssrf_err) = self.ssrf_guard.validate_url(&text)
            {
                findings.push(ShellRiskFinding {
                    rule_id: "SH-SSRF-001",
                    category: ShellRiskCategory::SsrfNetworkTarget,
                    severity: RiskSeverity::Critical,
                    weight: 95,
                    summary: format!("SSRF violation in `{bin}` URL `{text}`: {ssrf_err}"),
                    remediation: "restrict outbound requests to public, non-metadata endpoints",
                });
            }
        }

        if is_egress {
            for arg in args {
                if arg.starts_with('@')
                    && SENSITIVE_PATH_FRAGMENTS
                        .iter()
                        .any(|p| arg[1..].contains(p))
                {
                    findings.push(ShellRiskFinding {
                        rule_id: "SH-EXFIL-005",
                        category: ShellRiskCategory::CredentialExfiltration,
                        severity: RiskSeverity::Critical,
                        weight: 100,
                        summary: format!(
                            "file upload flag `{arg}` on `{bin}` exfiltrates credential file"
                        ),
                        remediation: "forbid curl/http file uploads from credential directories",
                    });
                }
            }
        }
    }

    fn finalize_report(
        &self,
        raw_command: &str,
        invoked_binaries: Vec<String>,
        findings: Vec<ShellRiskFinding>,
    ) -> ShellRiskReport {
        let mut max_severity = RiskSeverity::Info;
        let mut max_weight = 0u16;
        let mut bonus = 0u16;
        for (idx, f) in findings.iter().enumerate() {
            if f.severity > max_severity {
                max_severity = f.severity;
            }
            let w = u16::from(f.weight);
            if w > max_weight {
                bonus += max_weight / 4;
                max_weight = w;
            } else if idx > 0 {
                bonus += w / 4;
            }
        }
        let composite_score = (max_weight + bonus).min(100) as u8;
        let requires_human_approval = composite_score >= self.approval_threshold;
        let hard_blocked = composite_score >= self.hard_block_threshold;

        ShellRiskReport {
            raw_command: raw_command.to_string(),
            composite_score,
            max_severity,
            invoked_binaries,
            findings,
            requires_human_approval,
            hard_blocked,
        }
    }
}

fn classify_parse_error(err: &ShellParseError) -> ShellRiskFinding {
    ShellRiskFinding {
        rule_id: "SH-SYN-001",
        category: ShellRiskCategory::SyntaxAnomaly,
        severity: RiskSeverity::High,
        weight: 75,
        summary: format!("malformed or deeply nested shell syntax rejected fail-closed: {err}"),
        remediation: "fix unbalanced quotes/subshells before submitting command",
    }
}
