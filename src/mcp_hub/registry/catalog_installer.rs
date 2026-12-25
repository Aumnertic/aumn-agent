//! Marketplace Catalog Search & Transactional Plugin Installer.
//! Coordinates marketplace search, SemVer dependency planning, capability
//! upgrade diffing, staged atomic filesystem swaps with backup rollback,
//! `plugins.lock` SHA-256 updates, and reverse-dependency uninstall guards.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::mcp_hub::registry::env_checker::check_plugin_env;
use crate::mcp_hub::registry::lockfile::{
    PluginLockfile, compute_directory_integrity, verify_directory_against_lock,
};
use crate::mcp_hub::registry::manifest::PluginManifest;
use crate::mcp_hub::registry::permissions::{
    CapabilityDiffReport, UpgradeApprovalDecision, diff_plugin_capabilities,
};
use crate::mcp_hub::registry::resolver::{
    PluginVersionIndex, ResolutionStrategy, resolve_dependencies,
};
use crate::mcp_hub::registry::semver_engine::{SemVer, VersionReq};

/// Searchable marketplace package listing with bundled text asset files.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarketplacePackageBundle {
    pub manifest: PluginManifest,
    pub downloads: u64,
    pub verified_publisher: bool,
    /// Relative file paths (`skills/foo/SKILL.md`, scripts, etc.) -> UTF-8 contents.
    pub assets: BTreeMap<String, String>,
}

/// Ranked hit returned by `MarketplaceCatalog::search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarketplaceSearchHit {
    pub id: String,
    pub name: String,
    pub latest_version: SemVer,
    pub description: String,
    pub tags: Vec<String>,
    pub downloads: u64,
    pub verified_publisher: bool,
}

/// Outcome of installing or upgrading a single plugin inside a transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPluginOutcome {
    pub id: String,
    pub previous_version: Option<SemVer>,
    pub installed_version: SemVer,
    pub permission_diff: Option<CapabilityDiffReport>,
    pub tree_sha256: String,
}

/// Multi-version marketplace catalog & atomic local directory installer.
#[derive(Debug, Clone, Default)]
pub struct MarketplaceCatalog {
    version_index: PluginVersionIndex,
    bundles: BTreeMap<(String, SemVer), MarketplacePackageBundle>,
}

impl MarketplaceCatalog {
    pub fn publish_bundle(&mut self, mut bundle: MarketplacePackageBundle) -> Result<(), String> {
        bundle
            .manifest
            .validate()
            .map_err(|errs| errs.join("; "))?;
        let toml_text = bundle.manifest.to_toml_pretty()?;
        bundle.assets.insert("plugin.toml".to_owned(), toml_text);
        let key = (
            bundle.manifest.plugin.id.clone(),
            bundle.manifest.plugin.version.clone(),
        );
        self.version_index.publish(bundle.manifest.clone());
        self.bundles.insert(key, bundle);
        Ok(())
    }

    pub fn version_index(&self) -> &PluginVersionIndex {
        &self.version_index
    }

    pub fn get_bundle(&self, id: &str, version: &SemVer) -> Option<&MarketplacePackageBundle> {
        self.bundles.get(&(id.to_owned(), version.clone()))
    }

    /// Searches latest plugin releases by keyword, tag, and popularity.
    pub fn search(&self, query: &str, required_tag: Option<&str>) -> Vec<MarketplaceSearchHit> {
        let q = query.trim().to_lowercase();
        let mut latest_by_id: BTreeMap<&str, &MarketplacePackageBundle> = BTreeMap::new();
        for ((id, _ver), bundle) in &self.bundles {
            match latest_by_id.get(id.as_str()) {
                Some(prev) if prev.manifest.plugin.version >= bundle.manifest.plugin.version => {}
                _ => {
                    latest_by_id.insert(id.as_str(), bundle);
                }
            }
        }

        let mut scored: Vec<(i64, MarketplaceSearchHit)> = Vec::new();
        for bundle in latest_by_id.into_values() {
            let meta = &bundle.manifest.plugin;
            if let Some(tag) = required_tag
                && !meta.tags.iter().any(|t| t.eq_ignore_ascii_case(tag))
            {
                continue;
            }
            let mut score = (bundle.downloads.min(50_000) / 500) as i64;
            if bundle.verified_publisher {
                score += 25;
            }
            if !q.is_empty() {
                let id_l = meta.id.to_lowercase();
                let name_l = meta.name.to_lowercase();
                let desc_l = meta.description.to_lowercase();
                if id_l == q {
                    score += 500;
                } else if id_l.contains(&q) || name_l.contains(&q) {
                    score += 200;
                } else if meta.tags.iter().any(|t| t.to_lowercase().contains(&q)) {
                    score += 120;
                } else if desc_l.contains(&q) {
                    score += 60;
                } else {
                    continue;
                }
            }
            scored.push((
                score,
                MarketplaceSearchHit {
                    id: meta.id.clone(),
                    name: meta.name.clone(),
                    latest_version: meta.version.clone(),
                    description: meta.description.clone(),
                    tags: meta.tags.clone(),
                    downloads: bundle.downloads,
                    verified_publisher: bundle.verified_publisher,
                },
            ));
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
        scored.into_iter().map(|(_, hit)| hit).collect()
    }
}

/// Manages transactional installs, upgrades, integrity checks, and safe
/// uninstalls inside a local `plugins_root` directory.
#[derive(Debug, Clone)]
pub struct TransactionalPluginInstaller {
    plugins_root: PathBuf,
    lockfile_path: PathBuf,
}

impl TransactionalPluginInstaller {
    pub fn new(plugins_root: impl Into<PathBuf>) -> Self {
        let root = plugins_root.into();
        let lockfile_path = root.join("plugins.lock");
        Self {
            plugins_root: root,
            lockfile_path,
        }
    }

    pub fn plugins_root(&self) -> &Path {
        &self.plugins_root
    }

    pub fn lockfile_path(&self) -> &Path {
        &self.lockfile_path
    }

    pub fn load_or_default_lockfile(&self) -> PluginLockfile {
        PluginLockfile::read_from_path(&self.lockfile_path).unwrap_or_default()
    }

    /// Resolves `requested` against `catalog`, enforces capability upgrade gates
    /// and environment variable checks, atomically stages and swaps plugin
    /// directories, and updates `plugins.lock`.
    pub fn install_or_upgrade(
        &self,
        catalog: &MarketplaceCatalog,
        requested: &BTreeMap<String, VersionReq>,
        env_map: &BTreeMap<String, String>,
        strategy: ResolutionStrategy,
        allow_confirmed_escalations: bool,
    ) -> Result<Vec<InstalledPluginOutcome>, String> {
        fs::create_dir_all(&self.plugins_root)
            .map_err(|e| format!("failed to create plugins root: {e}"))?;
        let mut lockfile = self.load_or_default_lockfile();
        let plan = resolve_dependencies(
            catalog.version_index(),
            requested,
            &lockfile.pinned_versions(),
            false,
            strategy,
            None,
        )?;

        let mut outcomes = Vec::new();
        for release in &plan.install_order {
            let bundle = catalog
                .get_bundle(&release.id, &release.version)
                .ok_or_else(|| format!("missing bundle for `{}@{}`", release.id, release.version))?;

            let env_rep = check_plugin_env(&bundle.manifest, env_map);
            if !env_rep.all_satisfied {
                return Err(format!(
                    "environment requirements unsatisfied for `{}`",
                    release.id
                ));
            }

            let target_dir = self.plugins_root.join(&release.id);
            let existing_manifest = read_installed_manifest(&target_dir);
            let prev_version = existing_manifest.as_ref().map(|m| m.plugin.version.clone());

            let permission_diff = if let Some(old_m) = &existing_manifest {
                let diff = diff_plugin_capabilities(
                    &old_m.capabilities,
                    &bundle.manifest.capabilities,
                    true,
                );
                match diff.decision {
                    UpgradeApprovalDecision::DenyCriticalEscalation => {
                        return Err(format!(
                            "blocked upgrade of `{}` to `{}`: critical capability escalation detected",
                            release.id, release.version
                        ));
                    }
                    UpgradeApprovalDecision::RequireUserConfirmation
                        if !allow_confirmed_escalations =>
                    {
                        return Err(format!(
                            "upgrade of `{}` to `{}` requires user permission approval (risk score {})",
                            release.id, release.version, diff.total_risk_score
                        ));
                    }
                    _ => {}
                }
                Some(diff)
            } else {
                None
            };

            // Stage into temporary sibling directory and swap atomically:
            let stage_dir = self.plugins_root.join(format!(".stage-{}", release.id));
            let backup_dir = self.plugins_root.join(format!(".backup-{}", release.id));
            let _ = fs::remove_dir_all(&stage_dir);
            let _ = fs::remove_dir_all(&backup_dir);
            write_bundle_tree(&stage_dir, bundle)?;

            let locked_pkg = compute_directory_integrity(
                &release.id,
                release.version.clone(),
                "marketplace://verified",
                release.dependencies.clone(),
                &stage_dir,
            )?;

            if target_dir.exists() {
                fs::rename(&target_dir, &backup_dir).map_err(|e| e.to_string())?;
            }
            if let Err(swap_err) = fs::rename(&stage_dir, &target_dir) {
                if backup_dir.exists() {
                    let _ = fs::rename(&backup_dir, &target_dir);
                }
                return Err(format!("atomic swap failed for `{}`: {swap_err}", release.id));
            }
            let _ = fs::remove_dir_all(&backup_dir);

            let tree_sha256 = locked_pkg.tree_sha256.clone();
            lockfile.upsert_package(locked_pkg);
            outcomes.push(InstalledPluginOutcome {
                id: release.id.clone(),
                previous_version: prev_version,
                installed_version: release.version.clone(),
                permission_diff,
                tree_sha256,
            });
        }

        lockfile
            .write_atomic(&self.lockfile_path)
            .map_err(|e| e.to_string())?;
        Ok(outcomes)
    }

    /// Uninstalls `plugin_id` after verifying no other installed plugin depends on it.
    pub fn uninstall(&self, plugin_id: &str) -> Result<(), String> {
        let mut lockfile = self.load_or_default_lockfile();
        let dependents: Vec<String> = lockfile
            .packages
            .iter()
            .filter(|p| p.id != plugin_id && p.dependencies.contains_key(plugin_id))
            .map(|p| format!("{}@{}", p.id, p.version))
            .collect();
        if !dependents.is_empty() {
            return Err(format!(
                "cannot uninstall `{plugin_id}`: still required by {}",
                dependents.join(", ")
            ));
        }

        let dir = self.plugins_root.join(plugin_id);
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
        }
        lockfile.remove_package(plugin_id);
        lockfile
            .write_atomic(&self.lockfile_path)
            .map_err(|e| e.to_string())
    }

    /// Verifies SHA-256 content integrity of every locked plugin on disk.
    pub fn verify_all_installed(&self) -> Result<Vec<String>, String> {
        let lockfile = self.load_or_default_lockfile();
        let mut clean = Vec::new();
        for pkg in &lockfile.packages {
            let dir = self.plugins_root.join(&pkg.id);
            let rep = verify_directory_against_lock(pkg, &dir)?;
            if !rep.verified {
                return Err(format!(
                    "integrity check failed for `{}` (modified: {:?}, missing: {:?}, unexpected: {:?})",
                    pkg.id, rep.modified_files, rep.missing_files, rep.unexpected_files
                ));
            }
            clean.push(pkg.id.clone());
        }
        Ok(clean)
    }
}

fn write_bundle_tree(stage_dir: &Path, bundle: &MarketplacePackageBundle) -> Result<(), String> {
    fs::create_dir_all(stage_dir).map_err(|e| e.to_string())?;
    for (rel, content) in &bundle.assets {
        if !crate::mcp_hub::registry::manifest::is_confined_relative_path(rel) {
            return Err(format!("refusing unconfined bundle asset path `{rel}`"));
        }
        let dest = stage_dir.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(&dest, content.as_bytes()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn read_installed_manifest(plugin_dir: &Path) -> Option<PluginManifest> {
    let raw = fs::read_to_string(plugin_dir.join("plugin.toml")).ok()?;
    PluginManifest::parse_toml(&raw).ok()
}
