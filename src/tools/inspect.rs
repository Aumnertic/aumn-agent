use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::config::{AgentConfig, expand_tilde};
use crate::store::{Store, SubagentTaskRecord, now_ms};
use crate::subagents::providers::validate_auth_path_isolation;

use super::AgentToolError;

pub struct InspectPolicy {
    roots: Vec<PathBuf>,
    private_paths: Vec<PathBuf>,
    isolated_homes: Arc<[PathBuf]>,
    max_bytes: usize,
    git_timeout: Duration,
}

impl InspectPolicy {
    pub fn new(cfg: &AgentConfig) -> Self {
        let roots = if cfg.inspect.allowed_roots.is_empty() {
            vec![
                cfg.models.acp_coder.default_workspace.clone(),
                cfg.memory.repo_path.clone(),
            ]
        } else {
            cfg.inspect.allowed_roots.clone()
        };
        let db = expand_tilde(&cfg.db_path);
        let mut private_paths = Vec::from(crate::config::home::private_config_files());
        private_paths.extend(cfg.settings_path.iter().cloned());
        private_paths.extend([
            expand_tilde(&cfg.models.worker.codex_auth_path),
            crate::config::home::agent_home().join("codex_auth.json"),
            expand_tilde(Path::new("~/.codex/auth.json")),
            expand_tilde(&cfg.prompts_dir),
            db.with_added_extension("serve.lock"),
            db.clone(),
        ]);
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = db.as_os_str().to_owned();
            sidecar.push(suffix);
            private_paths.push(sidecar.into());
        }
        Self {
            roots: roots.iter().map(|path| expand_tilde(path)).collect(),
            private_paths,
            isolated_homes: Arc::clone(&cfg.runtime_isolated_homes),
            max_bytes: cfg.inspect.max_output_bytes,
            git_timeout: Duration::from_millis(cfg.inspect.git_timeout_ms),
        }
    }

    fn validate_root(&self, path: &Path) -> Result<()> {
        ensure!(
            self.roots
                .iter()
                .filter_map(|root| root.canonicalize().ok())
                .any(|root| root.is_dir() && path.starts_with(root)),
            "inspection path is outside allowed roots"
        );
        Ok(())
    }

    fn validate_spelling(&self, path: &Path) -> Result<()> {
        ensure!(
            !path
                .components()
                .any(|part| matches!(part, Component::Normal(name) if is_sensitive(name))),
            "sensitive path is excluded from inspection"
        );
        Ok(())
    }

    fn validate_file(&self, path: &Path) -> Result<()> {
        self.validate_spelling(path)?;
        for peer_home in self.isolated_homes.iter() {
            let expanded = expand_tilde(peer_home);
            let protected = super::workspace::canonicalize_best_effort(&expanded);
            ensure!(
                !path.starts_with(&expanded)
                    && !path.starts_with(&protected)
                    && !same_file(&protected, path),
                "inspection path belongs to another isolated aumn-agent instance"
            );
        }
        for private in &self.private_paths {
            let expanded = expand_tilde(private);
            let protected = super::workspace::canonicalize_best_effort(&expanded);
            ensure!(
                !path.starts_with(&expanded)
                    && !path.starts_with(&protected)
                    && !same_file(&protected, path),
                "private runtime file is excluded from inspection"
            );
        }
        validate_auth_path_isolation(path)?;
        Ok(())
    }

    fn path_inside_root(&self, path: &Path) -> Result<PathBuf> {
        let path = expand_tilde(path);
        let path = if path.is_relative() {
            self.roots
                .first()
                .context("no inspection root configured")?
                .join(path)
        } else {
            path
        };
        self.validate_spelling(&path)?;
        let canonical = path
            .canonicalize()
            .context("inspection path does not exist")?;
        self.validate_spelling(&canonical)?;
        self.validate_root(&canonical)?;
        self.validate_file(&canonical)?;
        Ok(canonical)
    }

    fn validate_diff_path(&self, root: &Path, relative: &Path) -> Result<()> {
        ensure!(
            !relative.as_os_str().is_empty()
                && relative
                    .components()
                    .all(|part| matches!(part, Component::Normal(_))),
            "file_path must be a path relative to the repository root"
        );
        self.validate_spelling(relative)?;
        let candidate = root.join(relative);
        let mut ancestor = candidate.as_path();
        loop {
            match ancestor.canonicalize() {
                Ok(path) => {
                    ensure!(path.starts_with(root), "diff path escapes the repository");
                    self.validate_spelling(&path)?;
                    if ancestor == candidate {
                        ensure!(path.is_file(), "file_path must name a file");
                        self.validate_file(&path)?;
                    }
                    return Ok(());
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    ensure!(
                        !fs::symlink_metadata(ancestor).is_ok_and(|meta| meta.is_symlink()),
                        "invalid diff symlink"
                    );
                    ancestor = ancestor
                        .parent()
                        .context("diff path has no repository ancestor")?;
                }
                Err(err) => return Err(err.into()),
            }
        }
    }
}

fn is_sensitive(name: &OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_lowercase();
    matches!(
        name.as_str(),
        ".env" | ".git" | ".codex" | ".ssh" | ".aws" | ".gnupg"
    ) || name.starts_with(".env.")
        || name.ends_with(".env")
        || name.starts_with("secrets.")
        || (name.contains("auth") && (name.ends_with(".json") || name.contains(".json.")))
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
}

fn same_file(first: &Path, second: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::metadata(first), fs::metadata(second)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        first == second
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InspectSubagentRunArgs {
    pub task_id: String,
}

#[derive(Debug, Serialize)]
pub struct InspectedSubagentRun {
    #[serde(flatten)]
    pub task: SubagentTaskRecord,
    pub duration_ms: i64,
}

#[derive(Clone)]
pub struct InspectSubagentRunTool {
    pub store: Store,
}

impl Tool for InspectSubagentRunTool {
    const NAME: &'static str = "inspect_subagent_run";
    type Args = InspectSubagentRunArgs;
    type Output = InspectedSubagentRun;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Read a subagent's stored specification, status, result, error and duration by task_id."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        let store = self.store.clone();
        Ok(tokio::task::spawn_blocking(move || {
            let task = store
                .get_subagent_task(&args.task_id)?
                .context("subagent task not found")?;
            let duration_ms = task
                .finished_at_ms
                .unwrap_or_else(now_ms)
                .saturating_sub(task.started_at_ms)
                .max(0);
            Ok::<_, anyhow::Error>(InspectedSubagentRun { task, duration_ms })
        })
        .await
        .context("subagent record reader failed")??)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InspectFileSliceArgs {
    pub path: String,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct InspectedFileSlice {
    pub path: PathBuf,
    pub start_line: usize,
    pub end_line: usize,
    pub content: String,
    pub truncated: bool,
}

#[derive(Clone)]
pub struct InspectFileSliceTool {
    pub policy: Arc<InspectPolicy>,
}

impl Tool for InspectFileSliceTool {
    const NAME: &'static str = "inspect_file_slice";
    type Args = InspectFileSliceArgs;
    type Output = InspectedFileSlice;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Read a numbered UTF-8 slice of a file inside allowed roots. Sensitive files are excluded."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        let policy = Arc::clone(&self.policy);
        Ok(
            tokio::task::spawn_blocking(move || read_slice(&policy, args))
                .await
                .context("file inspection task failed")??,
        )
    }
}

fn read_slice(policy: &InspectPolicy, args: InspectFileSliceArgs) -> Result<InspectedFileSlice> {
    let path = policy.path_inside_root(&expand_tilde(Path::new(&args.path)))?;
    policy.validate_file(&path)?;
    let start = args.start_line.unwrap_or(1);
    let requested_end = args.end_line.unwrap_or(usize::MAX);
    ensure!(
        start > 0 && requested_end >= start,
        "invalid 1-based line range"
    );
    let end = requested_end.min(start.saturating_add(199));
    let mut reader = BufReader::new(File::open(&path)?);
    let mut result = InspectedFileSlice {
        path,
        start_line: start,
        end_line: start - 1,
        content: String::new(),
        truncated: false,
    };
    for _ in 1..start {
        if reader.skip_until(b'\n')? == 0 {
            return Ok(result);
        }
    }
    for line_number in start..=end {
        if reader.fill_buf()?.is_empty() {
            return Ok(result);
        }
        let prefix = format!("{line_number} | ");
        let Some(budget) = policy
            .max_bytes
            .checked_sub(result.content.len() + prefix.len())
            .filter(|&n| n > 0)
        else {
            result.truncated = true;
            return Ok(result);
        };
        let mut line = Vec::new();
        (&mut reader)
            .take(budget as u64)
            .read_until(b'\n', &mut line)?;
        let cut = line.len() == budget && !line.ends_with(b"\n") && !reader.fill_buf()?.is_empty();
        ensure!(!line.contains(&0), "file is not UTF-8 text");
        let text = match std::str::from_utf8(&line) {
            Ok(text) => text,
            Err(err) if cut && err.error_len().is_none() => {
                std::str::from_utf8(&line[..err.valid_up_to()])?
            }
            Err(_) => bail!("file is not UTF-8 text"),
        };
        result.content.push_str(&prefix);
        result.content.push_str(text);
        result.end_line = line_number;
        if cut {
            result.truncated = true;
            return Ok(result);
        }
    }
    result.truncated = requested_end > end && !reader.fill_buf()?.is_empty();
    Ok(result)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InspectRepoStatusArgs {
    pub repo_path: String,
    pub file_path: Option<String>,
    pub max_diff_lines: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct InspectedRepoStatus {
    pub repo_path: PathBuf,
    pub status: String,
    pub recent_commits: String,
    pub diff_stat: String,
    pub file_diff: Option<String>,
    pub truncated: bool,
}

#[derive(Clone)]
pub struct InspectRepoStatusTool {
    pub policy: Arc<InspectPolicy>,
}

impl Tool for InspectRepoStatusTool {
    const NAME: &'static str = "inspect_repo_status";
    type Args = InspectRepoStatusArgs;
    type Output = InspectedRepoStatus;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Read Git status, recent commits and diff statistics. Supply a relative file_path to read its bounded diff.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        Ok(
            tokio::time::timeout(self.policy.git_timeout, inspect_repo(&self.policy, args))
                .await
                .context("Git inspection timed out")??,
        )
    }
}

async fn inspect_repo(
    policy: &InspectPolicy,
    args: InspectRepoStatusArgs,
) -> Result<InspectedRepoStatus> {
    let path = policy.path_inside_root(&expand_tilde(Path::new(&args.repo_path)))?;
    ensure!(
        path.is_dir(),
        "repo_path must name a Git worktree directory"
    );
    let file = args.file_path.as_deref().map(Path::new);
    if let Some(relative) = file {
        policy.validate_diff_path(&path, relative)?;
    }
    let mut git = GitReader {
        root: &path,
        overrides: Vec::new(),
    };
    let top = git.run(["rev-parse", "--show-toplevel"], 16 * 1024).await?;
    ensure!(
        top.exit.success() && !top.cut,
        "could not locate Git worktree"
    );
    let actual_root = Path::new(top.text()?.trim_end_matches(['\n', '\r'])).canonicalize()?;
    ensure!(
        actual_root == path,
        "repo_path must be the root of the Git worktree"
    );
    git.disable_filters().await?;

    let mut budget = OutputBudget {
        remaining: policy.max_bytes,
        truncated: false,
    };
    let status = budget
        .capture(
            &git,
            &["status", "--short", "--branch", "--ignore-submodules=all"],
            None,
        )
        .await?;
    let head = git
        .run(["rev-parse", "--verify", "--quiet", "HEAD"], 128)
        .await?;
    let recent_commits = if head.exit.success() {
        budget
            .capture(&git, &["log", "-n", "3", "--oneline", "--no-notes"], None)
            .await?
    } else {
        String::new()
    };
    let diff_stat = budget
        .capture(
            &git,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=all",
                "--stat",
            ],
            None,
        )
        .await?;
    let file_diff = if let Some(file) = args.file_path.as_deref() {
        let lines = args.max_diff_lines.unwrap_or(120).min(200);
        Some(
            budget
                .capture(
                    &git,
                    &[
                        "diff",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--ignore-submodules=all",
                        "--",
                        file,
                    ],
                    Some(lines),
                )
                .await?,
        )
    } else {
        None
    };
    Ok(InspectedRepoStatus {
        repo_path: path,
        status,
        recent_commits,
        diff_stat,
        file_diff,
        truncated: budget.truncated,
    })
}

struct GitReader<'a> {
    root: &'a Path,
    overrides: Vec<OsString>,
}

impl GitReader<'_> {
    async fn run(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        cap: usize,
    ) -> Result<GitOutput> {
        let mut command = Command::new("git");
        command
            .env_clear()
            .env(
                "PATH",
                std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin")),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "")
            .args([
                "--no-pager",
                "--no-optional-locks",
                "--literal-pathspecs",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "color.ui=false",
            ])
            .args(&self.overrides)
            .arg("-C")
            .arg(self.root)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().context("could not start Git")?;
        let mut stdout = child.stdout.take().context("missing Git stdout")?;
        let mut content = Vec::new();
        let mut cut = false;
        let mut buffer = [0; 8192];
        loop {
            let size = stdout.read(&mut buffer).await?;
            if size == 0 {
                break;
            }
            let keep = size.min(cap.saturating_sub(content.len()));
            content.extend_from_slice(&buffer[..keep]);
            cut |= keep < size;
        }
        Ok(GitOutput {
            exit: child.wait().await?,
            content,
            cut,
        })
    }

    async fn disable_filters(&mut self) -> Result<()> {
        // Status/diff may otherwise execute a repository's registered clean filters.
        let cfg = self
            .run(["config", "--null", "--name-only", "--list"], 256 * 1024)
            .await?;
        ensure!(
            cfg.exit.success() && !cfg.cut,
            "could not check Git filters"
        );
        let filters: BTreeSet<_> = cfg
            .text()?
            .split('\0')
            .filter_map(|key| {
                key.strip_prefix("filter.")?
                    .rsplit_once('.')
                    .map(|(name, _)| name)
            })
            .collect();
        for name in filters {
            for (key, value) in [
                ("clean", ""),
                ("smudge", ""),
                ("process", ""),
                ("required", "false"),
            ] {
                self.overrides.extend([
                    OsString::from("-c"),
                    OsString::from(format!("filter.{name}.{key}={value}")),
                ]);
            }
        }
        Ok(())
    }
}

struct GitOutput {
    exit: ExitStatus,
    content: Vec<u8>,
    cut: bool,
}

impl GitOutput {
    fn text(&self) -> Result<&str> {
        match std::str::from_utf8(&self.content) {
            Ok(text) => Ok(text),
            Err(err) if self.cut && err.error_len().is_none() => {
                Ok(std::str::from_utf8(&self.content[..err.valid_up_to()])?)
            }
            Err(err) => Err(err.into()),
        }
    }
}

struct OutputBudget {
    remaining: usize,
    truncated: bool,
}

impl OutputBudget {
    async fn capture(
        &mut self,
        git: &GitReader<'_>,
        args: &[&str],
        lines: Option<usize>,
    ) -> Result<String> {
        let output = git.run(args, self.remaining).await?;
        ensure!(
            output.exit.success(),
            "Git {} failed ({})",
            args[0],
            output.exit
        );
        let text = output.text()?;
        let end = lines
            .and_then(|lines| {
                if lines == 0 {
                    return Some(0);
                }
                text.match_indices('\n')
                    .nth(lines - 1)
                    .map(|(offset, _)| offset + 1)
            })
            .unwrap_or(text.len());
        self.truncated |= output.cut || end < text.len();
        self.remaining -= end;
        Ok(text[..end].to_owned())
    }
}
