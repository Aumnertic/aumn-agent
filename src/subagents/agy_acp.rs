use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio_util::sync::CancellationToken;

use crate::tools::workspace::ProcessGroupKillGuard;

const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
const MAX_REPLY_BYTES: usize = 64 * 1024;
const CANCEL_GRACE: Duration = Duration::from_secs(2);

pub(super) async fn run(
    cmd: &mut Command,
    workspace: &Path,
    prompt: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String> {
    let mut child = cmd
        .args(["acp", "--sandbox"])
        .current_dir(workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .context("could not start agy acp")?;
    let mut group = ProcessGroupKillGuard::new(child.id());
    let mut client = Client {
        stdin: child.stdin.take().context("missing ACP stdin")?,
        stdout: BufReader::new(child.stdout.take().context("missing ACP stdout")?),
        frame: Vec::new(),
        session: None,
        reply: String::new(),
    };

    let result = tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        result = tokio::time::timeout(timeout, client.run_turn(workspace, prompt)) => Some(result),
    };
    if !matches!(result, Some(Ok(_))) {
        let _ = tokio::time::timeout(CANCEL_GRACE, client.cancel_turn()).await;
    }
    group.kill_now();
    child.wait().await.context("could not reap agy acp")?;
    match result {
        None => bail!("acp_coder task cancelled by user"),
        Some(Err(_)) => bail!("acp_coder timed out after {}s", timeout.as_secs()),
        Some(Ok(result)) => result,
    }
}

struct Client {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    frame: Vec<u8>,
    session: Option<String>,
    reply: String,
}

impl Client {
    async fn run_turn(&mut self, workspace: &Path, prompt: &str) -> Result<String> {
        let initialized = self
            .request(
                1,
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
            "agy requires an unsupported ACP version"
        );
        let session = self
            .request(
                2,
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
            .context("agy did not return an ACP session ID")?
            .to_owned();
        self.session = Some(id.clone());
        let result = self
            .request(
                3,
                "session/prompt",
                json!({
                    "sessionId": id,
                    "prompt": [{ "type": "text", "text": prompt }]
                }),
            )
            .await?;
        match result["stopReason"].as_str() {
            Some("end_turn") => Ok(std::mem::take(&mut self.reply)),
            Some("cancelled") => bail!("agy cancelled the ACP turn"),
            Some("refusal") => bail!("agy refused the ACP task"),
            Some("max_tokens" | "max_turn_requests") => bail!("agy reached its ACP turn limit"),
            _ => bail!("agy returned an unknown ACP stop reason"),
        }
    }

    async fn cancel_turn(&mut self) -> Result<()> {
        if let Some(session_id) = &self.session {
            self.send(json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": { "sessionId": session_id }
            }))
            .await?;
            let _ = self.wait_for_response(3, "session/prompt").await;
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
                    let code = error["code"].as_i64();
                    if code == Some(-32000) {
                        bail!(
                            "agy ACP authentication required; run agy acp --login as the service account"
                        );
                    }
                    bail!("agy ACP {method} failed (code {code:?})");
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
            let outcome = match rejected {
                Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
                None => json!({ "outcome": "cancelled" }),
            };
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
            let bytes = text.floor_char_boundary(MAX_REPLY_BYTES.saturating_sub(self.reply.len()));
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
            "agy ACP message exceeded its size limit"
        );
        ensure!(
            self.frame.ends_with(b"\n"),
            "agy ACP closed the output stream"
        );
        let value: Value = serde_json::from_slice(&self.frame)
            .map_err(|_| anyhow::anyhow!("agy emitted an invalid ACP message"))?;
        self.frame.clear();
        ensure!(value["jsonrpc"] == "2.0", "agy emitted a non-ACP message");
        Ok(value)
    }
}
