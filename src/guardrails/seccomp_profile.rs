use serde::{Deserialize, Serialize};

/// Target OCI seccomp architecture tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SeccompArch {
    X86_64,
    Aarch64,
}

impl SeccompArch {
    pub fn oci_name(self) -> &'static str {
        match self {
            Self::X86_64 => "SCMP_ARCH_X86_64",
            Self::Aarch64 => "SCMP_ARCH_AARCH64",
        }
    }
}

/// Seccomp-BPF filter enforcement action matching OCI runtime specification names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SeccompAction {
    Allow,
    ErrnoEperm,
    ErrnoEacces,
    LogAndAllow,
    KillProcess,
}

impl SeccompAction {
    pub fn oci_name(self) -> &'static str {
        match self {
            Self::Allow => "SCMP_ACT_ALLOW",
            Self::ErrnoEperm | Self::ErrnoEacces => "SCMP_ACT_ERRNO",
            Self::LogAndAllow => "SCMP_ACT_LOG",
            Self::KillProcess => "SCMP_ACT_KILL_PROCESS",
        }
    }

    pub fn errno_ret(self) -> Option<u32> {
        match self {
            Self::ErrnoEperm => Some(1),  // EPERM
            Self::ErrnoEacces => Some(13), // EACCES
            _ => None,
        }
    }
}

/// Comparison operator for 64-bit syscall register argument filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SeccompCmpOp {
    EqualTo,
    NotEqual,
    MaskedEqual,
    LessOrEqual,
}

impl SeccompCmpOp {
    pub fn oci_name(self) -> &'static str {
        match self {
            Self::EqualTo => "SCMP_CMP_EQ",
            Self::NotEqual => "SCMP_CMP_NE",
            Self::MaskedEqual => "SCMP_CMP_MASKED_EQ",
            Self::LessOrEqual => "SCMP_CMP_LE",
        }
    }
}

/// Argument constraint on syscall register `index` (`0..=5`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeccompArgConstraint {
    pub index: u32,
    pub value: u64,
    pub value_two: u64,
    pub op: SeccompCmpOp,
}

/// Rule entry binding a group of Linux syscall names to a `SeccompAction` and optional register constraints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeccompSyscallRule {
    pub names: Vec<String>,
    pub action: SeccompAction,
    pub args: Vec<SeccompArgConstraint>,
    pub comment: String,
}

/// Pre-calibrated workload tier driving syscall allowlists and socket family guards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SeccompTier {
    /// Strictest compute-only sandbox: memory, stdio, and exit only (no `execve`, no sockets, no file open for write).
    StrictCompute,
    /// Read-only workspace inspection (`openat`, `statx`, `getdents64`, `mmap`, read-only child exec).
    ReadOnlyInspector,
    /// Local build/test sandbox (`fork`/`clone3`/`execve`, local UNIX domain sockets `AF_UNIX`, workspace writes; `AF_INET`/`AF_INET6` blocked!).
    WorkspaceBuilder,
    /// Authorized network client (`AF_INET`/`AF_INET6` stream/dgram permitted; raw `AF_PACKET`/`AF_NETLINK` and kernel admin syscalls blocked).
    NetworkClient,
}

/// Linux `seccomp-BPF` & OCI `linux.seccomp` JSON profile synthesizer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeccompFilterProfile {
    pub tier: SeccompTier,
    pub default_action: SeccompAction,
    pub architectures: Vec<SeccompArch>,
    pub syscalls: Vec<SeccompSyscallRule>,
    pub no_new_privs: bool,
}

const KERNEL_ESCAPE_DENYLIST: &[&str] = &[
    "acct",
    "add_key",
    "bpf",
    "clock_adjtime",
    "clock_settime",
    "create_module",
    "delete_module",
    "finit_module",
    "init_module",
    "ioperm",
    "iopl",
    "kcmp",
    "kexec_file_load",
    "kexec_load",
    "keyctl",
    "lookup_dcookie",
    "mount",
    "mount_setattr",
    "move_mount",
    "name_to_handle_at",
    "open_by_handle_at",
    "open_tree",
    "perf_event_open",
    "personality",
    "pivot_root",
    "process_vm_readv",
    "process_vm_writev",
    "ptrace",
    "quotactl",
    "reboot",
    "request_key",
    "setns",
    "settimeofday",
    "swapon",
    "swapoff",
    "sysfs",
    "umount2",
    "unshare",
    "uselib",
    "userfaultfd",
    "ustat",
    "vmsplice",
];

const BASE_RUNTIME_ALLOWLIST: &[&str] = &[
    "brk",
    "clock_gettime",
    "clock_nanosleep",
    "close",
    "close_range",
    "dup",
    "dup2",
    "dup3",
    "epoll_create1",
    "epoll_ctl",
    "epoll_pwait",
    "eventfd2",
    "exit",
    "exit_group",
    "fcntl",
    "fstat",
    "futex",
    "getcwd",
    "getegid",
    "geteuid",
    "getgid",
    "getpid",
    "getppid",
    "getrandom",
    "gettid",
    "gettimeofday",
    "getuid",
    "lseek",
    "madvise",
    "memfd_create",
    "mmap",
    "mprotect",
    "munmap",
    "nanosleep",
    "newfstatat",
    "pipe2",
    "poll",
    "ppoll",
    "pread64",
    "prlimit64",
    "read",
    "readlinkat",
    "readv",
    "restart_syscall",
    "rseq",
    "rt_sigaction",
    "rt_sigprocmask",
    "rt_sigreturn",
    "sched_getaffinity",
    "sched_yield",
    "set_robust_list",
    "set_tid_address",
    "sigaltstack",
    "statx",
    "tgkill",
    "write",
    "writev",
];

const FS_READ_ALLOWLIST: &[&str] = &[
    "access",
    "chdir",
    "faccessat",
    "faccessat2",
    "fchdir",
    "getdents64",
    "lstat",
    "open",
    "openat",
    "openat2",
    "readlink",
    "stat",
    "statfs",
];

const FS_WRITE_AND_PROC_ALLOWLIST: &[&str] = &[
    "chmod",
    "clone",
    "clone3",
    " copy_file_range",
    "creat",
    "execve",
    "execveat",
    "fallocate",
    "fchmod",
    "fchmodat",
    "fdatasync",
    "flock",
    "fork",
    "fsync",
    "ftruncate",
    "kill",
    "linkat",
    "mkdir",
    "mkdirat",
    "prctl",
    "pwrite64",
    "rename",
    "renameat",
    "renameat2",
    "rmdir",
    "sendfile",
    "symlinkat",
    "Truncate",
    "umask",
    "unlink",
    "unlinkat",
    "utimensat",
    "vfork",
    "wait4",
    "waitid",
];

const NET_SOCKET_IO_ALLOWLIST: &[&str] = &[
    "accept",
    "accept4",
    "bind",
    "connect",
    "getpeername",
    "getsockname",
    "getsockopt",
    "listen",
    "recvfrom",
    "recvmmsg",
    "recvmsg",
    "sendmmsg",
    "sendmsg",
    "sendto",
    "setsockopt",
    "shutdown",
    "socketpair",
];

impl SeccompFilterProfile {
    pub fn for_tier(tier: SeccompTier) -> Self {
        let architectures = vec![SeccompArch::X86_64, SeccompArch::Aarch64];
        let mut syscalls = Vec::new();

        // Always kill or hard-EPERM high-risk kernel attack surface syscalls
        syscalls.push(SeccompSyscallRule {
            names: KERNEL_ESCAPE_DENYLIST
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            action: SeccompAction::ErrnoEperm,
            args: Vec::new(),
            comment: "hard-deny kernel module, ptrace, bpf, mount, and namespace escape syscalls"
                .to_string(),
        });

        // Base memory/signal/stdio allowlist
        syscalls.push(SeccompSyscallRule {
            names: BASE_RUNTIME_ALLOWLIST
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            action: SeccompAction::Allow,
            args: Vec::new(),
            comment: "baseline memory, clock, futex, and stdio operations".to_string(),
        });

        if matches!(
            tier,
            SeccompTier::ReadOnlyInspector
                | SeccompTier::WorkspaceBuilder
                | SeccompTier::NetworkClient
        ) {
            syscalls.push(SeccompSyscallRule {
                names: FS_READ_ALLOWLIST.iter().map(|s| (*s).to_string()).collect(),
                action: SeccompAction::Allow,
                args: Vec::new(),
                comment: "filesystem directory and file read syscalls".to_string(),
            });
        }

        if matches!(tier, SeccompTier::WorkspaceBuilder | SeccompTier::NetworkClient) {
            syscalls.push(SeccompSyscallRule {
                names: FS_WRITE_AND_PROC_ALLOWLIST
                    .iter()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .collect(),
                action: SeccompAction::Allow,
                args: Vec::new(),
                comment: "confined workspace mutation and subprocess execution syscalls".to_string(),
            });
        }

        match tier {
            SeccompTier::StrictCompute | SeccompTier::ReadOnlyInspector => {}
            SeccompTier::WorkspaceBuilder => {
                // Permit AF_UNIX (`domain == 1`) local IPC sockets only; deny AF_INET(2), AF_INET6(10), AF_NETLINK(16), AF_PACKET(17)
                syscalls.push(SeccompSyscallRule {
                    names: vec!["socket".to_string()],
                    action: SeccompAction::Allow,
                    args: vec![SeccompArgConstraint {
                        index: 0,
                        value: 1, // AF_UNIX
                        value_two: 0,
                        op: SeccompCmpOp::EqualTo,
                    }],
                    comment: "allow local AF_UNIX IPC sockets while blocking AF_INET/AF_INET6/AF_PACKET"
                        .to_string(),
                });
                syscalls.push(SeccompSyscallRule {
                    names: NET_SOCKET_IO_ALLOWLIST
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect(),
                    action: SeccompAction::Allow,
                    args: Vec::new(),
                    comment: "socket I/O operations on open AF_UNIX descriptors".to_string(),
                });
            }
            SeccompTier::NetworkClient => {
                // Allow AF_UNIX (1), AF_INET (2), AF_INET6 (10); block AF_NETLINK (16), AF_PACKET (17), AF_VSOCK (40)
                for (domain_id, label) in [(1u64, "AF_UNIX"), (2, "AF_INET"), (10, "AF_INET6")] {
                    syscalls.push(SeccompSyscallRule {
                        names: vec!["socket".to_string()],
                        action: SeccompAction::Allow,
                        args: vec![SeccompArgConstraint {
                            index: 0,
                            value: domain_id,
                            value_two: 0,
                            op: SeccompCmpOp::EqualTo,
                        }],
                        comment: format!("permit {label} socket creation"),
                    });
                }
                syscalls.push(SeccompSyscallRule {
                    names: NET_SOCKET_IO_ALLOWLIST
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect(),
                    action: SeccompAction::Allow,
                    args: Vec::new(),
                    comment: "network socket connect/send/recv operations".to_string(),
                });
            }
        }

        Self {
            tier,
            default_action: SeccompAction::ErrnoEperm,
            architectures,
            syscalls,
            no_new_privs: true,
        }
    }

    pub fn is_syscall_explicitly_denied(&self, syscall: &str) -> bool {
        self.syscalls.iter().any(|r| {
            matches!(
                r.action,
                SeccompAction::ErrnoEperm | SeccompAction::ErrnoEacces | SeccompAction::KillProcess
            ) && r.names.iter().any(|n| n == syscall)
        })
    }

    pub fn allows_inet_sockets(&self) -> bool {
        self.syscalls.iter().any(|r| {
            r.action == SeccompAction::Allow
                && r.names.iter().any(|n| n == "socket")
                && (r.args.is_empty() || r.args.iter().any(|a| a.index == 0 && (a.value == 2 || a.value == 10)))
        })
    }

    /// Exports an OCI Runtime Specification (`config.json` -> `linux.seccomp`) compatible JSON document.
    pub fn to_oci_seccomp_json(&self) -> serde_json::Value {
        let arches: Vec<&str> = self
            .architectures
            .iter()
            .map(|a| a.oci_name())
            .collect();
        let rules_json: Vec<serde_json::Value> = self
            .syscalls
            .iter()
            .map(|rule| {
                let mut obj = serde_json::Map::new();
                obj.insert("names".to_string(), serde_json::json!(rule.names));
                obj.insert(
                    "action".to_string(),
                    serde_json::Value::String(rule.action.oci_name().to_string()),
                );
                if let Some(errno) = rule.action.errno_ret() {
                    obj.insert("errnoRet".to_string(), serde_json::json!(errno));
                }
                if !rule.args.is_empty() {
                    let args_arr: Vec<serde_json::Value> = rule
                        .args
                        .iter()
                        .map(|a| {
                            serde_json::json!({
                                "index": a.index,
                                "value": a.value,
                                "valueTwo": a.value_two,
                                "op": a.op.oci_name(),
                            })
                        })
                        .collect();
                    obj.insert("args".to_string(), serde_json::Value::Array(args_arr));
                }
                obj.insert(
                    "comment".to_string(),
                    serde_json::Value::String(rule.comment.clone()),
                );
                serde_json::Value::Object(obj)
            })
            .collect();

        serde_json::json!({
            "defaultAction": self.default_action.oci_name(),
            "defaultErrnoRet": self.default_action.errno_ret().unwrap_or(1),
            "architectures": arches,
            "syscalls": rules_json,
        })
    }
}
