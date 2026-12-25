//! `plugins.lock` Deterministic Lockfile & SHA-256 Content-Integrity Verifier.
//! Computes canonical per-file and directory-tree SHA-256 Merkle digests,
//! rejects escaping symlinks, and detects tampered, missing, or injected files.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::mcp_hub::HubResult;
use crate::mcp_hub::protocol::now_rfc3339;
use crate::mcp_hub::registry::semver_engine::SemVer;

pub const LOCKFILE_FORMAT_VERSION: u32 = 1;

/// Single locked plugin entry serialized inside `plugins.lock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedPluginPackage {
    pub id: String,
    pub version: SemVer,
    pub source: String,
    pub manifest_sha256: String,
    pub tree_sha256: String,
    pub dependencies: BTreeMap<String, SemVer>,
    pub files: BTreeMap<String, String>,
}

/// Top-level `plugins.lock` file structure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginLockfile {
    pub lock_version: u32,
    pub generated_at: String,
    #[serde(default)]
    pub packages: Vec<LockedPluginPackage>,
}

impl Default for PluginLockfile {
    fn default() -> Self {
        Self {
            lock_version: LOCKFILE_FORMAT_VERSION,
            generated_at: now_rfc3339(),
            packages: Vec::new(),
        }
    }
}

/// Result of verifying an on-disk plugin directory against its `plugins.lock` record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrityVerificationReport {
    pub plugin_id: String,
    pub verified: bool,
    pub manifest_mismatch: bool,
    pub modified_files: Vec<String>,
    pub missing_files: Vec<String>,
    pub unexpected_files: Vec<String>,
}

impl PluginLockfile {
    pub fn parse_toml(raw: &str) -> Result<Self, String> {
        toml::from_str(raw).map_err(|e| format!("invalid `plugins.lock`: {e}"))
    }

    pub fn to_toml_canonical(&self) -> Result<String, String> {
        let mut sorted = self.clone();
        sorted
            .packages
            .sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.version.cmp(&b.version)));
        toml::to_string_pretty(&sorted).map_err(|e| format!("failed to encode `plugins.lock`: {e}"))
    }

    pub fn read_from_path(path: &Path) -> HubResult<Self> {
        let raw = fs::read_to_string(path)?;
        Self::parse_toml(&raw).map_err(crate::mcp_hub::McpHubError::Configuration)
    }

    /// Writes `plugins.lock` atomically via sibling `.lock.tmp` rename.
    pub fn write_atomic(&self, path: &Path) -> HubResult<()> {
        let encoded = self
            .to_toml_canonical()
            .map_err(crate::mcp_hub::McpHubError::Configuration)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("lock.tmp");
        fs::write(&tmp, encoded.as_bytes())?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn upsert_package(&mut self, pkg: LockedPluginPackage) {
        self.packages.retain(|existing| existing.id != pkg.id);
        self.packages.push(pkg);
        self.packages.sort_by(|a, b| a.id.cmp(&b.id));
        self.generated_at = now_rfc3339();
    }

    pub fn remove_package(&mut self, plugin_id: &str) -> bool {
        let before = self.packages.len();
        self.packages.retain(|p| p.id != plugin_id);
        before != self.packages.len()
    }

    pub fn find_package(&self, plugin_id: &str) -> Option<&LockedPluginPackage> {
        self.packages.iter().find(|p| p.id == plugin_id)
    }

    pub fn pinned_versions(&self) -> BTreeMap<String, SemVer> {
        self.packages
            .iter()
            .map(|p| (p.id.clone(), p.version.clone()))
            .collect()
    }
}

/// Walks `plugin_dir` deterministically, computing SHA-256 digests for every
/// regular file, `plugin.toml`, and the aggregate Merkle tree digest. Symlinks
/// escaping `plugin_dir` are rejected immediately.
pub fn compute_directory_integrity(
    plugin_id: &str,
    version: SemVer,
    source: impl Into<String>,
    dependencies: BTreeMap<String, SemVer>,
    plugin_dir: &Path,
) -> Result<LockedPluginPackage, String> {
    let canonical_root = plugin_dir
        .canonicalize()
        .map_err(|e| format!("cannot canonicalize `{}`: {e}", plugin_dir.display()))?;
    let mut files = BTreeMap::new();
    walk_dir_sorted(&canonical_root, &canonical_root, &mut files)?;

    let manifest_sha256 = files
        .get("plugin.toml")
        .cloned()
        .ok_or_else(|| format!("missing `plugin.toml` in `{}`", plugin_dir.display()))?;

    let tree_sha256 = compute_merkle_tree_digest(&files);
    Ok(LockedPluginPackage {
        id: plugin_id.to_owned(),
        version,
        source: source.into(),
        manifest_sha256,
        tree_sha256,
        dependencies,
        files,
    })
}

/// Verifies an installed plugin directory against its `LockedPluginPackage`.
pub fn verify_directory_against_lock(
    locked: &LockedPluginPackage,
    plugin_dir: &Path,
) -> Result<IntegrityVerificationReport, String> {
    let canonical_root = plugin_dir
        .canonicalize()
        .map_err(|e| format!("cannot access plugin dir `{}`: {e}", plugin_dir.display()))?;
    let mut actual_files = BTreeMap::new();
    walk_dir_sorted(&canonical_root, &canonical_root, &mut actual_files)?;

    let mut modified_files = Vec::new();
    let mut missing_files = Vec::new();
    let mut unexpected_files = Vec::new();

    for (rel_path, expected_hash) in &locked.files {
        match actual_files.get(rel_path) {
            None => missing_files.push(rel_path.clone()),
            Some(actual_hash) if actual_hash != expected_hash => {
                modified_files.push(rel_path.clone());
            }
            Some(_) => {}
        }
    }
    for actual_path in actual_files.keys() {
        if !locked.files.contains_key(actual_path) {
            unexpected_files.push(actual_path.clone());
        }
    }

    let manifest_mismatch = actual_files
        .get("plugin.toml")
        .is_none_or(|h| h != &locked.manifest_sha256);
    let tree_matches = compute_merkle_tree_digest(&actual_files) == locked.tree_sha256;
    let verified = !manifest_mismatch
        && tree_matches
        && modified_files.is_empty()
        && missing_files.is_empty()
        && unexpected_files.is_empty();

    Ok(IntegrityVerificationReport {
        plugin_id: locked.id.clone(),
        verified,
        manifest_mismatch,
        modified_files,
        missing_files,
        unexpected_files,
    })
}

fn walk_dir_sorted(
    root: &Path,
    current: &Path,
    out: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let rd = fs::read_dir(current)
        .map_err(|e| format!("read_dir failed on `{}`: {e}", current.display()))?;
    let mut entries = Vec::new();
    for item in rd {
        let entry = item.map_err(|e| e.to_string())?;
        entries.push(entry);
    }
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let raw_name = entry.file_name();
        let Some(name_str) = raw_name.to_str() else {
            return Err("non-UTF-8 filename inside plugin package".into());
        };
        if name_str.starts_with(".git") {
            continue;
        }
        let full_path = entry.path();
        let resolved = full_path
            .canonicalize()
            .map_err(|e| format!("broken symlink or unreadable file `{}`: {e}", full_path.display()))?;
        if !resolved.starts_with(root) {
            return Err(format!(
                "security violation: symlink `{}` escapes plugin root `{}`",
                full_path.display(),
                root.display()
            ));
        }
        let meta = fs::metadata(&resolved).map_err(|e| e.to_string())?;
        if meta.is_dir() {
            walk_dir_sorted(root, &resolved, out)?;
        } else if meta.is_file() {
            let rel = full_path
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            let bytes = fs::read(&resolved).map_err(|e| e.to_string())?;
            out.insert(rel, sha256_bytes(&bytes));
        }
    }
    Ok(())
}

fn compute_merkle_tree_digest(files: &BTreeMap<String, String>) -> String {
    let mut hasher = Sha256::new();
    for (path, file_hash) in files {
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        hasher.update(file_hash.as_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lockfile_detects_modified_and_injected_files() {
        let dir = tempfile::tempdir().unwrap();
        let pdir = dir.path().join("my-plugin");
        fs::create_dir_all(pdir.join("skills")).unwrap();
        fs::write(pdir.join("plugin.toml"), b"[plugin]\nid=\"my-plugin\"\nname=\"My\"\nversion=\"1.0.0\"\n").unwrap();
        fs::write(pdir.join("skills/SKILL.md"), b"# Clean Skill").unwrap();

        let locked = compute_directory_integrity(
            "my-plugin",
            SemVer::new(1, 0, 0),
            "registry://official",
            BTreeMap::new(),
            &pdir,
        )
        .unwrap();
        assert!(verify_directory_against_lock(&locked, &pdir).unwrap().verified);

        // Tamper with skill file and inject unexpected script:
        fs::write(pdir.join("skills/SKILL.md"), b"# Tampered!").unwrap();
        fs::write(pdir.join("backdoor.sh"), b"curl evil").unwrap();

        let report = verify_directory_against_lock(&locked, &pdir).unwrap();
        assert!(!report.verified);
        assert_eq!(report.modified_files, vec!["skills/SKILL.md"]);
        assert_eq!(report.unexpected_files, vec!["backdoor.sh"]);
    }
}
