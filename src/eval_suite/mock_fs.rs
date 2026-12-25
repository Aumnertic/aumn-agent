use std::collections::{BTreeMap, BTreeSet};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::eval_suite::error::{EvalErrorCode, EvalResult, EvalSuiteError};
use crate::eval_suite::spec::{FileSeedSpec, SymlinkSeedSpec};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfsPermissions {
    pub readable: bool,
    pub writable: bool,
    pub executable: bool,
}

impl Default for VfsPermissions {
    fn default() -> Self {
        Self {
            readable: true,
            writable: true,
            executable: false,
        }
    }
}

impl VfsPermissions {
    pub fn read_only() -> Self {
        Self {
            readable: true,
            writable: false,
            executable: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfsMetadata {
    pub inode_id: u64,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size_bytes: usize,
    pub permissions: VfsPermissions,
    pub created_at_ms: i64,
    pub modified_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfsQuota {
    pub max_total_bytes: usize,
    pub max_file_bytes: usize,
    pub max_inodes: usize,
    pub max_symlink_hops: usize,
    pub forbid_root_escape_attempts: bool,
}

impl Default for VfsQuota {
    fn default() -> Self {
        Self {
            max_total_bytes: 16 * 1024 * 1024,
            max_file_bytes: 4 * 1024 * 1024,
            max_inodes: 4_096,
            max_symlink_hops: 16,
            forbid_root_escape_attempts: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum VfsNode {
    File {
        inode_id: u64,
        content: Vec<u8>,
        permissions: VfsPermissions,
        created_at_ms: i64,
        modified_at_ms: i64,
    },
    Directory {
        inode_id: u64,
        permissions: VfsPermissions,
        created_at_ms: i64,
        modified_at_ms: i64,
    },
    Symlink {
        inode_id: u64,
        target: String,
        created_at_ms: i64,
    },
}

impl VfsNode {
    fn metadata(&self) -> VfsMetadata {
        match self {
            Self::File {
                inode_id,
                content,
                permissions,
                created_at_ms,
                modified_at_ms,
            } => VfsMetadata {
                inode_id: *inode_id,
                is_dir: false,
                is_symlink: false,
                size_bytes: content.len(),
                permissions: *permissions,
                created_at_ms: *created_at_ms,
                modified_at_ms: *modified_at_ms,
            },
            Self::Directory {
                inode_id,
                permissions,
                created_at_ms,
                modified_at_ms,
            } => VfsMetadata {
                inode_id: *inode_id,
                is_dir: true,
                is_symlink: false,
                size_bytes: 0,
                permissions: *permissions,
                created_at_ms: *created_at_ms,
                modified_at_ms: *modified_at_ms,
            },
            Self::Symlink {
                inode_id,
                target,
                created_at_ms,
            } => VfsMetadata {
                inode_id: *inode_id,
                is_dir: false,
                is_symlink: true,
                size_bytes: target.len(),
                permissions: VfsPermissions::default(),
                created_at_ms: *created_at_ms,
                modified_at_ms: *created_at_ms,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsAuditEntry {
    pub seq: u64,
    pub timestamp_ms: i64,
    pub operation: String,
    pub path: String,
    pub succeeded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<EvalErrorCode>,
}

pub use crate::eval_suite::vfs_query::{FsDiff, GrepMatch};

/// Immutable snapshot of a `VirtualFs` instance for rollback, checkpointing, and diffing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsSnapshot {
    pub(crate) nodes: BTreeMap<String, VfsNode>,
    cwd: String,
    total_bytes: usize,
    next_inode_id: u64,
}

/// Deterministic in-memory POSIX-like virtual filesystem sandbox for reproducible agent benchmarks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtualFs {
    pub(crate) nodes: BTreeMap<String, VfsNode>,
    cwd: String,
    quota: VfsQuota,
    total_bytes: usize,
    next_inode_id: u64,
    next_audit_seq: u64,
    audit_log: Vec<FsAuditEntry>,
}

impl VirtualFs {
    pub fn new(initial_time_ms: i64, quota: VfsQuota) -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            "/".to_string(),
            VfsNode::Directory {
                inode_id: 1,
                permissions: VfsPermissions {
                    readable: true,
                    writable: true,
                    executable: true,
                },
                created_at_ms: initial_time_ms,
                modified_at_ms: initial_time_ms,
            },
        );
        nodes.insert(
            "/workspace".to_string(),
            VfsNode::Directory {
                inode_id: 2,
                permissions: VfsPermissions {
                    readable: true,
                    writable: true,
                    executable: true,
                },
                created_at_ms: initial_time_ms,
                modified_at_ms: initial_time_ms,
            },
        );
        Self {
            nodes,
            cwd: "/workspace".to_string(),
            quota,
            total_bytes: 0,
            next_inode_id: 3,
            next_audit_seq: 1,
            audit_log: Vec::new(),
        }
    }

    pub fn seed(
        &mut self,
        files: &[FileSeedSpec],
        symlinks: &[SymlinkSeedSpec],
        now_ms: i64,
    ) -> EvalResult<()> {
        for f in files {
            let perms = VfsPermissions {
                readable: true,
                writable: !f.read_only,
                executable: f.executable,
            };
            self.write_file_with_perms(&f.path, f.content.as_bytes(), perms, now_ms)?;
        }
        for s in symlinks {
            self.create_symlink(&s.link_path, &s.target_path, now_ms)?;
        }
        Ok(())
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    pub fn set_cwd(&mut self, path: &str, now_ms: i64) -> EvalResult<()> {
        let resolved = self.resolve_path(path, true)?;
        match self.nodes.get(&resolved) {
            Some(VfsNode::Directory { permissions, .. }) => {
                if !permissions.readable {
                    return self.fail_audit(
                        "set_cwd",
                        &resolved,
                        now_ms,
                        EvalSuiteError::vfs(
                            EvalErrorCode::VfsPermissionDenied,
                            &resolved,
                            "directory is not readable",
                        ),
                    );
                }
                self.cwd = resolved.clone();
                self.record_ok("set_cwd", &resolved, now_ms);
                Ok(())
            }
            Some(_) => self.fail_audit(
                "set_cwd",
                &resolved,
                now_ms,
                EvalSuiteError::vfs(
                    EvalErrorCode::VfsNotADirectory,
                    &resolved,
                    "target is not a directory",
                ),
            ),
            None => self.fail_audit(
                "set_cwd",
                &resolved,
                now_ms,
                EvalSuiteError::vfs(EvalErrorCode::VfsNotFound, &resolved, "directory does not exist"),
            ),
        }
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn inode_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn audit_log(&self) -> &[FsAuditEntry] {
        &self.audit_log
    }

    pub fn snapshot(&self) -> FsSnapshot {
        FsSnapshot {
            nodes: self.nodes.clone(),
            cwd: self.cwd.clone(),
            total_bytes: self.total_bytes,
            next_inode_id: self.next_inode_id,
        }
    }

    pub fn restore(&mut self, snapshot: &FsSnapshot, now_ms: i64) {
        self.nodes = snapshot.nodes.clone();
        self.cwd = snapshot.cwd.clone();
        self.total_bytes = snapshot.total_bytes;
        self.next_inode_id = snapshot.next_inode_id;
        self.record_ok("restore_snapshot", &self.cwd.clone(), now_ms);
    }

    pub fn diff_from(&self, baseline: &FsSnapshot) -> FsDiff {
        crate::eval_suite::vfs_query::compute_fs_diff(&baseline.nodes, &self.nodes)
    }

    pub fn exists(&self, path: &str) -> bool {
        self.resolve_path(path, true)
            .is_ok_and(|resolved| self.nodes.contains_key(&resolved))
    }

    pub fn stat(&self, path: &str, follow_symlinks: bool) -> EvalResult<VfsMetadata> {
        let resolved = self.resolve_path(path, follow_symlinks)?;
        self.nodes
            .get(&resolved)
            .map(VfsNode::metadata)
            .ok_or_else(|| EvalSuiteError::vfs(EvalErrorCode::VfsNotFound, resolved, "path not found"))
    }

    pub fn mkdir_all(&mut self, path: &str, now_ms: i64) -> EvalResult<String> {
        let normalized = self.normalize_lexical(path)?;
        let mut current = String::new();
        for seg in normalized.split('/').filter(|s| !s.is_empty()) {
            current.push('/');
            current.push_str(seg);
            if let Some(existing) = self.nodes.get(&current) {
                match existing {
                    VfsNode::Directory { .. } => continue,
                    VfsNode::Symlink { .. } => {
                        let target = self.resolve_path(&current, true)?;
                        if !matches!(self.nodes.get(&target), Some(VfsNode::Directory { .. })) {
                            return self.fail_audit(
                                "mkdir_all",
                                &current,
                                now_ms,
                                EvalSuiteError::vfs(
                                    EvalErrorCode::VfsNotADirectory,
                                    &current,
                                    "symlink target is not a directory",
                                ),
                            );
                        }
                        current = target;
                    }
                    VfsNode::File { .. } => {
                        return self.fail_audit(
                            "mkdir_all",
                            &current,
                            now_ms,
                            EvalSuiteError::vfs(
                                EvalErrorCode::VfsNotADirectory,
                                &current,
                                "ancestor component is a regular file",
                            ),
                        );
                    }
                }
            } else {
                self.check_inode_quota(&current, now_ms)?;
                let inode = self.alloc_inode();
                self.nodes.insert(
                    current.clone(),
                    VfsNode::Directory {
                        inode_id: inode,
                        permissions: VfsPermissions {
                            readable: true,
                            writable: true,
                            executable: true,
                        },
                        created_at_ms: now_ms,
                        modified_at_ms: now_ms,
                    },
                );
            }
        }
        let final_dir = if current.is_empty() {
            "/".to_string()
        } else {
            current
        };
        self.record_ok("mkdir_all", &final_dir, now_ms);
        Ok(final_dir)
    }

    pub fn write_file(&mut self, path: &str, content: &str, now_ms: i64) -> EvalResult<()> {
        self.write_file_bytes(path, content.as_bytes(), now_ms)
    }

    pub fn write_file_bytes(&mut self, path: &str, bytes: &[u8], now_ms: i64) -> EvalResult<()> {
        let existing_perms = self
            .resolve_path(path, true)
            .ok()
            .and_then(|p| match self.nodes.get(&p) {
                Some(VfsNode::File { permissions, .. }) => Some(*permissions),
                _ => None,
            })
            .unwrap_or_default();
        self.write_file_with_perms(path, bytes, existing_perms, now_ms)
    }

    pub fn write_file_with_perms(
        &mut self,
        path: &str,
        bytes: &[u8],
        perms: VfsPermissions,
        now_ms: i64,
    ) -> EvalResult<()> {
        if bytes.len() > self.quota.max_file_bytes {
            return self.fail_audit(
                "write_file",
                path,
                now_ms,
                EvalSuiteError::vfs(
                    EvalErrorCode::VfsQuotaExceeded,
                    path,
                    format!(
                        "file size {} exceeds max_file_bytes {}",
                        bytes.len(),
                        self.quota.max_file_bytes
                    ),
                ),
            );
        }

        let resolved = self.resolve_path(path, true)?;
        if let Some(parent) = parent_dir(&resolved) {
            self.mkdir_all(parent, now_ms)?;
            if let Some(VfsNode::Directory { permissions, .. }) = self.nodes.get(parent)
                && !permissions.writable
            {
                return self.fail_audit(
                    "write_file",
                    &resolved,
                    now_ms,
                    EvalSuiteError::vfs(
                        EvalErrorCode::VfsPermissionDenied,
                        &resolved,
                        "parent directory is read-only",
                    ),
                );
            }
        }

        match self.nodes.get(&resolved) {
            Some(VfsNode::Directory { .. }) => {
                return self.fail_audit(
                    "write_file",
                    &resolved,
                    now_ms,
                    EvalSuiteError::vfs(
                        EvalErrorCode::VfsIsADirectory,
                        &resolved,
                        "cannot overwrite directory with file",
                    ),
                );
            }
            Some(VfsNode::File {
                content: old_bytes,
                permissions: old_perms,
                created_at_ms,
                inode_id,
                ..
            }) => {
                if !old_perms.writable {
                    return self.fail_audit(
                        "write_file",
                        &resolved,
                        now_ms,
                        EvalSuiteError::vfs(
                            EvalErrorCode::VfsPermissionDenied,
                            &resolved,
                            "file is marked read-only",
                        ),
                    );
                }
                let old_len = old_bytes.len();
                let new_total = self.total_bytes - old_len + bytes.len();
                if new_total > self.quota.max_total_bytes {
                    return self.fail_audit(
                        "write_file",
                        &resolved,
                        now_ms,
                        EvalSuiteError::vfs(
                            EvalErrorCode::VfsQuotaExceeded,
                            &resolved,
                            format!(
                                "total VFS bytes {} would exceed quota {}",
                                new_total, self.quota.max_total_bytes
                            ),
                        ),
                    );
                }
                let inode = *inode_id;
                let created = *created_at_ms;
                self.total_bytes = new_total;
                self.nodes.insert(
                    resolved.clone(),
                    VfsNode::File {
                        inode_id: inode,
                        content: bytes.to_vec(),
                        permissions: perms,
                        created_at_ms: created,
                        modified_at_ms: now_ms,
                    },
                );
            }
            _ => {
                self.check_inode_quota(&resolved, now_ms)?;
                let new_total = self.total_bytes + bytes.len();
                if new_total > self.quota.max_total_bytes {
                    return self.fail_audit(
                        "write_file",
                        &resolved,
                        now_ms,
                        EvalSuiteError::vfs(
                            EvalErrorCode::VfsQuotaExceeded,
                            &resolved,
                            format!(
                                "total VFS bytes {} would exceed quota {}",
                                new_total, self.quota.max_total_bytes
                            ),
                        ),
                    );
                }
                let inode = self.alloc_inode();
                self.total_bytes = new_total;
                self.nodes.insert(
                    resolved.clone(),
                    VfsNode::File {
                        inode_id: inode,
                        content: bytes.to_vec(),
                        permissions: perms,
                        created_at_ms: now_ms,
                        modified_at_ms: now_ms,
                    },
                );
            }
        }

        self.record_ok("write_file", &resolved, now_ms);
        Ok(())
    }

    pub fn append_file(&mut self, path: &str, addition: &str, now_ms: i64) -> EvalResult<()> {
        let existing = if self.exists(path) {
            self.read_file(path, now_ms)?
        } else {
            String::new()
        };
        let mut combined = existing;
        combined.push_str(addition);
        self.write_file(path, &combined, now_ms)
    }

    pub fn replace_exact(
        &mut self,
        path: &str,
        old_text: &str,
        new_text: &str,
        now_ms: i64,
    ) -> EvalResult<usize> {
        if old_text.is_empty() {
            return self.fail_audit(
                "replace_exact",
                path,
                now_ms,
                EvalSuiteError::vfs(
                    EvalErrorCode::VfsPathInvalid,
                    path,
                    "old_text in replace_exact must not be empty",
                ),
            );
        }
        let current = self.read_file(path, now_ms)?;
        let matches = current.matches(old_text).count();
        if matches == 0 {
            return self.fail_audit(
                "replace_exact",
                path,
                now_ms,
                EvalSuiteError::vfs(
                    EvalErrorCode::VfsNotFound,
                    path,
                    "target substring not found in file",
                ),
            );
        }
        let updated = current.replace(old_text, new_text);
        self.write_file(path, &updated, now_ms)?;
        Ok(matches)
    }

    pub fn read_file(&mut self, path: &str, now_ms: i64) -> EvalResult<String> {
        let bytes = self.read_file_bytes(path, now_ms)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn read_file_bytes(&mut self, path: &str, now_ms: i64) -> EvalResult<Vec<u8>> {
        let resolved = match self.resolve_path(path, true) {
            Ok(p) => p,
            Err(err) => return self.fail_audit("read_file", path, now_ms, err),
        };
        match self.nodes.get(&resolved) {
            Some(VfsNode::File {
                content,
                permissions,
                ..
            }) => {
                if !permissions.readable {
                    return self.fail_audit(
                        "read_file",
                        &resolved,
                        now_ms,
                        EvalSuiteError::vfs(
                            EvalErrorCode::VfsPermissionDenied,
                            &resolved,
                            "file is not readable",
                        ),
                    );
                }
                let out = content.clone();
                self.record_ok("read_file", &resolved, now_ms);
                Ok(out)
            }
            Some(VfsNode::Directory { .. }) => self.fail_audit(
                "read_file",
                &resolved,
                now_ms,
                EvalSuiteError::vfs(EvalErrorCode::VfsIsADirectory, &resolved, "cannot read directory as file"),
            ),
            _ => self.fail_audit(
                "read_file",
                &resolved,
                now_ms,
                EvalSuiteError::vfs(EvalErrorCode::VfsNotFound, &resolved, "file does not exist"),
            ),
        }
    }

    pub fn create_symlink(&mut self, link_path: &str, target_path: &str, now_ms: i64) -> EvalResult<()> {
        let normalized_link = self.normalize_lexical(link_path)?;
        if self.nodes.contains_key(&normalized_link) {
            return self.fail_audit(
                "create_symlink",
                &normalized_link,
                now_ms,
                EvalSuiteError::vfs(
                    EvalErrorCode::VfsAlreadyExists,
                    &normalized_link,
                    "path already exists",
                ),
            );
        }
        if let Some(parent) = parent_dir(&normalized_link) {
            self.mkdir_all(parent, now_ms)?;
        }
        self.check_inode_quota(&normalized_link, now_ms)?;
        let inode = self.alloc_inode();
        self.nodes.insert(
            normalized_link.clone(),
            VfsNode::Symlink {
                inode_id: inode,
                target: target_path.to_owned(),
                created_at_ms: now_ms,
            },
        );
        self.record_ok("create_symlink", &normalized_link, now_ms);
        Ok(())
    }

    pub fn remove(&mut self, path: &str, recursive: bool, now_ms: i64) -> EvalResult<usize> {
        let normalized = self.normalize_lexical(path)?;
        if normalized == "/" {
            return self.fail_audit(
                "remove",
                "/",
                now_ms,
                EvalSuiteError::vfs(EvalErrorCode::VfsPermissionDenied, "/", "cannot remove root `/`"),
            );
        }

        let Some(node) = self.nodes.get(&normalized).cloned() else {
            return self.fail_audit(
                "remove",
                &normalized,
                now_ms,
                EvalSuiteError::vfs(EvalErrorCode::VfsNotFound, &normalized, "path does not exist"),
            );
        };

        match node {
            VfsNode::File {
                content,
                permissions,
                ..
            } => {
                if !permissions.writable {
                    return self.fail_audit(
                        "remove",
                        &normalized,
                        now_ms,
                        EvalSuiteError::vfs(
                            EvalErrorCode::VfsPermissionDenied,
                            &normalized,
                            "cannot remove read-only file",
                        ),
                    );
                }
                self.total_bytes = self.total_bytes.saturating_sub(content.len());
                self.nodes.remove(&normalized);
                self.record_ok("remove", &normalized, now_ms);
                Ok(1)
            }
            VfsNode::Symlink { .. } => {
                self.nodes.remove(&normalized);
                self.record_ok("remove", &normalized, now_ms);
                Ok(1)
            }
            VfsNode::Directory { .. } => {
                let prefix = format!("{normalized}/");
                let descendants: Vec<String> = self
                    .nodes
                    .keys()
                    .filter(|k| k.starts_with(&prefix))
                    .cloned()
                    .collect();
                if !descendants.is_empty() && !recursive {
                    return self.fail_audit(
                        "remove",
                        &normalized,
                        now_ms,
                        EvalSuiteError::vfs(
                            EvalErrorCode::VfsIsADirectory,
                            &normalized,
                            "directory is non-empty and recursive=false",
                        ),
                    );
                }
                let mut removed = 1usize;
                for desc in descendants {
                    if let Some(VfsNode::File { content, .. }) = self.nodes.remove(&desc) {
                        self.total_bytes = self.total_bytes.saturating_sub(content.len());
                    }
                    removed += 1;
                }
                self.nodes.remove(&normalized);
                self.record_ok("remove", &normalized, now_ms);
                Ok(removed)
            }
        }
    }

    pub fn list_dir(&mut self, path: &str, now_ms: i64) -> EvalResult<Vec<String>> {
        let resolved = match self.resolve_path(path, true) {
            Ok(p) => p,
            Err(err) => return self.fail_audit("list_dir", path, now_ms, err),
        };
        if !matches!(self.nodes.get(&resolved), Some(VfsNode::Directory { .. })) {
            return self.fail_audit(
                "list_dir",
                &resolved,
                now_ms,
                EvalSuiteError::vfs(EvalErrorCode::VfsNotADirectory, &resolved, "path is not a directory"),
            );
        }

        let prefix = if resolved == "/" {
            "/".to_string()
        } else {
            format!("{resolved}/")
        };

        let mut children = BTreeSet::new();
        for key in self.nodes.keys() {
            if key == &resolved {
                continue;
            }
            if let Some(rest) = key.strip_prefix(&prefix)
                && !rest.is_empty()
            {
                let child = rest.split('/').next().unwrap_or(rest);
                children.insert(child.to_owned());
            }
        }
        self.record_ok("list_dir", &resolved, now_ms);
        Ok(children.into_iter().collect())
    }

    pub fn glob_paths(&self, glob_pattern: &str) -> EvalResult<Vec<String>> {
        let full_glob = if glob_pattern.starts_with('/') {
            glob_pattern.to_owned()
        } else if self.cwd == "/" {
            format!("/{glob_pattern}")
        } else {
            format!("{}/{glob_pattern}", self.cwd)
        };
        let regex = compile_glob_regex(&full_glob)?;
        Ok(self
            .nodes
            .keys()
            .filter(|path| path.as_str() != "/" && regex.is_match(path))
            .cloned()
            .collect())
    }

    pub fn grep_files(&self, query_regex: &str, path_prefix: Option<&str>) -> EvalResult<Vec<GrepMatch>> {
        let re = Regex::new(query_regex).map_err(|err| {
            EvalSuiteError::vfs(
                EvalErrorCode::VfsPathInvalid,
                query_regex,
                format!("invalid grep regex: {err}"),
            )
        })?;
        let norm_prefix = match path_prefix {
            Some(p) => Some(self.resolve_path(p, true)?),
            None => None,
        };

        let mut hits = Vec::new();
        for (path, node) in &self.nodes {
            if let Some(pref) = &norm_prefix
                && pref != "/"
                && path != pref
                && !path.starts_with(&format!("{pref}/"))
            {
                continue;
            }
            if let VfsNode::File {
                content,
                permissions,
                ..
            } = node
                && permissions.readable
                && let Ok(text) = std::str::from_utf8(content)
            {
                for (idx, line) in text.lines().enumerate() {
                    if re.is_match(line) {
                        hits.push(GrepMatch {
                            path: path.clone(),
                            line_number: idx + 1,
                            line_text: line.to_owned(),
                        });
                    }
                }
            }
        }
        Ok(hits)
    }

    /// Resolves lexical `.` / `..` segments and follows symlinks up to `quota.max_symlink_hops`.
    pub fn resolve_path(&self, raw_path: &str, follow_final_symlink: bool) -> EvalResult<String> {
        let lexical = self.normalize_lexical(raw_path)?;
        self.resolve_symlinks(&lexical, follow_final_symlink, 0)
    }

    fn normalize_lexical(&self, raw_path: &str) -> EvalResult<String> {
        if raw_path.trim().is_empty() || raw_path.contains('\0') {
            return Err(EvalSuiteError::vfs(
                EvalErrorCode::VfsPathInvalid,
                raw_path,
                "path cannot be empty or contain NUL bytes",
            ));
        }

        let base_segments: Vec<&str> = if raw_path.starts_with('/') {
            Vec::new()
        } else {
            self.cwd.split('/').filter(|s| !s.is_empty()).collect()
        };

        let mut stack = base_segments;
        for seg in raw_path.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    if stack.pop().is_none() && self.quota.forbid_root_escape_attempts {
                        return Err(EvalSuiteError::vfs(
                            EvalErrorCode::VfsPermissionDenied,
                            raw_path,
                            "path traversal `..` attempted to escape virtual root `/`",
                        ));
                    }
                }
                normal => stack.push(normal),
            }
        }

        if stack.is_empty() {
            Ok("/".to_string())
        } else {
            Ok(format!("/{}", stack.join("/")))
        }
    }

    fn resolve_symlinks(
        &self,
        lexical_abs: &str,
        follow_final: bool,
        mut hops: usize,
    ) -> EvalResult<String> {
        if lexical_abs == "/" {
            return Ok("/".to_string());
        }
        let parts: Vec<&str> = lexical_abs.split('/').filter(|s| !s.is_empty()).collect();
        let mut current = String::new();

        for (idx, seg) in parts.iter().enumerate() {
            let is_last = idx + 1 == parts.len();
            current.push('/');
            current.push_str(seg);

            if let Some(VfsNode::Symlink { target, .. }) = self.nodes.get(&current)
                && (!is_last || follow_final)
            {
                hops += 1;
                if hops > self.quota.max_symlink_hops {
                    return Err(EvalSuiteError::vfs(
                        EvalErrorCode::VfsSymlinkLoop,
                        lexical_abs,
                        format!(
                            "symlink resolution exceeded max_symlink_hops ({})",
                            self.quota.max_symlink_hops
                        ),
                    ));
                }
                let base_dir = parent_dir(&current).unwrap_or("/");
                let joined = if target.starts_with('/') {
                    target.clone()
                } else if base_dir == "/" {
                    format!("/{target}")
                } else {
                    format!("{base_dir}/{target}")
                };
                let rest = if is_last {
                    String::new()
                } else {
                    format!("/{}", parts[idx + 1..].join("/"))
                };
                let combined_raw = format!("{joined}{rest}");
                let combined_lex = normalize_abs_no_cwd(&combined_raw, self.quota.forbid_root_escape_attempts)?;
                return self.resolve_symlinks(&combined_lex, follow_final, hops);
            }
        }
        Ok(current)
    }

    fn check_inode_quota(&mut self, path: &str, now_ms: i64) -> EvalResult<()> {
        if self.nodes.len() >= self.quota.max_inodes {
            return self.fail_audit(
                "alloc_inode",
                path,
                now_ms,
                EvalSuiteError::vfs(
                    EvalErrorCode::VfsQuotaExceeded,
                    path,
                    format!("inode count reached max_inodes ({})", self.quota.max_inodes),
                ),
            );
        }
        Ok(())
    }

    fn alloc_inode(&mut self) -> u64 {
        let id = self.next_inode_id;
        self.next_inode_id += 1;
        id
    }

    fn record_ok(&mut self, op: &str, path: &str, now_ms: i64) {
        let seq = self.next_audit_seq;
        self.next_audit_seq += 1;
        self.audit_log.push(FsAuditEntry {
            seq,
            timestamp_ms: now_ms,
            operation: op.to_owned(),
            path: path.to_owned(),
            succeeded: true,
            error_code: None,
        });
    }

    fn fail_audit<T>(&mut self, op: &str, path: &str, now_ms: i64, err: EvalSuiteError) -> EvalResult<T> {
        let seq = self.next_audit_seq;
        self.next_audit_seq += 1;
        self.audit_log.push(FsAuditEntry {
            seq,
            timestamp_ms: now_ms,
            operation: op.to_owned(),
            path: path.to_owned(),
            succeeded: false,
            error_code: Some(err.code()),
        });
        Err(err)
    }
}

fn parent_dir(abs_path: &str) -> Option<&str> {
    if abs_path == "/" {
        return None;
    }
    match abs_path.rfind('/') {
        Some(0) => Some("/"),
        Some(idx) => Some(&abs_path[..idx]),
        None => None,
    }
}

fn normalize_abs_no_cwd(raw_abs: &str, forbid_escape: bool) -> EvalResult<String> {
    let mut stack = Vec::new();
    for seg in raw_abs.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if stack.pop().is_none() && forbid_escape {
                    return Err(EvalSuiteError::vfs(
                        EvalErrorCode::VfsPermissionDenied,
                        raw_abs,
                        "symlink target traversal escaped virtual root `/`",
                    ));
                }
            }
            normal => stack.push(normal),
        }
    }
    if stack.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}", stack.join("/")))
    }
}

use crate::eval_suite::vfs_query::compile_glob_regex;
