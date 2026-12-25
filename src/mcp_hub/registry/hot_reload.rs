//! Live Plugin Directory Watcher & Zero-Downtime Hot-Reload Supervisor.
//! Scans the installed plugins directory, coalesces rapid edits, quarantines
//! malformed manifests or unapproved critical capability escalations while
//! preserving the last-known-good plugin generation, and publishes live
//! snapshots over `tokio::sync::watch`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::mcp_hub::registry::lockfile::{
    PluginLockfile, compute_directory_integrity, verify_directory_against_lock,
};
use crate::mcp_hub::registry::manifest::PluginManifest;
use crate::mcp_hub::registry::permissions::{
    UpgradeApprovalDecision, diff_plugin_capabilities,
};

/// Lifecycle event emitted by `PluginHotReloadManager` on directory scans.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum HotReloadEvent {
    PluginLoaded { id: String, version: String, generation: u64 },
    PluginReloaded { id: String, version: String, generation: u64 },
    PluginQuarantined { id: String, reason: String },
    PluginRemoved { id: String, generation: u64 },
}

/// Immutable active plugin entry published inside a generation snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveLoadedPlugin {
    pub id: String,
    pub dir_path: PathBuf,
    pub manifest: PluginManifest,
    pub tree_sha256: String,
}

/// Generation-stamped snapshot read lock-free by the MCP router and skill host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivePluginSnapshot {
    pub generation: u64,
    pub plugins: BTreeMap<String, ActiveLoadedPlugin>,
    pub quarantined: BTreeMap<String, String>,
}

/// Configuration for the live plugin hot-reload supervisor.
#[derive(Debug, Clone)]
pub struct HotReloadConfig {
    pub plugins_root: PathBuf,
    pub poll_interval_ms: u64,
    pub enforce_lockfile_integrity: bool,
    pub block_critical_capability_escalation: bool,
}

impl HotReloadConfig {
    pub fn new(plugins_root: impl Into<PathBuf>) -> Self {
        Self {
            plugins_root: plugins_root.into(),
            poll_interval_ms: 1_000,
            enforce_lockfile_integrity: false,
            block_critical_capability_escalation: true,
        }
    }
}

/// Supervises live hot-reloading of `plugin.toml` subdirectories without
/// dropping last-known-good plugin state when a partial or broken edit occurs.
#[derive(Clone)]
pub struct PluginHotReloadManager {
    cfg: HotReloadConfig,
    state: Arc<StdMutex<ActivePluginSnapshot>>,
    events: Arc<StdMutex<Vec<HotReloadEvent>>>,
    watch_tx: Arc<watch::Sender<ActivePluginSnapshot>>,
    watch_rx: watch::Receiver<ActivePluginSnapshot>,
}

impl PluginHotReloadManager {
    pub fn new(cfg: HotReloadConfig) -> Self {
        let initial = ActivePluginSnapshot::default();
        let (watch_tx, watch_rx) = watch::channel(initial.clone());
        Self {
            cfg,
            state: Arc::new(StdMutex::new(initial)),
            events: Arc::new(StdMutex::new(Vec::new())),
            watch_tx: Arc::new(watch_tx),
            watch_rx,
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<ActivePluginSnapshot> {
        self.watch_rx.clone()
    }

    pub fn current_snapshot(&self) -> ActivePluginSnapshot {
        self.watch_rx.borrow().clone()
    }

    pub fn recent_events(&self) -> Vec<HotReloadEvent> {
        self.events.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Performs a single deterministic scan pass over `plugins_root`, applying
    /// additions, changed trees, removals, and quarantine checks.
    pub fn scan_once(&self) -> Vec<HotReloadEvent> {
        let lockfile_opt = if self.cfg.enforce_lockfile_integrity {
            PluginLockfile::read_from_path(&self.cfg.plugins_root.join("plugins.lock")).ok()
        } else {
            None
        };

        let discovered_dirs = list_plugin_subdirs(&self.cfg.plugins_root);
        let mut emitted = Vec::new();
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut changed = false;

        // 1. Detect deleted plugin directories:
        let existing_ids: Vec<String> = guard.plugins.keys().cloned().collect();
        for old_id in existing_ids {
            if !discovered_dirs.contains_key(&old_id) {
                guard.plugins.remove(&old_id);
                guard.quarantined.remove(&old_id);
                guard.generation += 1;
                changed = true;
                emitted.push(HotReloadEvent::PluginRemoved {
                    id: old_id,
                    generation: guard.generation,
                });
            }
        }

        // 2. Evaluate new or modified plugin directories:
        for (dir_name, path) in discovered_dirs {
            let manifest_path = path.join("plugin.toml");
            let raw_toml = match fs::read_to_string(&manifest_path) {
                Ok(s) => s,
                Err(e) => {
                    let reason = format!("cannot read `plugin.toml`: {e}");
                    record_quarantine(&mut guard, &mut emitted, &mut changed, &dir_name, reason);
                    continue;
                }
            };

            let manifest = match PluginManifest::parse_toml(&raw_toml) {
                Ok(m) => m,
                Err(errs) => {
                    let reason = format!("manifest validation failed: {}", errs.join("; "));
                    record_quarantine(&mut guard, &mut emitted, &mut changed, &dir_name, reason);
                    continue;
                }
            };

            if manifest.plugin.id != dir_name {
                let reason = format!(
                    "directory `{dir_name}` does not match `plugin.id` `{}`",
                    manifest.plugin.id
                );
                record_quarantine(&mut guard, &mut emitted, &mut changed, &dir_name, reason);
                continue;
            }

            let integrity = match compute_directory_integrity(
                &manifest.plugin.id,
                manifest.plugin.version.clone(),
                "local://hot-reload",
                BTreeMap::new(),
                &path,
            ) {
                Ok(pkg) => pkg,
                Err(e) => {
                    record_quarantine(&mut guard, &mut emitted, &mut changed, &dir_name, e);
                    continue;
                }
            };

            // Fast skip when SHA-256 Merkle tree is identical to active generation:
            if let Some(active) = guard.plugins.get(&dir_name)
                && active.tree_sha256 == integrity.tree_sha256
                && !guard.quarantined.contains_key(&dir_name)
            {
                continue;
            }

            // Optional lockfile verification gate:
            if let Some(lf) = &lockfile_opt {
                let Some(locked_entry) = lf.find_package(&dir_name) else {
                    record_quarantine(
                        &mut guard,
                        &mut emitted,
                        &mut changed,
                        &dir_name,
                        "plugin missing from enforced `plugins.lock`".into(),
                    );
                    continue;
                };
                match verify_directory_against_lock(locked_entry, &path) {
                    Ok(rep) if rep.verified => {}
                    Ok(_) => {
                        record_quarantine(
                            &mut guard,
                            &mut emitted,
                            &mut changed,
                            &dir_name,
                            "SHA-256 content mismatch against `plugins.lock`".into(),
                        );
                        continue;
                    }
                    Err(e) => {
                        record_quarantine(&mut guard, &mut emitted, &mut changed, &dir_name, e);
                        continue;
                    }
                }
            }

            // Capability escalation check against currently running generation:
            if self.cfg.block_critical_capability_escalation
                && let Some(prev_active) = guard.plugins.get(&dir_name)
            {
                let diff = diff_plugin_capabilities(
                    &prev_active.manifest.capabilities,
                    &manifest.capabilities,
                    true,
                );
                if diff.decision == UpgradeApprovalDecision::DenyCriticalEscalation {
                    record_quarantine(
                        &mut guard,
                        &mut emitted,
                        &mut changed,
                        &dir_name,
                        "hot-reload blocked due to critical capability escalation; keeping previous generation active".into(),
                    );
                    continue;
                }
            }

            let was_present = guard.plugins.contains_key(&dir_name);
            let ver_str = manifest.plugin.version.to_string();
            guard.quarantined.remove(&dir_name);
            guard.generation += 1;
            let current_generation = guard.generation;
            guard.plugins.insert(
                dir_name.clone(),
                ActiveLoadedPlugin {
                    id: dir_name.clone(),
                    dir_path: path,
                    manifest,
                    tree_sha256: integrity.tree_sha256,
                },
            );
            changed = true;

            emitted.push(if was_present {
                HotReloadEvent::PluginReloaded {
                    id: dir_name,
                    version: ver_str,
                    generation: current_generation,
                }
            } else {
                HotReloadEvent::PluginLoaded {
                    id: dir_name,
                    version: ver_str,
                    generation: current_generation,
                }
            });
        }

        if changed {
            let _ = self.watch_tx.send(guard.clone());
        }
        drop(guard);

        if !emitted.is_empty() {
            let mut ev_log = self.events.lock().unwrap_or_else(|p| p.into_inner());
            ev_log.extend(emitted.iter().cloned());
        }
        emitted
    }

    /// Spawns a background polling watcher task terminating when `shutdown` fires.
    pub fn spawn_watcher(&self, shutdown: CancellationToken) -> tokio::task::JoinHandle<()> {
        let mgr = self.clone();
        let interval_ms = self.cfg.poll_interval_ms.max(100);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(interval_ms));
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    _ = ticker.tick() => {
                        let _ = mgr.scan_once();
                    }
                }
            }
        })
    }
}

fn record_quarantine(
    snap: &mut ActivePluginSnapshot,
    emitted: &mut Vec<HotReloadEvent>,
    changed: &mut bool,
    id: &str,
    reason: String,
) {
    if snap.quarantined.get(id) != Some(&reason) {
        snap.quarantined.insert(id.to_owned(), reason.clone());
        snap.generation += 1;
        *changed = true;
        emitted.push(HotReloadEvent::PluginQuarantined {
            id: id.to_owned(),
            reason,
        });
    }
}

fn list_plugin_subdirs(root: &Path) -> BTreeMap<String, PathBuf> {
    let mut out = BTreeMap::new();
    let Ok(rd) = fs::read_dir(root) else {
        return out;
    };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str()
            && !name.starts_with('.')
        {
            out.insert(name.to_owned(), entry.path());
        }
    }
    out
}
