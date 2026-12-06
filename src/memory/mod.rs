pub mod archivist;
pub mod indexer;
mod markdown;

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use crate::config::MemoryConfig;
use crate::store::Store;

use self::indexer::MemoryIndexer;

const CORE_FILES: [(&str, &str); 2] = [
    ("USER_CONTEXT.md", "user_context"),
    ("MEMORY.md", "long_term_memory"),
];

#[derive(Clone, Debug)]
pub struct MemoryRepo {
    config: MemoryConfig,
}

impl MemoryRepo {
    pub fn new(config: MemoryConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &MemoryConfig {
        &self.config
    }

    pub fn path(&self) -> &Path {
        &self.config.repo_path
    }

    pub fn ensure_initialized(&self) -> Result<()> {
        let _lock = self.lock_for_write()?;
        self.ensure_initialized_locked()
    }

    pub(super) fn lock_for_write(&self) -> Result<File> {
        ensure!(self.config.enabled, "memory is disabled");
        fs::create_dir_all(self.path())?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let lock = options.open(self.path().join(".memory.lock"))?;
        ensure!(lock.metadata()?.is_file(), "invalid memory lock file");
        lock.lock()?;
        Ok(lock)
    }

    pub(super) fn ensure_initialized_locked(&self) -> Result<()> {
        let root = self.path().canonicalize()?;
        for folder in ["memory", "people", "projects"] {
            let path = root.join(folder);
            if !path.exists() {
                fs::create_dir(&path)?;
            }
            ensure!(
                path.is_dir() && path.canonicalize()? == path,
                "invalid memory directory {folder}"
            );
        }
        for (file, _) in CORE_FILES {
            let path = self.markdown_path(Path::new(file), false)?;
            if !path.exists() {
                OpenOptions::new().write(true).create_new(true).open(path)?;
            }
        }

        let git_dir = root.join(".git");
        if git_dir.exists() {
            return Ok(());
        }
        match Command::new("git")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            result => ensure!(result?.success(), "git --version failed"),
        }
        self.git(["init", "-b", "main"])?;
        self.git(["config", "--local", "user.name", "aumn-archivist"])?;
        self.git(["config", "--local", "user.email", "archivist@aumn.local"])?;
        self.commit_markdown(
            "memory: initialize repository",
            &["USER_CONTEXT.md", "MEMORY.md"],
        )?;
        Ok(())
    }

    pub fn load_main_context_block(&self) -> Option<String> {
        if !self.config.enabled {
            return None;
        }
        let mut context = String::new();
        for (name, tag) in CORE_FILES {
            let open = format!("<{tag}>\n");
            let close = format!("\n</{tag}>");
            let separator = if context.is_empty() { "" } else { "\n\n" };
            let remaining = self
                .config
                .preamble_max_bytes
                .saturating_sub(context.len() + separator.len() + open.len() + close.len());
            if let Ok(text) = self.read_prefix(name, remaining)
                && !text.trim().is_empty()
            {
                context.push_str(separator);
                context.push_str(&open);
                context.push_str(text.trim());
                context.push_str(&close);
            }
        }
        (!context.is_empty()).then_some(context)
    }

    fn read_prefix(&self, relative: &str, max_bytes: usize) -> Result<String> {
        let path = self.markdown_path(Path::new(relative), true)?;
        let mut bytes = Vec::new();
        File::open(path)?
            .take(max_bytes as u64)
            .read_to_end(&mut bytes)?;
        match std::str::from_utf8(&bytes) {
            Ok(text) => Ok(text.to_owned()),
            Err(err) if err.error_len().is_none() && bytes.len() == max_bytes => {
                bytes.truncate(err.valid_up_to());
                Ok(String::from_utf8(bytes)?)
            }
            Err(err) => Err(err.into()),
        }
    }

    pub fn read_lines(
        &self,
        rel_path: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Result<MemoryReadResult> {
        ensure!(self.config.enabled, "memory is disabled");
        let path = self.markdown_path(Path::new(rel_path), true)?;
        let start = start_line.unwrap_or(1);
        let end = end_line
            .unwrap_or(usize::MAX)
            .min(start.saturating_add(199));
        ensure!(start > 0 && end >= start, "invalid 1-based line range");
        let mut content = String::new();
        let mut lines_read = 0usize;
        for line in BufReader::new(File::open(path)?)
            .lines()
            .skip(start - 1)
            .take(end - start + 1)
        {
            content.push_str(&line?);
            content.push('\n');
            lines_read += 1;
        }
        Ok(MemoryReadResult {
            rel_path: rel_path.to_owned(),
            start_line: start,
            end_line: (start - 1).saturating_add(lines_read),
            content,
        })
    }

    pub(super) fn markdown_path(&self, rel: &Path, must_exist: bool) -> Result<PathBuf> {
        ensure!(
            rel.extension() == Some(OsStr::new("md"))
                && rel.components().all(|c| {
                    matches!(c, Component::Normal(name) if !name.to_string_lossy().starts_with('.'))
                }),
            "expected a non-hidden Markdown path relative to the memory repository"
        );
        let root = self.path().canonicalize()?;
        let proposed = root.join(rel);
        if !must_exist && !proposed.exists() {
            ensure!(
                proposed
                    .parent()
                    .context("missing Markdown parent directory")?
                    .canonicalize()?
                    == proposed.parent().unwrap_or(&root),
                "memory path escapes the repository or uses a symlink"
            );
            ensure!(
                !fs::symlink_metadata(&proposed).is_ok_and(|meta| meta.is_symlink()),
                "invalid memory path"
            );
            return Ok(proposed);
        }
        let path = proposed.canonicalize()?;
        ensure!(
            path == proposed && path.is_file(),
            "memory path escapes the repository or is not a regular file"
        );
        Ok(path)
    }

    pub(super) fn snapshot_manual_edits(&self) -> Result<()> {
        if self.should_commit() {
            self.commit_markdown(
                "memory(manual): snapshot manual edits before archivist",
                &["*.md"],
            )?;
        }
        Ok(())
    }

    pub(super) fn commit_archive(
        &self,
        date: jiff::civil::Date,
        paths: &[String],
        run_id: &str,
    ) -> Result<Option<String>> {
        if paths.is_empty() {
            return Ok(None);
        }
        let paths: Vec<_> = paths.iter().map(String::as_str).collect();
        let message =
            format!("memory(archivist): consolidate {date}\n\nAumn-Archive-Run: {run_id}");
        if let Some(sha) = self.commit_markdown(&message, &paths)? {
            return Ok(Some(sha));
        }
        // An operator may have committed the exact pending contents while
        // recovery was paused. Record the batch without taking unrelated staged files.
        self.git(
            ["commit", "--only", "--allow-empty", "-m", &message, "--"]
                .into_iter()
                .chain(paths.iter().copied()),
        )?;
        let head = self.git(["rev-parse", "HEAD"])?;
        Ok(Some(String::from_utf8(head.stdout)?.trim().to_owned()))
    }

    pub(super) fn should_commit(&self) -> bool {
        self.config.auto_git_commit && self.path().join(".git").exists()
    }

    pub(super) fn find_archive_commit(&self, run_id: &str) -> Result<Option<String>> {
        ensure!(
            self.path().join(".git").exists(),
            "missing Git metadata for pending archive"
        );
        let trailer = format!("Aumn-Archive-Run: {run_id}");
        let result = self.git([
            "log",
            "-1",
            "--format=%H",
            "--fixed-strings",
            "--grep",
            &trailer,
        ])?;
        let sha = String::from_utf8(result.stdout)?.trim().to_owned();
        Ok((!sha.is_empty()).then_some(sha))
    }

    fn commit_markdown(&self, message: &str, paths: &[&str]) -> Result<Option<String>> {
        let status = self.git(
            ["status", "--porcelain", "--untracked-files=all", "--"]
                .into_iter()
                .chain(paths.iter().copied()),
        )?;
        if status.stdout.is_empty() {
            return Ok(None);
        }
        self.git(["add", "-A", "--"].into_iter().chain(paths.iter().copied()))?;
        let staged = self.git(
            ["diff", "--cached", "--name-only", "--"]
                .into_iter()
                .chain(paths.iter().copied()),
        )?;
        if staged.stdout.is_empty() {
            return Ok(None);
        }
        self.git(
            ["commit", "--only", "-m", message, "--"]
                .into_iter()
                .chain(paths.iter().copied()),
        )?;
        let head = self.git(["rev-parse", "HEAD"])?;
        Ok(Some(String::from_utf8(head.stdout)?.trim().to_string()))
    }

    fn git(&self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<Output> {
        let output = Command::new("git")
            .current_dir(self.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=aumn-archivist",
                "-c",
                "user.email=archivist@aumn.local",
                "--no-pager",
            ])
            .args(args)
            .output()
            .context("could not execute git for the memory repository")?;
        ensure!(
            output.status.success(),
            "memory git command failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(output)
    }
}

#[derive(Debug, Serialize)]
pub struct MemoryReadResult {
    pub rel_path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub content: String,
}

/// Publishes a short snapshot to user turns without an index, git, or archivist wait.
pub struct MemorySystem {
    pub repo: MemoryRepo,
    pub indexer: MemoryIndexer,
    context: RwLock<Option<Arc<str>>>,
    active_user_turns: AtomicUsize,
}

pub(crate) struct UserTurnGuard<'a>(&'a AtomicUsize);

impl Drop for UserTurnGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl MemorySystem {
    pub fn new(config: MemoryConfig, store: Store) -> Self {
        let repo = MemoryRepo::new(config);
        let context = RwLock::new(repo.load_main_context_block().map(Arc::from));
        let indexer = MemoryIndexer::new(repo.clone(), store);
        Self {
            repo,
            indexer,
            context,
            active_user_turns: AtomicUsize::new(0),
        }
    }

    pub(crate) fn begin_user_turn(&self) -> UserTurnGuard<'_> {
        self.active_user_turns.fetch_add(1, Ordering::AcqRel);
        UserTurnGuard(&self.active_user_turns)
    }

    fn has_active_user_turn(&self) -> bool {
        self.active_user_turns.load(Ordering::Acquire) != 0
    }

    pub fn main_context(&self) -> Option<Arc<str>> {
        self.context
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    pub fn refresh_context(&self) {
        let context = self.repo.load_main_context_block().map(Arc::from);
        *self.context.write().unwrap_or_else(|err| err.into_inner()) = context;
    }
}
