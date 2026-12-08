use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, ensure};
use include_dir::{Dir, include_dir};

use super::{AgentConfig, McpConfig, expand_tilde, read_settings};

const PROMPTS: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/config/prompts");
const SKILLS: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/skills");
static SECRET_ENV_KEYS: OnceLock<Vec<String>> = OnceLock::new();

pub(crate) fn secret_env_keys() -> &'static [String] {
    SECRET_ENV_KEYS.get().map(Vec::as_slice).unwrap_or_default()
}

pub fn agent_home() -> PathBuf {
    expand_tilde(Path::new("~/.aumn/agent"))
}

pub fn is_profile_config(path: &Path) -> bool {
    let standard = agent_home().join("agent.toml");
    std::path::absolute(path).is_ok_and(|p| p == standard)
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
    let updated = doc.to_string();
    toml::from_str::<AgentConfig>(&updated)
        .map_err(|_| anyhow::anyhow!("invalid settings in {}", path.display()))?;
    if updated == original && fs::metadata(&path)?.permissions().mode() & 0o7777 == 0o600 {
        return Ok(());
    }
    let parent = path.parent().context("missing config directory")?;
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
    seed_tree(&root.join("prompts"), &PROMPTS)?;
    if !config.is_file() {
        let mut defaults = AgentConfig::default();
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
