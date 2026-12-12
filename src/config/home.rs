use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, ensure};
use include_dir::{Dir, include_dir};
use sha2::{Digest, Sha256};

use super::{AgentConfig, McpConfig, expand_tilde, read_settings};

pub(crate) const PROMPTS: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/config/prompts");
const SKILLS: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/skills");
const BUNDLED_PROMPTS_MANIFEST: &str = ".bundled-manifest.json";
const LEGACY_BUNDLED_PROMPTS: &[(&str, &[&str])] = &[
    (
        "assistant.md",
        &[
            "c4ee9dae44e268f3792d1471c35301fd0bbe84a86001f204456654c7adfe7f22",
            "e259f1170b97af9734bc6c81b41a115cb0dfb0f0537b04e3b011b4920fda17db",
            "59752a46cdb011c2d63d5f53f1b44b91c06be8d904e603d87bb49f83999969b3",
            "84cd39a5eff9f6ce67fe957cb1cf58e0d84c7317343023244937e2546d5b9b1d",
            "b75529fc69f8333c55bace60dbb7264b9ef747400d8458ce99b58e9c77c0a015",
            "18fa5fa96e74181b231b37a6eb87d0174fb9db5c59a95d1e8075e3958460ac22",
            "7eefbb15ce72d6be6ee3360e3e6b43c563aed0ad0cdf24992e9ca32fcf1e9cdf",
        ],
    ),
    (
        "briefing.md",
        &[
            "3fcc71b07bb1cc88ef0c757506d6c8620b5ec16dd1c67bc598d94f7f665e3809",
            "f8d8a45761590c00d60352425e9a7b00d4203f0078d38ef96a3a1da378535019",
            "44c60d7c2b8bd4019d1b8ede0d960829411f287b717ffd28eac71305ea4b72cf",
        ],
    ),
    (
        "memory_archivist.md",
        &[
            "d3f76a882560a2faf2f9032c6281eb89c9237e01a313dfaa4a0b450a617cbb7f",
            "30468191cc3d28a84fb9ca5e1fd12b083fb24dd47c54f96fb06cfcb289ed96e2",
        ],
    ),
    (
        "patrol.md",
        &[
            "784b79593d2dc90e53b02c7e6af172dfa2a106dbe8a7bd157869b182a4351215",
            "ea86694f38b8eb97604e08e64e3c7b260da99b74c073dd7c3e3f7a7833267ecc",
            "09b73674af4c2a00b9b7f498d55fea6853586e0d38185917c210d34cf7236074",
        ],
    ),
    (
        "proactive_research.md",
        &[
            "b1f87fe811b515123b958a0f77d8fcf248f158f7c26e1c8d9fb6bb6c16694f81",
            "95e3b0d69ba960287a770575cb11f64760d333b2ea6259625a0fcba3f1e9a25f",
        ],
    ),
    (
        "worker_calendar.md",
        &[
            "7d87c93261860d6580630aad07ac0cc436f2d40af3875935cc9f6d2baaa7e8c5",
            "d304511d18ba8257b1891c97f2c9a350ca18d3959b92e2e646caa97df2d6239d",
            "85376135ea0bd1f243a7c031fde191c85a9a2d972c453770183948ad92676df6",
        ],
    ),
];
static SECRET_ENV_KEYS: OnceLock<Vec<String>> = OnceLock::new();

pub(crate) fn secret_env_keys() -> &'static [String] {
    SECRET_ENV_KEYS.get().map(Vec::as_slice).unwrap_or_default()
}

pub fn agent_home() -> PathBuf {
    expand_tilde(Path::new("~/.aumn/agent"))
}

pub fn is_profile_config(path: &Path) -> bool {
    let standard = agent_home().join("agent.toml");
    path == standard
        || std::path::absolute(path).is_ok_and(|p| p == standard)
        || path
            .canonicalize()
            .is_ok_and(|p| standard.canonicalize().is_ok_and(|s| p == s))
}

pub(crate) fn private_config_files() -> [PathBuf; 3] {
    let home = agent_home();
    ["agent.toml", "secrets.env", "mcp/config.toml"].map(|name| home.join(name))
}

pub fn migrate(path: &Path) -> Result<()> {
    use toml_edit::{DocumentMut, Item, Table, value};

    let path = path.canonicalize().context("找不到要迁移的配置文件")?;
    let original = fs::read_to_string(&path)?;
    let mut doc = original
        .parse::<DocumentMut>()
        .map_err(|_| anyhow::anyhow!("invalid TOML at {}", path.display()))?;
    let workspace = doc
        .entry("workspace")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .context("workspace must be a TOML table")?;
    if workspace.remove("allow_unrestricted_shell").is_some()
        || !workspace.contains_key("main_mode")
    {
        workspace.insert("main_mode", value("full-access"));
    }
    if !workspace.contains_key("pty_enabled") {
        workspace.insert("pty_enabled", value(true));
    }
    let scheduler = doc
        .entry("scheduler")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .context("scheduler must be a TOML table")?;
    let legacy_schedule_tool = scheduler
        .remove("schedule_tool")
        .and_then(|item| item.as_bool());
    if !scheduler.contains_key("cron_tool") {
        scheduler.insert("cron_tool", value(legacy_schedule_tool.unwrap_or(true)));
    }
    let tracking = doc
        .entry("tracking")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .context("tracking must be a TOML table")?;
    if !tracking.contains_key("enabled") {
        tracking.insert("enabled", value(true));
    }
    let updated = doc.to_string();
    let parsed_cfg = toml::from_str::<AgentConfig>(&updated)
        .map_err(|_| anyhow::anyhow!("invalid settings in {}", path.display()))?;
    let parent = path.parent().context("missing config directory")?;
    if is_profile_config(&path) {
        let prompts_dir = parent.join(expand_tilde(&parsed_cfg.prompts_dir));
        sync_bundled_prompts(&prompts_dir)?;
    }
    if updated == original && fs::metadata(&path)?.permissions().mode() & 0o7777 == 0o600 {
        return Ok(());
    }
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    tmp.write_all(updated.as_bytes())?;
    tmp.as_file().sync_all()?;
    ensure!(
        fs::read_to_string(&path)? == original,
        "配置在迁移期间已更改，请重试"
    );
    tmp.persist(&path)?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

fn private_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("create {}", path.display()))
}

fn seed(path: &Path, bytes: &[u8]) -> Result<()> {
    if path.is_file() {
        return Ok(());
    }
    let parent = path.parent().context("profile file has no parent")?;
    private_dir(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == ErrorKind::AlreadyExists && path.is_file() => Ok(()),
        Err(e) => Err(e.error).with_context(|| format!("install {}", path.display())),
    }
}

fn seed_tree(root: &Path, dir: &Dir<'_>) -> Result<()> {
    for file in dir.files() {
        seed(&root.join(file.path()), file.contents())?;
    }
    for child in dir.dirs() {
        seed_tree(root, child)?;
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn is_legacy_bundled_prompt(rel_key: &str, digest: &str) -> bool {
    LEGACY_BUNDLED_PROMPTS
        .iter()
        .find(|(name, _)| *name == rel_key)
        .is_some_and(|(_, hashes)| hashes.contains(&digest))
}

fn sync_bundled_prompts_dir(
    root: &Path,
    dir: &Dir<'_>,
    manifest: &mut BTreeMap<String, String>,
    manifest_dirty: &mut bool,
) -> Result<()> {
    for file in dir.files() {
        let rel = file.path();
        let rel_key = rel.to_string_lossy().replace('\\', "/");
        if rel_key == BUNDLED_PROMPTS_MANIFEST {
            continue;
        }
        let target = root.join(rel);
        let bundled = file.contents();
        let bundled_hash = sha256_hex(bundled);
        match fs::symlink_metadata(&target) {
            Err(err) if err.kind() == ErrorKind::NotFound => {
                seed(&target, bundled)?;
                manifest.insert(rel_key, bundled_hash);
                *manifest_dirty = true;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("inspect {}", target.display()));
            }
            Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
                // Never follow symlinks or clobber non-regular user files.
            }
            Ok(meta) => {
                let current =
                    fs::read(&target).with_context(|| format!("read {}", target.display()))?;
                let current_hash = sha256_hex(&current);
                if current_hash == bundled_hash {
                    if manifest.get(&rel_key) != Some(&bundled_hash) {
                        manifest.insert(rel_key, bundled_hash);
                        *manifest_dirty = true;
                    }
                    continue;
                }
                let unmodified_bundled = manifest
                    .get(&rel_key)
                    .is_some_and(|recorded| recorded == &current_hash)
                    || is_legacy_bundled_prompt(&rel_key, &current_hash);
                if unmodified_bundled {
                    let parent = target.parent().context("prompt file has no parent")?;
                    private_dir(parent)?;
                    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
                    let mode = meta.permissions().mode() & 0o777;
                    if mode != 0 {
                        tmp.as_file()
                            .set_permissions(fs::Permissions::from_mode(mode))?;
                    }
                    tmp.write_all(bundled)?;
                    tmp.as_file().sync_all()?;
                    if fs::read(&target).is_ok_and(|latest| sha256_hex(&latest) == current_hash) {
                        tmp.persist(&target)
                            .with_context(|| format!("upgrade {}", target.display()))?;
                        manifest.insert(rel_key, bundled_hash);
                        *manifest_dirty = true;
                    }
                }
            }
        }
    }
    for child in dir.dirs() {
        sync_bundled_prompts_dir(root, child, manifest, manifest_dirty)?;
    }
    Ok(())
}

pub(crate) fn sync_bundled_prompts(prompts_root: &Path) -> Result<()> {
    private_dir(prompts_root)?;
    let manifest_path = prompts_root.join(BUNDLED_PROMPTS_MANIFEST);
    let mut manifest: BTreeMap<String, String> = match fs::symlink_metadata(&manifest_path) {
        Ok(meta) if meta.file_type().is_file() => fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default(),
        _ => BTreeMap::new(),
    };
    let mut dirty = false;
    sync_bundled_prompts_dir(prompts_root, &PROMPTS, &mut manifest, &mut dirty)?;
    if dirty || !manifest_path.is_file() {
        if let Ok(meta) = fs::symlink_metadata(&manifest_path)
            && meta.file_type().is_symlink()
        {
            return Ok(());
        }
        let encoded = serde_json::to_vec_pretty(&manifest)?;
        let mut tmp = tempfile::NamedTempFile::new_in(prompts_root)?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        tmp.write_all(&encoded)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&manifest_path)
            .with_context(|| format!("write {}", manifest_path.display()))?;
    }
    Ok(())
}

pub fn ensure_runtime_dirs() -> Result<PathBuf> {
    let root = agent_home();
    ensure!(
        root.is_absolute(),
        "could not resolve the agent user's home directory"
    );
    for name in ["", "data", "memory", "workspace", "mcp"] {
        private_dir(&root.join(name))?;
    }
    let metadata = fs::symlink_metadata(&root)?;
    if metadata.is_dir() && metadata.permissions().mode() & 0o077 != 0 {
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    }
    sync_bundled_prompts(&root.join("prompts"))?;
    Ok(root)
}

/// Install bundled defaults without replacing edited files. Publish agent.toml last so a
/// partially interrupted first start can finish installing the other files on retry.
pub fn initialize() -> Result<PathBuf> {
    let root = ensure_runtime_dirs()?;
    let config = root.join("agent.toml");
    let mcp_config = root.join("mcp/config.toml");
    if !mcp_config.is_file() {
        let old = read_settings::<toml::Table>(&config)?.and_then(|mut t| t.remove("mcp"));
        let mcp = match old {
            Some(mut settings) => {
                if let Some(servers) = settings
                    .get_mut("servers")
                    .and_then(toml::Value::as_array_mut)
                {
                    for server in servers.iter_mut().filter_map(toml::Value::as_table_mut) {
                        let stdio = server
                            .get("transport")
                            .is_none_or(|value| value.as_str() == Some("stdio"));
                        if stdio
                            && let Some(cwd) = server.get_mut("cwd")
                            && let Some(path) = cwd.as_str()
                        {
                            let path = expand_tilde(Path::new(path));
                            if path.is_relative() {
                                *cwd = toml::Value::String(
                                    Path::new("..").join(path).to_string_lossy().into_owned(),
                                );
                            }
                        }
                    }
                }
                toml::to_string_pretty(&settings)?
            }
            None => toml::to_string_pretty(&McpConfig::default())?,
        };
        seed(&mcp_config, mcp.as_bytes())?;
    }
    seed(&root.join("secrets.env"), b"")?;
    seed_tree(&root.join("skills"), &SKILLS)?;
    if !config.is_file() {
        let mut defaults = AgentConfig::standalone();
        defaults.map_paths(|p| p.strip_prefix(&root).unwrap_or(p).to_owned());
        let mut settings = toml::Table::try_from(defaults)?;
        settings.remove("mcp");
        seed(&config, toml::to_string_pretty(&settings)?.as_bytes())?;
    }
    Ok(root)
}

/// Parse the entire file before the CLI applies any variables to its environment.
pub fn read_secrets() -> Result<Vec<(String, String)>> {
    let path = agent_home().join("secrets.env");
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    ensure!(!raw.contains('\0'), "invalid NUL in {}", path.display());
    // dotenvy's parse errors include the full input line. Do not attach them to CLI errors.
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let vars = dotenvy::from_read_iter(raw.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| anyhow::anyhow!("invalid environment file {}", path.display()))?;
    SECRET_ENV_KEYS.get_or_init(|| vars.iter().map(|(key, _)| key.clone()).collect());
    Ok(vars)
}

#[cfg(test)]
mod prompt_tests {
    use super::*;

    #[test]
    fn new_roles_are_seeded_and_persona_is_an_explicit_nonrecursive_slot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = AgentConfig {
            prompts_dir: dir.path().to_owned(),
            ..Default::default()
        };
        sync_bundled_prompts(dir.path())?;
        for file in PROMPTS.files() {
            assert_eq!(fs::read(dir.path().join(file.path()))?, file.contents());
        }

        fs::write(dir.path().join("SOUL.md"), "私人语气 {{SOUL}}")?;
        fs::write(dir.path().join("assistant.md"), "原有完整人设")?;
        fs::write(dir.path().join("AGENTS.md"), "工作约定")?;
        sync_bundled_prompts(dir.path())?;
        let main = cfg.role_prompt("assistant.md");
        assert!(main.contains("原有完整人设") && main.contains("工作约定"));
        assert!(!main.contains("私人语气"));
        for name in [
            "briefing.md",
            "background_report.md",
            "proactive_delivery.md",
            "schedule_delivery.md",
            "cron.md",
        ] {
            let prompt = cfg.role_prompt(name);
            assert_eq!(prompt.matches("私人语气 {{SOUL}}").count(), 1);
            assert!(!prompt.contains("工作约定"));
        }

        fs::write(dir.path().join("SOUL.md"), "\n")?;
        fs::write(dir.path().join("assistant.md"), "")?;
        let fallback = cfg.role_prompt("assistant.md");
        assert!(
            fallback.contains(
                &include_str!("../../config/prompts/SOUL.md")
                    .trim()
                    .replace("{{OWNER}}", &cfg.identity.owner_name)
            )
        );
        assert!(!fallback.contains("{{SOUL}}"));
        Ok(())
    }
}
