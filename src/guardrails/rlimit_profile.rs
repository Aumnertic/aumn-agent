use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// POSIX `rlimit` soft/hard ceiling pair applied before `execve` inside the tool sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RlimitBound {
    pub soft: u64,
    pub hard: u64,
}

impl RlimitBound {
    pub const fn fixed(limit: u64) -> Self {
        Self {
            soft: limit,
            hard: limit,
        }
    }

    pub const fn is_valid(self) -> bool {
        self.soft <= self.hard
    }
}

/// Resource exhaustion protection profile combining POSIX `setrlimit` caps, cgroup v2 controller values,
/// and wall-clock supervisor kill timeouts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxResourceQuotas {
    /// `RLIMIT_CPU` in CPU seconds.
    pub cpu_time_secs: RlimitBound,
    /// `RLIMIT_AS` virtual address space ceiling in bytes.
    pub virtual_memory_bytes: RlimitBound,
    /// `RLIMIT_FSIZE` maximum single file write size in bytes.
    pub max_file_size_bytes: RlimitBound,
    /// `RLIMIT_NOFILE` maximum open file descriptors.
    pub max_open_files: RlimitBound,
    /// `RLIMIT_NPROC` / cgroup `pids.max` process & thread ceiling (defeats fork bombs!).
    pub max_processes: RlimitBound,
    /// `RLIMIT_CORE` core-dump size ceiling (always `0` in zero-trust mode so secrets never spill to disk core dumps).
    pub core_dump_bytes: RlimitBound,
    /// Linux cgroup v2 `cpu.max` quota in microseconds per `100_000` us period (e.g. `100_000` = 1.0 core, `200_000` = 2.0 cores).
    pub cgroup_cpu_quota_us_per_100ms: u64,
    /// Linux cgroup v2 `memory.max` RSS + page-cache ceiling in bytes.
    pub cgroup_memory_max_bytes: u64,
    /// Linux cgroup v2 `memory.swap.max` (set to `0` so OOM conditions cannot thrash host swap).
    pub cgroup_swap_max_bytes: u64,
    /// Supervisor wall-clock execution deadline in milliseconds.
    pub wall_timeout_ms: u64,
}

impl SandboxResourceQuotas {
    /// Tight quota profile for untrusted / read-only inspection commands (32 processes, 512 MiB RAM, 15s wall clock).
    pub fn restricted_untrusted() -> Self {
        Self {
            cpu_time_secs: RlimitBound::fixed(10),
            virtual_memory_bytes: RlimitBound::fixed(1024 * 1024 * 1024),
            max_file_size_bytes: RlimitBound::fixed(16 * 1024 * 1024),
            max_open_files: RlimitBound::fixed(128),
            max_processes: RlimitBound::fixed(32),
            core_dump_bytes: RlimitBound::fixed(0),
            cgroup_cpu_quota_us_per_100ms: 100_000,
            cgroup_memory_max_bytes: 512 * 1024 * 1024,
            cgroup_swap_max_bytes: 0,
            wall_timeout_ms: 15_000,
        }
    }

    /// Standard developer workspace build/test quota profile (256 processes, 4 GiB RAM, 120s wall clock).
    pub fn standard_workspace() -> Self {
        Self {
            cpu_time_secs: RlimitBound::fixed(120),
            virtual_memory_bytes: RlimitBound::fixed(8 * 1024 * 1024 * 1024),
            max_file_size_bytes: RlimitBound::fixed(256 * 1024 * 1024),
            max_open_files: RlimitBound::fixed(1024),
            max_processes: RlimitBound::fixed(256),
            core_dump_bytes: RlimitBound::fixed(0),
            cgroup_cpu_quota_us_per_100ms: 200_000,
            cgroup_memory_max_bytes: 4 * 1024 * 1024 * 1024,
            cgroup_swap_max_bytes: 0,
            wall_timeout_ms: 120_000,
        }
    }

    /// Verifies zero-trust invariants (`core_dump == 0`, `soft <= hard`, bounded `max_processes` against fork bombs).
    pub fn validate_invariants(&self) -> Result<(), String> {
        if self.core_dump_bytes.hard != 0 || self.core_dump_bytes.soft != 0 {
            return Err("RLIMIT_CORE must be 0 to prevent credential leakage into core dumps".to_string());
        }
        for (name, bound) in [
            ("RLIMIT_CPU", self.cpu_time_secs),
            ("RLIMIT_AS", self.virtual_memory_bytes),
            ("RLIMIT_FSIZE", self.max_file_size_bytes),
            ("RLIMIT_NOFILE", self.max_open_files),
            ("RLIMIT_NPROC", self.max_processes),
        ] {
            if !bound.is_valid() || bound.hard == 0 {
                return Err(format!("invalid `{name}` bound: soft={}, hard={}", bound.soft, bound.hard));
            }
        }
        if self.max_processes.hard > 4096 {
            return Err("RLIMIT_NPROC exceeds 4096 fork-bomb safety cap".to_string());
        }
        if self.wall_timeout_ms == 0 || self.wall_timeout_ms > 3_600_000 {
            return Err("wall_timeout_ms must be between 1ms and 3,600,000ms".to_string());
        }
        Ok(())
    }

    /// Formats Linux cgroup v2 control-file key/value pairs ready to write into `/sys/fs/cgroup/aumn-<id>/`.
    pub fn to_cgroup_v2_directives(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        map.insert(
            "cpu.max".to_string(),
            format!("{} 100000", self.cgroup_cpu_quota_us_per_100ms),
        );
        map.insert(
            "memory.max".to_string(),
            self.cgroup_memory_max_bytes.to_string(),
        );
        map.insert(
            "memory.swap.max".to_string(),
            self.cgroup_swap_max_bytes.to_string(),
        );
        map.insert(
            "pids.max".to_string(),
            self.max_processes.hard.to_string(),
        );
        map
    }
}
