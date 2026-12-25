use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors raised when an agent tool attempts to access paths outside confined workspace roots or inside secret zones.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize)]
pub enum PathGuardError {
    #[error("path cannot be empty or contain NUL bytes")]
    InvalidPathEncoding,

    #[error("relative path `{path}` escapes workspace root via `..` traversal")]
    ParentTraversalEscape { path: String },

    #[error("normalized path `{resolved}` falls outside allowed workspace roots")]
    OutsideAllowedRoots { resolved: String },

    #[error("path `{resolved}` matches protected credential/hook pattern `{pattern}`")]
    ProtectedPathBlocked {
        resolved: String,
        pattern: &'static str,
    },

    #[error("symlink escape detected at `{path}` resolving outside confined workspace")]
    SymlinkEscape { path: String },
}

/// Filesystem operation mode used to apply read vs write confinement policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FsOperationKind {
    Read,
    Write,
    Delete,
    Execute,
}

const PROTECTED_READ_WRITE_SEGMENTS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    "shadow",
    "gshadow",
    "sudoers",
];

const PROTECTED_WRITE_RELATIVE_SUFFIXES: &[&str] = &[
    ".git/hooks",
    ".git/config",
    ".bashrc",
    ".bash_profile",
    ".zshrc",
    ".profile",
    "authorized_keys",
];

/// Zero-trust workspace path confinement and credential-directory guard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathConfinementGuard {
    allowed_roots: Vec<PathBuf>,
    allow_system_readonly: bool,
}

impl PathConfinementGuard {
    pub fn new(allowed_roots: Vec<PathBuf>) -> Self {
        let normalized_roots = allowed_roots
            .into_iter()
            .filter_map(|p| lexical_normalize_absolute(&p).ok())
            .collect();
        Self {
            allowed_roots: normalized_roots,
            allow_system_readonly: false,
        }
    }

    pub fn with_system_readonly(mut self, allow: bool) -> Self {
        self.allow_system_readonly = allow;
        self
    }

    pub fn allowed_roots(&self) -> &[PathBuf] {
        &self.allowed_roots
    }

    /// Normalizes `raw_path` relative to `cwd` and verifies confinement and protected-file rules.
    pub fn validate_path(
        &self,
        raw_path: &str,
        cwd: &Path,
        op: FsOperationKind,
    ) -> Result<PathBuf, PathGuardError> {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(PathGuardError::InvalidPathEncoding);
        }

        let candidate = Path::new(trimmed);
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            cwd.join(candidate)
        };

        let normalized = lexical_normalize_absolute(&joined)?;
        let normalized_str = normalized.to_string_lossy().to_string();

        check_protected_segments(&normalized, &normalized_str, op)?;

        let in_allowed_root = self
            .allowed_roots
            .iter()
            .any(|root| normalized.starts_with(root));

        let system_ro_ok = self.allow_system_readonly
            && op == FsOperationKind::Read
            && (normalized.starts_with("/usr")
                || normalized.starts_with("/lib")
                || normalized.starts_with("/bin"));

        if !in_allowed_root && !system_ro_ok {
            return Err(PathGuardError::OutsideAllowedRoots {
                resolved: normalized_str,
            });
        }

        // If any prefix of the path exists on disk, verify real canonical symlink target stays confined.
        if let Some(real_target) = resolve_existing_prefix_canonical(&normalized) {
            let real_str = real_target.to_string_lossy().to_string();
            check_protected_segments(&real_target, &real_str, op)?;
            let real_in_root = self
                .allowed_roots
                .iter()
                .any(|root| {
                    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
                    real_target.starts_with(&canonical_root) || real_target.starts_with(root)
                });
            if !real_in_root && !system_ro_ok {
                return Err(PathGuardError::SymlinkEscape { path: real_str });
            }
        }

        Ok(normalized)
    }
}

/// Performs purely lexical normalization of an absolute path, rejecting traversal above `/`.
pub fn lexical_normalize_absolute(path: &Path) -> Result<PathBuf, PathGuardError> {
    if !path.is_absolute() {
        return Err(PathGuardError::ParentTraversalEscape {
            path: path.to_string_lossy().to_string(),
        });
    }
    let mut stack: Vec<std::ffi::OsString> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::RootDir | Component::Prefix(_) => {}
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return Err(PathGuardError::ParentTraversalEscape {
                        path: path.to_string_lossy().to_string(),
                    });
                }
            }
            Component::Normal(seg) => stack.push(seg.to_os_string()),
        }
    }
    let mut out = PathBuf::from("/");
    for seg in stack {
        out.push(seg);
    }
    Ok(out)
}

fn check_protected_segments(
    path: &Path,
    path_str: &str,
    op: FsOperationKind,
) -> Result<(), PathGuardError> {
    if path_str.starts_with("/proc/") && path_str.ends_with("/environ") {
        return Err(PathGuardError::ProtectedPathBlocked {
            resolved: path_str.to_string(),
            pattern: "/proc/*/environ",
        });
    }
    for comp in path.components() {
        if let Component::Normal(os) = comp
            && let Some(seg) = os.to_str()
        {
            for &blocked in PROTECTED_READ_WRITE_SEGMENTS {
                if seg.eq_ignore_ascii_case(blocked) {
                    return Err(PathGuardError::ProtectedPathBlocked {
                        resolved: path_str.to_string(),
                        pattern: blocked,
                    });
                }
            }
        }
    }
    if matches!(
        op,
        FsOperationKind::Write | FsOperationKind::Delete | FsOperationKind::Execute
    ) {
        for &suffix in PROTECTED_WRITE_RELATIVE_SUFFIXES {
            if path_str.ends_with(suffix) || path_str.contains(&format!("{suffix}/")) {
                return Err(PathGuardError::ProtectedPathBlocked {
                    resolved: path_str.to_string(),
                    pattern: suffix,
                });
            }
        }
    }
    Ok(())
}

fn resolve_existing_prefix_canonical(normalized: &Path) -> Option<PathBuf> {
    let mut cursor = normalized;
    let mut trailing = Vec::new();
    while !cursor.exists() {
        let name = cursor.file_name()?;
        trailing.push(name.to_os_string());
        cursor = cursor.parent()?;
    }
    let mut canonical = std::fs::canonicalize(cursor).ok()?;
    for seg in trailing.into_iter().rev() {
        canonical.push(seg);
    }
    Some(canonical)
}
