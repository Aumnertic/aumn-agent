//! Environment Variable & Secret Requirement Checker for Plugins.
//! Evaluates `[env.<VAR>]` manifest contracts against an injected environment
//! map (never mutating global `std::env`), checks regex patterns and allowed
//! choices, surfaces deprecated aliases, redacts secrets in diagnostics, and
//! renders `.env.example` templates.

use std::collections::BTreeMap;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::mcp_hub::registry::manifest::{EnvVarSpec, PluginManifest};

/// Diagnostic status of a single declared `[env.<KEY>]` requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EnvVarStatus {
    Satisfied {
        display_value: String,
        used_default: bool,
        used_deprecated_alias: Option<String>,
    },
    OptionalUnset,
    MissingRequired,
    InvalidFormat {
        reason: String,
    },
}

/// Complete environment verification report for a `PluginManifest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvVerificationReport {
    pub plugin_id: String,
    pub all_satisfied: bool,
    pub statuses: BTreeMap<String, EnvVarStatus>,
    /// Resolved key-value map ready to inject into the plugin's subprocess
    /// environment (including applied defaults and mapped deprecated aliases).
    pub resolved_runtime_env: BTreeMap<String, String>,
    pub warnings: Vec<String>,
}

/// Captures `std::env::vars()` into an immutable `BTreeMap` snapshot.
pub fn snapshot_process_env() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

/// Masks sensitive secret strings so diagnostic logs never leak raw tokens
/// (e.g. `"ghp_1234567890abcdef"` -> `"ghp_****cdef"`).
pub fn redact_secret_value(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    if chars.len() <= 8 {
        return "****".to_owned();
    }
    let prefix: String = chars[..3].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}****{suffix}")
}

/// Evaluates all `[env]` requirements declared by `manifest` against `provided_env`.
pub fn check_plugin_env(
    manifest: &PluginManifest,
    provided_env: &BTreeMap<String, String>,
) -> EnvVerificationReport {
    let mut statuses = BTreeMap::new();
    let mut resolved_runtime_env = BTreeMap::new();
    let mut warnings = Vec::new();
    let mut all_satisfied = true;

    for (key, spec) in &manifest.env {
        let (raw_opt, used_default, used_alias) = resolve_raw_value(key, spec, provided_env);

        let Some(val) = raw_opt else {
            if spec.required {
                all_satisfied = false;
                statuses.insert(key.clone(), EnvVarStatus::MissingRequired);
            } else {
                statuses.insert(key.clone(), EnvVarStatus::OptionalUnset);
            }
            continue;
        };

        if let Some(alias) = &used_alias {
            warnings.push(format!(
                "env `{alias}` is deprecated for plugin `{}`; migrate to `{key}`",
                manifest.plugin.id
            ));
        }

        if let Err(reason) = validate_env_value(&val, spec) {
            all_satisfied = false;
            statuses.insert(key.clone(), EnvVarStatus::InvalidFormat { reason });
            continue;
        }

        let display_value = if spec.secret {
            redact_secret_value(&val)
        } else {
            val.clone()
        };
        resolved_runtime_env.insert(key.clone(), val);
        statuses.insert(
            key.clone(),
            EnvVarStatus::Satisfied {
                display_value,
                used_default,
                used_deprecated_alias: used_alias,
            },
        );
    }

    EnvVerificationReport {
        plugin_id: manifest.plugin.id.clone(),
        all_satisfied,
        statuses,
        resolved_runtime_env,
        warnings,
    }
}

fn resolve_raw_value(
    key: &str,
    spec: &EnvVarSpec,
    env: &BTreeMap<String, String>,
) -> (Option<String>, bool, Option<String>) {
    if let Some(v) = env.get(key).filter(|s| !s.is_empty()) {
        return (Some(v.clone()), false, None);
    }
    if let Some(alias) = &spec.deprecated_alias
        && let Some(v) = env.get(alias).filter(|s| !s.is_empty())
    {
        return (Some(v.clone()), false, Some(alias.clone()));
    }
    if let Some(def) = &spec.default {
        return (Some(def.clone()), true, None);
    }
    (None, false, None)
}

fn validate_env_value(val: &str, spec: &EnvVarSpec) -> Result<(), String> {
    if !spec.choices.is_empty() && !spec.choices.iter().any(|c| c == val) {
        return Err(format!(
            "value is not one of allowed choices: [{}]",
            spec.choices.join(", ")
        ));
    }
    if let Some(pat) = &spec.pattern {
        let re = Regex::new(pat).map_err(|e| format!("invalid schema regex `{pat}`: {e}"))?;
        if !re.is_match(val) {
            return Err(format!("value does not match required pattern `{pat}`"));
        }
    }
    Ok(())
}

/// Renders a self-documented `.env.example` template for `manifest`.
pub fn generate_dotenv_template(manifest: &PluginManifest) -> String {
    let mut out = format!(
        "# Environment configuration for {} ({}@{})\n",
        manifest.plugin.name, manifest.plugin.id, manifest.plugin.version
    );
    for (key, spec) in &manifest.env {
        out.push('\n');
        let req_tag = if spec.required { "REQUIRED" } else { "optional" };
        let sec_tag = if spec.secret { ", secret" } else { "" };
        if let Some(desc) = &spec.description {
            out.push_str(&format!("# [{req_tag}{sec_tag}] {desc}\n"));
        } else {
            out.push_str(&format!("# [{req_tag}{sec_tag}]\n"));
        }
        if !spec.choices.is_empty() {
            out.push_str(&format!("# Allowed values: {}\n", spec.choices.join(" | ")));
        }
        let sample = spec.default.as_deref().unwrap_or("");
        out.push_str(&format!("{key}={sample}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_patterns_choices_deprecated_aliases_and_redacts_secrets() {
        let manifest = PluginManifest::parse_toml(
            r#"
            [plugin]
            id = "slack-bot"
            name = "Slack Bot"
            version = "1.0.0"

            [capabilities]
            secret_env = ["SLACK_BOT_TOKEN"]

            [env.SLACK_BOT_TOKEN]
            required = true
            secret = true
            pattern = "^xoxb-[0-9A-Za-z-]+$"
            deprecated_alias = "LEGACY_SLACK_TOKEN"

            [env.LOG_MODE]
            required = false
            choices = ["compact", "json"]
            default = "json"
            "#,
        )
        .unwrap();

        let mut env = BTreeMap::new();
        env.insert("LEGACY_SLACK_TOKEN".into(), "xoxb-9876543210-secret".into());

        let rep = check_plugin_env(&manifest, &env);
        assert!(rep.all_satisfied);
        assert_eq!(rep.warnings.len(), 1);
        assert_eq!(rep.resolved_runtime_env["LOG_MODE"], "json");
        match &rep.statuses["SLACK_BOT_TOKEN"] {
            EnvVarStatus::Satisfied { display_value, .. } => {
                assert!(display_value.contains("****"));
                assert!(!display_value.contains("9876543210"));
            }
            other => panic!("unexpected status: {other:?}"),
        }
    }
}
