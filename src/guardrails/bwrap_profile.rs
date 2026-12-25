use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::path_guard::{PathGuardError, lexical_normalize_absolute};

/// Errors produced while synthesizing or validating a Bubblewrap (`bwrap`) sandbox profile.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize)]
pub enum BwrapProfileError {
    #[error(transparent)]
    Path(#[from] PathGuardError),

    #[error("refusing to grant read-write mount to critical system root `{dest}`")]
    CriticalSystemRootWritable { dest: String },

    #[error("environment variable `{name}` is blocked from passing into sandboxed child")]
    BlockedEnvironmentVar { name: String },
}

/// Mount directive inside a synthesized Bubblewrap (`bwrap`) execution profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BwrapMountRule {
    ReadOnlyBind { src: PathBuf, dest: PathBuf },
    ReadWriteBind { src: PathBuf, dest: PathBuf },
    Tmpfs { dest: PathBuf, size_bytes: Option<u64> },
    Proc { dest: PathBuf },
    Dev { dest: PathBuf },
    MaskWithDevNull { dest: PathBuf },
}

/// Linux namespace isolation flags applied by `bwrap`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BwrapNamespaceFlags {
    pub unshare_user: bool,
    pub unshare_ipc: bool,
    pub unshare_pid: bool,
    pub unshare_net: bool,
    pub unshare_uts: bool,
    pub unshare_cgroup: bool,
    pub die_with_parent: bool,
    pub new_session: bool,
}

impl Default for BwrapNamespaceFlags {
    fn default() -> Self {
        Self {
            unshare_user: true,
            unshare_ipc: true,
            unshare_pid: true,
            unshare_net: true,
            unshare_uts: true,
            unshare_cgroup: true,
            die_with_parent: true,
            new_session: true,
        }
    }
}

const BLOCKED_INHERITED_ENV: &[&str] = &[
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "DYLD_INSERT_LIBRARIES",
    "BASH_ENV",
    "ENV",
    "PROMPT_COMMAND",
];

/// Declarative Bubblewrap (`bwrap`) Linux sandbox profile builder generating hardened argv vectors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BwrapSandboxProfile {
    pub bwrap_binary: PathBuf,
    pub namespaces: BwrapNamespaceFlags,
    pub mounts: Vec<BwrapMountRule>,
    pub clear_env: bool,
    pub env_vars: BTreeMap<String, String>,
    pub unset_vars: BTreeSet<String>,
    pub chdir: PathBuf,
    pub hostname: String,
    pub cap_drop_all: bool,
}

impl BwrapSandboxProfile {
    /// Creates a strict zero-trust baseline `bwrap` profile with isolated namespaces, read-only `/usr`/`/lib`/`/bin`,
    /// ephemeral `/tmp`, empty environment (`--clearenv`), and no network access (`unshare_net = true`).
    pub fn strict_baseline(workspace_dir: &Path, user_home: Option<&Path>) -> Result<Self, BwrapProfileError> {
        let ws = lexical_normalize_absolute(workspace_dir)?;
        let mounts = vec![
            BwrapMountRule::ReadOnlyBind {
                src: PathBuf::from("/usr"),
                dest: PathBuf::from("/usr"),
            },
            BwrapMountRule::ReadOnlyBind {
                src: PathBuf::from("/bin"),
                dest: PathBuf::from("/bin"),
            },
            BwrapMountRule::ReadOnlyBind {
                src: PathBuf::from("/lib"),
                dest: PathBuf::from("/lib"),
            },
            BwrapMountRule::ReadOnlyBind {
                src: PathBuf::from("/lib64"),
                dest: PathBuf::from("/lib64"),
            },
            BwrapMountRule::ReadOnlyBind {
                src: PathBuf::from("/etc/ssl/certs"),
                dest: PathBuf::from("/etc/ssl/certs"),
            },
            BwrapMountRule::ReadOnlyBind {
                src: PathBuf::from("/etc/ca-certificates"),
                dest: PathBuf::from("/etc/ca-certificates"),
            },
            BwrapMountRule::Proc {
                dest: PathBuf::from("/proc"),
            },
            BwrapMountRule::Dev {
                dest: PathBuf::from("/dev"),
            },
            BwrapMountRule::Tmpfs {
                dest: PathBuf::from("/tmp"),
                size_bytes: Some(256 * 1024 * 1024),
            },
        ];

        let mut env_vars = BTreeMap::new();
        env_vars.insert(
            "PATH".to_string(),
            "/usr/local/bin:/usr/bin:/bin".to_string(),
        );
        env_vars.insert("HOME".to_string(), "/tmp".to_string());
        env_vars.insert("LANG".to_string(), "C.UTF-8".to_string());

        let mut profile = Self {
            bwrap_binary: PathBuf::from("bwrap"),
            namespaces: BwrapNamespaceFlags::default(),
            mounts,
            clear_env: true,
            env_vars,
            unset_vars: BTreeSet::new(),
            chdir: ws.clone(),
            hostname: "aumn-sandbox".to_string(),
            cap_drop_all: true,
        };

        // Mask workspace `.git/hooks` and `.env` even when workspace is mounted
        profile.add_readonly_mount(&ws, &ws)?;
        profile.mask_workspace_secrets(&ws);
        if let Some(home) = user_home
            && let Ok(norm_home) = lexical_normalize_absolute(home)
        {
            profile.mask_user_home_credentials(&norm_home);
        }
        Ok(profile)
    }

    /// Promotes `workspace_dir` from read-only to read-write while keeping `.git/hooks` and `.env` masked read-only!
    pub fn grant_workspace_read_write(&mut self, workspace_dir: &Path) -> Result<(), BwrapProfileError> {
        let ws = lexical_normalize_absolute(workspace_dir)?;
        reject_if_critical_root(&ws)?;
        self.mounts.retain(|m| {
            !matches!(
                m,
                BwrapMountRule::ReadOnlyBind { dest, .. } | BwrapMountRule::ReadWriteBind { dest, .. }
                if dest == &ws
            )
        });
        self.mounts.push(BwrapMountRule::ReadWriteBind {
            src: ws.clone(),
            dest: ws.clone(),
        });
        self.mask_workspace_secrets(&ws);
        Ok(())
    }

    pub fn add_readonly_mount(&mut self, src: &Path, dest: &Path) -> Result<(), BwrapProfileError> {
        let norm_src = lexical_normalize_absolute(src)?;
        let norm_dest = lexical_normalize_absolute(dest)?;
        self.mounts.push(BwrapMountRule::ReadOnlyBind {
            src: norm_src,
            dest: norm_dest,
        });
        Ok(())
    }

    /// Enables outbound network namespace sharing (`--share-net`) and binds `/etc/resolv.conf` read-only.
    pub fn enable_network_egress(&mut self) {
        self.namespaces.unshare_net = false;
        let resolv = PathBuf::from("/etc/resolv.conf");
        let already = self.mounts.iter().any(|m| {
            matches!(m, BwrapMountRule::ReadOnlyBind { dest, .. } if dest == &resolv)
        });
        if !already {
            self.mounts.push(BwrapMountRule::ReadOnlyBind {
                src: resolv.clone(),
                dest: resolv,
            });
        }
    }

    pub fn set_env(&mut self, name: impl Into<String>, value: impl Into<String>) -> Result<(), BwrapProfileError> {
        let key = name.into();
        if BLOCKED_INHERITED_ENV
            .iter()
            .any(|b| key.eq_ignore_ascii_case(b))
        {
            return Err(BwrapProfileError::BlockedEnvironmentVar { name: key });
        }
        self.env_vars.insert(key, value.into());
        Ok(())
    }

    fn mask_workspace_secrets(&mut self, ws: &Path) {
        for rel in [".env", ".env.local", ".env.production"] {
            self.mounts.push(BwrapMountRule::MaskWithDevNull {
                dest: ws.join(rel),
            });
        }
        self.mounts.push(BwrapMountRule::Tmpfs {
            dest: ws.join(".git/hooks"),
            size_bytes: Some(64 * 1024),
        });
    }

    fn mask_user_home_credentials(&mut self, home: &Path) {
        for secret_dir in [".ssh", ".aws", ".gnupg", ".kube", ".config/gh", ".docker"] {
            self.mounts.push(BwrapMountRule::Tmpfs {
                dest: home.join(secret_dir),
                size_bytes: Some(4096),
            });
        }
    }

    /// Compiles the profile plus child `command_argv` into the exact `bwrap` CLI argument vector (no shell interpolation!).
    pub fn to_command_argv(&self, command_argv: &[String]) -> Vec<String> {
        let mut args = Vec::new();

        if self.namespaces.unshare_user
            && self.namespaces.unshare_ipc
            && self.namespaces.unshare_pid
            && self.namespaces.unshare_net
            && self.namespaces.unshare_uts
            && self.namespaces.unshare_cgroup
        {
            args.push("--unshare-all".to_string());
        } else {
            if self.namespaces.unshare_user {
                args.push("--unshare-user-try".to_string());
            }
            if self.namespaces.unshare_ipc {
                args.push("--unshare-ipc".to_string());
            }
            if self.namespaces.unshare_pid {
                args.push("--unshare-pid".to_string());
            }
            if self.namespaces.unshare_net {
                args.push("--unshare-net".to_string());
            } else {
                args.push("--share-net".to_string());
            }
            if self.namespaces.unshare_uts {
                args.push("--unshare-uts".to_string());
            }
            if self.namespaces.unshare_cgroup {
                args.push("--unshare-cgroup-try".to_string());
            }
        }

        if self.namespaces.die_with_parent {
            args.push("--die-with-parent".to_string());
        }
        if self.namespaces.new_session {
            args.push("--new-session".to_string());
        }
        if self.cap_drop_all {
            args.push("--cap-drop".to_string());
            args.push("ALL".to_string());
        }
        if !self.hostname.is_empty() && self.namespaces.unshare_uts {
            args.push("--hostname".to_string());
            args.push(self.hostname.clone());
        }

        for mount in &self.mounts {
            match mount {
                BwrapMountRule::ReadOnlyBind { src, dest } => {
                    args.push("--ro-bind-try".to_string());
                    args.push(src.to_string_lossy().to_string());
                    args.push(dest.to_string_lossy().to_string());
                }
                BwrapMountRule::ReadWriteBind { src, dest } => {
                    args.push("--bind".to_string());
                    args.push(src.to_string_lossy().to_string());
                    args.push(dest.to_string_lossy().to_string());
                }
                BwrapMountRule::Tmpfs { dest, size_bytes } => {
                    if let Some(sz) = size_bytes {
                        args.push("--size".to_string());
                        args.push(sz.to_string());
                    }
                    args.push("--tmpfs".to_string());
                    args.push(dest.to_string_lossy().to_string());
                }
                BwrapMountRule::Proc { dest } => {
                    args.push("--proc".to_string());
                    args.push(dest.to_string_lossy().to_string());
                }
                BwrapMountRule::Dev { dest } => {
                    args.push("--dev".to_string());
                    args.push(dest.to_string_lossy().to_string());
                }
                BwrapMountRule::MaskWithDevNull { dest } => {
                    args.push("--ro-bind-try".to_string());
                    args.push("/dev/null".to_string());
                    args.push(dest.to_string_lossy().to_string());
                }
            }
        }

        if self.clear_env {
            args.push("--clearenv".to_string());
        }
        for unset in &self.unset_vars {
            args.push("--unsetenv".to_string());
            args.push(unset.clone());
        }
        for (k, v) in &self.env_vars {
            args.push("--setenv".to_string());
            args.push(k.clone());
            args.push(v.clone());
        }

        args.push("--chdir".to_string());
        args.push(self.chdir.to_string_lossy().to_string());
        args.push("--".to_string());
        args.extend(command_argv.iter().cloned());
        args
    }
}

fn reject_if_critical_root(path: &Path) -> Result<(), BwrapProfileError> {
    let s = path.to_string_lossy();
    if matches!(
        s.as_ref(),
        "/" | "/usr" | "/bin" | "/sbin" | "/lib" | "/lib64" | "/etc" | "/proc" | "/sys" | "/dev" | "/boot" | "/root"
    ) {
        return Err(BwrapProfileError::CriticalSystemRootWritable {
            dest: s.to_string(),
        });
    }
    Ok(())
}
