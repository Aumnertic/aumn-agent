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
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::config::{AgentConfig, expand_tilde};
use crate::store::Store;
use crate::subagents::providers::validate_auth_path_isolation;

use super::{AgentToolError, InboundToolCall};

#[derive(Clone, Debug)]
pub struct WorkspacePolicy {
    read_roots: Vec<PathBuf>,
    write_roots: Vec<PathBuf>,
    memory_root: PathBuf,
    private_paths: Vec<PathBuf>,
    explicit_roots: bool,
    allow_unrestricted_shell: bool,
    shell_timeout: Duration,
    max_shell_timeout: Duration,
    max_output_bytes: usize,
}

impl WorkspacePolicy {
    pub fn new(cfg: &AgentConfig) -> Self {
        let explicit_roots = !cfg.workspace.allowed_roots.is_empty();
        let base_roots = if explicit_roots {
            cfg.workspace.allowed_roots.clone()
        } else if !cfg.inspect.allowed_roots.is_empty() {
            cfg.inspect.allowed_roots.clone()
        } else {
            vec![
                cfg.models.acp_coder.default_workspace.clone(),
                PathBuf::from("."),
            ]
        };
        let mut read_roots: Vec<PathBuf> = base_roots.iter().map(|p| expand_tilde(p)).collect();
        let memory_root = expand_tilde(&cfg.memory.repo_path);
        if !read_roots.iter().any(|r| r == &memory_root) {
            read_roots.push(memory_root.clone());
        }
        let write_roots: Vec<PathBuf> = base_roots.iter().map(|p| expand_tilde(p)).collect();
        Self {
            read_roots,
            write_roots,
            memory_root,
            private_paths: vec![
                expand_tilde(&cfg.models.worker.codex_auth_path),
                expand_tilde(&cfg.db_path),
            ],
            explicit_roots,
            allow_unrestricted_shell: cfg.workspace.allow_unrestricted_shell,
            shell_timeout: Duration::from_secs(cfg.workspace.shell_timeout_secs.max(1)),
            max_shell_timeout: Duration::from_secs(cfg.workspace.max_shell_timeout_secs.max(1)),
            max_output_bytes: cfg.workspace.max_output_bytes.max(1024),
        }
    }

    fn validate_spelling(&self, path: &Path) -> Result<()> {
        ensure!(
            !path
                .components()
                .any(|part| matches!(part, Component::Normal(name) if is_sensitive(name))),
            "sensitive path is excluded from workspace tools"
        );
        Ok(())
    }

    fn validate_not_private(&self, canonical: &Path) -> Result<()> {
        for private in &self.private_paths {
            if let Ok(priv_canon) = private.canonicalize() {
                ensure!(
                    priv_canon != canonical && !same_file(&priv_canon, canonical),
                    "private runtime file is excluded from workspace tools"
                );
            } else if let (Some(p_parent), Some(p_name)) = (private.parent(), private.file_name())
                && let Ok(parent_canon) = p_parent.canonicalize()
            {
                let candidate = parent_canon.join(p_name);
                ensure!(
                    candidate != canonical,
                    "private runtime file is excluded from workspace tools"
                );
            }
        }
        validate_auth_path_isolation(canonical)?;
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
            std::env::current_dir()?.join(expanded)
        };
        self.validate_spelling(&abs)?;
        let canonical = abs
            .canonicalize()
            .with_context(|| format!("path does not exist: {}", abs.display()))?;
        self.validate_spelling(&canonical)?;
        ensure!(
            self.read_roots
                .iter()
                .filter_map(|r| r.canonicalize().ok())
                .any(|r| r.is_dir() && canonical.starts_with(r)),
            "read path is outside allowed workspace roots"
        );
        self.validate_not_private(&canonical)?;
        Ok(canonical)
    }

    fn resolve_write_path(&self, raw: &str) -> Result<PathBuf> {
        let expanded = expand_tilde(Path::new(raw));
        let abs = if expanded.is_absolute() {
            expanded
        } else {
            std::env::current_dir()?.join(expanded)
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
                        !is_sensitive(name),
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
            self.write_roots
                .iter()
                .filter_map(|r| r.canonicalize().ok())
                .any(|r| r.is_dir() && target.starts_with(r)),
            "write path is outside allowed workspace roots"
        );
        ensure!(
            !self.is_inside_memory_root(&target),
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
            {
                return Ok(canon);
            }
        }
        Ok(std::env::current_dir()?)
    }

    fn sensitive_targets(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for p in &self.private_paths {
            let canon = canonicalize_best_effort(p);
            out.push(canon.clone());
            if let Some(s) = canon.to_str() {
                out.push(PathBuf::from(format!("{s}-wal")));
                out.push(PathBuf::from(format!("{s}-shm")));
            }
        }
        if let Some(home) = home_dir() {
            for rel in [".ssh", ".aws", ".gnupg", ".codex"] {
                out.push(canonicalize_best_effort(&home.join(rel)));
            }
        }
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
        let mut sbpl = String::from("(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write* (subpath \"/dev\")");
        let _ = write!(sbpl, " (subpath {})", quote(scratch_canon));
        for root in &self.write_roots {
            let canon = canonicalize_best_effort(root);
            let _ = write!(sbpl, " (subpath {})", quote(&canon));
        }
        sbpl.push_str(")\n");

        if self.explicit_roots {
            sbpl.push_str("(deny file-read-data (subpath \"/private/tmp\") (subpath \"/private/var/folders\")");
            if let Some(home) = home_dir() {
                let _ = write!(sbpl, " (subpath {})", quote(&canonicalize_best_effort(&home)));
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
        }

        let mem = canonicalize_best_effort(&self.memory_root);
        let _ = writeln!(sbpl, "(deny file-write* (subpath {}))", quote(&mem));
        for priv_path in self.sensitive_targets() {
            let q = quote(&priv_path);
            let _ = writeln!(sbpl, "(deny file-read-data file-write* (literal {q}) (subpath {q}))");
        }
        sbpl
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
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

#[derive(Debug, Deserialize, JsonSchema)]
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
        "Execute a bounded bash shell command inside the workspace (e.g. CLI tools, git, cargo, or inspecting system state)."
            .into()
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
        let op_key = InboundToolCall::from_context(context)?;
        if let (Some(store), Some(key)) = (&self.store, &op_key) {
            if let Some(done) = store.tool_result::<Value>(key)? {
                return Ok(done);
            }
            let started_key = format!("shell_started:{key}");
            if store.get_kv(&started_key)?.is_some() {
                let uncertain = json!({
                    "interrupted_before_completion": true,
                    "replayed": false,
                    "warning": "daemon restarted while shell command was executing; automatic replay was skipped to avoid duplicate side effects"
                });
                store.save_tool_result(key, &uncertain)?;
                return Ok(uncertain);
            }
        }

        let cwd = self.policy.resolve_cwd(args.cwd.as_deref())?;
        let timeout = args
            .timeout_secs
            .map(Duration::from_secs)
            .unwrap_or(self.policy.shell_timeout)
            .clamp(Duration::from_secs(1), self.policy.max_shell_timeout);
        let scratch_tmp = tempfile::TempDir::new().context("failed to allocate shell TMPDIR")?;
        let scratch_canon = canonicalize_best_effort(scratch_tmp.path());

        let started = Instant::now();
        let mut cmd = build_sandboxed_shell_command(
            &self.policy,
            &args.command,
            &cwd,
            &scratch_canon,
        )?;
        cmd.current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("TMPDIR", &scratch_canon)
            .env_remove("TELEGRAM_BOT_TOKEN")
            .env_remove("GEMINI_API_KEY")
            .env_remove("GOOGLE_API_KEY")
            .env_remove("AUMN_HUB_TOKEN")
            .env_remove("AUMN_CAL_TOKEN")
            .env_remove("AUMN_CAL_HUMAN_TOKEN")
            .env_remove("AUMN_CAL_ICS_TOKEN");
        #[cfg(unix)]
        cmd.process_group(0);

        if let (Some(store), Some(key)) = (&self.store, &op_key) {
            store.set_kv(&format!("shell_started:{key}"), "1")?;
        }

        let mut child = cmd.spawn().context("failed to start shell command")?;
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
            "stdout": String::from_utf8_lossy(&out_bytes),
            "stderr": String::from_utf8_lossy(&err_bytes),
            "truncated": out_trunc || err_trunc,
            "duration_ms": started.elapsed().as_millis() as i64,
        });
        if let (Some(store), Some(key)) = (&self.store, &op_key) {
            store.save_tool_result(key, &result)?;
        }
        Ok(result)
    }
}

fn build_sandboxed_shell_command(
    policy: &WorkspacePolicy,
    command: &str,
    _cwd: &Path,
    scratch_canon: &Path,
) -> Result<Command> {
    if policy.allow_unrestricted_shell {
        let mut cmd = Command::new("bash");
        cmd.arg("-c").arg(command);
        return Ok(cmd);
    }

    #[cfg(target_os = "macos")]
    {
        let profile = policy.macos_seatbelt_profile(scratch_canon);
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.arg("-p").arg(profile).arg("bash").arg("-c").arg(command);
        Ok(cmd)
    }

    #[cfg(target_os = "linux")]
    {
        if !policy.explicit_roots {
            let mut cmd = Command::new("bash");
            cmd.arg("-c").arg(command);
            return Ok(cmd);
        }
        let bwrap = std::env::var_os("PATH")
            .and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|dir| dir.join("bwrap"))
                    .find(|p| p.is_file())
            })
            .context(
                "restricted workspace shell on Linux requires `bubblewrap` (`bwrap`) or `workspace.allow_unrestricted_shell = true`",
            )?;
        let mut cmd = Command::new(bwrap);
        cmd.arg("--ro-bind").arg("/").arg("/")
            .arg("--dev").arg("/dev")
            .arg("--proc").arg("/proc")
            .arg("--tmpfs").arg("/tmp")
            .arg("--bind").arg(scratch_canon).arg(scratch_canon);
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
        for priv_path in policy.sensitive_targets() {
            if priv_path.is_dir() {
                cmd.arg("--tmpfs").arg(&priv_path);
            } else if priv_path.exists() {
                cmd.arg("--ro-bind").arg("/dev/null").arg(&priv_path);
            }
        }
        cmd.arg("bash").arg("-c").arg(command);
        Ok(cmd)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let mut cmd = Command::new("bash");
        cmd.arg("-c").arg(command);
        Ok(cmd)
    }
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
        "Read a bounded UTF-8 file slice (up to 200 lines) or list a directory inside allowed workspace roots."
            .into()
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
        Ok(tokio::task::spawn_blocking(move || read_entry(&policy, &args))
            .await
            .context("read tool task failed")??)
    }
}

fn read_entry(policy: &WorkspacePolicy, args: &ReadArgs) -> Result<Value> {
    let path = policy.resolve_read_path(&args.path)?;
    if path.is_dir() {
        let mut entries = Vec::new();
        for item in fs::read_dir(&path)? {
            let item = item?;
            let name = item.file_name();
            if is_sensitive(&name) {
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
        "Create or overwrite a UTF-8 file inside writable workspace roots (never touches memory repo or secrets)."
            .into()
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
        "Apply exact string replacements in an existing UTF-8 file inside writable workspace roots."
            .into()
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
            ensure!(!pairs.is_empty(), "edit requires target/replacement or edits");

            let original = fs::read_to_string(&target)
                .with_context(|| format!("read {} as UTF-8", target.display()))?;
            let mut updated = original.clone();
            let mut replacements = 0usize;
            for pair in &pairs {
                ensure!(!pair.target.is_empty(), "edit target cannot be empty");
                let count = updated.matches(&pair.target).count();
                ensure!(
                    count > 0,
                    "edit target not found in {}",
                    target.display()
                );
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
