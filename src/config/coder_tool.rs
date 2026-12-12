use std::path::{Path, PathBuf};

use super::{AcpCoderConfig, agent_home, expand_tilde};

/// Only built-in command names may use AA's private installations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CoderTool {
    Codex,
    CodexAcp,
    Agy,
}

impl CoderTool {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::CodexAcp => "codex-acp",
            Self::Agy => "agy",
        }
    }

    pub(crate) fn configured(self, cfg: &AcpCoderConfig) -> &str {
        match self {
            Self::Codex => &cfg.codex_bin,
            Self::CodexAcp => cfg.codex_acp_bin.trim(),
            Self::Agy => &cfg.agy_bin,
        }
    }

    pub(crate) fn managed_path(self) -> PathBuf {
        let name = match self {
            Self::CodexAcp => "codex-acp.mjs",
            _ => self.name(),
        };
        agent_home().join("deps/bin").join(name)
    }

    // Resolve before switching to a task worktree. A broken installation must
    // be diagnosed, not silently replaced or retried through a different backend.
    pub(crate) fn resolve(self, cfg: &AcpCoderConfig) -> Option<PathBuf> {
        let name = self.configured(cfg);
        if name.is_empty() {
            return None;
        }
        let present = |path: &PathBuf| path.try_exists().unwrap_or(true);
        if name.contains('/') {
            let path = std::path::absolute(expand_tilde(Path::new(name))).ok()?;
            // A missing explicit CLI must still refer to the launch directory,
            // never to a similarly named file in a task's worktree.
            return (self != Self::CodexAcp || present(&path)).then_some(path);
        }
        std::env::var_os("PATH")
            .as_deref()
            .into_iter()
            .flat_map(std::env::split_paths)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(name))
            .chain((name == self.name()).then(|| self.managed_path()))
            .find(present)
    }
}
