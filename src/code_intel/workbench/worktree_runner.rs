use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use uuid::Uuid;

use crate::code_intel::patch::{AtomicEditTransaction, PatchDialect};
use crate::code_intel::types::{CodeIntelError, CodeIntelResult};

const MAX_CAPTURED_STREAM_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellCheckCmd {
    pub program: String,
    pub args: Vec<String>,
}

impl ShellCheckCmd {
    pub fn new(program: impl Into<String>, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    pub fn display_line(&self) -> String {
        if self.args.is_empty() {
            self.program.clone()
        } else {
            format!("{} {}", self.program, self.args.join(" "))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExperimentSpec {
    pub id: String,
    pub label: String,
    pub base_ref: String,
    pub patch_text: Option<String>,
    pub patch_dialect: PatchDialect,
    pub verification_commands: Vec<ShellCheckCmd>,
    pub timeout_per_command: Duration,
    pub env_overrides: Vec<(String, String)>,
}

impl ExperimentSpec {
    pub fn new(label: impl Into<String>, base_ref: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4().simple().to_string()[..12].to_string(),
            label: label.into(),
            base_ref: base_ref.into(),
            patch_text: None,
            patch_dialect: PatchDialect::Auto,
            verification_commands: Vec::new(),
            timeout_per_command: Duration::from_secs(60),
            env_overrides: Vec::new(),
        }
    }

    pub fn with_patch(mut self, patch_text: impl Into<String>, dialect: PatchDialect) -> Self {
        self.patch_text = Some(patch_text.into());
        self.patch_dialect = dialect;
        self
    }

    pub fn with_command(mut self, cmd: ShellCheckCmd) -> Self {
        self.verification_commands.push(cmd);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRunOutcome {
    pub command: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
}

impl CommandRunOutcome {
    pub fn succeeded(&self) -> bool {
        !self.timed_out && self.exit_code == Some(0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiffStatSummary {
    pub files_changed: usize,
    pub insertions: usize,
    pub deletions: usize,
}

impl DiffStatSummary {
    pub fn total_churn(&self) -> usize {
        self.insertions + self.deletions
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentReport {
    pub experiment_id: String,
    pub label: String,
    pub worktree_path: PathBuf,
    pub patch_applied: bool,
    pub patch_error: Option<String>,
    pub diff_stat: DiffStatSummary,
    pub unified_diff: String,
    pub command_outcomes: Vec<CommandRunOutcome>,
    pub all_checks_passed: bool,
    pub total_duration_ms: u64,
}

/// Manages isolated ephemeral Git worktrees to evaluate candidate agent patches safely.
pub struct WorktreeExperimentRunner {
    repo_root: PathBuf,
    scratch_worktrees_root: PathBuf,
}

impl WorktreeExperimentRunner {
    pub fn new(repo_root: impl Into<PathBuf>, scratch_worktrees_root: impl Into<PathBuf>) -> Self {
        Self {
            repo_root: repo_root.into(),
            scratch_worktrees_root: scratch_worktrees_root.into(),
        }
    }

    /// Runs a single isolated experiment inside a detached temporary git worktree and cleans it up if `cleanup` is true.
    pub async fn run_experiment(
        &self,
        spec: &ExperimentSpec,
        cleanup_after: bool,
    ) -> CodeIntelResult<ExperimentReport> {
        let started = Instant::now();
        std::fs::create_dir_all(&self.scratch_worktrees_root).map_err(|e| CodeIntelError::Io {
            path: self.scratch_worktrees_root.display().to_string(),
            message: e.to_string(),
        })?;

        let wt_dir = self
            .scratch_worktrees_root
            .join(format!("exp-{}", sanitize_slug(&spec.id)));
        if wt_dir.exists() {
            let _ = self.remove_worktree(&wt_dir).await;
        }

        let add_out = run_bounded_command(
            &self.repo_root,
            "git",
            &[
                "worktree".to_string(),
                "add".to_string(),
                "--detach".to_string(),
                wt_dir.to_string_lossy().into_owned(),
                spec.base_ref.clone(),
            ],
            &[],
            Duration::from_secs(30),
        )
        .await?;

        if !add_out.succeeded() {
            return Err(CodeIntelError::Workbench(format!(
                "git worktree add failed: {}",
                add_out.stderr.trim()
            )));
        }

        let eval_res = self.evaluate_in_worktree(&wt_dir, spec, started).await;
        if cleanup_after {
            let _ = self.remove_worktree(&wt_dir).await;
        }
        eval_res
    }

    /// Runs multiple competing candidate patches and returns reports ordered best-first
    /// (passing checks -> minimal churn -> fastest runtime).
    pub async fn run_tournament(
        &self,
        specs: &[ExperimentSpec],
        cleanup_after: bool,
    ) -> CodeIntelResult<Vec<ExperimentReport>> {
        let mut reports = Vec::with_capacity(specs.len());
        for spec in specs {
            reports.push(self.run_experiment(spec, cleanup_after).await?);
        }
        reports.sort_by(|a, b| {
            b.all_checks_passed
                .cmp(&a.all_checks_passed)
                .then_with(|| b.patch_applied.cmp(&a.patch_applied))
                .then_with(|| a.diff_stat.total_churn().cmp(&b.diff_stat.total_churn()))
                .then_with(|| a.total_duration_ms.cmp(&b.total_duration_ms))
        });
        Ok(reports)
    }

    pub async fn remove_worktree(&self, wt_dir: &Path) -> CodeIntelResult<()> {
        let _ = run_bounded_command(
            &self.repo_root,
            "git",
            &[
                "worktree".to_string(),
                "remove".to_string(),
                "--force".to_string(),
                wt_dir.to_string_lossy().into_owned(),
            ],
            &[],
            Duration::from_secs(20),
        )
        .await;
        if wt_dir.exists() {
            let _ = std::fs::remove_dir_all(wt_dir);
        }
        let _ = run_bounded_command(
            &self.repo_root,
            "git",
            &["worktree".to_string(), "prune".to_string()],
            &[],
            Duration::from_secs(15),
        )
        .await;
        Ok(())
    }

    async fn evaluate_in_worktree(
        &self,
        wt_dir: &Path,
        spec: &ExperimentSpec,
        started: Instant,
    ) -> CodeIntelResult<ExperimentReport> {
        let mut patch_applied = true;
        let mut patch_error = None;

        if let Some(patch_text) = &spec.patch_text {
            let mut tx = AtomicEditTransaction::new(wt_dir, spec.label.clone());
            match tx
                .stage_patch_text(patch_text, spec.patch_dialect)
                .and_then(|_| tx.commit(None))
            {
                Ok(_) => {}
                Err(err) => {
                    patch_applied = false;
                    patch_error = Some(err.to_string());
                }
            }
        }

        let mut command_outcomes = Vec::new();
        let mut all_checks_passed = patch_applied;

        if patch_applied {
            for cmd in &spec.verification_commands {
                let outcome = run_bounded_command(
                    wt_dir,
                    &cmd.program,
                    &cmd.args,
                    &spec.env_overrides,
                    spec.timeout_per_command,
                )
                .await?;
                let ok = outcome.succeeded();
                command_outcomes.push(outcome);
                if !ok {
                    all_checks_passed = false;
                    break;
                }
            }
        }

        let (diff_stat, unified_diff) = self.capture_worktree_diff(wt_dir).await?;
        Ok(ExperimentReport {
            experiment_id: spec.id.clone(),
            label: spec.label.clone(),
            worktree_path: wt_dir.to_path_buf(),
            patch_applied,
            patch_error,
            diff_stat,
            unified_diff,
            command_outcomes,
            all_checks_passed,
            total_duration_ms: started.elapsed().as_millis() as u64,
        })
    }

    async fn capture_worktree_diff(
        &self,
        wt_dir: &Path,
    ) -> CodeIntelResult<(DiffStatSummary, String)> {
        let _ = run_bounded_command(
            wt_dir,
            "git",
            &["add".to_string(), "-N".to_string(), ".".to_string()],
            &[],
            Duration::from_secs(10),
        )
        .await;

        let numstat = run_bounded_command(
            wt_dir,
            "git",
            &["diff".to_string(), "--numstat".to_string()],
            &[],
            Duration::from_secs(15),
        )
        .await?;

        let mut stat = DiffStatSummary::default();
        for line in numstat.stdout.lines() {
            let mut parts = line.split_whitespace();
            let Some(ins_s) = parts.next() else {
                continue;
            };
            let Some(del_s) = parts.next() else {
                continue;
            };
            if parts.next().is_some() {
                stat.files_changed += 1;
                stat.insertions += ins_s.parse::<usize>().unwrap_or(0);
                stat.deletions += del_s.parse::<usize>().unwrap_or(0);
            }
        }

        let patch_out = run_bounded_command(
            wt_dir,
            "git",
            &["diff".to_string()],
            &[],
            Duration::from_secs(15),
        )
        .await?;

        Ok((stat, patch_out.stdout))
    }
}

pub async fn run_bounded_command(
    cwd: &Path,
    program: &str,
    args: &[String],
    env_overrides: &[(String, String)],
    timeout: Duration,
) -> CodeIntelResult<CommandRunOutcome> {
    let cmd_display = if args.is_empty() {
        program.to_string()
    } else {
        format!("{program} {}", args.join(" "))
    };
    let start = Instant::now();

    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in env_overrides {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().map_err(|e| {
        CodeIntelError::Workbench(format!("failed spawning `{cmd_display}` in {}: {e}", cwd.display()))
    })?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let read_out = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = r
                .take(MAX_CAPTURED_STREAM_BYTES as u64)
                .read_to_end(&mut buf)
                .await;
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let read_err = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = r
                .take(MAX_CAPTURED_STREAM_BYTES as u64)
                .read_to_end(&mut buf)
                .await;
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => {
            let stdout = read_out.await.unwrap_or_default();
            let stderr = read_err.await.unwrap_or_default();
            Ok(CommandRunOutcome {
                command: cmd_display,
                exit_code: status.code(),
                timed_out: false,
                duration_ms: start.elapsed().as_millis() as u64,
                stdout,
                stderr,
            })
        }
        Ok(Err(e)) => Err(CodeIntelError::Workbench(format!(
            "error waiting for `{cmd_display}`: {e}"
        ))),
        Err(_) => {
            let _ = child.kill().await;
            let stdout = read_out.await.unwrap_or_default();
            let stderr = read_err.await.unwrap_or_default();
            Ok(CommandRunOutcome {
                command: cmd_display,
                exit_code: None,
                timed_out: true,
                duration_ms: start.elapsed().as_millis() as u64,
                stdout,
                stderr,
            })
        }
    }
}

fn sanitize_slug(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .collect()
}
