use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::config::SkillsConfig;
use crate::tools::AgentToolError;

const FRONTMATTER_MAX_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillRole {
    Main,
    AssistantWorker,
    AcpCoder,
    Patrol,
    BriefingWriter,
}

impl SkillRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::AssistantWorker => "assistant_worker",
            Self::AcpCoder => "acp_coder",
            Self::Patrol => "patrol",
            Self::BriefingWriter => "briefing_writer",
        }
    }
}

fn default_roles() -> Vec<SkillRole> {
    vec![SkillRole::Main, SkillRole::AssistantWorker]
}

#[derive(Debug, Clone, Deserialize)]
pub struct SkillFrontmatter {
    pub name: String,
    pub description: String,
    #[serde(default = "default_roles")]
    pub allowed_roles: Vec<SkillRole>,
}

impl SkillFrontmatter {
    fn permits(&self, role: &str) -> bool {
        self.allowed_roles
            .iter()
            .any(|allowed| allowed.as_str() == role)
    }
}

#[derive(Debug, Clone)]
pub struct SkillSummary {
    pub frontmatter: SkillFrontmatter,
    pub skill_path: PathBuf,
}

#[derive(Debug, Default)]
pub struct SkillRegistry {
    skills: BTreeMap<String, SkillSummary>,
    max_read_bytes: usize,
}

impl SkillRegistry {
    pub fn scan(cfg: &SkillsConfig) -> Self {
        let mut registry = Self {
            max_read_bytes: cfg.max_read_bytes,
            ..Self::default()
        };
        if !cfg.enabled {
            return registry;
        }
        let entries = match cfg.dir.canonicalize().and_then(fs::read_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return registry,
            Err(err) => {
                warn!(path = %cfg.dir.display(), %err, "could not scan skills directory");
                return registry;
            }
        };
        for entry in entries {
            let result = (|| {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    return Ok(None);
                }
                let name = entry.file_name();
                let name = name.to_str().context("non-UTF-8 skill directory name")?;
                ensure!(is_valid_slug(name), "invalid skill directory name: {name}");
                let dir = entry.path();
                let skill_path = file_in_skill(&dir, Path::new("SKILL.md"))?;
                let mut file = BufReader::new(File::open(&skill_path)?);
                let frontmatter = read_frontmatter(&mut file, name)?;
                Ok::<_, anyhow::Error>(Some(SkillSummary {
                    frontmatter,
                    skill_path: dir.join("SKILL.md"),
                }))
            })();
            match result {
                Ok(Some(skill)) => {
                    registry
                        .skills
                        .insert(skill.frontmatter.name.clone(), skill);
                }
                Ok(None) => {}
                Err(err) => warn!(%err, "ignoring invalid skill directory"),
            }
        }
        registry
    }

    fn for_role(&self, role: &str) -> impl Iterator<Item = &SkillSummary> {
        self.skills
            .values()
            .filter(move |skill| skill.frontmatter.permits(role))
    }

    pub fn render_catalog_for_role(&self, role: &str) -> Option<String> {
        let mut entries = String::new();
        for skill in self.for_role(role) {
            let _ = writeln!(
                entries,
                "- {}: {}",
                skill.frontmatter.name,
                description_summary(&skill.frontmatter.description)
            );
        }
        if entries.is_empty() {
            return None;
        }
        Some(format!(
            "<available_skills>\n需要执行匹配下列场景的任务时，先调用 `load_skill` 读取完整操作规程：\n{entries}</available_skills>"
        ))
    }

    pub(crate) fn append_catalog(&self, preamble: &mut String, role: &str) {
        if let Some(catalog) = self.render_catalog_for_role(role) {
            preamble.push_str("\n\n");
            preamble.push_str(&catalog);
        }
    }

    pub(crate) fn coder_skill_index(&self) -> Option<String> {
        let mut entries = String::new();
        for skill in self.for_role("acp_coder") {
            let Some(dir) = skill.skill_path.parent() else {
                continue;
            };
            if let Ok(path) = file_in_skill(dir, Path::new("SKILL.md")) {
                let _ = writeln!(
                    entries,
                    "- {}: {}（读取 `{}`）",
                    skill.frontmatter.name,
                    description_summary(&skill.frontmatter.description),
                    path.display()
                );
            }
        }
        (!entries.is_empty()).then(|| format!("## 可按需查阅的技能\n{}", entries.trim_end()))
    }

    pub fn load(&self, caller_role: &str, args: &LoadSkillArgs) -> Result<LoadedSkill> {
        ensure!(is_valid_slug(&args.name), "invalid skill name");
        let skill = self
            .skills
            .get(&args.name)
            .context("skill is not available")?;
        let not_permitted = || {
            format!(
                "skill `{}` is not permitted for role `{caller_role}`",
                args.name
            )
        };
        ensure!(
            skill.frontmatter.permits(caller_role),
            "{}",
            not_permitted()
        );

        let dir = skill
            .skill_path
            .parent()
            .context("missing skill directory")?;
        let skill_file = file_in_skill(dir, Path::new("SKILL.md"))?;
        let mut reader = BufReader::new(File::open(&skill_file)?);
        let frontmatter = read_frontmatter(&mut reader, &args.name)?;
        ensure!(frontmatter.permits(caller_role), "{}", not_permitted());

        let (content, companion_files) = if let Some(reference) = &args.reference_path {
            let path = file_in_skill(dir, Path::new(reference))?;
            if path == skill_file {
                (read_utf8_prefix(reader, self.max_read_bytes)?, Vec::new())
            } else {
                (
                    read_utf8_prefix(File::open(path)?, self.max_read_bytes)?,
                    Vec::new(),
                )
            }
        } else {
            let mut companions = Vec::new();
            collect_companions(dir, dir, &mut companions)?;
            companions.sort_unstable();
            (read_utf8_prefix(reader, self.max_read_bytes)?, companions)
        };
        Ok(LoadedSkill {
            name: frontmatter.name,
            description: frontmatter.description,
            content,
            companion_files,
        })
    }
}

pub(crate) fn is_valid_slug(name: &str) -> bool {
    let valid_start = |ch: u8| ch.is_ascii_lowercase() || ch.is_ascii_digit();
    let mut bytes = name.bytes();
    name.len() <= 64
        && bytes.next().is_some_and(valid_start)
        && bytes.all(|ch| valid_start(ch) || matches!(ch, b'_' | b'-'))
}

fn description_summary(description: &str) -> String {
    description
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect()
}

fn read_frontmatter(reader: &mut impl BufRead, expected_name: &str) -> Result<SkillFrontmatter> {
    let mut reader = reader.take(FRONTMATTER_MAX_BYTES);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    ensure!(line.trim_end() == "---", "missing skill YAML frontmatter");
    let mut yaml = String::new();
    loop {
        line.clear();
        ensure!(
            reader.read_line(&mut line)? > 0,
            "unterminated skill YAML frontmatter"
        );
        if line.trim_end() == "---" {
            break;
        }
        yaml.push_str(&line);
    }
    let frontmatter: SkillFrontmatter = serde_yaml_ng::from_str(&yaml)?;
    ensure!(
        frontmatter.name == expected_name,
        "skill name must match its directory: {expected_name}"
    );
    ensure!(
        !frontmatter.description.trim().is_empty(),
        "empty skill description: {expected_name}"
    );
    Ok(frontmatter)
}

fn file_in_skill(dir: &Path, relative: &Path) -> Result<PathBuf> {
    ensure!(
        !relative.as_os_str().is_empty()
            && !relative.to_string_lossy().contains("..")
            && relative
                .components()
                .all(|component| matches!(component, Component::Normal(_))),
        "invalid skill reference path"
    );
    let root = dir.canonicalize()?;
    ensure!(
        dir == root,
        "skill directory no longer resolves to its registered location"
    );
    let path = root.join(relative).canonicalize()?;
    ensure!(
        path.starts_with(&root) && path != root && path.is_file(),
        "skill path escapes its directory or is not a regular file"
    );
    Ok(path)
}

fn collect_companions(root: &Path, dir: &Path, paths: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let relative = path.strip_prefix(root)?;
        if entry.file_type()?.is_dir() {
            collect_companions(root, &path, paths)?;
        } else if relative != Path::new("SKILL.md")
            && let Some(name) = relative.to_str()
            && file_in_skill(root, relative).is_ok()
        {
            paths.push(name.to_string());
        }
    }
    Ok(())
}

fn read_utf8_prefix(reader: impl Read, max_bytes: usize) -> Result<String> {
    let mut bytes = Vec::new();
    reader.take(max_bytes as u64).read_to_end(&mut bytes)?;
    match std::str::from_utf8(&bytes) {
        Ok(s) => Ok(s.to_string()),
        Err(err) if err.error_len().is_none() && bytes.len() == max_bytes => {
            bytes.truncate(err.valid_up_to());
            Ok(String::from_utf8(bytes)?)
        }
        Err(err) => bail!("skill is not valid UTF-8: {err}"),
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LoadSkillArgs {
    pub name: String,
    /// Optional path relative to the named skill's directory.
    pub reference_path: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct LoadedSkill {
    pub name: String,
    pub description: String,
    pub content: String,
    pub companion_files: Vec<String>,
}

#[derive(Clone)]
pub struct LoadSkillTool {
    pub registry: Arc<SkillRegistry>,
    pub caller_role: &'static str,
}

impl Tool for LoadSkillTool {
    const NAME: &'static str = "load_skill";
    type Args = LoadSkillArgs;
    type Output = LoadedSkill;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Read the instructions for an available skill or one of its reference files.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        let registry = Arc::clone(&self.registry);
        let role = self.caller_role;
        Ok(
            tokio::task::spawn_blocking(move || registry.load(role, &args))
                .await
                .context("skill reader failed")??,
        )
    }
}
