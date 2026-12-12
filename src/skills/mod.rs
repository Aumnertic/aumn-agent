use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::tools::approval::{Decision, ReviewCall};
use anyhow::{Context, Result, bail, ensure};
use rig_agent::tool::server::ToolServerHandle;
use rig_core::message::ToolName;
use rig_core::tool::{DynamicTool, Tool, ToolContext, ToolExecutionError, ToolOutput, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tracing::warn;

use crate::config::SkillsConfig;
use crate::store::{Store, UnlockedSkillTool, now_ms};
use crate::tools::AgentToolError;
use crate::tools::workspace::{ProcessGroupKillGuard, scrub_subprocess_env};

const FRONTMATTER_MAX_BYTES: u64 = 64 * 1024;
const SKILL_TOOL_MAX_OUTPUT_BYTES: usize = 64 * 1024;
const RESIDENT_TOOL_NAMES: &[&str] = &[
    "shell",
    "pty",
    "read",
    "write",
    "edit",
    "cal",
    "inbox",
    "memory",
    "load_skill",
    "dispatch_subagent",
    "manage_subagents",
    "manage_hooks",
    "cron",
    "schedule",
    "tracking",
    "browser",
    "ask_advisor",
    "web_search",
    "load_tool_namespace",
    "tool_search",
    "tool_describe",
    "tool_call",
];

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
pub struct SkillToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    pub script: String,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SkillFrontmatter {
    pub name: String,
    pub description: String,
    #[serde(default = "default_roles")]
    pub allowed_roles: Vec<SkillRole>,
    #[serde(default)]
    pub tools: Vec<SkillToolSpec>,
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
                for tool in &frontmatter.tools {
                    file_in_skill(&dir, Path::new(&tool.script))?;
                }
                Ok::<_, anyhow::Error>(Some(SkillSummary {
                    frontmatter,
                    skill_path: dir.join("SKILL.md"),
                }))
            })();
            match result {
                Ok(Some(skill)) => {
                    let existing_tools: BTreeSet<&str> = registry
                        .skills
                        .values()
                        .flat_map(|s| s.frontmatter.tools.iter().map(|t| t.name.as_str()))
                        .collect();
                    if skill
                        .frontmatter
                        .tools
                        .iter()
                        .any(|t| existing_tools.contains(t.name.as_str()))
                    {
                        warn!(
                            skill = skill.frontmatter.name,
                            "ignoring skill with duplicate tool name"
                        );
                        continue;
                    }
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
        let entries = skill_summaries(self.for_role(role));
        if entries.is_empty() {
            return None;
        }
        Some(format!(
            "<available_skills>\n需要执行匹配下列场景的任务时，先调用 `load_skill` 读取完整操作规程：\n{entries}</available_skills>"
        ))
    }

    pub fn list_available(&self) -> String {
        skill_summaries(
            self.skills
                .values()
                .filter(|skill| !skill.frontmatter.allowed_roles.is_empty()),
        )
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
        for tool in &frontmatter.tools {
            file_in_skill(dir, Path::new(&tool.script))?;
        }

        let is_primary_load = args.reference_path.is_none();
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
        let unlocked_tools = if is_primary_load {
            frontmatter
                .tools
                .iter()
                .map(|tool| tool.name.clone())
                .collect()
        } else {
            Vec::new()
        };
        Ok(LoadedSkill {
            name: frontmatter.name,
            description: frontmatter.description,
            content,
            companion_files,
            unlocked_tools,
        })
    }

    pub fn build_dynamic_tool_for_role(
        &self,
        skill_name: &str,
        tool_name: &str,
        caller_role: &str,
    ) -> Result<DynamicTool> {
        let skill = self
            .skills
            .get(skill_name)
            .with_context(|| format!("skill `{skill_name}` is not registered"))?;
        ensure!(
            skill.frontmatter.permits(caller_role),
            "skill `{skill_name}` is not allowed for role `{caller_role}`"
        );
        self.dynamic_tool(skill_name, tool_name, caller_role == "main")
    }

    pub fn build_dynamic_tool(&self, skill_name: &str, tool_name: &str) -> Result<DynamicTool> {
        self.dynamic_tool(skill_name, tool_name, false)
    }

    fn dynamic_tool(
        &self,
        skill_name: &str,
        tool_name: &str,
        foreground: bool,
    ) -> Result<DynamicTool> {
        let skill = self
            .skills
            .get(skill_name)
            .with_context(|| format!("skill `{skill_name}` is not registered"))?;
        let dir = skill
            .skill_path
            .parent()
            .context("missing skill directory")?
            .to_path_buf();
        let spec = skill
            .frontmatter
            .tools
            .iter()
            .find(|tool| tool.name == tool_name)
            .cloned()
            .with_context(|| format!("tool `{tool_name}` is not declared by `{skill_name}`"))?;
        let _ = file_in_skill(&dir, Path::new(&spec.script))?;
        let rig_name = ToolName::new(&spec.name)?;
        let script_rel = spec.script.clone();
        let timeout = Duration::from_secs(spec.timeout_secs.unwrap_or(30).max(1));
        let tool_label = spec.name.clone();
        Ok(DynamicTool::new_with_context(
            rig_name,
            spec.description,
            spec.parameters,
            move |context: &mut ToolContext, args: Value| {
                let dir = dir.clone();
                let script_rel = script_rel.clone();
                let tool_label = tool_label.clone();
                let review = context.scope::<ReviewCall>();
                Box::pin(async move {
                    let result = async {
                        ensure!(
                            !foreground || review.is_some(),
                            "前台 Skill 缺少命令审批上下文"
                        );
                        ensure!(
                            args.is_object() || args.is_null(),
                            "skill arguments must be a JSON object"
                        );
                        execute_skill(&dir, &script_rel, &tool_label, args, timeout, review).await
                    }
                    .await
                    .map_err(|e| ToolExecutionError::refused(format!("{e:#}")))?;
                    Ok(match result {
                        Value::String(text) => ToolOutput::text(text),
                        other => ToolOutput::json(other),
                    })
                })
            },
        ))
    }
}

// Mirror sibling paths around the snapshot so scripts can locate bundled files
// relative to either their working directory or their own file, even in a read-only skill.
fn stage_script(dir: &Path, script: &Path, scratch: &Path, content: &str) -> Result<PathBuf> {
    let mut source = dir.to_owned();
    let mut target = scratch.to_owned();
    for part in script.strip_prefix(dir)?.components() {
        let name = part.as_os_str();
        for entry in fs::read_dir(&source)? {
            let entry = entry?;
            if entry.file_name() != name {
                std::os::unix::fs::symlink(entry.path(), target.join(entry.file_name()))?;
            }
        }
        source.push(name);
        target.push(name);
        if source != script {
            fs::create_dir(&target)?;
        }
    }
    fs::write(&target, content)?;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700))?;
    Ok(target)
}

async fn execute_skill(
    dir: &Path,
    script_rel: &str,
    name: &str,
    args: Value,
    timeout: Duration,
    review: Option<Arc<ReviewCall>>,
) -> Result<Value> {
    let path = file_in_skill(dir, Path::new(script_rel))?;
    let interpreter = match path
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "sh" | "bash" => Some("bash"),
        "py" => Some("python3"),
        _ => None,
    };
    let scratch = tempfile::tempdir()?;
    let scratch_path = scratch.path().canonicalize()?;
    let (mut cmd, permit) = if let Some(review) = review {
        let content = fs::read_to_string(&path).context("review requires a UTF-8 script")?;
        let action = json!({"tool":name,"usage":"one-shot skill", "script_path":path,"script":content,
            "interpreter":interpreter.unwrap_or("shebang"),"arguments":args,"cwd":dir,"timeout_secs":timeout.as_secs()});
        let permit = match review.review(action).await? {
            Decision::Return(result) => return Ok(result),
            Decision::Execute(permit) => permit,
        };
        let staged = stage_script(dir, &path, &scratch_path, &content)?;
        let mut argv = vec![
            OsStr::new("-c"),
            OsStr::new("exec \"$@\""),
            OsStr::new("skill"),
        ];
        if let Some(program) = interpreter {
            argv.push(OsStr::new(program));
        }
        argv.push(staged.as_os_str());
        let cmd = review
            .turn
            .workspace()
            .with_skill_directory(dir)
            .build_sandboxed_bash(&argv, &scratch_path)?;
        (cmd, Some(permit))
    } else {
        let cmd = if let Some(program) = interpreter {
            let mut cmd = Command::new(program);
            cmd.arg(&path);
            cmd
        } else {
            Command::new(&path)
        };
        (cmd, None)
    };
    let args_json = serde_json::to_vec(&args)?;
    cmd.current_dir(dir)
        .env("SKILL_ARGS_JSON", std::str::from_utf8(&args_json)?)
        .env("TMPDIR", &scratch_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    scrub_subprocess_env(&mut cmd);
    let mut child = match &permit {
        Some(p) => p.spawn(&mut cmd)?,
        None => cmd.spawn()?,
    };
    let mut guard = ProcessGroupKillGuard::new(child.id());
    let mut input = child.stdin.take().context("missing skill stdin")?;
    let stdout = child.stdout.take().context("missing skill stdout")?;
    let stderr = child.stderr.take().context("missing skill stderr")?;
    let feed = async move {
        let _ = input.write_all(&args_json).await;
        drop(input);
        Ok::<(), std::io::Error>(())
    };
    let collect = async {
        tokio::try_join!(
            feed,
            drain_skill_pipe(stdout),
            drain_skill_pipe(stderr),
            child.wait()
        )
    };
    let (_, stdout, stderr, status) = tokio::time::timeout(timeout, collect)
        .await
        .context("skill tool timed out")??;
    guard.disarm();
    let result = if status.success() {
        let text = String::from_utf8_lossy(&stdout);
        serde_json::from_str(text.trim()).unwrap_or_else(|_| Value::String(text.trim().to_owned()))
    } else {
        let error = format!(
            "skill tool {name} exited {status}: {}",
            String::from_utf8_lossy(&stderr)
                .trim()
                .chars()
                .take(500)
                .collect::<String>()
        );
        if permit.is_none() {
            bail!("{error}");
        }
        json!({"error":error})
    };
    if let Some(permit) = permit {
        permit.finish(&result)?;
    }
    Ok(result)
}

async fn drain_skill_pipe(mut pipe: impl tokio::io::AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            return Ok(out);
        }
        out.extend_from_slice(&buf[..n.min(SKILL_TOOL_MAX_OUTPUT_BYTES.saturating_sub(out.len()))]);
    }
}

pub(crate) fn is_valid_slug(name: &str) -> bool {
    let valid_start = |ch: u8| ch.is_ascii_lowercase() || ch.is_ascii_digit();
    let mut bytes = name.bytes();
    name.len() <= 64
        && bytes.next().is_some_and(valid_start)
        && bytes.all(|ch| valid_start(ch) || matches!(ch, b'_' | b'-'))
}

fn skill_summaries<'a>(skills: impl Iterator<Item = &'a SkillSummary>) -> String {
    let mut entries = String::new();
    for skill in skills {
        let _ = writeln!(
            entries,
            "- {}: {}",
            skill.frontmatter.name,
            description_summary(&skill.frontmatter.description)
        );
    }
    entries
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
    let mut seen_tools = BTreeSet::new();
    for tool in &frontmatter.tools {
        ensure!(
            is_valid_slug(&tool.name),
            "invalid skill tool name `{}` in `{expected_name}`",
            tool.name
        );
        ensure!(
            !RESIDENT_TOOL_NAMES.contains(&tool.name.as_str()),
            "skill tool `{}` in `{expected_name}` conflicts with a resident tool",
            tool.name
        );
        ensure!(
            seen_tools.insert(tool.name.as_str()),
            "duplicate skill tool `{}` in `{expected_name}`",
            tool.name
        );
        ensure!(
            !tool.description.trim().is_empty(),
            "empty description for skill tool `{}`",
            tool.name
        );
        ensure!(
            tool.parameters.is_object(),
            "parameters for skill tool `{}` must be a JSON Schema object",
            tool.name
        );
    }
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unlocked_tools: Vec<String>,
}

#[derive(Clone)]
pub struct SkillUnlockSink {
    pub store: Store,
    pub logical_session_key: String,
    pub active_session_key: String,
    pub handle: Arc<Mutex<Option<ToolServerHandle>>>,
}

#[derive(Clone)]
pub struct LoadSkillTool {
    pub registry: Arc<SkillRegistry>,
    pub caller_role: &'static str,
    pub unlock_sink: Option<SkillUnlockSink>,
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
        let is_primary = args.reference_path.is_none();
        let loaded = tokio::task::spawn_blocking(move || registry.load(role, &args))
            .await
            .context("skill reader failed")??;

        if is_primary
            && !loaded.unlocked_tools.is_empty()
            && let Some(sink) = self.unlock_sink.clone()
        {
            let skill_name = loaded.name.clone();
            let to_unlock: Vec<UnlockedSkillTool> = loaded
                .unlocked_tools
                .iter()
                .map(|tool_name| UnlockedSkillTool {
                    skill_name: skill_name.clone(),
                    tool_name: tool_name.clone(),
                })
                .collect();
            let newly_added =
                tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<String>> {
                    let before: BTreeSet<String> = sink
                        .store
                        .get_chat_session(&sink.logical_session_key)?
                        .filter(|s| s.active_session_key == sink.active_session_key)
                        .map(|s| {
                            s.unlocked_tools
                                .into_iter()
                                .filter(|t| t.skill_name != crate::mcp::MCP_NAMESPACE_SENTINEL)
                                .map(|t| t.tool_name)
                                .collect()
                        })
                        .unwrap_or_default();
                    let after = sink.store.append_session_unlocked_tools(
                        &sink.logical_session_key,
                        &sink.active_session_key,
                        &to_unlock,
                    )?;
                    let _ = sink.store.touch_session_activity(
                        &sink.logical_session_key,
                        &sink.active_session_key,
                        now_ms(),
                    );
                    Ok(after
                        .into_iter()
                        .filter(|t| t.skill_name == skill_name && !before.contains(&t.tool_name))
                        .map(|t| t.tool_name)
                        .collect())
                })
                .await
                .context("skill unlock persistence failed")??;

            if !newly_added.is_empty()
                && let Some(handle) = self
                    .unlock_sink
                    .as_ref()
                    .and_then(|s| s.handle.lock().unwrap_or_else(|e| e.into_inner()).clone())
            {
                for tool_name in newly_added {
                    let dyn_tool = self.registry.build_dynamic_tool_for_role(
                        &loaded.name,
                        &tool_name,
                        role,
                    )?;
                    handle.add_dynamic_tool(dyn_tool);
                }
            }
        }

        Ok(loaded)
    }
}
