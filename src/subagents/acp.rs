use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use crate::config::AcpCoderBackend;
use crate::tools::workspace::{ProcessGroupKillGuard, canonicalize_best_effort};

const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
const MAX_REPLY_BYTES: usize = 64 * 1024;
const CANCEL_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractiveSubagentState {
    RunningTurn,
    WaitingInput,
    WaitingPermission,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpPermissionOption {
    pub option_id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingAcpPermission {
    pub request_id: Value,
    pub options: Vec<AcpPermissionOption>,
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractiveTurnEntry {
    pub turn: usize,
    pub prompt: String,
    pub reply: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractiveSessionSnapshot {
    pub interactive: bool,
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<PathBuf>,
    pub state: InteractiveSubagentState,
    pub turns_completed: usize,
    pub current_turn_stream: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_reply: Option<String>,
    pub transcript: Vec<InteractiveTurnEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_permission: Option<PendingAcpPermission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl InteractiveSessionSnapshot {
    pub fn new(backend: &str, workspace: Option<PathBuf>, worktree: Option<PathBuf>) -> Self {
        Self {
            interactive: true,
            backend: backend.to_owned(),
            acp_session_id: None,
            workspace,
            worktree,
            state: InteractiveSubagentState::RunningTurn,
            turns_completed: 0,
            current_turn_stream: String::new(),
            latest_reply: None,
            transcript: Vec::new(),
            pending_permission: None,
            last_error: None,
        }
    }
}

pub(crate) enum InteractiveCommand {
    SendInput {
        prompt: String,
    },
    RespondPermission {
        option_id: Option<String>,
        approve: Option<bool>,
    },
    Close,
}

pub(crate) type AsyncPauseHook = Arc<dyn Fn(InteractiveSessionSnapshot) + Send + Sync>;

pub(super) fn check_permission_paths(
    protected: &[PathBuf],
    params: &Value,
    workspace: Option<&Path>,
) -> Result<()> {
    fn collect_strings<'a>(val: &'a serde_json::Value, out: &mut Vec<&'a str>) {
        match val {
            serde_json::Value::String(s) => out.push(s.as_str()),
            serde_json::Value::Array(arr) => {
                for item in arr {
                    collect_strings(item, out);
                }
            }
            serde_json::Value::Object(map) => {
                for (k, v) in map {
                    if k == "optionId" || k == "kind" || k == "sessionId" {
                        continue;
                    }
                    collect_strings(v, out);
                }
            }
            _ => {}
        }
    }

    let mut strings = Vec::new();
    collect_strings(params, &mut strings);
    for raw in strings {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        for prot in protected {
            let prot_str = prot.to_string_lossy();
            if !prot_str.is_empty() && trimmed.contains(prot_str.as_ref()) {
                bail!(
                    "cannot approve ACP permission referencing protected agent runtime path `{}`",
                    prot.display()
                );
            }
        }
        // Also resolve workspace-relative paths (including plain relative names without `/`,
        // `~/`, or `..` that could be symlinks inside `workspace`) against `protected`.
        let looks_like_path = trimmed.starts_with('/')
            || trimmed.starts_with("~/")
            || trimmed.contains("..")
            || (workspace.is_some()
                && trimmed.len() <= 1024
                && !trimmed.contains('\n')
                && !trimmed.contains('\0'));
        if looks_like_path {
            let candidate = crate::config::expand_tilde(std::path::Path::new(trimmed));
            let resolved = match (candidate.is_absolute(), workspace) {
                (true, _) => canonicalize_best_effort(&candidate),
                (false, Some(ws)) => canonicalize_best_effort(&ws.join(&candidate)),
                (false, None) => canonicalize_best_effort(&candidate),
            };
            for prot in protected {
                if resolved == *prot || resolved.starts_with(prot) {
                    bail!(
                        "cannot approve ACP permission targeting protected agent runtime path `{}`",
                        prot.display()
                    );
                }
            }
        }
    }
    Ok(())
}

/// A single ACP process owns the session for the task, including permission decisions.
pub(super) struct Launch {
    pub command: Command,
    pub backend: AcpCoderBackend,
    pub protected: Vec<PathBuf>,
    pub full_access: bool,
    pub read_only: bool,
    pub _temporary_home: Option<tempfile::TempDir>,
}

impl Launch {
    fn spawn(
        mut self,
        workspace: &Path,
    ) -> Result<(tokio::process::Child, ProcessGroupKillGuard, Client)> {
        let mut child = self
            .command
            .current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("could not start {} ACP", self.backend.as_str()))?;
        let group = ProcessGroupKillGuard::new(child.id());
        let client = Client {
            stdin: child.stdin.take().context("missing ACP stdin")?,
            stdout: BufReader::new(child.stdout.take().context("missing ACP stdout")?),
            frame: Vec::new(),
            session: None,
            reply: String::new(),
            next_rpc_id: 1,
            launch: self,
            workspace: workspace.to_path_buf(),
        };
        Ok((child, group, client))
    }
}

pub(super) async fn run(
    launch: Launch,
    workspace: &Path,
    prompt: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String> {
    let (mut child, mut group, mut client) = launch.spawn(workspace)?;

    let result = tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        result = tokio::time::timeout(timeout, client.run_single_turn(workspace, prompt)) => Some(result),
    };
    if !matches!(result, Some(Ok(_))) {
        let _ = tokio::time::timeout(CANCEL_GRACE, client.cancel_turn(3)).await;
    }
    group.kill_now();
    if tokio::time::timeout(Duration::from_secs(2), child.wait())
        .await
        .is_err()
    {
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    }
    match result {
        None => bail!("acp_coder task cancelled by user"),
        Some(Err(_)) => bail!("acp_coder timed out after {}s", timeout.as_secs()),
        Some(Ok(result)) => result,
    }
}

/// Runs a persistent multi-turn interactive ACP session over stdio, keeping the
/// ACP session alive across follow-up `session/prompt` turns and routing `session/request_permission`
/// interactively through `cmd_rx`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_interactive(
    launch: Launch,
    workspace: PathBuf,
    initial_prompt: String,
    turn_timeout: Duration,
    snapshot: Arc<Mutex<InteractiveSessionSnapshot>>,
    notify: Arc<Notify>,
    mut cmd_rx: mpsc::Receiver<InteractiveCommand>,
    on_pause: AsyncPauseHook,
    cancel: CancellationToken,
) -> Result<String> {
    let (mut child, mut group, mut client) = launch.spawn(&workspace)?;

    let outcome: Result<String> = async {
        tokio::select! {
            biased;
            () = cancel.cancelled() => bail!("acp_coder task cancelled by user"),
            init_res = tokio::time::timeout(turn_timeout, client.init_session(&workspace)) => {
                let session_id = init_res.context("ACP session initialization timed out")??;
                {
                    let mut snap = snapshot.lock().unwrap_or_else(|e| e.into_inner());
                    snap.acp_session_id = Some(session_id);
                }
                notify.notify_waiters();
            }
        }

        let mut next_prompt = Some(initial_prompt);
        let mut turn_number = 0usize;

        loop {
            if let Some(prompt_text) = next_prompt.take() {
                turn_number += 1;
                {
                    let mut snap = snapshot.lock().unwrap_or_else(|e| e.into_inner());
                    snap.state = InteractiveSubagentState::RunningTurn;
                    snap.current_turn_stream.clear();
                    snap.pending_permission = None;
                }
                notify.notify_waiters();

                let prompt_rpc_id = client.alloc_id();
                let session_id = client
                    .session
                    .clone()
                    .context("missing initialized ACP session ID")?;
                client
                    .send(json!({
                        "jsonrpc": "2.0",
                        "id": prompt_rpc_id,
                        "method": "session/prompt",
                        "params": {
                            "sessionId": session_id,
                            "prompt": [{ "type": "text", "text": prompt_text }]
                        }
                    }))
                    .await?;

                let turn_reply = match client
                    .drive_interactive_turn(
                        prompt_rpc_id,
                        turn_timeout,
                        &snapshot,
                        &notify,
                        &mut cmd_rx,
                        &on_pause,
                        &cancel,
                    )
                    .await
                {
                    Ok(Some(reply)) => reply,
                    Ok(None) => {
                        // Session closed cleanly by user while in-turn
                        let _ =
                            tokio::time::timeout(CANCEL_GRACE, client.cancel_turn(prompt_rpc_id))
                                .await;
                        break;
                    }
                    Err(err) => {
                        let _ =
                            tokio::time::timeout(CANCEL_GRACE, client.cancel_turn(prompt_rpc_id))
                                .await;
                        return Err(err);
                    }
                };

                let paused_snap = {
                    let mut snap = snapshot.lock().unwrap_or_else(|e| e.into_inner());
                    snap.turns_completed = turn_number;
                    snap.current_turn_stream.clear();
                    snap.pending_permission = None;
                    snap.latest_reply = Some(turn_reply.clone());
                    snap.transcript.push(InteractiveTurnEntry {
                        turn: turn_number,
                        prompt: prompt_text,
                        reply: turn_reply,
                    });
                    snap.state = InteractiveSubagentState::WaitingInput;
                    snap.clone()
                };
                notify.notify_waiters();
                on_pause(paused_snap);
            }

            // Wait for follow-up prompt or session close in `WaitingInput` state
            let idle_wait = turn_timeout.max(Duration::from_secs(900));
            tokio::select! {
                biased;
                () = cancel.cancelled() => bail!("acp_coder task cancelled by user"),
                cmd_opt = tokio::time::timeout(idle_wait, cmd_rx.recv()) => {
                    match cmd_opt {
                        Ok(Some(InteractiveCommand::SendInput { prompt })) => {
                            next_prompt = Some(prompt);
                        }
                        Ok(Some(InteractiveCommand::RespondPermission { .. })) => {
                            // Ignore stale permission reply after turn already finished
                        }
                        Ok(Some(InteractiveCommand::Close)) | Ok(None) | Err(_) => {
                            break;
                        }
                    }
                }
            }
        }

        let final_summary = {
            let mut snap = snapshot.lock().unwrap_or_else(|e| e.into_inner());
            snap.state = InteractiveSubagentState::Completed;
            snap.pending_permission = None;
            snap.latest_reply.clone().unwrap_or_default()
        };
        notify.notify_waiters();
        Ok(final_summary)
    }
    .await;

    group.kill_now();
    if tokio::time::timeout(Duration::from_secs(2), child.wait())
        .await
        .is_err()
    {
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    }
    if let Err(ref err) = outcome {
        let mut snap = snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snap.pending_permission = None;
        if cancel.is_cancelled() {
            snap.state = InteractiveSubagentState::Cancelled;
        } else {
            snap.state = InteractiveSubagentState::Failed;
            snap.last_error = Some(format!("{err:#}"));
        }
        notify.notify_waiters();
    }
    outcome
}

fn parse_permission_options(params: &Value) -> Vec<AcpPermissionOption> {
    params["options"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|opt| {
                    let option_id = opt["optionId"].as_str()?.to_owned();
                    let kind = opt["kind"].as_str().unwrap_or("unknown").to_owned();
                    let name = opt["name"].as_str().map(str::to_owned);
                    Some(AcpPermissionOption {
                        option_id,
                        kind,
                        name,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn select_permission_outcome(
    options: &[AcpPermissionOption],
    option_id: Option<&str>,
    approve: Option<bool>,
) -> Value {
    if let Some(explicit) = option_id.map(str::trim).filter(|s| !s.is_empty())
        && options.iter().any(|o| o.option_id == explicit)
    {
        return json!({ "outcome": "selected", "optionId": explicit });
    }
    match approve {
        Some(true) => {
            if let Some(found) = options
                .iter()
                .find(|o| o.kind == "allow_once")
                .or_else(|| options.iter().find(|o| o.kind == "allow_always"))
                .or_else(|| options.iter().find(|o| o.kind.starts_with("allow")))
            {
                return json!({ "outcome": "selected", "optionId": found.option_id });
            }
            json!({ "outcome": "cancelled" })
        }
        Some(false) => {
            if let Some(found) = options
                .iter()
                .find(|o| o.kind == "reject_once")
                .or_else(|| options.iter().find(|o| o.kind == "reject_always"))
                .or_else(|| options.iter().find(|o| o.kind.starts_with("reject")))
            {
                return json!({ "outcome": "selected", "optionId": found.option_id });
            }
            json!({ "outcome": "cancelled" })
        }
        None => json!({ "outcome": "cancelled" }),
    }
}

struct Client {
    launch: Launch,
    workspace: PathBuf,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    frame: Vec<u8>,
    session: Option<String>,
    reply: String,
    next_rpc_id: u64,
}

impl Client {
    /// Only answer routine, scoped requests. Do not turn a single task into a
    /// persistent permission grant or guess at a request with no target.
    fn automatic_permission(&self, params: &Value) -> Option<Value> {
        if self.launch.read_only {
            return Some(json!({"outcome": "cancelled"}));
        }
        if !self.launch.full_access
            || self.session.is_none()
            || params["sessionId"].as_str() != self.session.as_deref()
        {
            return None;
        }
        let tool = &params["toolCall"];
        let kind = tool["kind"].as_str().or_else(|| params["tool"].as_str())?;
        if !matches!(
            kind,
            "read"
                | "edit"
                | "search"
                | "read_file"
                | "write_file"
                | "edit_file"
                | "list_directory"
        ) {
            return None;
        }
        let mut paths = Vec::new();
        if let Some(locations) = tool["locations"].as_array() {
            for location in locations {
                paths.push(location["path"].as_str()?);
            }
        }
        for path in [
            &params["path"],
            &tool["rawInput"]["path"],
            &tool["rawInput"]["file_path"],
        ] {
            if let Some(path) = path.as_str() {
                paths.push(path);
            }
        }
        if paths.is_empty()
            || paths.iter().any(|path| {
                let resolved = canonicalize_best_effort(&self.workspace.join(path));
                path.trim().is_empty()
                    || !resolved.starts_with(&self.workspace)
                    || self
                        .launch
                        .protected
                        .iter()
                        .any(|p| p.starts_with(&resolved) || resolved.starts_with(p))
            })
        {
            return None;
        }
        check_permission_paths(&self.launch.protected, params, Some(&self.workspace)).ok()?;
        let options = parse_permission_options(params);
        let option = options.iter().find(|o| o.kind == "allow_once")?;
        Some(json!({"outcome": "selected", "optionId": option.option_id}))
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_rpc_id;
        self.next_rpc_id += 1;
        id
    }

    fn rpc_error(&self, method: &str, error: &Value) -> anyhow::Error {
        let code = error["code"].as_i64();
        if code == Some(-32000) {
            let cmd = match self.launch.backend {
                AcpCoderBackend::Agy => "agy acp --login",
                AcpCoderBackend::Codex => "aumn-agent auth login",
            };
            return anyhow::anyhow!(
                "ACP authentication required; run {cmd} as the service account"
            );
        }
        anyhow::anyhow!(
            "{} ACP {method} failed (code {code:?})",
            self.launch.backend.as_str()
        )
    }

    async fn init_session(&mut self, workspace: &Path) -> Result<String> {
        let init_id = self.alloc_id();
        let initialized = self
            .request(
                init_id,
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": { "name": "aumn-agent", "version": env!("CARGO_PKG_VERSION") }
                }),
            )
            .await?;
        ensure!(
            initialized["protocolVersion"] == 1,
            "agent requires an unsupported ACP version"
        );
        let new_id = self.alloc_id();
        let session = self
            .request(
                new_id,
                "session/new",
                json!({
                    "cwd": workspace.to_str().context("ACP workspace path is not UTF-8")?,
                    "mcpServers": []
                }),
            )
            .await?;
        let id = session["sessionId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("agent did not return an ACP session ID")?
            .to_owned();
        // An older adapter may silently select a built-in mode instead. Never
        // submit the prompt unless Codex accepted our protected profile.
        if self.launch.backend == AcpCoderBackend::Codex {
            ensure!(
                session["modes"]["currentModeId"] == "permission-profile:aumn_worker",
                "codex-acp did not activate the aumn_worker permission profile"
            );
        }
        self.session = Some(id.clone());
        Ok(id)
    }

    async fn run_single_turn(&mut self, workspace: &Path, prompt: &str) -> Result<String> {
        let id = self.init_session(workspace).await?;
        let prompt_id = self.alloc_id();
        let result = self
            .request(
                prompt_id,
                "session/prompt",
                json!({
                    "sessionId": id,
                    "prompt": [{ "type": "text", "text": prompt }]
                }),
            )
            .await?;
        self.finish_prompt_result(&result)
    }

    fn finish_prompt_result(&mut self, result: &Value) -> Result<String> {
        match result["stopReason"].as_str() {
            Some("end_turn") => Ok(std::mem::take(&mut self.reply)),
            Some("cancelled") => bail!("agent cancelled the ACP turn"),
            Some("refusal") => bail!("agent refused the ACP task"),
            Some("max_tokens" | "max_turn_requests") => bail!("agent reached its ACP turn limit"),
            _ => bail!("agent returned an unknown ACP stop reason"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn drive_interactive_turn(
        &mut self,
        prompt_id: u64,
        turn_timeout: Duration,
        snapshot: &Arc<Mutex<InteractiveSessionSnapshot>>,
        notify: &Arc<Notify>,
        cmd_rx: &mut mpsc::Receiver<InteractiveCommand>,
        on_pause: &AsyncPauseHook,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        self.reply.clear();
        let mut deadline = tokio::time::Instant::now() + turn_timeout;

        loop {
            let message = tokio::select! {
                biased;
                () = cancel.cancelled() => bail!("acp_coder task cancelled by user"),
                cmd_opt = cmd_rx.recv() => {
                    match cmd_opt {
                        Some(InteractiveCommand::Close) | None => return Ok(None),
                        Some(InteractiveCommand::SendInput { .. })
                        | Some(InteractiveCommand::RespondPermission { .. }) => continue,
                    }
                }
                res = tokio::time::timeout_at(deadline, self.receive()) => {
                    res.map_err(|_| anyhow::anyhow!("acp_coder timed out after {}s", turn_timeout.as_secs()))??
                }
            };

            if let Some(request_method) = message["method"].as_str() {
                if let Some(request_id) = message.get("id").cloned() {
                    if request_method == "session/request_permission" {
                        if let Some(outcome) = self.automatic_permission(&message["params"]) {
                            self.send(json!({"jsonrpc": "2.0", "id": request_id,
                                "result": { "outcome": outcome }}))
                                .await?;
                            continue;
                        }
                        let options = parse_permission_options(&message["params"]);
                        let perm = PendingAcpPermission {
                            request_id: request_id.clone(),
                            options: options.clone(),
                            params: message["params"].clone(),
                        };
                        let paused_snap = {
                            let mut snap = snapshot.lock().unwrap_or_else(|e| e.into_inner());
                            snap.state = InteractiveSubagentState::WaitingPermission;
                            snap.pending_permission = Some(perm);
                            snap.clone()
                        };
                        notify.notify_waiters();
                        on_pause(paused_snap);

                        // Wait for user/MainAgent permission response without ticking down active compute timeout
                        let perm_wait = turn_timeout.max(Duration::from_secs(900));
                        let outcome = tokio::select! {
                            biased;
                            () = cancel.cancelled() => bail!("acp_coder task cancelled by user"),
                            cmd_res = tokio::time::timeout(perm_wait, async {
                                loop {
                                    match cmd_rx.recv().await {
                                        Some(InteractiveCommand::RespondPermission { option_id, approve }) => {
                                            return Some(Some((option_id, approve)));
                                        }
                                        Some(InteractiveCommand::Close) | None => return Some(None),
                                        Some(InteractiveCommand::SendInput { .. }) => continue,
                                    }
                                }
                            }) => {
                                match cmd_res {
                                    Ok(Some(Some((opt_id, approve)))) => {
                                        select_permission_outcome(&options, opt_id.as_deref(), approve)
                                    }
                                    Ok(Some(None)) => {
                                        let _ = self.send(json!({
                                            "jsonrpc": "2.0",
                                            "id": request_id,
                                            "result": { "outcome": { "outcome": "cancelled" } }
                                        })).await;
                                        return Ok(None);
                                    }
                                    Ok(None) | Err(_) => json!({ "outcome": "cancelled" }),
                                }
                            }
                        };
                        {
                            let mut snap = snapshot.lock().unwrap_or_else(|e| e.into_inner());
                            snap.pending_permission = None;
                            snap.state = InteractiveSubagentState::RunningTurn;
                        }
                        notify.notify_waiters();
                        deadline = tokio::time::Instant::now() + turn_timeout;
                        self.send(json!({
                            "jsonrpc": "2.0",
                            "id": request_id,
                            "result": { "outcome": outcome }
                        }))
                        .await?;
                    } else {
                        self.reply_to_request(&request_id, request_method, &message["params"])
                            .await?;
                    }
                } else if request_method == "session/update" {
                    self.append_update(&message["params"]);
                    {
                        let mut snap = snapshot.lock().unwrap_or_else(|e| e.into_inner());
                        snap.current_turn_stream = self.reply.clone();
                    }
                    notify.notify_waiters();
                }
            } else if message["id"] == prompt_id {
                if let Some(error) = message.get("error").filter(|error| !error.is_null()) {
                    return Err(self.rpc_error("session/prompt", error));
                }
                let result = message
                    .get("result")
                    .context("missing ACP response result")?;
                return self.finish_prompt_result(result).map(Some);
            }
        }
    }

    async fn cancel_turn(&mut self, prompt_id: u64) -> Result<()> {
        // Drain pending replies without authorizing new work after cancellation.
        self.launch.full_access = false;
        if let Some(session_id) = &self.session {
            self.send(json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": { "sessionId": session_id }
            }))
            .await?;
            let _ = self.wait_for_response(prompt_id, "session/prompt").await;
        }
        Ok(())
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await?;
        self.wait_for_response(id, method).await
    }

    async fn wait_for_response(&mut self, id: u64, method: &str) -> Result<Value> {
        loop {
            let message = self.receive().await?;
            if let Some(request) = message["method"].as_str() {
                if let Some(request_id) = message.get("id") {
                    self.reply_to_request(request_id, request, &message["params"])
                        .await?;
                } else if request == "session/update" {
                    self.append_update(&message["params"]);
                }
            } else if message["id"] == id {
                if let Some(error) = message.get("error").filter(|error| !error.is_null()) {
                    return Err(self.rpc_error(method, error));
                }
                return message
                    .get("result")
                    .cloned()
                    .context("missing ACP response result");
            }
        }
    }

    async fn reply_to_request(&mut self, id: &Value, method: &str, params: &Value) -> Result<()> {
        let response = if method == "session/request_permission" {
            let rejected = params["options"]
                .as_array()
                .and_then(|options| {
                    options
                        .iter()
                        .find(|option| option["kind"] == "reject_once")
                })
                .and_then(|option| option["optionId"].as_str());
            let outcome = self
                .automatic_permission(params)
                .unwrap_or_else(|| match rejected {
                    Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
                    None => json!({ "outcome": "cancelled" }),
                });
            json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": outcome } })
        } else {
            json!({ "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": "Client method unavailable" } })
        };
        self.send(response).await
    }

    fn append_update(&mut self, params: &Value) {
        let update = &params["update"];
        if params["sessionId"].as_str() == self.session.as_deref()
            && self.session.is_some()
            && update["sessionUpdate"] == "agent_message_chunk"
            && update["content"]["type"] == "text"
            && let Some(text) = update["content"]["text"].as_str()
        {
            let bytes = crate::reliability::utf8::floor_grapheme_byte_boundary(
                text,
                MAX_REPLY_BYTES.saturating_sub(self.reply.len()),
            );
            self.reply.push_str(&text[..bytes]);
        }
    }

    async fn send(&mut self, message: Value) -> Result<()> {
        let mut line = serde_json::to_vec(&message)?;
        line.push(b'\n');
        self.stdin
            .write_all(&line)
            .await
            .context("could not send ACP message")
    }

    async fn receive(&mut self) -> Result<Value> {
        let remaining = MAX_FRAME_BYTES.saturating_sub(self.frame.len()) + 1;
        (&mut self.stdout)
            .take(remaining as u64)
            .read_until(b'\n', &mut self.frame)
            .await
            .context("could not read ACP message")?;
        ensure!(
            self.frame.len() <= MAX_FRAME_BYTES,
            "ACP message exceeded its size limit"
        );
        ensure!(
            self.frame.ends_with(b"\n"),
            "ACP agent closed the output stream"
        );
        let value: Value = serde_json::from_slice(&self.frame)
            .map_err(|_| anyhow::anyhow!("agent emitted an invalid ACP message"))?;
        self.frame.clear();
        ensure!(value["jsonrpc"] == "2.0", "agent emitted a non-ACP message");
        Ok(value)
    }
}
