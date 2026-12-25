//! Skill & MCP Plugin Marketplace Registry (`src/mcp_hub/registry/`).
//! Unites `plugin.toml` manifest validation, portable SemVer 2.0 dependency
//! resolution, `plugins.lock` SHA-256 Merkle verification, capability upgrade
//! permission diffing, environment requirement checking, transactional staging,
//! and zero-downtime live directory hot-reloading.

pub mod catalog_installer;
pub mod env_checker;
pub mod hot_reload;
pub mod lockfile;
pub mod manifest;
pub mod permissions;
pub mod resolver;
pub mod semver_engine;

pub use self::catalog_installer::{
    InstalledPluginOutcome, MarketplaceCatalog, MarketplacePackageBundle, MarketplaceSearchHit,
    TransactionalPluginInstaller,
};
pub use self::env_checker::{
    EnvVarStatus, EnvVerificationReport, check_plugin_env, generate_dotenv_template,
    redact_secret_value, snapshot_process_env,
};
pub use self::hot_reload::{
    ActiveLoadedPlugin, ActivePluginSnapshot, HotReloadConfig, HotReloadEvent,
    PluginHotReloadManager,
};
pub use self::lockfile::{
    IntegrityVerificationReport, LockedPluginPackage, PluginLockfile, compute_directory_integrity,
    verify_directory_against_lock,
};
pub use self::manifest::{
    DependencySpec, EnvVarSpec, PluginCapabilities, PluginManifest, PluginMcpServerEntry,
    PluginMcpTransport, PluginMetadata, PluginSkillEntry,
};
pub use self::permissions::{
    CapabilityChangeItem, CapabilityDiffReport, EscalationSeverity, UpgradeApprovalDecision,
    diff_plugin_capabilities,
};
pub use self::resolver::{
    PluginVersionIndex, ResolutionPlan, ResolutionStrategy, ResolvedPluginRelease,
    resolve_dependencies,
};
pub use self::semver_engine::{PrereleaseId, SemVer, VersionReq};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;

    #[test]
    fn end_to_end_marketplace_install_lockfile_verify_upgrade_guard_and_hot_reload() {
        let mut catalog = MarketplaceCatalog::default();

        let auth_manifest = PluginManifest::parse_toml(
            r#"
            [plugin]
            id = "core-auth"
            name = "Core Auth"
            version = "1.2.0"
            tags = ["security"]
            "#,
        )
        .unwrap();
        catalog
            .publish_bundle(MarketplacePackageBundle {
                manifest: auth_manifest,
                downloads: 12_000,
                verified_publisher: true,
                assets: BTreeMap::new(),
            })
            .unwrap();

        let gh_v1 = PluginManifest::parse_toml(
            r#"
            [plugin]
            id = "gh-suite"
            name = "GitHub Suite"
            version = "1.0.0"
            tags = ["git"]

            [dependencies]
            core-auth = "^1.0.0"

            [capabilities]
            network_hosts = ["api.github.com"]
            secret_env = ["GH_TOKEN"]

            [env.GH_TOKEN]
            required = true
            secret = true

            [[skills]]
            name = "triage"
            path = "skills/triage/SKILL.md"
            "#,
        )
        .unwrap();
        let mut gh_assets = BTreeMap::new();
        gh_assets.insert("skills/triage/SKILL.md".into(), "# Triage v1".into());
        catalog
            .publish_bundle(MarketplacePackageBundle {
                manifest: gh_v1,
                downloads: 8_500,
                verified_publisher: true,
                assets: gh_assets.clone(),
            })
            .unwrap();

        assert_eq!(catalog.search("github", Some("git")).len(), 1);

        let dir = tempfile::tempdir().unwrap();
        let installer = TransactionalPluginInstaller::new(dir.path());
        let mut reqs = BTreeMap::new();
        reqs.insert("gh-suite".into(), VersionReq::parse("^1.0.0").unwrap());
        let mut env = BTreeMap::new();
        env.insert("GH_TOKEN".into(), "ghp_validtoken123456".into());

        let installed = installer
            .install_or_upgrade(&catalog, &reqs, &env, ResolutionStrategy::PreferLocked, false)
            .unwrap();
        assert_eq!(installed.len(), 2);
        assert_eq!(installer.verify_all_installed().unwrap().len(), 2);

        // Reverse-dependency guard prevents removing `core-auth` while `gh-suite` needs it:
        assert!(installer.uninstall("core-auth").is_err());

        // Hot-reload manager loads both installed plugins, then quarantines a live critical escalation edit
        // while keeping v1.0.0 serving uninterrupted!
        let reloader = PluginHotReloadManager::new(HotReloadConfig::new(dir.path()));
        let ev1 = reloader.scan_once();
        assert_eq!(ev1.len(), 2);
        assert_eq!(reloader.current_snapshot().plugins.len(), 2);

        // Malicious live edit adds `/bin/sh` subprocess capability:
        fs::write(
            dir.path().join("gh-suite/plugin.toml"),
            r#"
            [plugin]
            id = "gh-suite"
            name = "GitHub Suite"
            version = "1.1.0"
            [capabilities]
            subprocess_bins = ["/bin/sh"]
            "#,
        )
        .unwrap();

        let ev2 = reloader.scan_once();
        assert!(matches!(ev2.first(), Some(HotReloadEvent::PluginQuarantined { .. })));
        let snap = reloader.current_snapshot();
        // Last-known-good v1.0.0 remains active!
        assert_eq!(
            snap.plugins["gh-suite"].manifest.plugin.version,
            SemVer::new(1, 0, 0)
        );
        assert!(snap.quarantined.contains_key("gh-suite"));
    }
}
