//! `plugin.toml` Manifest Schema Parser & Security Validator.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

use crate::mcp_hub::registry::semver_engine::{SemVer, VersionReq};

/// Top-level `plugin.toml` manifest structure for an Aumn-Agent Skill & MCP Plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub plugin: PluginMetadata,
    #[serde(default)]
    pub dependencies: BTreeMap<String, DependencySpec>,
    #[serde(default)]
    pub capabilities: PluginCapabilities,
    #[serde(default)]
    pub env: BTreeMap<String, EnvVarSpec>,
    #[serde(default)]
    pub mcp_servers: Vec<PluginMcpServerEntry>,
    #[serde(default)]
    pub skills: Vec<PluginSkillEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginMetadata {
    pub id: String,
    pub name: String,
    pub version: SemVer,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_agent_version: Option<VersionReq>,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Dependency specification supporting either `"^1.2.0"` shorthand or a full
/// `{ version = "^1.2.0", optional = true, features = ["..."] }` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DependencySpec {
    Simple(VersionReq),
    Detailed {
        version: VersionReq,
        #[serde(default)]
        optional: bool,
        #[serde(default)]
        features: Vec<String>,
    },
}

impl DependencySpec {
    pub fn version_req(&self) -> &VersionReq {
        match self {
            Self::Simple(r) => r,
            Self::Detailed { version, .. } => version,
        }
    }

    pub fn is_optional(&self) -> bool {
        match self {
            Self::Simple(_) => false,
            Self::Detailed { optional, .. } => *optional,
        }
    }
}

/// Security capabilities requested by a plugin package.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCapabilities {
    #[serde(default)]
    pub fs_read: BTreeSet<String>,
    #[serde(default)]
    pub fs_write: BTreeSet<String>,
    #[serde(default)]
    pub network_hosts: BTreeSet<String>,
    #[serde(default)]
    pub subprocess_bins: BTreeSet<String>,
    #[serde(default)]
    pub secret_env: BTreeSet<String>,
    #[serde(default)]
    pub allow_destructive_tools: bool,
    #[serde(default)]
    pub allow_sampling: bool,
}

/// Declarative environment variable or secret contract inside `[env.<VAR>]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvVarSpec {
    #[serde(default = "default_true")]
    pub required: bool,
    #[serde(default)]
    pub secret: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(default)]
    pub choices: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecated_alias: Option<String>,
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginMcpTransport {
    Stdio,
    StreamableHttp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginMcpServerEntry {
    pub name: String,
    pub transport: PluginMcpTransport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default = "default_priority")]
    pub priority: i32,
}

const fn default_priority() -> i32 {
    50
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSkillEntry {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub allowed_roles: Vec<String>,
}

impl PluginManifest {
    /// Parses and validates a `plugin.toml` document.
    pub fn parse_toml(raw_toml: &str) -> Result<Self, Vec<String>> {
        let manifest: Self =
            toml::from_str(raw_toml).map_err(|e| vec![format!("TOML syntax error: {e}")])?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn to_toml_pretty(&self) -> Result<String, String> {
        toml::to_string_pretty(self).map_err(|e| format!("TOML encode error: {e}"))
    }

    /// Performs comprehensive structural, path-confinement, and capability
    /// cross-validation, returning every violation found.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();

        if !is_valid_plugin_slug(&self.plugin.id) {
            errors.push(format!(
                "invalid `plugin.id` `{}`: must match `[a-z0-9][a-z0-9_-]{{1,63}}`",
                self.plugin.id
            ));
        }
        if self.plugin.name.trim().is_empty() {
            errors.push("`plugin.name` must not be empty".into());
        }
        if self.dependencies.contains_key(&self.plugin.id) {
            errors.push(format!(
                "plugin `{}` cannot declare a self-dependency",
                self.plugin.id
            ));
        }
        for dep_id in self.dependencies.keys() {
            if !is_valid_plugin_slug(dep_id) {
                errors.push(format!("invalid dependency id `{dep_id}`"));
            }
        }

        // Cross-check `[env]` against `capabilities.secret_env`:
        for (env_key, spec) in &self.env {
            if !is_valid_env_key(env_key) {
                errors.push(format!(
                    "invalid environment variable identifier `{env_key}`"
                ));
            }
            if spec.secret && !self.capabilities.secret_env.contains(env_key) {
                errors.push(format!(
                    "secret env var `{env_key}` must also be declared in `capabilities.secret_env`"
                ));
            }
            if let Some(pat) = &spec.pattern
                && regex::Regex::new(pat).is_err()
            {
                errors.push(format!("invalid regex `pattern` on env `{env_key}`: `{pat}`"));
            }
        }

        // Validate MCP server transport completeness and capability declaration:
        let mut seen_servers = BTreeSet::new();
        for srv in &self.mcp_servers {
            if !is_valid_plugin_slug(&srv.name) {
                errors.push(format!("invalid `mcp_servers.name` `{}`", srv.name));
            }
            if !seen_servers.insert(&srv.name) {
                errors.push(format!("duplicate MCP server entry `{}`", srv.name));
            }
            match srv.transport {
                PluginMcpTransport::Stdio => {
                    let Some(cmd) = &srv.command else {
                        errors.push(format!(
                            "stdio MCP server `{}` requires `command`",
                            srv.name
                        ));
                        continue;
                    };
                    let bin_base = Path::new(cmd)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(cmd.as_str());
                    if !self.capabilities.subprocess_bins.contains(cmd)
                        && !self.capabilities.subprocess_bins.contains(bin_base)
                    {
                        errors.push(format!(
                            "stdio MCP server `{}` binary `{cmd}` must be declared in `capabilities.subprocess_bins`",
                            srv.name
                        ));
                    }
                }
                PluginMcpTransport::StreamableHttp => {
                    let Some(url) = &srv.url else {
                        errors.push(format!(
                            "streamable_http MCP server `{}` requires `url`",
                            srv.name
                        ));
                        continue;
                    };
                    if !url.starts_with("https://") && !url.starts_with("http://") {
                        errors.push(format!(
                            "MCP server `{}` URL `{url}` must start with `http://` or `https://`",
                            srv.name
                        ));
                    }
                }
            }
        }

        // Validate skill relative path confinement (rejecting absolute paths & `..`):
        let mut seen_skills = BTreeSet::new();
        for sk in &self.skills {
            if !is_valid_plugin_slug(&sk.name) {
                errors.push(format!("invalid skill name `{}`", sk.name));
            }
            if !seen_skills.insert(&sk.name) {
                errors.push(format!("duplicate skill `{}`", sk.name));
            }
            if !is_confined_relative_path(&sk.path) {
                errors.push(format!(
                    "skill `{}` path `{}` escapes plugin root (must be relative without `..`)",
                    sk.name, sk.path
                ));
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

pub fn is_valid_plugin_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    if bytes.len() < 2 || bytes.len() > 64 {
        return false;
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

pub fn is_valid_env_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && (bytes[0].is_ascii_uppercase() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
}

pub fn is_confined_relative_path(raw: &str) -> bool {
    if raw.trim().is_empty() {
        return false;
    }
    let p = Path::new(raw);
    if p.is_absolute() {
        return false;
    }
    let mut has_normal = false;
    for comp in p.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    has_normal
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_plugin_toml_and_rejects_path_traversal_or_undeclared_secrets() {
        let valid = r#"
            [plugin]
            id = "github-enterprise"
            name = "GitHub Enterprise Pack"
            version = "1.4.2"
            tags = ["git", "devops"]

            [dependencies]
            core-oauth = "^2.1.0"

            [capabilities]
            network_hosts = ["api.github.com"]
            subprocess_bins = ["gh-mcp-bridge"]
            secret_env = ["GITHUB_PAT"]

            [env.GITHUB_PAT]
            required = true
            secret = true
            pattern = "^ghp_[A-Za-z0-9]+$"

            [[mcp_servers]]
            name = "gh-bridge"
            transport = "stdio"
            command = "gh-mcp-bridge"

            [[skills]]
            name = "pr-reviewer"
            path = "skills/pr_reviewer/SKILL.md"
        "#;
        let parsed = PluginManifest::parse_toml(valid).unwrap();
        assert_eq!(parsed.plugin.id, "github-enterprise");

        let bad = valid.replace("skills/pr_reviewer/SKILL.md", "../../etc/passwd");
        let errs = PluginManifest::parse_toml(&bad).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("escapes plugin root")));
    }
}
