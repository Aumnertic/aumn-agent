use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::config::{AgentConfig, MainMode, expand_tilde};
use crate::store::Store;

use super::approval::{Decision, ReviewCall};
use super::{AgentToolError, InboundToolCall};

pub(crate) const SENSITIVE_SUBPROCESS_ENV_KEYS: &[&str] = &[
    "BASH_ENV",
    "ENV",
    "TELEGRAM_BOT_TOKEN",
    "GEMINI_API_KEY",
    "AUMN_MAIN_FALLBACK_API_KEY",
    "GOOGLE_API_KEY",
    "AUMN_HUB_TOKEN",
    "AUMN_CAL_TOKEN",
    "AUMN_CAL_AGENT_TOKEN",
    "AUMN_CAL_HUMAN_TOKEN",
    "AUMN_CAL_ICS_TOKEN",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "ANTHROPIC_API_KEY",
    "CHATGPT_ACCESS_TOKEN",
    "CODEX_ACCESS_TOKEN",
    "CHATGPT_ID_TOKEN",
    "CODEX_ID_TOKEN",
    "CLOUDFLARE_API_TOKEN",
    "CF_API_TOKEN",
    "CF_ACCESS_CLIENT_SECRET",
    "DEEPSEEK_API_KEY",
    "AUMN_ADVISOR_API_KEY",
    "TAVILY_API_KEY",
];

pub(crate) fn scrub_subprocess_env(cmd: &mut Command) {
    for key in SENSITIVE_SUBPROCESS_ENV_KEYS {
        cmd.env_remove(key);
    }
    for key in crate::config::home::secret_env_keys() {
        cmd.env_remove(key);
    }
}

#[derive(Clone, Debug)]
pub struct WorkspacePolicy {
    read_roots: Vec<PathBuf>,
    write_roots: Vec<PathBuf>,
    memory_root: PathBuf,
    private_paths: Vec<PathBuf>,
    isolated_homes: Arc<[PathBuf]>,
    foreground: bool,
    pub(crate) mode: MainMode,
    shell_timeout: Duration,
    max_shell_timeout: Duration,
    max_output_bytes: usize,
    receipt_store: Option<Store>,
}

impl WorkspacePolicy {
    pub fn new(cfg: &AgentConfig) -> Self {
        Self::background(cfg)
    }

    pub fn foreground(cfg: &AgentConfig, mode: MainMode) -> Self {
        Self {
            foreground: true,
            mode,
            ..Self::background(cfg)
        }
    }

    pub fn background(cfg: &AgentConfig) -> Self {
        let base_roots = if !cfg.workspace.allowed_roots.is_empty() {
            cfg.workspace.allowed_roots.clone()
        } else if !cfg.inspect.allowed_roots.is_empty() {
            cfg.inspect.allowed_roots.clone()
        } else {
            vec![cfg.models.acp_coder.default_workspace.clone()]
        };
        let mut read_roots: Vec<PathBuf> = base_roots.iter().map(|p| expand_tilde(p)).collect();
        let memory_root = expand_tilde(&cfg.memory.repo_path);
        if !read_roots.iter().any(|r| r == &memory_root) {
            read_roots.push(memory_root.clone());
        }
        let write_roots: Vec<PathBuf> = base_roots.iter().map(|p| expand_tilde(p)).collect();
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
        let mut auth_lock = expand_tilde(&cfg.models.worker.codex_auth_path).into_os_string();
        auth_lock.push(".lock");
        private_paths.push(auth_lock.into());
        if let Some(dir) = std::env::var_os("CODEX_HOME").filter(|s| !s.is_empty()) {
            private_paths.push(PathBuf::from(dir).join("auth.json"));
        }
        // Protect aliases of hot-loaded prompts as well as their configured directory.
        let prompts_dir = expand_tilde(&cfg.prompts_dir);
        for prompt in crate::config::home::PROMPTS.files() {
            private_paths.push(prompts_dir.join(prompt.path()));
        }
        private_paths.push(prompts_dir.join("AGENTS.md"));
        let custom_research_prompt = cfg.research.prompt_file.trim();
        if !custom_research_prompt.is_empty() {
            private_paths.push(expand_tilde(&cfg.prompts_dir).join(custom_research_prompt));
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut path = db.as_os_str().to_owned();
            path.push(suffix);
            private_paths.push(path.into());
        }
        Self {
            read_roots,
            write_roots,
            memory_root,
            private_paths,
            isolated_homes: Arc::clone(&cfg.runtime_isolated_homes),
            foreground: false,
            mode: MainMode::WorkspaceWrite,
            shell_timeout: Duration::from_secs(cfg.workspace.shell_timeout_secs.max(1)),
            max_shell_timeout: Duration::from_secs(cfg.workspace.max_shell_timeout_secs.max(1)),
            max_output_bytes: cfg.workspace.max_output_bytes.max(1024),
            receipt_store: None,
        }
    }

    pub fn with_isolated_homes(mut self, homes: Arc<[PathBuf]>) -> Self {
        self.isolated_homes = homes;
        self
    }

    pub fn with_store(mut self, store: Store) -> Self {
        self.receipt_store = Some(store);
        self
    }

    pub(crate) fn store(&self) -> Option<&Store> {
        self.receipt_store.as_ref()
    }

    pub(crate) fn is_background(&self) -> bool {
        !self.foreground && self.mode == MainMode::WorkspaceWrite
    }

    pub(crate) fn is_foreground(&self) -> bool {
        self.foreground
    }

    pub(crate) fn access_scope_description(&self) -> &str {
        self.access_scope()
    }

    pub(crate) fn resolve_pty_cwd(&self, cwd: Option<&str>) -> Result<PathBuf> {
        self.resolve_cwd(cwd)
    }

    pub(crate) fn protected_paths(&self) -> &[PathBuf] {
        &self.private_paths
    }

    pub(crate) fn all_protected_paths(&self) -> Vec<PathBuf> {
        let mut out =
            Vec::with_capacity(self.private_paths.len() * 2 + self.isolated_homes.len() * 2);
        for p in self
            .private_paths
            .iter()
            .chain(self.isolated_homes.iter())
        {
            out.push(canonicalize_best_effort(p));
            out.push(lexically_normalize_abs(p));
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    pub(crate) fn max_output_bytes(&self) -> usize {
        self.max_output_bytes
    }

    fn access_scope(&self) -> &str {
        match self.mode {
            MainMode::FullAccess => {
                "any local path accessible to the service account, except the daemon's private files"
            }
            MainMode::WorkspaceWrite => "the configured workspace roots",
        }
    }

    pub(crate) fn shell_settings(&self, args: &ShellArgs) -> Result<(PathBuf, Duration)> {
        let cwd = self.resolve_cwd(args.cwd.as_deref())?;
        let timeout = args
            .timeout_secs
            .map(Duration::from_secs)
            .unwrap_or(self.shell_timeout)
            .clamp(Duration::from_secs(1), self.max_shell_timeout);
        Ok((cwd, timeout))
    }

    pub(crate) fn default_cwd(&self) -> Result<PathBuf> {
        self.resolve_cwd(None)
    }

    pub(crate) fn build_sandboxed_bash(
        &self,
        bash_args: &[&OsStr],
        scratch_canon: &Path,
    ) -> Result<Command> {
        build_sandboxed_bash_command(self, bash_args, scratch_canon)
    }

    pub(crate) fn with_skill_directory(&self, path: &Path) -> Self {
        let mut policy = self.clone();
        policy.read_roots.push(path.to_owned());
        policy
    }

    pub(crate) fn permits_file_name(&self, name: &OsStr) -> bool {
        self.mode == MainMode::FullAccess || !is_sensitive(name)
    }

    fn validate_spelling(&self, path: &Path) -> Result<()> {
        ensure!(
            self.mode == MainMode::FullAccess
                || !path
                    .components()
                    .any(|part| matches!(part, Component::Normal(name) if is_sensitive(name))),
            "sensitive path is excluded from workspace tools"
        );
        self.validate_not_private(path)
    }

    fn validate_not_private(&self, canonical: &Path) -> Result<()> {
        for peer_home in self.isolated_homes.iter() {
            let protected = canonicalize_best_effort(peer_home);
            ensure!(
                !canonical.starts_with(peer_home)
                    && !canonical.starts_with(&protected)
                    && !same_file(&protected, canonical),
                "该路径属于另一个 aumn-agent 实例，已被隔离"
            );
        }
        for private in &self.private_paths {
            let protected = canonicalize_best_effort(private);
            ensure!(
                !canonical.starts_with(private)
                    && !canonical.starts_with(&protected)
                    && !same_file(&protected, canonical),
                "private runtime path is excluded from workspace tools"
            );
        }
        Ok(())
    }

    fn is_inside_memory_root(&self, canonical: &Path) -> bool {
        let mem = self
            .memory_root
            .canonicalize()
            .unwrap_or_else(|_| self.memory_root.clone());
        canonical == mem || canonical.starts_with(&mem)
    }

    fn resolve_read_path(&self, raw: &str) -> Result<PathBuf> {
        let expanded = expand_tilde(Path::new(raw));
        let abs = if expanded.is_absolute() {
            expanded
        } else {
            self.default_cwd()?.join(expanded)
        };
        self.validate_spelling(&abs)?;
        let canonical = abs
            .canonicalize()
            .with_context(|| format!("path does not exist: {}", abs.display()))?;
        self.validate_spelling(&canonical)?;
        ensure!(
            self.mode == MainMode::FullAccess
                || self
                    .read_roots
                    .iter()
                    .filter_map(|r| r.canonicalize().ok())
                    .any(|r| r.is_dir() && canonical.starts_with(r)),
            "read path is outside allowed workspace roots"
        );
        Ok(canonical)
    }

    pub(crate) fn resolve_write_path(&self, raw: &str) -> Result<PathBuf> {
        let expanded = expand_tilde(Path::new(raw));
        let abs = if expanded.is_absolute() {
            expanded
        } else {
            self.default_cwd()?.join(expanded)
        };
        self.validate_spelling(&abs)?;

        let mut missing_tail = Vec::new();
        let mut cursor = abs.as_path();
        let canon_ancestor = loop {
            match cursor.canonicalize() {
                Ok(c) => break c,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    ensure!(
                        !fs::symlink_metadata(cursor).is_ok_and(|m| m.file_type().is_symlink()),
                        "broken symlink cannot be written"
                    );
                    let name = cursor
                        .file_name()
                        .context("write path must have a filename")?;
                    ensure!(
                        self.mode == MainMode::FullAccess || !is_sensitive(name),
                        "sensitive path is excluded from workspace tools"
                    );
                    missing_tail.push(name.to_os_string());
                    cursor = cursor
                        .parent()
                        .context("write path has no existing ancestor directory")?;
                }
                Err(err) => return Err(err.into()),
            }
        };

        self.validate_spelling(&canon_ancestor)?;
        let mut target = canon_ancestor;
        for part in missing_tail.into_iter().rev() {
            target.push(part);
        }
        ensure!(
            self.mode == MainMode::FullAccess
                || self
                    .write_roots
                    .iter()
                    .filter_map(|r| r.canonicalize().ok())
                    .any(|r| r.is_dir() && target.starts_with(r)),
            "write path is outside allowed workspace roots"
        );
        ensure!(
            self.mode == MainMode::FullAccess || !self.is_inside_memory_root(&target),
            "memory repository is read-only from foreground tools; updates go through memory_archivist"
        );
        self.validate_not_private(&target)?;
        Ok(target)
    }

    fn resolve_cwd(&self, cwd: Option<&str>) -> Result<PathBuf> {
        if let Some(dir) = cwd.filter(|s| !s.trim().is_empty()) {
            let resolved = self.resolve_read_path(dir)?;
            ensure!(resolved.is_dir(), "cwd must be a directory");
            return Ok(resolved);
        }
        for root in &self.write_roots {
            if let Ok(canon) = root.canonicalize()
                && canon.is_dir()
                && self.validate_spelling(&canon).is_ok()
            {
                return Ok(canon);
            }
        }
        anyhow::bail!("configured workspace directory does not exist")
    }

    fn sensitive_targets(&self) -> Vec<PathBuf> {
        let mut out = Vec::with_capacity(self.private_paths.len() * 2 + self.isolated_homes.len() * 2 + 4);
        for p in self
            .private_paths
            .iter()
            .chain(self.isolated_homes.iter())
        {
            out.push(canonicalize_best_effort(p));
            // Also include the lexically normalized symlink path itself so bwrap/Seatbelt masks
            // private symlinks even before dereferencing them.
            out.push(lexically_normalize_abs(p));
        }
        if self.mode == MainMode::WorkspaceWrite
            && let Some(home) = home_dir()
        {
            for rel in [".ssh", ".aws", ".gnupg", ".codex"] {
                let p = home.join(rel);
                out.push(canonicalize_best_effort(&p));
                out.push(lexically_normalize_abs(&p));
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    #[cfg(target_os = "macos")]
    fn macos_seatbelt_profile(&self, scratch_canon: &Path) -> String {
        use std::fmt::Write as _;
        let quote = |p: &Path| -> String {
            let raw = p.to_string_lossy();
            let escaped = raw.replace('\\', "\\\\").replace('"', "\\\"");
            format!("\"{escaped}\"")
        };
        let mut sbpl = String::from("(version 1)\n(allow default)\n");
        if self.mode == MainMode::WorkspaceWrite {
            sbpl.push_str("(deny file-write*)\n(allow file-write* (subpath \"/dev\")");
            let _ = write!(sbpl, " (subpath {})", quote(scratch_canon));
            for root in &self.write_roots {
                let canon = canonicalize_best_effort(root);
                let _ = write!(sbpl, " (subpath {})", quote(&canon));
            }
            sbpl.push_str(")\n");

            sbpl.push_str(
            "(deny file-read-data (subpath \"/private/tmp\") (subpath \"/private/var/folders\")",
        );
            if let Some(home) = home_dir() {
                let _ = write!(
                    sbpl,
                    " (subpath {})",
                    quote(&canonicalize_best_effort(&home))
                );
            }
            sbpl.push_str(")\n(allow file-read-data");
            let _ = write!(sbpl, " (subpath {})", quote(scratch_canon));
            for root in &self.read_roots {
                let canon = canonicalize_best_effort(root);
                let _ = write!(sbpl, " (subpath {})", quote(&canon));
            }
            if let Some(home) = home_dir() {
                for rel in [".cargo", ".rustup", ".nvm", ".local"] {
                    let p = home.join(rel);
                    if let Ok(canon) = p.canonicalize() {
                        let _ = write!(sbpl, " (subpath {})", quote(&canon));
                    }
                }
            }
            for env_key in ["CARGO_HOME", "RUSTUP_HOME"] {
                if let Some(val) = std::env::var_os(env_key)
                    && let Ok(canon) = PathBuf::from(val).canonicalize()
                {
                    let _ = write!(sbpl, " (subpath {})", quote(&canon));
                }
            }
            sbpl.push_str(")\n");

            let mem = canonicalize_best_effort(&self.memory_root);
            let _ = writeln!(sbpl, "(deny file-write* (subpath {}))", quote(&mem));
        }
        // Protect both the target and the configured spelling of private symlinks and isolated homes.
        for priv_path in self.sensitive_targets() {
            let q = quote(&priv_path);
            let _ = writeln!(
                sbpl,
                "(deny file-read-data file-write* (literal {q}) (subpath {q}))"
            );
        }
        sbpl
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn lexically_normalize_abs(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                // Pop last normal component without popping above root `/`.
                if matches!(normalized.components().next_back(), Some(Component::Normal(_))) {
                    normalized.pop();
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

pub(crate) fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(direct) = path.canonicalize() {
        return direct;
    }
    let abs = lexically_normalize_abs(path);
    let mut tail = Vec::new();
    let mut cursor = abs.as_path();
    loop {
        if let Ok(canon) = cursor.canonicalize() {
            let mut out = canon;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        let Some(name) = cursor.file_name() else {
            return abs;
        };
        tail.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            return abs;
        };
        cursor = parent;
    }
}

pub(crate) struct ProcessGroupKillGuard {
    pid: Option<u32>,
    armed: bool,
}

impl ProcessGroupKillGuard {
    pub(crate) fn new(pid: Option<u32>) -> Self {
        Self { pid, armed: true }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    #[cfg(unix)]
    pub(crate) fn kill_now(&mut self) {
        if self.armed {
            self.armed = false;
            if let Some(pid) = self.pid.filter(|&p| p > 0) {
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGKILL);
                }
            }
        }
    }

    #[cfg(not(unix))]
    pub(crate) fn kill_now(&mut self) {}
}

impl Drop for ProcessGroupKillGuard {
    fn drop(&mut self) {
        self.kill_now();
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

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ShellArgs {
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[derive(Clone)]
pub struct ShellTool {
    pub policy: Arc<WorkspacePolicy>,
    pub store: Option<Store>,
}

impl Tool for ShellTool {
    const NAME: &'static str = "shell";
    type Args = ShellArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        format!(
            "Execute a time- and output-limited Bash command in {}.",
            self.policy.access_scope()
        )
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        ensure_nonempty(&args.command, "command")?;
        // Pre-migration completed calls used the bare operation key.
        if let (Some(store), Some(key)) = (&self.store, InboundToolCall::from_context(context)?)
            && let Some(done) = store.tool_result::<Value>(&key)?
        {
            return Ok(done);
        }
        let (cwd, timeout) = self.policy.shell_settings(&args)?;
        let permit = if self.policy.foreground {
            let review = ReviewCall::from_context(context)?;
            match review
                .review(
                    json!({"tool":"shell", "interpreter":"bash", "command":args.command,
                "cwd": cwd, "timeout_secs":timeout.as_secs()}),
                )
                .await?
            {
                Decision::Return(result) => return Ok(result),
                Decision::Execute(permit) => Some(permit),
            }
        } else {
            None
        };
        let scratch_tmp = tempfile::TempDir::new().context("failed to allocate shell TMPDIR")?;
        let scratch_canon = canonicalize_best_effort(scratch_tmp.path());

        let started = Instant::now();
        let mut cmd = build_sandboxed_bash_command(
            &self.policy,
            &[OsStr::new("-c"), OsStr::new(&args.command)],
            &scratch_canon,
        )?;
        cmd.current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("TMPDIR", &scratch_canon);
        scrub_subprocess_env(&mut cmd);
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = match &permit {
            Some(permit) => permit.spawn(&mut cmd)?,
            None => cmd.spawn().context("failed to start shell command")?,
        };
        let mut pg_guard = ProcessGroupKillGuard::new(child.id());
        let mut stdout = child.stdout.take().context("missing shell stdout")?;
        let mut stderr = child.stderr.take().context("missing shell stderr")?;
        let max_bytes = self.policy.max_output_bytes;

        let out_fut = async {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut truncated = false;
            loop {
                let n = stdout.read(&mut tmp).await?;
                if n == 0 {
                    break;
                }
                let keep = n.min(max_bytes.saturating_sub(buf.len()));
                buf.extend_from_slice(&tmp[..keep]);
                truncated |= keep < n;
            }
            Ok::<_, std::io::Error>((buf, truncated))
        };
        let err_fut = async {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut truncated = false;
            loop {
                let n = stderr.read(&mut tmp).await?;
                if n == 0 {
                    break;
                }
                let keep = n.min(max_bytes.saturating_sub(buf.len()));
                buf.extend_from_slice(&tmp[..keep]);
                truncated |= keep < n;
            }
            Ok::<_, std::io::Error>((buf, truncated))
        };

        let res = tokio::time::timeout(timeout, async {
            let ((out_bytes, out_trunc), (err_bytes, err_trunc), status) =
                tokio::try_join!(out_fut, err_fut, child.wait())?;
            Ok::<_, std::io::Error>((out_bytes, out_trunc, err_bytes, err_trunc, status))
        })
        .await;

        let (out_bytes, out_trunc, err_bytes, err_trunc, status) = match res {
            Ok(Ok(tuple)) => {
                pg_guard.disarm();
                tuple
            }
            Ok(Err(err)) => {
                pg_guard.kill_now();
                let _ = child.start_kill();
                return Err(anyhow::Error::from(err).into());
            }
            Err(_) => {
                pg_guard.kill_now();
                let _ = child.start_kill();
                return Err(AgentToolError(format!(
                    "shell command timed out after {}s",
                    timeout.as_secs()
                )));
            }
        };

        let result = json!({
            "exit_code": status.code().unwrap_or(-1),
            "stdout": crate::reliability::utf8::lossy_trimmed_tail(&out_bytes, out_trunc),
            "stderr": crate::reliability::utf8::lossy_trimmed_tail(&err_bytes, err_trunc),
            "truncated": out_trunc || err_trunc,
            "duration_ms": started.elapsed().as_millis() as i64,
        });
        if let Some(permit) = permit {
            permit.finish(&result)?;
        }
        Ok(result)
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn bubblewrap_path() -> Option<&'static str> {
    ["/usr/bin/bwrap", "/bin/bwrap", "/usr/local/bin/bwrap"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
}

fn build_sandboxed_bash_command(
    policy: &WorkspacePolicy,
    bash_args: &[&OsStr],
    scratch_canon: &Path,
) -> Result<Command> {
    #[cfg(target_os = "macos")]
    {
        let profile = policy.macos_seatbelt_profile(scratch_canon);
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.arg("-p").arg(profile).arg("bash").args(bash_args);
        Ok(cmd)
    }

    #[cfg(target_os = "linux")]
    {
        let bwrap = bubblewrap_path().context(
            "protecting daemon-private files in the Linux shell requires bubblewrap (bwrap)",
        )?;
        let mut cmd = Command::new(bwrap);
        cmd.env_remove("LD_PRELOAD")
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("LD_AUDIT");
        let full_access = policy.mode == MainMode::FullAccess;
        cmd.arg(if full_access { "--bind" } else { "--ro-bind" })
            .arg("/")
            .arg("/")
            .arg("--unshare-pid")
            .arg("--die-with-parent")
            .arg("--cap-drop")
            .arg("ALL")
            .arg("--proc")
            .arg("/proc");
        if full_access {
            cmd.args(["--dev-bind", "/dev", "/dev"]);
        } else {
            cmd.args(["--dev", "/dev"]);
        }
        if !full_access {
            cmd.arg("--tmpfs")
                .arg("/tmp")
                .arg("--bind")
                .arg(scratch_canon)
                .arg(scratch_canon);
            if let Some(home) = home_dir() {
                let home_c = canonicalize_best_effort(&home);
                cmd.arg("--tmpfs").arg(&home_c);
                for rel in [".cargo", ".rustup", ".nvm", ".local"] {
                    if let Ok(canon) = home.join(rel).canonicalize() {
                        cmd.arg("--ro-bind").arg(&canon).arg(&canon);
                    }
                }
            }
            for root in &policy.read_roots {
                if let Ok(canon) = root.canonicalize() {
                    cmd.arg("--ro-bind").arg(&canon).arg(&canon);
                }
            }
            for root in &policy.write_roots {
                if let Ok(canon) = root.canonicalize() {
                    cmd.arg("--bind").arg(&canon).arg(&canon);
                }
            }
            let mem = canonicalize_best_effort(&policy.memory_root);
            if mem.exists() {
                cmd.arg("--ro-bind").arg(&mem).arg(&mem);
            }
        }
        // Bind a read-only substitute over each existing private path.
        // Keep the surrounding service-account filesystem writable in full-access mode.
        use std::os::unix::fs::OpenOptionsExt;
        let hidden_file = scratch_canon.join(".private-file");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o000)
            .open(&hidden_file)?;
        let hidden_dir = scratch_canon.join(".private-dir");
        fs::create_dir(&hidden_dir)?;
        let mut masked_dirs = Vec::<PathBuf>::new();
        for priv_path in policy.sensitive_targets() {
            if masked_dirs.iter().any(|dir| priv_path.starts_with(dir)) {
                continue;
            }
            let source = match fs::metadata(&priv_path) {
                Ok(metadata) if metadata.is_dir() => {
                    masked_dirs.push(priv_path.clone());
                    &hidden_dir
                }
                Ok(_) => &hidden_file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error).context("checking a private shell path"),
            };
            cmd.arg("--ro-bind").arg(source).arg(&priv_path);
        }
        cmd.arg("bash").args(bash_args);
        Ok(cmd)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    anyhow::bail!("no filesystem sandbox is available for shell commands on this platform")
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadArgs {
    pub path: String,
    #[serde(default)]
    pub start_line: Option<usize>,
    #[serde(default)]
    pub end_line: Option<usize>,
}

#[derive(Clone)]
pub struct ReadTool {
    pub policy: Arc<WorkspacePolicy>,
}

impl Tool for ReadTool {
    const NAME: &'static str = "read";
    type Args = ReadArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        format!(
            "Read up to 200 lines of UTF-8 or list a directory in {}.",
            self.policy.access_scope()
        )
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        let policy = Arc::clone(&self.policy);
        Ok(
            tokio::task::spawn_blocking(move || read_entry(&policy, &args))
                .await
                .context("read tool task failed")??,
        )
    }
}

fn read_entry(policy: &WorkspacePolicy, args: &ReadArgs) -> Result<Value> {
    let path = policy.resolve_read_path(&args.path)?;
    if path.is_dir() {
        let mut entries = Vec::new();
        for item in fs::read_dir(&path)? {
            let item = item?;
            let name = item.file_name();
            if policy.validate_spelling(&item.path()).is_err() {
                continue;
            }
            let kind = if item.file_type()?.is_dir() {
                "dir"
            } else {
                "file"
            };
            entries.push(format!("{kind}\t{}", name.to_string_lossy()));
        }
        entries.sort();
        let truncated = entries.len() > 200;
        entries.truncate(200);
        return Ok(json!({
            "path": path,
            "kind": "directory",
            "entries": entries,
            "truncated": truncated,
        }));
    }

    let start = args.start_line.unwrap_or(1);
    let requested_end = args.end_line.unwrap_or(usize::MAX);
    ensure!(
        start > 0 && requested_end >= start,
        "invalid 1-based line range"
    );
    let end = requested_end.min(start.saturating_add(199));
    let mut reader = BufReader::new(File::open(&path)?);
    let mut content = String::new();
    let mut actual_end = start - 1;
    let mut truncated = false;
    for _ in 1..start {
        if reader.skip_until(b'\n')? == 0 {
            return Ok(json!({
                "path": path,
                "start_line": start,
                "end_line": actual_end,
                "content": content,
                "truncated": false,
            }));
        }
    }
    for line_number in start..=end {
        if reader.fill_buf()?.is_empty() {
            return Ok(json!({
                "path": path,
                "start_line": start,
                "end_line": actual_end,
                "content": content,
                "truncated": false,
            }));
        }
        let prefix = format!("{line_number} | ");
        let Some(budget) = policy
            .max_output_bytes
            .checked_sub(content.len() + prefix.len())
            .filter(|&n| n > 0)
        else {
            truncated = true;
            break;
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
        content.push_str(&prefix);
        content.push_str(text);
        actual_end = line_number;
        if cut {
            truncated = true;
            break;
        }
    }
    if !truncated {
        truncated = requested_end > end && !reader.fill_buf()?.is_empty();
    }
    Ok(json!({
        "path": path,
        "start_line": start,
        "end_line": actual_end,
        "content": content,
        "truncated": truncated,
    }))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteArgs {
    pub path: String,
    pub content: String,
}

#[derive(Clone)]
pub struct WriteTool {
    pub policy: Arc<WorkspacePolicy>,
    pub store: Option<Store>,
}

impl Tool for WriteTool {
    const NAME: &'static str = "write";
    type Args = WriteArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        format!(
            "Create or overwrite a UTF-8 file in {}.",
            self.policy.access_scope()
        )
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        let key = InboundToolCall::from_context(context)?;
        if let (Some(store), Some(op_key)) = (&self.store, &key)
            && let Some(cached) = store.tool_result::<Value>(op_key)?
        {
            return Ok(cached);
        }
        let policy = Arc::clone(&self.policy);
        let result = tokio::task::spawn_blocking(move || -> Result<Value> {
            let target = policy.resolve_write_path(&args.path)?;
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            let parent = target.parent().context("write target has no parent")?;
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            if let Ok(existing_meta) = fs::metadata(&target) {
                let _ = tmp.as_file().set_permissions(existing_meta.permissions());
            }
            tmp.write_all(args.content.as_bytes())?;
            tmp.as_file().sync_all()?;
            tmp.persist(&target)
                .with_context(|| format!("write {}", target.display()))?;
            Ok(json!({
                "path": target,
                "bytes_written": args.content.len(),
            }))
        })
        .await
        .context("write task failed")??;
        if let (Some(store), Some(op_key)) = (&self.store, &key) {
            store.save_tool_result(op_key, &result)?;
        }
        Ok(result)
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct EditPair {
    pub target: String,
    pub replacement: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EditArgs {
    pub path: String,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub replacement: Option<String>,
    #[serde(default)]
    pub edits: Vec<EditPair>,
}

#[derive(Clone)]
pub struct EditTool {
    pub policy: Arc<WorkspacePolicy>,
    pub store: Option<Store>,
}

impl Tool for EditTool {
    const NAME: &'static str = "edit";
    type Args = EditArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        format!(
            "Apply exact string replacements to an existing UTF-8 file in {}.",
            self.policy.access_scope()
        )
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        let key = InboundToolCall::from_context(context)?;
        if let (Some(store), Some(op_key)) = (&self.store, &key)
            && let Some(cached) = store.tool_result::<Value>(op_key)?
        {
            return Ok(cached);
        }
        let policy = Arc::clone(&self.policy);
        let result = tokio::task::spawn_blocking(move || -> Result<Value> {
            let target = policy.resolve_write_path(&args.path)?;
            ensure!(target.is_file(), "edit target must be an existing file");
            let mut pairs = args.edits;
            if let (Some(t), Some(r)) = (args.target, args.replacement) {
                pairs.insert(
                    0,
                    EditPair {
                        target: t,
                        replacement: r,
                    },
                );
            }
            ensure!(
                !pairs.is_empty(),
                "edit requires target/replacement or edits"
            );

            let original = fs::read_to_string(&target)
                .with_context(|| format!("read {} as UTF-8", target.display()))?;
            let mut updated = original.clone();
            let mut replacements = 0usize;
            for pair in &pairs {
                ensure!(!pair.target.is_empty(), "edit target cannot be empty");
                let count = updated.matches(&pair.target).count();
                ensure!(count > 0, "edit target not found in {}", target.display());
                updated = updated.replace(&pair.target, &pair.replacement);
                replacements += count;
            }
            let parent = target.parent().context("edit target has no parent")?;
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            if let Ok(existing_meta) = fs::metadata(&target) {
                let _ = tmp.as_file().set_permissions(existing_meta.permissions());
            }
            tmp.write_all(updated.as_bytes())?;
            tmp.as_file().sync_all()?;
            tmp.persist(&target)
                .with_context(|| format!("persist edit to {}", target.display()))?;
            Ok(json!({
                "path": target,
                "replacements": replacements,
                "bytes": updated.len(),
            }))
        })
        .await
        .context("edit task failed")??;
        if let (Some(store), Some(op_key)) = (&self.store, &key) {
            store.save_tool_result(op_key, &result)?;
        }
        Ok(result)
    }
}

fn ensure_nonempty(s: &str, label: &str) -> Result<()> {
    ensure!(!s.trim().is_empty(), "{label} cannot be empty");
    Ok(())
}

#[cfg(test)]
mod foreground_tests {
    use super::*;

    #[tokio::test]
    async fn full_access_child_keeps_other_paths_writable_but_excludes_runtime_files() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let outside = temp.path().join("other-repo");
        let prompts = temp.path().join("prompts");
        fs::create_dir(&outside)?;
        fs::create_dir(&prompts)?;
        let mut cfg = AgentConfig {
            db_path: temp.path().join("live.db"),
            settings_path: Some(temp.path().join("agent.toml")),
            prompts_dir: prompts.clone(),
            ..AgentConfig::default()
        };
        cfg.models.worker.codex_auth_path = temp.path().join("auth.json");
        let wal = temp.path().join("live.db-wal");
        let prompt = prompts.join("assistant.md");
        let settings = cfg.settings_path.as_ref().unwrap();
        for path in [
            &cfg.db_path,
            &wal,
            settings,
            &prompt,
            &cfg.models.worker.codex_auth_path,
        ] {
            fs::write(path, "fixture")?;
        }
        let policy = WorkspacePolicy::foreground(&cfg, MainMode::FullAccess);
        let scratch = tempfile::tempdir()?;
        let script = r#"
            set -eu
            printf allowed > result
            for path in "$@"; do
                if cat "$path" >/dev/null 2>&1 || (printf blocked > "$path") 2>/dev/null; then
                    exit 1
                fi
            done
        "#;
        let mut command = policy.build_sandboxed_bash(
            &[
                OsStr::new("-c"),
                OsStr::new(script),
                OsStr::new("fixture"),
                cfg.db_path.as_os_str(),
                wal.as_os_str(),
                settings.as_os_str(),
                prompt.as_os_str(),
                cfg.models.worker.codex_auth_path.as_os_str(),
            ],
            &scratch.path().canonicalize()?,
        )?;
        let output = command.current_dir(&outside).output().await?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read_to_string(outside.join("result"))?, "allowed");
        for path in [
            &cfg.db_path,
            &wal,
            settings,
            &prompt,
            &cfg.models.worker.codex_auth_path,
        ] {
            assert_eq!(fs::read_to_string(path)?, "fixture");
        }
        Ok(())
    }

    #[tokio::test]
    async fn authenticated_file_tools_share_full_access_and_protect_runtime_paths() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("workspace");
        let other = tmp.path().join("other");
        let profile = tmp.path().join("profile");
        let prompts = profile.join("prompts");
        for dir in [&root, &other, &prompts] {
            fs::create_dir_all(dir)?;
        }
        let mut cfg = AgentConfig {
            settings_path: Some(profile.join("custom.toml")),
            db_path: profile.join("state.db"),
            prompts_dir: prompts.clone(),
            ..Default::default()
        };
        cfg.models.worker.codex_auth_path = profile.join("worker.json");
        cfg.workspace.allowed_roots = vec![root.clone()];
        cfg.memory.repo_path = other.join("memory");
        let foreground = Arc::new(WorkspacePolicy::foreground(&cfg, MainMode::FullAccess));
        let background = WorkspacePolicy::background(&cfg);
        let read = ReadTool {
            policy: foreground.clone(),
        };
        let write = WriteTool {
            policy: foreground.clone(),
            store: None,
        };
        let edit = EditTool {
            policy: foreground.clone(),
            store: None,
        };
        let mut context = ToolContext::new();
        for file in [
            other.join(".env.test"),
            cfg.memory.repo_path.join("MEMORY.md"),
        ] {
            let path = file.display().to_string();
            write
                .call(
                    &mut context,
                    WriteArgs {
                        path: path.clone(),
                        content: "old".into(),
                    },
                )
                .await?;
            edit.call(
                &mut context,
                EditArgs {
                    path: path.clone(),
                    target: Some("old".into()),
                    replacement: Some("new".into()),
                    edits: vec![],
                },
            )
            .await?;
            assert!(
                read.call(
                    &mut context,
                    ReadArgs {
                        path: path.clone(),
                        start_line: None,
                        end_line: None
                    }
                )
                .await?["content"]
                    .as_str()
                    .unwrap()
                    .contains("new")
            );
            assert!(background.resolve_write_path(&path).is_err());
        }
        assert_eq!(
            foreground.resolve_cwd(other.to_str())?,
            other.canonicalize()?
        );
        assert_eq!(
            foreground.resolve_write_path("relative.txt")?,
            root.canonicalize()?.join("relative.txt")
        );
        assert!(background.resolve_cwd(other.to_str()).is_err());
        for path in [
            profile.join("custom.toml"),
            profile.join("state.db"),
            profile.join("state.db-wal"),
            profile.join("state.db-shm"),
            profile.join("state.db-journal"),
            profile.join("state.db.serve.lock"),
            profile.join("worker.json"),
            prompts.join("assistant.md"),
        ] {
            fs::write(&path, "private")?;
            let link = other.join(path.file_name().unwrap());
            fs::hard_link(&path, &link)?;
            for name in [&path, &link] {
                assert!(
                    foreground
                        .resolve_read_path(name.to_str().unwrap())
                        .is_err(),
                    "{name:?}"
                );
                assert!(
                    foreground
                        .resolve_write_path(name.to_str().unwrap())
                        .is_err(),
                    "{name:?}"
                );
            }
            assert_eq!(fs::read_to_string(path)?, "private");
        }
        assert!(
            foreground
                .resolve_write_path(prompts.join("new/name").to_str().unwrap())
                .is_err()
        );
        std::os::unix::fs::symlink(&prompts, other.join("alias"))?;
        assert!(
            foreground
                .resolve_read_path(other.join("alias/assistant.md").to_str().unwrap())
                .is_err()
        );
        for path in crate::config::home::private_config_files()
            .iter()
            .chain([expand_tilde(Path::new("~/.codex/auth.json"))].iter())
        {
            assert!(
                foreground
                    .resolve_write_path(path.to_str().unwrap())
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn isolated_peer_homes_return_friendly_error_across_all_modes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let own_ws = tmp.path().join("alice/workspace");
        let peer_home = tmp.path().join("bob");
        let normal_home = tmp.path().join("carol");
        fs::create_dir_all(&own_ws)?;
        fs::create_dir_all(&peer_home)?;
        fs::create_dir_all(&normal_home)?;
        let peer_file = peer_home.join("notes.txt");
        let normal_file = normal_home.join("public.txt");
        fs::write(&peer_file, "secret")?;
        fs::write(&normal_file, "hello")?;

        let mut cfg = AgentConfig::default();
        cfg.workspace.allowed_roots = vec![own_ws.clone()];
        cfg.runtime_isolated_homes = Arc::from(vec![peer_home.clone()]);

        for mode in [MainMode::WorkspaceWrite, MainMode::FullAccess] {
            let policy = WorkspacePolicy::foreground(&cfg, mode);
            let read_err = policy
                .resolve_read_path(peer_file.to_str().unwrap())
                .unwrap_err()
                .to_string();
            assert!(
                read_err.contains("该路径属于另一个 aumn-agent 实例，已被隔离"),
                "mode {mode:?} read error: {read_err}"
            );
            let write_err = policy
                .resolve_write_path(peer_home.join("new.txt").to_str().unwrap())
                .unwrap_err()
                .to_string();
            assert!(
                write_err.contains("该路径属于另一个 aumn-agent 实例，已被隔离"),
                "mode {mode:?} write error: {write_err}"
            );
        }

        // In FullAccess, normal non-instance user directories remain accessible
        let full = WorkspacePolicy::foreground(&cfg, MainMode::FullAccess);
        assert_eq!(
            full.resolve_read_path(normal_file.to_str().unwrap())?,
            normal_file.canonicalize()?
        );
        // Shell/PTY sandbox `sensitive_targets` must also mask `peer_home` in FullAccess!
        let peer_canon = peer_home.canonicalize()?;
        assert!(full.sensitive_targets().contains(&peer_canon));
        // Uncreated paths containing `..` after a missing directory must still normalize cleanly.
        let uncreated_dotdot = tmp.path().join("missing-dir/../bob/future.db-wal");
        assert_eq!(
            canonicalize_best_effort(&uncreated_dotdot),
            peer_canon.join("future.db-wal")
        );
        Ok(())
    }
}
