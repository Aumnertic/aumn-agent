use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tracing::info;

use super::acp;
use super::providers::validate_auth_path_isolation;
use crate::config::{
    AcpCoderBackend, AcpCoderConfig, AgentConfig, CoderTool, MemoryConfig, WorkerModelConfig,
    expand_tilde,
};

/// Runs an external coding agent in a validated workspace or a managed Git worktree.
#[derive(Clone, Debug)]
pub struct AcpCoderRunner {
    cfg: AcpCoderConfig,
    memory_root: PathBuf,
    service_auth: PathBuf,
    db_path: PathBuf,
    private_paths: Vec<PathBuf>,
    codex_adapter: Option<PathBuf>,
}

struct GitWorkspace {
    root: PathBuf,
    common_dir: PathBuf,
}

impl AcpCoderRunner {
    pub(crate) fn for_backend(&self, backend: AcpCoderBackend) -> Result<Self> {
        Ok(Self {
            cfg: self.cfg.for_backend(backend)?,
            memory_root: self.memory_root.clone(),
            service_auth: self.service_auth.clone(),
            db_path: self.db_path.clone(),
            private_paths: self.private_paths.clone(),
            codex_adapter: self.codex_adapter.clone(),
        })
    }

    pub(crate) fn with_private_paths(mut self, paths: &[PathBuf]) -> Self {
        self.private_paths = paths.to_vec();
        self
    }

    pub(crate) fn interactive_label(&self) -> &'static str {
        match self.cfg.backend {
            AcpCoderBackend::Agy => "agy_acp",
            AcpCoderBackend::Codex if self.codex_adapter.is_some() => "codex_acp",
            AcpCoderBackend::Codex => "codex_interactive",
        }
    }

    pub(crate) fn backend(&self) -> AcpCoderBackend {
        self.cfg.backend
    }

    pub fn new(cfg: AcpCoderConfig) -> Self {
        Self::with_memory_root(cfg, MemoryConfig::default().repo_path)
    }

    pub fn with_memory_root(cfg: AcpCoderConfig, memory_root: PathBuf) -> Self {
        Self::with_protected_paths(
            cfg,
            memory_root,
            WorkerModelConfig::default().codex_auth_path,
            AgentConfig::default().db_path,
        )
    }

    pub fn with_protected_paths(
        mut cfg: AcpCoderConfig,
        memory_root: PathBuf,
        service_auth: PathBuf,
        db_path: PathBuf,
    ) -> Self {
        if let Some(path) = CoderTool::Codex.resolve(&cfg) {
            cfg.codex_bin = path.to_string_lossy().into_owned();
        }
        if let Some(path) = CoderTool::Agy.resolve(&cfg) {
            cfg.agy_bin = path.to_string_lossy().into_owned();
        }
        Self {
            codex_adapter: CoderTool::CodexAcp.resolve(&cfg),
            private_paths: Vec::new(),
            cfg,
            memory_root,
            service_auth,
            db_path,
        }
    }

    pub(crate) fn check_auxiliary_directory(&self, dir: &Path) -> Result<()> {
        let protected = canonical_location(&self.memory_root)?;
        reject_overlap(&dir.canonicalize()?, &protected)
    }

    async fn checked_workspace(
        &self,
        repo_path: Option<&str>,
        memory: &Path,
    ) -> Result<(PathBuf, Option<GitWorkspace>)> {
        let selected = repo_path
            .filter(|s| !s.trim().is_empty())
            .map(|s| expand_tilde(Path::new(s)))
            .unwrap_or_else(|| expand_tilde(&self.cfg.default_workspace));
        let workdir = selected
            .canonicalize()
            .with_context(|| format!("invalid acp_coder workspace {}", selected.display()))?;
        self.check_root(&workdir, memory)?;

        if !workdir
            .ancestors()
            .any(|parent| parent.join(".git").exists())
        {
            return Ok((workdir, None));
        }
        // A linked worktree can store its metadata outside the requested workspace.
        let mut git = Command::new("git");
        clear_git_overrides(&mut git);
        let info = git
            .current_dir(&workdir)
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--show-toplevel",
                "--absolute-git-dir",
                "--git-common-dir",
            ])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await?;
        ensure!(
            info.status.success(),
            "could not verify Git workspace boundaries"
        );
        let output = String::from_utf8(info.stdout)?;
        let [root, git_dir, common_dir] = output
            .lines()
            .collect::<Vec<_>>()
            .try_into()
            .map_err(|_| anyhow::anyhow!("unexpected Git workspace paths"))?;
        let root = Path::new(root).canonicalize()?;
        ensure!(
            workdir.starts_with(&root),
            "Git worktree does not contain the requested workspace"
        );
        self.check_root(&root, memory)?;
        let common_dir = Path::new(common_dir).canonicalize()?;
        reject_overlap(&Path::new(git_dir).canonicalize()?, memory)?;
        reject_overlap(&common_dir, memory)?;
        Ok((workdir, Some(GitWorkspace { root, common_dir })))
    }

    fn check_root(&self, path: &Path, memory: &Path) -> Result<()> {
        reject_overlap(path, memory)?;
        ensure!(
            path.is_dir() && self.cfg.allows_workspace(path),
            "acp_coder workspace must be a directory inside an allowed root"
        );
        Ok(())
    }

    fn check_protected_workspace(&self, workspace: &Path, memory: &Path, db: &Path) -> Result<()> {
        reject_overlap(workspace, memory)?;
        if self.cfg.allow_outside_workspace || self.cfg.backend == AcpCoderBackend::Agy {
            let private_files = crate::config::home::private_config_files();
            let codex_home_auth = std::env::var_os("CODEX_HOME")
                .filter(|path| !path.is_empty())
                .map(|path| PathBuf::from(path).join("auth.json"));
            for path in private_files
                .iter()
                .map(PathBuf::as_path)
                .chain([db, &self.service_auth, Path::new("~/.codex/auth.json")])
                .chain(codex_home_auth.as_deref())
            {
                let protected = canonical_location(path)?;
                ensure!(
                    !protected.starts_with(workspace) && !workspace.starts_with(&protected),
                    "acp_coder workspace overlaps protected agent data"
                );
            }
        }
        Ok(())
    }

    pub(crate) async fn default_workspace_for_doctor(&self) -> Result<(PathBuf, Option<PathBuf>)> {
        let memory = canonical_location(&self.memory_root)?;
        let db = canonical_location(&self.db_path)?;
        let (selected, git) = self.checked_workspace(None, &memory).await?;
        let root = git.as_ref().map_or(selected.as_path(), |repo| &repo.root);
        for &backend in self.cfg.enabled_backends() {
            self.for_backend(backend)?
                .check_protected_workspace(root, &memory, &db)?;
        }
        let common_dir = git
            .filter(|_| self.cfg.use_worktree)
            .map(|repo| repo.common_dir);
        Ok((selected, common_dir))
    }
}

struct PreparedCoderWorkspace {
    workdir: PathBuf,
    worktree: Option<PathBuf>,
    git_root: Option<PathBuf>,
    protected: Vec<PathBuf>,
}

impl AcpCoderRunner {
    async fn prepare_validated_workdir(
        &self,
        task_id: &str,
        repo_path: Option<&str>,
    ) -> Result<PreparedCoderWorkspace> {
        anyhow::ensure!(self.cfg.enabled, "models.acp_coder.enabled is false");
        self.cfg.validate_backend()?;
        let memory = canonical_location(&self.memory_root)?;
        let (selected, git) = self.checked_workspace(repo_path, &memory).await?;
        let git_root = git.map(|repo| repo.root);
        let db = canonical_location(&self.db_path)?;
        self.check_protected_workspace(git_root.as_deref().unwrap_or(&selected), &memory, &db)?;
        let worktree = match git_root.as_deref() {
            Some(root) if self.cfg.use_worktree => {
                Some(self.create_worktree(task_id, root, &db, &memory).await?)
            }
            _ => None,
        };
        let workdir = match (git_root.as_deref(), &worktree) {
            (Some(root), Some(worktree)) => {
                let checkout = worktree.canonicalize()?;
                let dir = checkout
                    .join(selected.strip_prefix(root)?)
                    .canonicalize()
                    .context("requested directory is missing in the managed Git worktree")?;
                ensure!(
                    dir.is_dir() && dir.starts_with(&checkout),
                    "requested directory escapes the managed Git worktree"
                );
                self.check_protected_workspace(&dir, &memory, &db)?;
                dir
            }
            _ => selected,
        };
        let protected = self.protected_paths(git_root.as_deref().zip(worktree.as_deref()))?;
        Ok(PreparedCoderWorkspace {
            workdir,
            worktree,
            git_root,
            protected,
        })
    }

    fn acp_launch(
        &self,
        prepared: &PreparedCoderWorkspace,
        isolated_home: Option<&Path>,
    ) -> Result<Option<acp::Launch>> {
        let mut temporary_home = None;
        let mut cmd = match self.cfg.backend {
            AcpCoderBackend::Agy => {
                let mut cmd = Command::new(&self.cfg.agy_bin);
                cmd.args(["acp", "--sandbox"]);
                cmd
            }
            AcpCoderBackend::Codex => {
                let Some(adapter) = &self.codex_adapter else {
                    return Ok(None);
                };
                let home = match isolated_home {
                    Some(path) => path,
                    None => temporary_home.insert(tempfile::tempdir()?).path(),
                };
                self.check_auxiliary_directory(home)?;
                validate_auth_path_isolation(&home.join("auth.json"))?;
                let mut config = toml::Table::new();
                config.insert("model".into(), self.cfg.model.clone().into());
                config.insert(
                    "model_reasoning_effort".into(),
                    self.cfg.reasoning_effort.clone().into(),
                );
                if let Some(tier) = self.cfg.codex_service_tier() {
                    config.insert("service_tier".into(), tier.into());
                }
                config.insert("cli_auth_credentials_store".into(), "file".into());
                config.insert("default_permissions".into(), "aumn_worker".into());
                if self.cfg.sandbox_mode == "danger-full-access" {
                    config.insert("approval_policy".into(), "on-request".into());
                    config.insert("approvals_reviewer".into(), "auto_review".into());
                } else {
                    config.insert("approval_policy".into(), "never".into());
                }
                let mut file = std::fs::File::create_new(home.join("config.toml"))
                    .context("create isolated codex-acp config")?;
                writeln!(file, "{}", toml::to_string(&config)?)?;
                writeln!(
                    file,
                    "{}",
                    permission_profile(&self.cfg.sandbox_mode, &prepared.protected)?
                )?;
                Command::new(adapter)
            }
        };
        cmd.env_clear();
        for key in [
            "PATH",
            "HOME",
            "TMPDIR",
            "LANG",
            "LC_ALL",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
        ] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        if self.cfg.backend == AcpCoderBackend::Codex {
            let home = isolated_home
                .or_else(|| temporary_home.as_ref().map(tempfile::TempDir::path))
                .context("missing private Codex home")?;
            cmd.env("CODEX_HOME", std::path::absolute(home)?)
                .env("CODEX_PATH", &self.cfg.codex_bin)
                .env("INITIAL_AGENT_MODE", "permission-profile:aumn_worker");
        } else if Path::new(&self.cfg.agy_bin) == CoderTool::Agy.managed_path() {
            cmd.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
        }
        Ok(Some(acp::Launch {
            command: cmd,
            backend: self.cfg.backend,
            full_access: self.cfg.sandbox_mode == "danger-full-access",
            read_only: self.cfg.sandbox_mode == "read-only",
            protected: prepared.protected.clone(),
            _temporary_home: temporary_home,
        }))
    }

    async fn run_codex_turn_in_workdir(
        &self,
        task_id: &str,
        prepared: &PreparedCoderWorkspace,
        prompt: &str,
        isolated_codex_home: Option<&Path>,
        timeout_dur: Duration,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let output_dir = tempfile::tempdir()?;
        self.check_auxiliary_directory(output_dir.path())?;
        let out_file = output_dir.path().join("last-message.txt");

        // `-a` is a top-level option. The full-access mode routes eligible
        // approval requests to Codex's automatic reviewer.
        let mut cmd = Command::new(&self.cfg.codex_bin);
        clear_git_overrides(&mut cmd);
        // Worker auth is supplied through its own CODEX_HOME in every permission mode.
        crate::tools::workspace::scrub_subprocess_env(&mut cmd);
        if self.cfg.sandbox_mode == "danger-full-access" {
            cmd.args([
                "-a",
                "on-request",
                "exec",
                "-c",
                r#"approvals_reviewer="auto_review""#,
            ]);
        } else {
            cmd.args(["-a", "never", "exec"]);
        }
        cmd.args(["-c", r#"default_permissions="aumn_worker""#, "-c"])
            .arg(permission_profile(
                &self.cfg.sandbox_mode,
                &prepared.protected,
            )?);
        cmd.arg("--model")
            .arg(&self.cfg.model)
            .arg("-c")
            .arg(format!(
                "model_reasoning_effort={}",
                toml::Value::String(self.cfg.reasoning_effort.clone())
            ));
        if let Some(tier) = self.cfg.codex_service_tier() {
            cmd.arg("-c")
                .arg(format!("service_tier={}", toml::Value::String(tier.into())));
        }
        cmd.arg("-C")
            .arg(&prepared.workdir)
            .arg("--color")
            .arg("never")
            .arg("-o")
            .arg(&out_file);

        cmd.arg("--ephemeral");
        if prepared.git_root.is_none() {
            cmd.arg("--skip-git-repo-check");
        }

        let empty_home;
        let codex_home = match isolated_codex_home {
            Some(path) => path,
            None => {
                empty_home = tempfile::tempdir()?;
                empty_home.path()
            }
        };
        self.check_auxiliary_directory(codex_home)?;
        validate_auth_path_isolation(&codex_home.join("auth.json"))?;
        cmd.env("CODEX_HOME", std::path::absolute(codex_home)?);

        cmd.arg(prompt)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        info!(
            task_id,
            workspace = %prepared.workdir.display(),
            worktree = prepared.worktree.is_some(),
            sandbox_mode = %self.cfg.sandbox_mode,
            "launching acp_coder via codex exec"
        );

        let child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn `{}` CLI", self.cfg.codex_bin))?;

        let output = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                bail!("acp_coder task cancelled by user");
            }
            res = tokio::time::timeout(timeout_dur, child.wait_with_output()) => {
                match res {
                    Ok(waited) => waited.context("failed waiting for codex exec process")?,
                    Err(_) => {
                        bail!("acp_coder timed out after {}s", timeout_dur.as_secs());
                    }
                }
            }
        };

        let last_msg = std::fs::read_to_string(&out_file).ok();

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            bail!(
                "codex exec exited with {}: {} {}",
                output.status,
                stderr.trim(),
                stdout.trim()
            );
        }

        Ok(last_msg
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| String::from_utf8_lossy(&output.stdout).into_owned()))
    }

    pub async fn execute(
        &self,
        task_id: &str,
        enriched_spec: &str,
        repo_path: Option<&str>,
        isolated_codex_home: Option<&Path>,
        cancel: CancellationToken,
    ) -> Result<String> {
        ensure!(!cancel.is_cancelled(), "acp_coder task cancelled by user");
        let prepared = self.prepare_validated_workdir(task_id, repo_path).await?;
        let timeout_dur = Duration::from_secs(self.cfg.timeout_secs.max(30));
        if let Some(launch) = self.acp_launch(&prepared, isolated_codex_home)? {
            ensure!(!cancel.is_cancelled(), "acp_coder task cancelled by user");
            info!(task_id, workspace = %prepared.workdir.display(), backend = self.cfg.backend.as_str(), "launching ACP coder");
            let result = acp::run(
                launch,
                &prepared.workdir,
                enriched_spec,
                timeout_dur,
                &cancel,
            )
            .await;
            let summary = match &prepared.worktree {
                Some(path) => result.with_context(|| format!("工作树保存在 {}", path.display()))?,
                None => result?,
            };
            return Ok(coder_summary(&summary, prepared.worktree.as_deref()));
        }

        let summary = self
            .run_codex_turn_in_workdir(
                task_id,
                &prepared,
                enriched_spec,
                isolated_codex_home,
                timeout_dur,
                &cancel,
            )
            .await?;
        Ok(coder_summary(&summary, prepared.worktree.as_deref()))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute_interactive(
        &self,
        task_id: &str,
        enriched_spec: &str,
        repo_path: Option<&str>,
        isolated_codex_home: Option<&Path>,
        snapshot: std::sync::Arc<std::sync::Mutex<acp::InteractiveSessionSnapshot>>,
        notify: std::sync::Arc<tokio::sync::Notify>,
        mut cmd_rx: tokio::sync::mpsc::Receiver<acp::InteractiveCommand>,
        on_pause: acp::AsyncPauseHook,
        cancel: CancellationToken,
    ) -> Result<String> {
        use acp::{InteractiveCommand, InteractiveSubagentState, InteractiveTurnEntry};

        ensure!(!cancel.is_cancelled(), "acp_coder task cancelled by user");
        let prepared = self.prepare_validated_workdir(task_id, repo_path).await?;
        {
            let mut snap = snapshot.lock().unwrap_or_else(|e| e.into_inner());
            snap.workspace = Some(prepared.workdir.clone());
            snap.worktree = prepared.worktree.clone();
        }
        notify.notify_waiters();

        let timeout_dur = Duration::from_secs(self.cfg.timeout_secs.max(30));
        if let Some(launch) = self.acp_launch(&prepared, isolated_codex_home)? {
            info!(task_id, workspace = %prepared.workdir.display(), backend = self.cfg.backend.as_str(), "launching interactive ACP coder");
            let result = acp::run_interactive(
                launch,
                prepared.workdir,
                enriched_spec.to_owned(),
                timeout_dur,
                snapshot,
                notify,
                cmd_rx,
                on_pause,
                cancel,
            )
            .await;
            let summary = match &prepared.worktree {
                Some(path) => result.with_context(|| format!("工作树保存在 {}", path.display()))?,
                None => result?,
            };
            return Ok(coder_summary(&summary, prepared.worktree.as_deref()));
        }

        // Interactive multi-turn loop in the same managed worktree for `Codex` backend:
        let mut next_prompt = Some(enriched_spec.to_owned());
        let mut turn_number = 0usize;
        loop {
            if let Some(current_prompt) = next_prompt.take() {
                turn_number += 1;
                {
                    let mut snap = snapshot.lock().unwrap_or_else(|e| e.into_inner());
                    snap.state = InteractiveSubagentState::RunningTurn;
                    snap.current_turn_stream.clear();
                }
                notify.notify_waiters();

                let effective_prompt = if turn_number == 1 {
                    current_prompt.clone()
                } else {
                    let history_context = {
                        let snap = snapshot.lock().unwrap_or_else(|e| e.into_inner());
                        snap.transcript
                            .iter()
                            .map(|t| {
                                format!(
                                    "### Turn {} Prompt\n{}\n\n### Turn {} Output\n{}",
                                    t.turn, t.prompt, t.turn, t.reply
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n\n---\n\n")
                    };
                    format!(
                        "你在同一个工作区继续上文编码任务。\n\n## 前序回合记录\n{history_context}\n\n## 本轮追加指令\n{current_prompt}"
                    )
                };

                let reply = self
                    .run_codex_turn_in_workdir(
                        task_id,
                        &prepared,
                        &effective_prompt,
                        isolated_codex_home,
                        timeout_dur,
                        &cancel,
                    )
                    .await?;

                let paused_snap = {
                    let mut snap = snapshot.lock().unwrap_or_else(|e| e.into_inner());
                    snap.turns_completed = turn_number;
                    snap.latest_reply = Some(reply.clone());
                    snap.transcript.push(InteractiveTurnEntry {
                        turn: turn_number,
                        prompt: current_prompt,
                        reply,
                    });
                    snap.state = InteractiveSubagentState::WaitingInput;
                    snap.clone()
                };
                notify.notify_waiters();
                on_pause(paused_snap);
            }

            let idle_wait = timeout_dur.max(Duration::from_secs(900));
            tokio::select! {
                biased;
                () = cancel.cancelled() => bail!("acp_coder task cancelled by user"),
                cmd_opt = tokio::time::timeout(idle_wait, cmd_rx.recv()) => {
                    match cmd_opt {
                        Ok(Some(InteractiveCommand::SendInput { prompt })) => {
                            next_prompt = Some(prompt);
                        }
                        Ok(Some(InteractiveCommand::RespondPermission { .. })) => {}
                        Ok(Some(InteractiveCommand::Close)) | Ok(None) | Err(_) => break,
                    }
                }
            }
        }

        let summary = {
            let mut snap = snapshot.lock().unwrap_or_else(|e| e.into_inner());
            snap.state = InteractiveSubagentState::Completed;
            snap.latest_reply.clone().unwrap_or_default()
        };
        notify.notify_waiters();
        Ok(coder_summary(&summary, prepared.worktree.as_deref()))
    }

    async fn create_worktree(
        &self,
        task_id: &str,
        root: &Path,
        db: &Path,
        memory: &Path,
    ) -> Result<PathBuf> {
        ensure!(
            Path::new(task_id)
                .file_name()
                .is_some_and(|name| name == task_id),
            "invalid task ID for worktree"
        );
        // Codex normally stores managed checkouts under CODEX_HOME. The service
        // removes that directory and its access token when the process exits.
        let parent = canonical_location(
            &db.parent()
                .context("invalid agent database path")?
                .join("coder-worktrees"),
        )?;
        reject_overlap(&parent, memory)?;
        std::fs::create_dir_all(&parent)?;
        let worktree = parent.join(task_id);
        ensure!(
            !worktree.try_exists()?,
            "worktree already exists: {}",
            worktree.display()
        );
        let mut git = Command::new("git");
        clear_git_overrides(&mut git);
        let result = git
            .current_dir(root)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "worktree",
                "add",
                "--detach",
                "--",
            ])
            .arg(&worktree)
            .arg("HEAD")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await?;
        ensure!(
            result.status.success(),
            "could not create worktree {}: {}",
            worktree.display(),
            String::from_utf8_lossy(&result.stderr).trim()
        );
        Ok(worktree)
    }

    pub fn workspace_default(&self) -> &PathBuf {
        &self.cfg.default_workspace
    }
}

fn coder_summary(text: &str, worktree: Option<&Path>) -> String {
    let mut summary = text.trim().to_owned();
    if summary.is_empty() {
        summary = "编码任务已执行完毕（无额外文本输出）。".into();
    }
    if let Some(path) = worktree {
        summary.push_str(&format!("\n\n工作树保存在 {}", path.display()));
    }
    summary
}

fn canonical_location(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(expand_tilde(path))?;
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ensure!(
                std::fs::symlink_metadata(&path).is_err(),
                "cannot resolve protected symlink"
            );
            let parent = path.parent().context("invalid protected path")?;
            let name = path.file_name().context("invalid protected path")?;
            Ok(canonical_location(parent)?.join(name))
        }
        Err(err) => Err(err.into()),
    }
}

fn reject_overlap(path: &Path, protected: &Path) -> Result<()> {
    ensure!(
        !path.starts_with(protected) && !protected.starts_with(path),
        "acp_coder workspace overlaps the protected memory repository"
    );
    Ok(())
}

impl AcpCoderRunner {
    pub(super) fn protected_paths(&self, worktree: Option<(&Path, &Path)>) -> Result<Vec<PathBuf>> {
        let mut paths = vec![
            canonical_location(&self.memory_root)?,
            canonical_location(&self.service_auth)?,
            canonical_location(Path::new("~/.codex/auth.json"))?,
        ];
        for path in crate::config::home::private_config_files() {
            paths.push(canonical_location(&path)?);
        }
        if let Some(home) = std::env::var_os("CODEX_HOME").filter(|value| !value.is_empty()) {
            paths.push(canonical_location(&PathBuf::from(home).join("auth.json"))?);
        }
        let db = canonical_location(&self.db_path)?;
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut name = db.as_os_str().to_owned();
            name.push(suffix);
            paths.push(canonical_location(Path::new(&name))?);
        }
        for path in &self.private_paths {
            paths.push(canonical_location(path)?);
        }
        if let Some((root, checkout)) = worktree {
            let copies = paths
                .iter()
                .filter_map(|path| path.strip_prefix(root).ok())
                .map(|path| checkout.join(path))
                .collect::<Vec<_>>();
            paths.extend(copies);
        }
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

// Codex cannot extend :danger-full-access with denials. A named profile
// preserves broad file and network access while excluding private AA state.
fn permission_profile(mode: &str, protected: &[PathBuf]) -> Result<String> {
    let mut entries = Vec::new();
    let settings = match mode {
        "workspace-write" => r#"extends=":workspace""#,
        "read-only" => r#"extends=":read-only""#,
        "danger-full-access" => {
            entries.push(r#"":root"="write""#.to_owned());
            "network={enabled=true}"
        }
        _ => bail!("unsupported acp_coder sandbox_mode"),
    };
    for path in protected {
        let path = path.to_str().context("protected path is not UTF-8")?;
        entries.push(format!(
            "{} = \"deny\"",
            toml::Value::String(path.to_owned())
        ));
    }
    Ok(format!(
        "permissions.aumn_worker={{ {settings}, filesystem={{ {} }} }}",
        entries.join(", ")
    ))
}

fn clear_git_overrides(cmd: &mut Command) {
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        cmd.env_remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn managed_worktree_cannot_select_a_directory_outside_its_checkout() -> Result<()> {
        let temp = tempfile::TempDir::new()?;
        let repo = temp.path().join("repo");
        let outside = temp.path().join("outside");
        fs::create_dir(&repo)?;
        fs::create_dir(&outside)?;
        let project_dir = repo.join("project");
        std::os::unix::fs::symlink(&outside, &project_dir)?;
        for args in [
            vec!["init", "-q"],
            vec!["add", "project"],
            vec![
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "fixture",
            ],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&repo)
                    .status()?
                    .success()
            );
        }
        fs::remove_file(&project_dir)?;
        fs::create_dir(&project_dir)?;
        for backend in [AcpCoderBackend::Codex, AcpCoderBackend::Agy] {
            let runner = AcpCoderRunner::with_protected_paths(
                AcpCoderConfig {
                    backend,
                    default_workspace: repo.clone(),
                    use_worktree: true,
                    ..AcpCoderConfig::default()
                },
                temp.path().join("memory"),
                temp.path().join("service-auth.json"),
                temp.path().join("data/agent.db"),
            );
            let error = runner
                .execute(
                    &format!("fixture-{backend:?}"),
                    "fixture",
                    project_dir.to_str(),
                    None,
                    CancellationToken::new(),
                )
                .await
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("escapes the managed Git worktree"),
                "{error:#}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn coder_rejects_memory_path_aliases_and_a_git_root_that_contains_memory() -> Result<()> {
        let temp = tempfile::TempDir::new()?;
        let root = temp.path().to_path_buf();
        let memory = root.join("memory-repo");
        let safe = root.join("code");
        fs::create_dir_all(memory.join("projects"))?;
        fs::create_dir(&safe)?;
        let runner = AcpCoderRunner::with_memory_root(
            AcpCoderConfig {
                default_workspace: root.clone(),
                ..AcpCoderConfig::default()
            },
            memory.clone(),
        );
        let memory = memory.canonicalize()?;
        assert!(runner.checked_workspace(None, &memory).await.is_err());
        for path in [&memory, &memory.join("projects")] {
            assert!(
                runner
                    .checked_workspace(path.to_str(), &memory)
                    .await
                    .is_err()
            );
        }
        #[cfg(unix)]
        {
            let alias = root.join("alias");
            std::os::unix::fs::symlink(memory.join("projects"), &alias)?;
            assert!(
                runner
                    .checked_workspace(alias.to_str(), &memory)
                    .await
                    .is_err()
            );
        }
        let outside = tempfile::TempDir::new()?;
        assert!(
            runner
                .checked_workspace(outside.path().to_str(), &memory)
                .await
                .is_err()
        );
        assert!(
            runner
                .checked_workspace(safe.to_str(), &memory)
                .await?
                .1
                .is_none()
        );

        let git_init = |path| {
            std::process::Command::new("git")
                .args(["init", "-b", "main"])
                .current_dir(path)
                .output()
        };
        assert!(git_init(&safe)?.status.success());
        assert!(
            runner
                .checked_workspace(safe.to_str(), &memory)
                .await?
                .1
                .is_some()
        );
        let nested = root.join("nested");
        fs::create_dir(&nested)?;
        assert!(git_init(&root)?.status.success());
        assert!(
            runner
                .checked_workspace(nested.to_str(), &memory)
                .await
                .is_err()
        );
        let service_auth = safe.join("service-auth.json");
        let db = safe.join("agent.db");
        let protected = AcpCoderRunner::with_protected_paths(
            AcpCoderConfig::default(),
            memory.clone(),
            service_auth.clone(),
            db.clone(),
        )
        .protected_paths(None)?;
        let full: toml::Value =
            toml::from_str(&permission_profile("danger-full-access", &protected)?)?;
        let fs = &full["permissions"]["aumn_worker"]["filesystem"];
        assert_eq!(fs[":root"].as_str(), Some("write"));
        assert_eq!(fs[memory.to_str().unwrap()].as_str(), Some("deny"));
        assert_eq!(
            fs[canonical_location(&db)?.to_str().unwrap()].as_str(),
            Some("deny")
        );
        let profile: toml::Value =
            toml::from_str(&permission_profile("workspace-write", &protected)?)?;
        assert_eq!(
            profile["permissions"]["aumn_worker"]["filesystem"]
                [canonical_location(&service_auth)?.to_str().unwrap()]
            .as_str(),
            Some("deny"),
        );
        assert_eq!(
            profile["permissions"]["aumn_worker"]["filesystem"][memory.to_str().unwrap()].as_str(),
            Some("deny"),
        );
        for name in [
            "agent.db",
            "agent.db-wal",
            "agent.db-shm",
            "agent.db-journal",
        ] {
            assert_eq!(
                profile["permissions"]["aumn_worker"]["filesystem"]
                    [canonical_location(&safe.join(name))?.to_str().unwrap()]
                .as_str(),
                Some("deny")
            );
        }
        Ok(())
    }
}
