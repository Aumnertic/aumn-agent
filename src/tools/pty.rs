use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::store::{Store, now_ms};

use super::approval::{Decision, ReviewCall};
use super::workspace::{
    ProcessGroupKillGuard, WorkspacePolicy, canonicalize_best_effort, scrub_subprocess_env,
};
use super::{AgentToolError, InboundToolCall};

const DEFAULT_ROWS: u16 = 24;
const DEFAULT_COLS: u16 = 80;
const MIN_ROWS: u16 = 4;
const MAX_ROWS: u16 = 200;
const MIN_COLS: u16 = 20;
const MAX_COLS: u16 = 400;

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct PtyToolArgs {
    /// Action:
    /// - `"spawn"` (or `"open"`, `"start"`, `"exec"`): allocate a real interactive PTY session and run `command` (or an interactive Bash shell if `command` is omitted)
    /// - `"write"` (or `"send"`, `"input"`): write `input` text and/or a control `key` (e.g. `"enter"`, `"ctrl-c"`, `"ctrl-d"`) to `session_id`, then read newly produced output
    /// - `"read"` (or `"poll"`): read unread output (or recent scrollback when `full_tail = true`) from `session_id`
    /// - `"resize"`: update terminal window size (`rows`, `cols`) and deliver `SIGWINCH`
    /// - `"list"`: list active and recently finished PTY sessions in this chat
    /// - `"kill"` (or `"close"`, `"terminate"`): terminate the PTY process group and close `session_id`
    pub action: String,
    /// Target PTY session ID returned by `"spawn"`. Required for `"write"`, `"read"`, `"resize"`, and `"kill"`.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Optional Bash command for `"spawn"`. Omit to start a persistent interactive `bash -i` session.
    #[serde(default)]
    pub command: Option<String>,
    /// Optional working directory for `"spawn"`.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Text to send to the PTY master when `action == "write"` (include `\n` to press Enter, or set `key = "enter"`).
    #[serde(default)]
    pub input: Option<String>,
    /// Optional named key for `"write"`: `"enter"`, `"ctrl-c"`, `"ctrl-d"`, `"ctrl-z"`, `"ctrl-u"`, `"esc"`, `"tab"`, `"backspace"`, `"up"`, `"down"`, `"left"`, `"right"`.
    #[serde(default)]
    pub key: Option<String>,
    /// Terminal height in rows (`4..=200`, default `24`).
    #[serde(default)]
    pub rows: Option<u16>,
    /// Terminal width in columns (`20..=400`, default `80`).
    #[serde(default)]
    pub cols: Option<u16>,
    /// Milliseconds to wait for output / process settlement (`0..=15000`).
    #[serde(default)]
    pub wait_ms: Option<u64>,
    /// When `true` on `"read"`, return the retained ring-buffer scrollback tail instead of only unread bytes.
    #[serde(default)]
    pub full_tail: bool,
}

struct PtyOutputBuffer {
    ring: VecDeque<u8>,
    capacity: usize,
    base_offset: u64,
    total_written: u64,
    read_cursor: u64,
    running: bool,
    exit_code: Option<i32>,
    closed_at: Option<Instant>,
}

impl PtyOutputBuffer {
    fn new(capacity: usize) -> Self {
        Self {
            ring: VecDeque::with_capacity(capacity.min(64 * 1024)),
            capacity: capacity.max(4096),
            base_offset: 0,
            total_written: 0,
            read_cursor: 0,
            running: true,
            exit_code: None,
            closed_at: None,
        }
    }

    fn push_bytes(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.total_written = self.total_written.saturating_add(data.len() as u64);
        if data.len() >= self.capacity {
            let tail = &data[data.len() - self.capacity..];
            self.ring.clear();
            self.ring.extend(tail.iter().copied());
            self.base_offset = self.total_written - self.capacity as u64;
            return;
        }
        let overflow = (self.ring.len() + data.len()).saturating_sub(self.capacity);
        if overflow > 0 {
            self.ring.drain(..overflow);
            self.base_offset = self.base_offset.saturating_add(overflow as u64);
        }
        self.ring.extend(data.iter().copied());
    }

    fn has_unread(&self) -> bool {
        let cursor = self.read_cursor.max(self.base_offset);
        if self.total_written <= cursor {
            return false;
        }
        if !self.running {
            return true;
        }
        let unread_len = (self.total_written - cursor) as usize;
        if unread_len > 3 {
            return true;
        }
        let start = (cursor - self.base_offset) as usize;
        let tail: Vec<u8> = self.ring.iter().skip(start).copied().collect();
        tail.len() > incomplete_utf8_tail_len(&tail)
    }

    fn drain_unread(&mut self, full_tail: bool) -> (String, bool) {
        if full_tail {
            let mut bytes: Vec<u8> = self.ring.iter().copied().collect();
            let truncated = self.base_offset > 0;
            if truncated {
                let lead_cont = bytes
                    .iter()
                    .take(3)
                    .take_while(|&&b| (b & 0b1100_0000) == 0b1000_0000)
                    .count();
                if lead_cont > 0 {
                    bytes.drain(..lead_cont);
                }
            }
            let hold = if self.running {
                incomplete_utf8_tail_len(&bytes)
            } else {
                0
            };
            if hold > 0 {
                bytes.truncate(bytes.len() - hold);
            }
            self.read_cursor = self.total_written.saturating_sub(hold as u64);
            return (String::from_utf8_lossy(&bytes).into_owned(), truncated);
        }
        let mut truncated = false;
        if self.read_cursor < self.base_offset {
            truncated = true;
            self.read_cursor = self.base_offset;
        }
        let start = (self.read_cursor - self.base_offset) as usize;
        if start >= self.ring.len() {
            return (String::new(), truncated);
        }
        let mut bytes: Vec<u8> = self.ring.iter().skip(start).copied().collect();
        if truncated {
            let lead_cont = bytes
                .iter()
                .take(3)
                .take_while(|&&b| (b & 0b1100_0000) == 0b1000_0000)
                .count();
            if lead_cont > 0 {
                bytes.drain(..lead_cont);
                self.read_cursor = self.read_cursor.saturating_add(lead_cont as u64);
            }
        }
        // If the session is still running and the buffer ends in the middle of a multi-byte
        // UTF-8 sequence, hold the 1–3 trailing incomplete bytes for the next read (including when valid == 0).
        if self.running {
            let hold = incomplete_utf8_tail_len(&bytes);
            if hold > 0 {
                bytes.truncate(bytes.len() - hold);
            }
        }
        self.read_cursor = self.read_cursor.saturating_add(bytes.len() as u64);
        (String::from_utf8_lossy(&bytes).into_owned(), truncated)
    }
}

fn incomplete_utf8_tail_len(bytes: &[u8]) -> usize {
    let max_back = bytes.len().min(3);
    for k in 1..=max_back {
        let b = bytes[bytes.len() - k];
        if (b & 0b1100_0000) == 0b1000_0000 {
            continue;
        }
        let expected = if b < 0x80 {
            1
        } else if (b & 0b1110_0000) == 0b1100_0000 {
            2
        } else if (b & 0b1111_0000) == 0b1110_0000 {
            3
        } else if (b & 0b1111_1000) == 0b1111_0000 {
            4
        } else {
            1
        };
        return if k < expected { k } else { 0 };
    }
    0
}

#[cfg(unix)]
fn kill_pty_foreground_pgrp(master_fd: libc::c_int, exclude_pgid: Option<u32>) {
    let mut fg_pgid: libc::pid_t = 0;
    let rc = unsafe { libc::ioctl(master_fd, libc::TIOCGPGRP as _, &mut fg_pgid) };
    if rc == 0 && fg_pgid > 1 && Some(fg_pgid as u32) != exclude_pgid {
        unsafe {
            libc::kill(-fg_pgid, libc::SIGKILL);
        }
    }
}

struct PtySession {
    session_id: String,
    scope: String,
    command_label: String,
    cwd: PathBuf,
    rows: Mutex<u16>,
    cols: Mutex<u16>,
    child_pid: Option<u32>,
    writer: Mutex<Option<File>>,
    kill_token: CancellationToken,
    killed: AtomicBool,
    buffer: Arc<Mutex<PtyOutputBuffer>>,
    notify: Arc<Notify>,
    created_at_ms: i64,
    last_active: Mutex<Instant>,
    _scratch_tmp: Mutex<Option<tempfile::TempDir>>,
}

impl PtySession {
    fn touch(&self) {
        *self.last_active.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    fn idle_duration(&self) -> Duration {
        self.last_active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }

    fn kill_session(&self) {
        // The reader takes the writer before reaping the child. Never signal
        // a cached process group after it has exited (including on Drop).
        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let Some(master) = writer.take() else {
            return;
        };
        self.killed.store(true, Ordering::SeqCst);
        // Query and kill any job-controlled foreground process group on the PTY before dropping
        // the master writer FD, then signal the session leader's process group and wake the reader
        // task so `async_master` drops immediately (closing the last master FD -> kernel SIGHUP).
        #[cfg(unix)]
        kill_pty_foreground_pgrp(master.as_raw_fd(), self.child_pid);
        drop(master);
        #[cfg(unix)]
        if let Some(pid) = self.child_pid.filter(|&p| p > 0) {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
        self.kill_token.cancel();
        self.notify.notify_waiters();
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.kill_session();
    }
}

pub struct PtyManager {
    sessions: Mutex<HashMap<String, Arc<PtySession>>>,
    max_sessions: usize,
    idle_timeout: Duration,
}

impl Default for PtyManager {
    fn default() -> Self {
        Self::new(8, Duration::from_secs(1800))
    }
}

impl Drop for PtyManager {
    fn drop(&mut self) {
        // Reader tasks also own a session reference, so dropping the map alone
        // cannot shut down a long-running shell.
        for session in self
            .sessions
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            session.kill_session();
        }
    }
}

impl PtyManager {
    pub fn new(max_sessions: usize, idle_timeout: Duration) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            max_sessions: max_sessions.max(1),
            idle_timeout: idle_timeout.max(Duration::from_secs(5)),
        }
    }

    pub fn reap_expired(&self) {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let idle_limit = self.idle_timeout;
        let finished_retention = Duration::from_secs(300).min(idle_limit);
        sessions.retain(|_, sess| {
            let (running, closed_elapsed) = {
                let buf = sess.buffer.lock().unwrap_or_else(|e| e.into_inner());
                (buf.running, buf.closed_at.map(|t| t.elapsed()))
            };
            if running {
                if sess.idle_duration() > idle_limit {
                    sess.kill_session();
                    return false;
                }
                true
            } else {
                closed_elapsed.is_none_or(|elapsed| elapsed <= finished_retention)
            }
        });
    }

    fn active_count_for_scope(&self, scope: &str) -> usize {
        let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions
            .values()
            .filter(|s| {
                s.scope == scope && s.buffer.lock().unwrap_or_else(|e| e.into_inner()).running
            })
            .count()
    }

    fn get_scoped(&self, scope: &str, session_id: &str) -> Result<Arc<PtySession>> {
        self.reap_expired();
        let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let sess = sessions
            .get(session_id)
            .ok_or_else(|| anyhow!("PTY session `{session_id}` not found (or expired)"))?;
        ensure!(
            sess.scope == scope,
            "PTY session `{session_id}` belongs to a different conversation"
        );
        Ok(Arc::clone(sess))
    }

    pub fn active_session_count(&self) -> usize {
        self.reap_expired();
        let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions
            .values()
            .filter(|s| s.buffer.lock().unwrap_or_else(|e| e.into_inner()).running)
            .count()
    }
}

#[derive(Clone)]
pub struct PtyTool {
    pub manager: Arc<PtyManager>,
    pub policy: Arc<WorkspacePolicy>,
    pub store: Option<Store>,
    pub session_scope: String,
}

impl Tool for PtyTool {
    const NAME: &'static str = "pty";
    type Args = PtyToolArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        format!(
            "Allocate and interact with persistent pseudo-terminal (PTY) sessions (`spawn`, `write`, `read`, `resize`, `list`, `kill`) in {}. \
             Use for interactive CLIs, REPLs, prompts, TUI/SSH/Rex commands, or background dev processes.",
            self.policy.access_scope_description()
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
        self.execute(context, args)
            .await
            .map_err(AgentToolError::from)
    }
}

fn open_configured_pty(rows: u16, cols: u16) -> Result<(File, File)> {
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    #[allow(unused_mut)]
    let mut ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    #[cfg(target_os = "macos")]
    let winp = &mut ws;
    #[cfg(not(target_os = "macos"))]
    let winp = &ws;
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            winp,
        )
    };
    ensure!(
        rc == 0,
        "failed to allocate PTY via openpty: {}",
        io::Error::last_os_error()
    );
    let master_file = unsafe { File::from_raw_fd(master) };
    let slave_file = unsafe { File::from_raw_fd(slave) };
    unsafe {
        let fd_flags = libc::fcntl(master_file.as_raw_fd(), libc::F_GETFD);
        if fd_flags >= 0 {
            libc::fcntl(
                master_file.as_raw_fd(),
                libc::F_SETFD,
                fd_flags | libc::FD_CLOEXEC,
            );
        }
        let fl_flags = libc::fcntl(master_file.as_raw_fd(), libc::F_GETFL);
        if fl_flags >= 0 {
            libc::fcntl(
                master_file.as_raw_fd(),
                libc::F_SETFL,
                fl_flags | libc::O_NONBLOCK,
            );
        }
        let s_flags = libc::fcntl(slave_file.as_raw_fd(), libc::F_GETFD);
        if s_flags >= 0 {
            libc::fcntl(
                slave_file.as_raw_fd(),
                libc::F_SETFD,
                s_flags | libc::FD_CLOEXEC,
            );
        }
    }
    Ok((master_file, slave_file))
}

fn resolve_named_key(key: &str) -> Result<&'static [u8]> {
    match key.trim().to_ascii_lowercase().as_str() {
        "enter" | "return" | "cr" => Ok(b"\r"),
        "lf" | "newline" => Ok(b"\n"),
        "ctrl-c" | "ctrl+c" | "^c" | "sigint" => Ok(&[0x03]),
        "ctrl-d" | "ctrl+d" | "^d" | "eof" => Ok(&[0x04]),
        "ctrl-z" | "ctrl+z" | "^z" | "sigtstp" => Ok(&[0x1a]),
        "ctrl-u" | "ctrl+u" | "^u" => Ok(&[0x15]),
        "ctrl-l" | "ctrl+l" | "^l" => Ok(&[0x0c]),
        "esc" | "escape" => Ok(&[0x1b]),
        "tab" => Ok(b"\t"),
        "backspace" | "bs" => Ok(&[0x7f]),
        "up" => Ok(b"\x1b[A"),
        "down" => Ok(b"\x1b[B"),
        "right" => Ok(b"\x1b[C"),
        "left" => Ok(b"\x1b[D"),
        "home" => Ok(b"\x1b[H"),
        "end" => Ok(b"\x1b[F"),
        "space" => Ok(b" "),
        other => bail!(
            "unsupported PTY `key` `{other}`: expected `enter`, `ctrl-c`, `ctrl-d`, `ctrl-z`, `ctrl-u`, `esc`, `tab`, `backspace`, `up`, `down`, `left`, `right`, `home`, or `end`"
        ),
    }
}

fn write_all_pty(file: &mut File, mut bytes: &[u8]) -> Result<()> {
    let fd = file.as_raw_fd();
    while !bytes.is_empty() {
        match file.write(bytes) {
            Ok(0) => bail!("PTY master closed while writing input"),
            Ok(n) => bytes = &bytes[n..],
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut pfd, 1, 2000) };
                ensure!(rc > 0, "timed out waiting for PTY input buffer space");
            }
            Err(err) => return Err(err).context("failed writing to PTY master"),
        }
    }
    Ok(())
}

async fn wait_and_collect_pty_output(
    session: &PtySession,
    wait_ms: u64,
    full_tail: bool,
) -> Value {
    let wait_dur = Duration::from_millis(wait_ms.min(15_000));
    if !wait_dur.is_zero() {
        let deadline = tokio::time::Instant::now() + wait_dur;
        // Wait until first output/exit arrives, then allow a short settle window (60ms) so burst
        // terminal lines coalesce cleanly without forcing the full wait_ms on fast commands!
        loop {
            let notified = session.notify.notified();
            let (running, has_unread) = {
                let buf = session.buffer.lock().unwrap_or_else(|e| e.into_inner());
                (buf.running, buf.has_unread())
            };
            if !running {
                break;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let step_budget = if has_unread {
                (deadline - now).min(Duration::from_millis(60))
            } else {
                deadline - now
            };
            if tokio::time::timeout(step_budget, notified).await.is_err() {
                break;
            }
        }
    }

    let (output, truncated, running, exit_code, total_bytes) = {
        let mut buf = session.buffer.lock().unwrap_or_else(|e| e.into_inner());
        let (out, trunc) = buf.drain_unread(full_tail);
        (out, trunc, buf.running, buf.exit_code, buf.total_written)
    };
    let rows = *session.rows.lock().unwrap_or_else(|e| e.into_inner());
    let cols = *session.cols.lock().unwrap_or_else(|e| e.into_inner());
    json!({
        "session_id": session.session_id,
        "running": running,
        "exit_code": exit_code,
        "output": output,
        "truncated": truncated,
        "total_bytes": total_bytes,
        "rows": rows,
        "cols": cols,
    })
}

/// Self-test probe used by `aumn-agent doctor` to certify POSIX PTY + sandboxed Bash works on this host.
pub async fn probe_pty_sandbox(policy: &WorkspacePolicy, cwd: &std::path::Path) -> Result<()> {
    let (master_file, slave_file) = open_configured_pty(24, 80)?;
    let scratch_tmp = tempfile::TempDir::new().context("allocate PTY probe TMPDIR")?;
    let scratch_canon = canonicalize_best_effort(scratch_tmp.path());
    let mut cmd = policy.build_sandboxed_bash(
        &[
            OsStr::new("--noprofile"),
            OsStr::new("--norc"),
            OsStr::new("-c"),
            OsStr::new("test -t 0 && printf 'PTY_OK\\n'"),
        ],
        &scratch_canon,
    )?;
    let slave_in = slave_file.try_clone()?;
    let slave_out = slave_file.try_clone()?;
    cmd.current_dir(cwd)
        .stdin(Stdio::from(slave_in))
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::from(slave_file))
        .kill_on_drop(true)
        .env("TMPDIR", &scratch_canon)
        .env("TERM", "xterm-256color");
    scrub_subprocess_env(&mut cmd);
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            let _ = libc::ioctl(0, libc::TIOCSCTTY as _, 0);
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("spawn sandboxed PTY probe")?;
    // Drop `cmd` immediately so parent-side `Stdio` slave PTY FDs close before polling master!
    drop(cmd);
    let mut guard = ProcessGroupKillGuard::new(child.id());
    // SAFETY: `master_file` is an owned `File` whose FD stays valid for the lifetime of `AsyncFd`.
    let async_master =
        unsafe { AsyncFd::register(master_file) }.context("register PTY master with reactor")?;
    let mut collected = Vec::new();
    let status = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(st) = child.try_wait()? {
                // Drain remaining bytes
                let mut tmp = [0u8; 1024];
                loop {
                    let n = unsafe {
                        libc::read(
                            async_master.as_raw_fd(),
                            tmp.as_mut_ptr().cast(),
                            tmp.len(),
                        )
                    };
                    if n > 0 {
                        collected.extend_from_slice(&tmp[..n as usize]);
                    } else {
                        break;
                    }
                }
                return Ok::<_, io::Error>(st);
            }
            if let Ok(Ok(mut rg)) =
                tokio::time::timeout(Duration::from_millis(50), async_master.readable()).await
            {
                let mut tmp = [0u8; 1024];
                loop {
                    let n = unsafe {
                        libc::read(
                            async_master.as_raw_fd(),
                            tmp.as_mut_ptr().cast(),
                            tmp.len(),
                        )
                    };
                    if n > 0 {
                        collected.extend_from_slice(&tmp[..n as usize]);
                    } else {
                        rg.clear_ready();
                        break;
                    }
                }
            }
        }
    })
    .await
    .context("PTY probe timed out")??;
    guard.disarm();
    ensure!(status.success(), "PTY probe exited with {status}");
    ensure!(
        String::from_utf8_lossy(&collected).contains("PTY_OK"),
        "PTY probe did not observe controlling TTY output"
    );
    Ok(())
}

impl PtyTool {
    async fn execute(&self, context: &mut ToolContext, args: PtyToolArgs) -> Result<Value> {
        let action = args.action.trim();
        let is_mutating = !matches!(action, "read" | "poll" | "list");
        let op_key = if is_mutating {
            InboundToolCall::from_context(context).map_err(|e| anyhow!(e.0))?
        } else {
            None
        };
        if let (Some(store), Some(key)) = (&self.store, op_key.as_deref())
            && let Some(done) = store.tool_result::<Value>(key)?
        {
            return Ok(done);
        }

        match action {
            "spawn" | "open" | "start" | "exec" => self.spawn_session(context, args, op_key).await,
            "write" | "send" | "input" => self.write_session(context, args, op_key).await,
            "read" | "poll" => self.read_session(args).await,
            "resize" => self.resize_session(args, op_key),
            "list" => self.list_sessions(),
            "kill" | "close" | "terminate" => self.kill_session(args, op_key).await,
            other => bail!(
                "unsupported pty action `{other}`: expected `spawn`, `write`, `read`, `resize`, `list`, or `kill`"
            ),
        }
    }

    async fn spawn_session(
        &self,
        context: &mut ToolContext,
        args: PtyToolArgs,
        op_key: Option<String>,
    ) -> Result<Value> {
        self.manager.reap_expired();
        ensure!(
            self.manager.active_count_for_scope(&self.session_scope) < self.manager.max_sessions,
            "maximum concurrent PTY sessions ({}) reached for this chat; close an unused session with `pty(action=\"kill\", session_id=...)` first",
            self.manager.max_sessions
        );

        let cwd = self.policy.resolve_pty_cwd(args.cwd.as_deref())?;
        let rows = args
            .rows
            .unwrap_or(DEFAULT_ROWS)
            .clamp(MIN_ROWS, MAX_ROWS);
        let cols = args
            .cols
            .unwrap_or(DEFAULT_COLS)
            .clamp(MIN_COLS, MAX_COLS);
        let clean_cmd = args
            .command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let command_label = clean_cmd.unwrap_or("bash -i").to_owned();

        let permit = if self.policy.is_foreground() {
            let review = ReviewCall::from_context(context)?;
            match review
                .review(json!({
                    "tool": "pty",
                    "action": "spawn",
                    "interpreter": "bash",
                    "command": command_label,
                    "cwd": cwd,
                    "rows": rows,
                    "cols": cols,
                }))
                .await?
            {
                Decision::Return(result) => return Ok(result),
                Decision::Execute(permit) => Some(permit),
            }
        } else {
            None
        };

        // Re-check session quota after awaiting interactive approval so concurrent approvals cannot
        // overshoot `max_sessions`.
        self.manager.reap_expired();
        ensure!(
            self.manager.active_count_for_scope(&self.session_scope) < self.manager.max_sessions,
            "maximum concurrent PTY sessions ({}) reached for this chat; close an unused session with `pty(action=\"kill\", session_id=...)` first",
            self.manager.max_sessions
        );

        let (master_file, slave_file) = open_configured_pty(rows, cols)?;
        let master_writer = master_file
            .try_clone()
            .context("duplicate PTY master writer")?;
        let slave_in = slave_file.try_clone().context("duplicate PTY slave stdin")?;
        let slave_out = slave_file
            .try_clone()
            .context("duplicate PTY slave stdout")?;

        let scratch_tmp = tempfile::TempDir::new().context("failed to allocate PTY TMPDIR")?;
        let scratch_canon = canonicalize_best_effort(scratch_tmp.path());

        let mut cmd = match clean_cmd {
            Some(c) => self.policy.build_sandboxed_bash(
                &[
                    OsStr::new("--noprofile"),
                    OsStr::new("--norc"),
                    OsStr::new("-c"),
                    OsStr::new(c),
                ],
                &scratch_canon,
            )?,
            None => self.policy.build_sandboxed_bash(
                &[
                    OsStr::new("--noprofile"),
                    OsStr::new("--norc"),
                    OsStr::new("-i"),
                ],
                &scratch_canon,
            )?,
        };
        cmd.current_dir(&cwd)
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave_file))
            .kill_on_drop(true)
            .env("TMPDIR", &scratch_canon)
            .env("TERM", "xterm-256color")
            .env("PS1", "aumn-pty$ ");
        scrub_subprocess_env(&mut cmd);
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                let _ = libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }

        let mut child = match &permit {
            Some(p) => p.spawn(&mut cmd)?,
            None => cmd.spawn().context("failed to spawn PTY process")?,
        };
        // CRITICAL: Drop `cmd` immediately so its 3 parent-side `Stdio` slave PTY FDs close right
        // away; otherwise the kernel slave refcount stays >0 until `spawn_session` returns and
        // fast commands never deliver EOF/EIO to `async_master` during `wait_and_collect_pty_output`!
        drop(cmd);
        let child_pid = child.id();

        let session_id = format!("pty_{}", &Uuid::now_v7().simple().to_string()[..12]);
        let buffer = Arc::new(Mutex::new(PtyOutputBuffer::new(
            self.policy.max_output_bytes().max(32 * 1024),
        )));
        let notify = Arc::new(Notify::new());
        let session = Arc::new(PtySession {
            session_id: session_id.clone(),
            scope: self.session_scope.clone(),
            command_label: command_label.clone(),
            cwd: cwd.clone(),
            rows: Mutex::new(rows),
            cols: Mutex::new(cols),
            child_pid,
            writer: Mutex::new(Some(master_writer)),
            kill_token: CancellationToken::new(),
            killed: AtomicBool::new(false),
            buffer: Arc::clone(&buffer),
            notify: Arc::clone(&notify),
            created_at_ms: now_ms(),
            last_active: Mutex::new(Instant::now()),
            _scratch_tmp: Mutex::new(Some(scratch_tmp)),
        });

        // SAFETY: `master_file` is an owned `File` whose FD stays valid for the lifetime of `AsyncFd`.
        let async_master = unsafe { AsyncFd::register(master_file) }
            .context("failed registering PTY master with Tokio")?;
        let session_bg = Arc::clone(&session);
        let idle_timeout = self.manager.idle_timeout;
        tokio::spawn(async move {
            let mut pg_guard = ProcessGroupKillGuard::new(child_pid);
            let mut tmp = [0u8; 4096];
            loop {
                let mut rg = tokio::select! {
                    biased;
                    () = session_bg.kill_token.cancelled() => break,
                    () = tokio::time::sleep(idle_timeout.saturating_sub(session_bg.idle_duration())) => {
                        if session_bg.idle_duration() >= idle_timeout {
                            session_bg.kill_session();
                            break;
                        }
                        continue;
                    }
                    res = async_master.readable() => match res {
                        Ok(g) => g,
                        Err(_) => break,
                    },
                };
                let mut saw_eof = false;
                for _ in 0..16 {
                    let n = unsafe {
                        libc::read(
                            async_master.as_raw_fd(),
                            tmp.as_mut_ptr().cast(),
                            tmp.len(),
                        )
                    };
                    if n > 0 {
                        session_bg
                            .buffer
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push_bytes(&tmp[..n as usize]);
                        session_bg.notify.notify_waiters();
                    } else if n == 0 {
                        saw_eof = true;
                        break;
                    } else {
                        let err = io::Error::last_os_error();
                        if err.kind() == ErrorKind::Interrupted {
                            continue;
                        }
                        if err.kind() == ErrorKind::WouldBlock {
                            rg.clear_ready();
                            break;
                        }
                        // On Linux, master PTY returns EIO (errno 5) when all slave FDs close.
                        saw_eof = true;
                        break;
                    }
                }
                if saw_eof {
                    break;
                }
            }

            if session_bg.killed.load(Ordering::SeqCst) {
                #[cfg(unix)]
                kill_pty_foreground_pgrp(async_master.as_raw_fd(), child_pid);
            }
            let _ = session_bg
                .writer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            // Drop `async_master` BEFORE `child.wait()` so the kernel closes the last master PTY FD
            // and immediately sends SIGHUP/EOF to any remaining slave processes.
            drop(async_master);

            let wait_budget = if session_bg.killed.load(Ordering::SeqCst) {
                Duration::from_millis(250)
            } else {
                Duration::from_secs(2)
            };
            let mut status = tokio::time::timeout(wait_budget, child.wait())
                .await
                .ok()
                .and_then(Result::ok);
            if status.is_some() {
                pg_guard.disarm();
            } else {
                pg_guard.kill_now();
                let _ = child.start_kill();
                status = tokio::time::timeout(Duration::from_secs(2), child.wait())
                    .await
                    .ok()
                    .and_then(Result::ok);
            }
            {
                let mut buf = session_bg
                    .buffer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                buf.running = false;
                buf.exit_code = status.and_then(|s| s.code()).or(Some(-1));
                buf.closed_at = Some(Instant::now());
            }
            let _ = session_bg
                ._scratch_tmp
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            session_bg.notify.notify_waiters();
        });

        {
            let mut sessions = self
                .manager
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let max_retained = self.manager.max_sessions.saturating_mul(16).max(32);
            if sessions.len() >= max_retained {
                let oldest_finished = sessions
                    .iter()
                    .filter(|(_, s)| !s.buffer.lock().unwrap_or_else(|e| e.into_inner()).running)
                    .min_by_key(|(_, s)| s.created_at_ms)
                    .map(|(k, _)| k.clone());
                if let Some(evict_id) = oldest_finished {
                    sessions.remove(&evict_id);
                }
            }
            sessions.insert(session_id, Arc::clone(&session));
        }

        let wait_ms = args.wait_ms.unwrap_or(1200);
        let mut out = wait_and_collect_pty_output(&session, wait_ms, false).await;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("command".into(), json!(command_label));
            obj.insert("cwd".into(), json!(cwd));
        }
        if let Some(permit) = permit {
            permit.finish(&out)?;
        } else if let (Some(store), Some(key)) = (&self.store, op_key.as_deref()) {
            store.upsert_tool_result(key, &out)?;
        }
        Ok(out)
    }

    async fn write_session(
        &self,
        context: &mut ToolContext,
        args: PtyToolArgs,
        op_key: Option<String>,
    ) -> Result<Value> {
        let sid = args
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("`session_id` is required for `pty(action=\"write\")`"))?;
        let session = self.manager.get_scoped(&self.session_scope, sid)?;
        ensure!(
            session
                .buffer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .running,
            "PTY session `{sid}` has already exited"
        );

        let mut payload = Vec::new();
        if let Some(text) = args.input.as_deref() {
            payload.extend_from_slice(text.as_bytes());
        }
        if let Some(key) = args.key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            payload.extend_from_slice(resolve_named_key(key)?);
        }
        ensure!(
            !payload.is_empty(),
            "either `input` or `key` must be non-empty for `pty(action=\"write\")`"
        );

        let permit = if self.policy.is_foreground() {
            let review = ReviewCall::from_context(context)?;
            match review
                .review(json!({
                    "tool": "pty",
                    "action": "write",
                    "session_id": sid,
                    "session_command": session.command_label,
                    "cwd": session.cwd,
                    "input": args.input,
                    "key": args.key,
                }))
                .await?
            {
                Decision::Return(result) => return Ok(result),
                Decision::Execute(permit) => Some(permit),
            }
        } else {
            None
        };

        if let Some(ref p) = permit {
            p.mark_started()?;
        }
        session.touch();
        {
            let mut guard = session.writer.lock().unwrap_or_else(|e| e.into_inner());
            let writer = guard
                .as_mut()
                .ok_or_else(|| anyhow!("PTY session `{sid}` stdin is already closed"))?;
            write_all_pty(writer, &payload)?;
        }

        let wait_ms = args.wait_ms.unwrap_or(1000);
        let result = wait_and_collect_pty_output(&session, wait_ms, args.full_tail).await;
        if let Some(permit) = permit {
            permit.finish(&result)?;
        } else if let (Some(store), Some(key)) = (&self.store, op_key.as_deref()) {
            store.upsert_tool_result(key, &result)?;
        }
        Ok(result)
    }

    async fn read_session(&self, args: PtyToolArgs) -> Result<Value> {
        let sid = args
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("`session_id` is required for `pty(action=\"read\")`"))?;
        let session = self.manager.get_scoped(&self.session_scope, sid)?;
        session.touch();
        let wait_ms = args.wait_ms.unwrap_or(500);
        Ok(wait_and_collect_pty_output(&session, wait_ms, args.full_tail).await)
    }

    fn resize_session(&self, args: PtyToolArgs, op_key: Option<String>) -> Result<Value> {
        let sid = args
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("`session_id` is required for `pty(action=\"resize\")`"))?;
        let rows = args
            .rows
            .ok_or_else(|| anyhow!("`rows` is required for `resize`"))?
            .clamp(MIN_ROWS, MAX_ROWS);
        let cols = args
            .cols
            .ok_or_else(|| anyhow!("`cols` is required for `resize`"))?
            .clamp(MIN_COLS, MAX_COLS);
        let session = self.manager.get_scoped(&self.session_scope, sid)?;
        session.touch();
        {
            let guard = session.writer.lock().unwrap_or_else(|e| e.into_inner());
            let writer = guard
                .as_ref()
                .ok_or_else(|| anyhow!("PTY session `{sid}` is already closed"))?;
            let ws = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // Kernel TIOCSWINSZ automatically delivers SIGWINCH to the PTY's current foreground process group.
            let rc = unsafe { libc::ioctl(writer.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) };
            ensure!(
                rc == 0,
                "TIOCSWINSZ failed on `{sid}`: {}",
                io::Error::last_os_error()
            );
        }
        *session.rows.lock().unwrap_or_else(|e| e.into_inner()) = rows;
        *session.cols.lock().unwrap_or_else(|e| e.into_inner()) = cols;
        let out = json!({
            "session_id": sid,
            "resized": true,
            "rows": rows,
            "cols": cols,
        });
        if let (Some(store), Some(key)) = (&self.store, op_key.as_deref()) {
            store.upsert_tool_result(key, &out)?;
        }
        Ok(out)
    }

    fn list_sessions(&self) -> Result<Value> {
        self.manager.reap_expired();
        let now = now_ms();
        let sessions = self
            .manager
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut list: Vec<Value> = sessions
            .values()
            .filter(|s| s.scope == self.session_scope)
            .map(|s| {
                let (running, exit_code, total_bytes, has_unread) = {
                    let buf = s.buffer.lock().unwrap_or_else(|e| e.into_inner());
                    (buf.running, buf.exit_code, buf.total_written, buf.has_unread())
                };
                let rows = *s.rows.lock().unwrap_or_else(|e| e.into_inner());
                let cols = *s.cols.lock().unwrap_or_else(|e| e.into_inner());
                json!({
                    "session_id": s.session_id,
                    "command": s.command_label,
                    "cwd": s.cwd,
                    "running": running,
                    "exit_code": exit_code,
                    "has_unread": has_unread,
                    "total_bytes": total_bytes,
                    "rows": rows,
                    "cols": cols,
                    "created_at_ms": s.created_at_ms,
                    "age_ms": now.saturating_sub(s.created_at_ms),
                    "idle_ms": s.idle_duration().as_millis() as i64,
                })
            })
            .collect();
        list.sort_by_key(|v| v["created_at_ms"].as_i64().unwrap_or(0));
        Ok(json!({
            "count": list.len(),
            "sessions": list,
        }))
    }

    async fn kill_session(&self, args: PtyToolArgs, op_key: Option<String>) -> Result<Value> {
        let sid = args
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("`session_id` is required for `pty(action=\"kill\")`"))?;
        let session = self.manager.get_scoped(&self.session_scope, sid)?;
        session.kill_session();
        // Wait briefly for the background reader task to drop master FD and reap the child process.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        loop {
            let notified = session.notify.notified();
            if !session
                .buffer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .running
                || tokio::time::Instant::now() >= deadline
            {
                break;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                break;
            }
        }
        self.manager
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(sid);
        let out = json!({
            "session_id": sid,
            "killed": true,
        });
        if let (Some(store), Some(key)) = (&self.store, op_key.as_deref()) {
            store.upsert_tool_result(key, &out)?;
        }
        Ok(out)
    }
}
