use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::path_guard::{PathGuardError, lexical_normalize_absolute};

/// Target Linux Landlock LSM ABI revision (`1..=5`), governing supported filesystem & TCP port rights.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum LandlockAbiVersion {
    V1 = 1,
    V2 = 2,
    V3 = 3,
    V4 = 4,
    V5 = 5,
}

impl LandlockAbiVersion {
    /// Bitmask of `LANDLOCK_ACCESS_FS_*` flags supported by this kernel ABI revision.
    pub const fn supported_fs_mask(self) -> u32 {
        match self {
            Self::V1 => (1 << 13) - 1, // bits 0..=12
            Self::V2 => (1 << 14) - 1, // + REFER (bit 13)
            Self::V3 | Self::V4 => (1 << 15) - 1, // + TRUNCATE (bit 14)
            Self::V5 => (1 << 16) - 1, // + IOCTL_DEV (bit 15)
        }
    }

    pub const fn supports_tcp_net_rules(self) -> bool {
        matches!(self, Self::V4 | Self::V5)
    }
}

/// Bitflag wrapper matching Linux `uapi/linux/landlock.h` `LANDLOCK_ACCESS_FS_*` constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct LandlockFsAccess(pub u32);

impl LandlockFsAccess {
    pub const EXECUTE: Self = Self(1 << 0);
    pub const WRITE_FILE: Self = Self(1 << 1);
    pub const READ_FILE: Self = Self(1 << 2);
    pub const READ_DIR: Self = Self(1 << 3);
    pub const REMOVE_DIR: Self = Self(1 << 4);
    pub const REMOVE_FILE: Self = Self(1 << 5);
    pub const MAKE_CHAR: Self = Self(1 << 6);
    pub const MAKE_DIR: Self = Self(1 << 7);
    pub const MAKE_REG: Self = Self(1 << 8);
    pub const MAKE_SOCK: Self = Self(1 << 9);
    pub const MAKE_FIFO: Self = Self(1 << 10);
    pub const MAKE_BLOCK: Self = Self(1 << 11);
    pub const MAKE_SYM: Self = Self(1 << 12);
    pub const REFER: Self = Self(1 << 13);
    pub const TRUNCATE: Self = Self(1 << 14);
    pub const IOCTL_DEV: Self = Self(1 << 15);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn read_only() -> Self {
        Self(Self::READ_FILE.0 | Self::READ_DIR.0)
    }

    pub const fn read_execute() -> Self {
        Self(Self::READ_FILE.0 | Self::READ_DIR.0 | Self::EXECUTE.0)
    }

    pub const fn workspace_read_write() -> Self {
        Self(
            Self::READ_FILE.0
                | Self::READ_DIR.0
                | Self::WRITE_FILE.0
                | Self::EXECUTE.0
                | Self::REMOVE_DIR.0
                | Self::REMOVE_FILE.0
                | Self::MAKE_DIR.0
                | Self::MAKE_REG.0
                | Self::MAKE_SYM.0
                | Self::REFER.0
                | Self::TRUNCATE.0,
        )
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn clamp_to_abi(self, abi: LandlockAbiVersion) -> Self {
        Self(self.0 & abi.supported_fs_mask())
    }

    pub const fn contains(self, flag: Self) -> bool {
        (self.0 & flag.0) == flag.0
    }

    pub fn flag_names(self) -> Vec<&'static str> {
        let table = [
            (Self::EXECUTE, "execute"),
            (Self::WRITE_FILE, "write_file"),
            (Self::READ_FILE, "read_file"),
            (Self::READ_DIR, "read_dir"),
            (Self::REMOVE_DIR, "remove_dir"),
            (Self::REMOVE_FILE, "remove_file"),
            (Self::MAKE_CHAR, "make_char"),
            (Self::MAKE_DIR, "make_dir"),
            (Self::MAKE_REG, "make_reg"),
            (Self::MAKE_SOCK, "make_sock"),
            (Self::MAKE_FIFO, "make_fifo"),
            (Self::MAKE_BLOCK, "make_block"),
            (Self::MAKE_SYM, "make_sym"),
            (Self::REFER, "refer"),
            (Self::TRUNCATE, "truncate"),
            (Self::IOCTL_DEV, "ioctl_dev"),
        ];
        table
            .into_iter()
            .filter_map(|(bit, name)| self.contains(bit).then_some(name))
            .collect()
    }
}

/// Landlock ABI v4+ TCP port rule (`LANDLOCK_ACCESS_NET_BIND_TCP` / `LANDLOCK_ACCESS_NET_CONNECT_TCP`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LandlockTcpPortRule {
    pub port: u16,
    pub allow_bind: bool,
    pub allow_connect: bool,
}

/// Path-beneath filesystem rule inside a Landlock ruleset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandlockPathBeneathRule {
    pub path: PathBuf,
    pub access: LandlockFsAccess,
}

/// Synthesized Linux Landlock LSM ruleset confining filesystem hierarchies and TCP bind/connect ports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandlockRulesetProfile {
    pub target_abi: LandlockAbiVersion,
    pub handled_fs_access: LandlockFsAccess,
    pub handle_tcp_bind: bool,
    pub handle_tcp_connect: bool,
    path_rules: BTreeMap<PathBuf, LandlockFsAccess>,
    tcp_rules: BTreeMap<u16, LandlockTcpPortRule>,
}

impl LandlockRulesetProfile {
    pub fn strict_for_workspace(
        abi: LandlockAbiVersion,
        workspace_dir: &Path,
        writable_workspace: bool,
    ) -> Result<Self, PathGuardError> {
        let ws = lexical_normalize_absolute(workspace_dir)?;
        let mut profile = Self {
            target_abi: abi,
            handled_fs_access: LandlockFsAccess(abi.supported_fs_mask()),
            handle_tcp_bind: abi.supports_tcp_net_rules(),
            handle_tcp_connect: abi.supports_tcp_net_rules(),
            path_rules: BTreeMap::new(),
            tcp_rules: BTreeMap::new(),
        };

        // System shared libraries & executables: read + execute only
        for ro_exec in ["/usr", "/bin", "/lib", "/lib64"] {
            profile.add_path_rule(Path::new(ro_exec), LandlockFsAccess::read_execute())?;
        }
        for ro_data in ["/etc/ssl/certs", "/etc/ca-certificates"] {
            profile.add_path_rule(Path::new(ro_data), LandlockFsAccess::read_only())?;
        }
        profile.add_path_rule(Path::new("/tmp"), LandlockFsAccess::workspace_read_write())?;

        let ws_rights = if writable_workspace {
            LandlockFsAccess::workspace_read_write()
        } else {
            LandlockFsAccess::read_only()
        };
        profile.add_path_rule(&ws, ws_rights)?;
        Ok(profile)
    }

    pub fn add_path_rule(
        &mut self,
        path: &Path,
        access: LandlockFsAccess,
    ) -> Result<(), PathGuardError> {
        let norm = lexical_normalize_absolute(path)?;
        let clamped = access.clamp_to_abi(self.target_abi);
        self.path_rules
            .entry(norm)
            .and_modify(|existing| *existing = existing.union(clamped))
            .or_insert(clamped);
        Ok(())
    }

    pub fn allow_outbound_tcp_port(&mut self, port: u16) {
        if !self.target_abi.supports_tcp_net_rules() {
            return;
        }
        self.tcp_rules
            .entry(port)
            .and_modify(|r| r.allow_connect = true)
            .or_insert(LandlockTcpPortRule {
                port,
                allow_bind: false,
                allow_connect: true,
            });
    }

    pub fn allow_local_bind_tcp_port(&mut self, port: u16) {
        if !self.target_abi.supports_tcp_net_rules() {
            return;
        }
        self.tcp_rules
            .entry(port)
            .and_modify(|r| r.allow_bind = true)
            .or_insert(LandlockTcpPortRule {
                port,
                allow_bind: true,
                allow_connect: false,
            });
    }

    pub fn revoke_all_tcp_ports(&mut self) {
        self.tcp_rules.clear();
    }

    /// Simulates Landlock hierarchical path-beneath check: returns effective `LandlockFsAccess` granted to `candidate_path`.
    pub fn effective_fs_access(&self, candidate_path: &Path) -> Result<LandlockFsAccess, PathGuardError> {
        let norm = lexical_normalize_absolute(candidate_path)?;
        let mut granted = LandlockFsAccess::empty();
        for (rule_path, access) in &self.path_rules {
            if norm.starts_with(rule_path) {
                granted = granted.union(*access);
            }
        }
        Ok(granted)
    }

    pub fn permits_tcp_connect(&self, port: u16) -> bool {
        if !self.handle_tcp_connect {
            return true;
        }
        self.tcp_rules
            .get(&port)
            .is_some_and(|r| r.allow_connect)
    }

    pub fn path_rules(&self) -> Vec<LandlockPathBeneathRule> {
        self.path_rules
            .iter()
            .map(|(p, a)| LandlockPathBeneathRule {
                path: p.clone(),
                access: *a,
            })
            .collect()
    }

    pub fn tcp_rules(&self) -> Vec<LandlockTcpPortRule> {
        self.tcp_rules.values().copied().collect()
    }

    pub fn to_policy_json(&self) -> serde_json::Value {
        let paths: Vec<serde_json::Value> = self
            .path_rules
            .iter()
            .map(|(p, a)| {
                serde_json::json!({
                    "path": p.to_string_lossy(),
                    "rights": a.flag_names(),
                    "mask": a.0,
                })
            })
            .collect();
        let tcp: Vec<serde_json::Value> = self
            .tcp_rules
            .values()
            .map(|r| {
                serde_json::json!({
                    "port": r.port,
                    "bind": r.allow_bind,
                    "connect": r.allow_connect,
                })
            })
            .collect();
        serde_json::json!({
            "abi_version": self.target_abi as u8,
            "handled_fs_mask": self.handled_fs_access.0,
            "handle_tcp_bind": self.handle_tcp_bind,
            "handle_tcp_connect": self.handle_tcp_connect,
            "path_beneath": paths,
            "net_tcp": tcp,
        })
    }
}
