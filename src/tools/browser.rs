use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow, bail, ensure};
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::config::BrowserConfig;

use super::workspace::{ProcessGroupKillGuard, WorkspacePolicy, scrub_subprocess_env};
use super::{AgentToolError, InboundToolCall};

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct BrowserToolArgs {
    /// Action:
    /// - `"open"`: open `url` in a new TaskSpace (when `space_id` is omitted) or an existing `space_id`, and return page snapshot
    /// - `"snapshot"` (or `"read"`): capture the current accessibility/text snapshot of `page` in `space_id`
    /// - `"click"`: click `selector` on `page` in `space_id` and return updated snapshot
    /// - `"fill"`: fill input `selector` with `value` on `page` in `space_id`
    /// - `"screenshot"`: capture PNG screenshot of `page` in `space_id` to workspace `output_path` (or auto path)
    /// - `"finish"`: finish the `space_id` TaskSpace (closing or keeping listed pages)
    pub action: String,
    /// Target URL for `"open"`.
    #[serde(default)]
    pub url: Option<String>,
    /// Existing Ego Lite `taskSpaceId` to resume across actions.
    #[serde(default)]
    pub space_id: Option<i64>,
    /// Goal name when opening a new TaskSpace (defaults to `"aumn-agent browser task"`).
    #[serde(default)]
    pub goal: Option<String>,
    /// Page label inside the TaskSpace (defaults to `"p1"`).
    #[serde(default)]
    pub page: Option<String>,
    /// Element selector (`@ref`, `loc=role:...`, `text=...`, or CSS) for `"click"` and `"fill"`.
    #[serde(default)]
    pub selector: Option<String>,
    /// Input text for `"fill"`.
    #[serde(default)]
    pub value: Option<String>,
    /// Concise 3-6 word pointer label for `"click"`.
    #[serde(default)]
    pub label: Option<String>,
    /// Snapshot scope (`"viewport"` default or `"full_page"`).
    #[serde(default)]
    pub scope: Option<String>,
    /// Relative or workspace-allowed path for `"screenshot"`.
    #[serde(default)]
    pub output_path: Option<String>,
    /// Page labels to keep open when `action == "finish"` (defaults to empty `[]`).
    #[serde(default)]
    pub keep: Vec<String>,
    #[serde(default, skip_serializing)]
    #[schemars(skip)]
    pub script: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum BrowserMutationReceipt {
    Started {
        action: String,
        space_id: Option<i64>,
        page: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal: Option<String>,
    },
    Completed {
        result: Value,
    },
}

#[derive(Clone)]
pub struct BrowserTool {
    pub cfg: BrowserConfig,
    pub policy: Arc<WorkspacePolicy>,
}

impl Tool for BrowserTool {
    const NAME: &'static str = "browser";
    type Args = BrowserToolArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Operate `ego-browser` (Ego Lite Chromium CLI) to open web pages (`open`), read page snapshots (`snapshot`), \
         click elements (`click`), fill inputs (`fill`), take screenshots (`screenshot`), and finish task spaces (`finish`)."
            .to_string()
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

impl BrowserTool {
    async fn execute(
        &self,
        context: &mut ToolContext,
        args: BrowserToolArgs,
    ) -> anyhow::Result<Value> {
        ensure!(self.cfg.enabled, "browser tool is disabled in configuration");
        let action = args.action.trim();
        if matches!(action, "script" | "eval")
            || args
                .script
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            bail!(
                "arbitrary Node.js script execution is disabled in `browser`; use fixed actions (`open`, `snapshot`, `click`, `fill`, `screenshot`, `finish`)"
            );
        }

        let explicit_page = args
            .page
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let page_label = explicit_page.unwrap_or("p1");
        let goal = args
            .goal
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                format!(
                    "aumn-agent browser task {}",
                    &uuid::Uuid::now_v7().simple().to_string()[..8]
                )
            });

        let max_bytes = self.policy.max_output_bytes().max(16 * 1024);
        let max_snap_chars = (max_bytes * 3 / 4).max(8_192);
        let is_mutation = matches!(action, "open" | "click" | "fill" | "finish" | "close");
        let op_key = if is_mutation {
            InboundToolCall::from_context(context).map_err(|e| anyhow!(e.0))?
        } else {
            None
        };

        if let (Some(store), Some(key)) = (self.policy.store(), op_key.as_deref())
            && let Some(receipt) = store.tool_result::<BrowserMutationReceipt>(key)?
        {
            match receipt {
                BrowserMutationReceipt::Completed { result } => return Ok(result),
                BrowserMutationReceipt::Started {
                    action: prev_action,
                    space_id,
                    page,
                    goal: prev_goal,
                } => {
                    let recovered = self
                        .recover_started_mutation(
                            &prev_action,
                            space_id,
                            prev_goal.as_deref(),
                            &page,
                            args.scope.as_deref(),
                            max_snap_chars,
                        )
                        .await;
                    store.upsert_tool_result(
                        key,
                        &BrowserMutationReceipt::Completed {
                            result: recovered.clone(),
                        },
                    )?;
                    return Ok(recovered);
                }
            }
        }

        let mut screenshot_dest: Option<PathBuf> = None;
        let js = match action {
            "open" => {
                let url = args
                    .url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`url` is required for `browser(action=\"open\")`"))?;
                validate_browser_open_url(url)?;
                let scope_js = snapshot_options_js(args.scope.as_deref());
                format!(
                    "{open_space}\nawait page.goto({url});\n\
                     let snap = null;\nlet observation_error = null;\n\
                     try {{\n\
                       const rawSnap = await page.snapshot({scope_js});\n\
                       snap = typeof rawSnap === \"string\" && rawSnap.length > {max_snap_chars} ? rawSnap.slice(0, {max_snap_chars}) + \"\\n...[snapshot truncated]\" : rawSnap;\n\
                     }} catch (snapErr) {{\n\
                       observation_error = String(snapErr && snapErr.message ? snapErr.message : snapErr);\n\
                     }}\n\
                     console.log(JSON.stringify(observation_error === null\n\
                       ? {{ space_id: task.spaceId, page: page.label, url: {url}, snapshot: snap }}\n\
                       : {{ space_id: task.spaceId, page: page.label, url: {url}, mutated: true, snapshot: null, observation_error }}\n\
                     ));",
                    open_space = open_space_and_page_js(
                        args.space_id,
                        &goal,
                        page_label,
                        explicit_page.is_some(),
                    )?,
                    url = serde_json::to_string(url)?,
                )
            }
            "snapshot" | "read" => {
                let space_id = require_space_id(args.space_id, "snapshot")?;
                let scope_js = snapshot_options_js(args.scope.as_deref());
                format!(
                    "{resume}\nconst rawSnap = await page.snapshot({scope_js});\n\
                     const snap = typeof rawSnap === \"string\" && rawSnap.length > {max_snap_chars} ? rawSnap.slice(0, {max_snap_chars}) + \"\\n...[snapshot truncated]\" : rawSnap;\n\
                     console.log(JSON.stringify({{ space_id: task.spaceId, page: page.label, snapshot: snap }}));",
                    resume = require_existing_space_and_page_js(space_id, page_label)?,
                )
            }
            "click" => {
                let space_id = require_space_id(args.space_id, "click")?;
                let selector = args
                    .selector
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`selector` is required for `click`"))?;
                let opts = match args.label.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(lbl) => format!(", {{ label: {} }}", serde_json::to_string(lbl)?),
                    None => String::new(),
                };
                let scope_js = snapshot_options_js(args.scope.as_deref());
                format!(
                    "{resume}\nconst receipt = await page.click({sel}{opts});\n\
                     let snap = null;\nlet observation_error = null;\n\
                     try {{\n\
                       const rawSnap = await page.snapshot({scope_js});\n\
                       snap = typeof rawSnap === \"string\" && rawSnap.length > {max_snap_chars} ? rawSnap.slice(0, {max_snap_chars}) + \"\\n...[snapshot truncated]\" : rawSnap;\n\
                     }} catch (snapErr) {{\n\
                       observation_error = String(snapErr && snapErr.message ? snapErr.message : snapErr);\n\
                     }}\n\
                     console.log(JSON.stringify(observation_error === null\n\
                       ? {{ space_id: task.spaceId, page: page.label, receipt, snapshot: snap }}\n\
                       : {{ space_id: task.spaceId, page: page.label, mutated: true, receipt, snapshot: null, observation_error }}\n\
                     ));",
                    resume = require_existing_space_and_page_js(space_id, page_label)?,
                    sel = serde_json::to_string(selector)?,
                )
            }
            "fill" => {
                let space_id = require_space_id(args.space_id, "fill")?;
                let selector = args
                    .selector
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`selector` is required for `fill`"))?;
                let value = args
                    .value
                    .as_deref()
                    .ok_or_else(|| anyhow!("`value` is required for `fill`"))?;
                format!(
                    "{resume}\nawait page.fill({sel}, {val});\n\
                     console.log(JSON.stringify({{ space_id: task.spaceId, page: page.label, filled: true }}));",
                    resume = require_existing_space_and_page_js(space_id, page_label)?,
                    sel = serde_json::to_string(selector)?,
                    val = serde_json::to_string(value)?,
                )
            }
            "screenshot" => {
                let space_id = require_space_id(args.space_id, "screenshot")?;
                let dest = self.resolve_screenshot_path(args.output_path.as_deref())?;
                let dest_str = dest
                    .to_str()
                    .ok_or_else(|| anyhow!("screenshot path must be valid UTF-8"))?
                    .to_owned();
                screenshot_dest = Some(dest);
                format!(
                    "{resume}\nconst saved = await page.screenshot({{ path: {path} }});\n\
                     console.log(JSON.stringify({{ space_id: task.spaceId, page: page.label, screenshot_path: saved }}));",
                    resume = require_existing_space_and_page_js(space_id, page_label)?,
                    path = serde_json::to_string(&dest_str)?,
                )
            }
            "finish" | "close" => {
                let space_id = require_space_id(args.space_id, "finish")?;
                let keep_json = serde_json::to_string(&args.keep)?;
                format!(
                    "{check_space}\n\
                     await task.finish({{ keep: {keep_json} }});\n\
                     console.log(JSON.stringify({{ space_id: {space_id}, finished: true, kept: {keep_json} }}));",
                    check_space = require_existing_space_js(space_id),
                )
            }
            other => bail!(
                "unsupported browser action `{other}`: expected `open`, `snapshot`, `click`, `fill`, `screenshot`, or `finish`"
            ),
        };

        if let (Some(store), Some(key)) = (self.policy.store(), op_key.as_deref()) {
            store.upsert_tool_result(
                key,
                &BrowserMutationReceipt::Started {
                    action: action.to_owned(),
                    space_id: args.space_id,
                    page: page_label.to_owned(),
                    goal: (action == "open" && args.space_id.is_none()).then_some(goal),
                },
            )?;
        }

        let raw_output = match self.exec_ego_nodejs(&js).await {
            Ok(out) => out,
            Err(ExecFailure::FailedBeforeOrWithoutUncertainState(err)) => {
                if let (Some(store), Some(key)) = (self.policy.store(), op_key.as_deref()) {
                    let _ = store.clear_started_tool_result(key);
                }
                return Err(err);
            }
            Err(ExecFailure::UncertainAfterStart(err)) => {
                return Err(err);
            }
        };

        let result = if let Some(parsed) = raw_output.parsed_json {
            parsed
        } else {
            json!({
                "action": args.action,
                "output": raw_output.head_text,
                "screenshot_path": screenshot_dest,
            })
        };

        if let (Some(store), Some(key)) = (self.policy.store(), op_key.as_deref()) {
            store.upsert_tool_result(
                key,
                &BrowserMutationReceipt::Completed {
                    result: result.clone(),
                },
            )?;
        }
        Ok(result)
    }

    async fn recover_started_mutation(
        &self,
        action: &str,
        space_id: Option<i64>,
        started_goal: Option<&str>,
        page_label: &str,
        scope: Option<&str>,
        max_snap_chars: usize,
    ) -> Value {
        let resume_js = if let Some(sid) = space_id
            && !matches!(action, "finish" | "close")
        {
            require_existing_space_and_page_js(sid, page_label).ok()
        } else if let Some(goal_name) = started_goal
            && action == "open"
            && let Ok(goal_json) = serde_json::to_string(goal_name)
            && let Ok(label_json) = serde_json::to_string(page_label)
        {
            Some(format!(
                "const entry = (await listTaskSpaces()).find((s) => s.name === {goal_json});\n\
                 if (!entry) {{ throw new Error(\"PRE_MUTATION_ERROR: started open space not found\"); }}\n\
                 const task = entry.ownership === \"user\" ? await claimTaskSpace(entry.id) : entry.ownership === \"agentDelegatedToUser\" ? await takeOverTaskSpace(entry.id) : await taskSpace(entry.id);\n\
                 const pages = await task.pages();\n\
                 const page = pages.find((p) => p.label === {label_json}) ?? pages[0];\n\
                 if (!page) {{ throw new Error(\"PRE_MUTATION_ERROR: started open page not found\"); }}"
            ))
        } else {
            None
        };
        if let Some(resume) = resume_js {
            let scope_js = snapshot_options_js(scope);
            let snap_js = format!(
                "{resume}\nconst rawSnap = await page.snapshot({scope_js});\n\
                 const snap = typeof rawSnap === \"string\" && rawSnap.length > {max_snap_chars} ? rawSnap.slice(0, {max_snap_chars}) + \"\\n...[snapshot truncated]\" : rawSnap;\n\
                 console.log(JSON.stringify({{ space_id: task.spaceId, page: page.label, snapshot: snap }}));"
            );
            match self.exec_ego_nodejs(&snap_js).await {
                Ok(out) => {
                    let parsed = out.parsed_json.unwrap_or(Value::Null);
                    let recovered_sid = parsed
                        .get("space_id")
                        .and_then(Value::as_i64)
                        .or(space_id);
                    let snap = parsed.get("snapshot").cloned().unwrap_or(Value::Null);
                    return json!({
                        "status": "unconfirmed_after_restart",
                        "mutated": "unknown",
                        "action": action,
                        "space_id": recovered_sid,
                        "page": page_label,
                        "snapshot": snap,
                        "note": "browser mutation was already started before restart; skipped duplicate execution — inspect snapshot before retrying"
                    });
                }
                Err(err) => {
                    return json!({
                        "status": "unconfirmed_after_restart",
                        "mutated": "unknown",
                        "action": action,
                        "space_id": space_id,
                        "page": page_label,
                        "snapshot": null,
                        "observation_error": err.into_anyhow().to_string(),
                        "note": "browser mutation was already started before restart; skipped duplicate execution"
                    });
                }
            }
        }
        json!({
            "status": "unconfirmed_after_restart",
            "mutated": "unknown",
            "action": action,
            "space_id": space_id,
            "page": page_label,
            "note": "browser mutation was already started before restart; skipped duplicate execution"
        })
    }

    fn resolve_screenshot_path(&self, explicit: Option<&str>) -> anyhow::Result<PathBuf> {
        let rel = match explicit.map(str::trim).filter(|s| !s.is_empty()) {
            Some(path) => path.to_owned(),
            None => format!(
                "browser-screenshots/shot-{}.png",
                uuid::Uuid::now_v7().simple()
            ),
        };
        let resolved = self.policy.resolve_write_path(&rel)?;
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create screenshot directory {}", parent.display()))?;
        }
        Ok(resolved)
    }

    async fn exec_ego_nodejs(
        &self,
        script: &str,
    ) -> std::result::Result<BrowserExecOutput, ExecFailure> {
        let bin = crate::config::expand_tilde(std::path::Path::new(&self.cfg.ego_browser_bin));
        let mut cmd = Command::new(&bin);
        scrub_subprocess_env(&mut cmd);
        for key in [
            "HOME",
            "TMPDIR",
            "USER",
            "LOGNAME",
            "DISPLAY",
            "XDG_RUNTIME_DIR",
        ] {
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }
        if let Some(server) = self
            .cfg
            .server_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if server.len() > 64
                || !server
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Err(ExecFailure::FailedBeforeOrWithoutUncertainState(anyhow!(
                    "invalid browser.server_name `{server}`"
                )));
            }
            cmd.arg(format!("--ego-server-name={server}"));
        }
        cmd.arg("nodejs").arg("-e").arg(script);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd.spawn().map_err(|err| {
            ExecFailure::FailedBeforeOrWithoutUncertainState(anyhow!(err).context(format!(
                "failed to launch `{}` (ensure ego-browser CLI is installed and in PATH)",
                self.cfg.ego_browser_bin
            )))
        })?;
        let mut guard = ProcessGroupKillGuard::new(child.id());
        let stdout = child.stdout.take().ok_or_else(|| {
            ExecFailure::FailedBeforeOrWithoutUncertainState(anyhow!("missing ego-browser stdout"))
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            ExecFailure::FailedBeforeOrWithoutUncertainState(anyhow!("missing ego-browser stderr"))
        })?;
        let max_bytes = self.policy.max_output_bytes().max(16 * 1024);
        // Keep enough trailing UTF-8 bytes to preserve the final JSON line even when
        // `max_snap_chars` contains 3-byte UTF-8 CJK characters after noisy console output.
        let tail_cap = (max_bytes.saturating_mul(4)).clamp(64 * 1024, 512 * 1024);

        let timeout = Duration::from_secs(self.cfg.timeout_secs.clamp(3, 180));
        let outcome = tokio::time::timeout(timeout, async {
            let read_out = drain_pipe_head_and_tail(stdout, max_bytes, tail_cap);
            let read_err = drain_pipe_head_and_tail(stderr, max_bytes, max_bytes);
            tokio::try_join!(child.wait(), read_out, read_err)
        })
        .await;

        let (status, (out_head, out_tail), (err_head, _err_tail)) = match outcome {
            Ok(Ok(res)) => {
                guard.disarm();
                res
            }
            Ok(Err(err)) => {
                guard.kill_now();
                let _ = child.start_kill();
                return Err(ExecFailure::UncertainAfterStart(err.into()));
            }
            Err(_) => {
                guard.kill_now();
                let _ = child.start_kill();
                return Err(ExecFailure::UncertainAfterStart(anyhow!(
                    "ego-browser timed out after {}s",
                    self.cfg.timeout_secs.clamp(3, 180)
                )));
            }
        };

        let head_str =
            crate::reliability::utf8::lossy_trimmed_tail(&out_head, out_head.len() >= max_bytes)
                .trim()
                .to_owned();
        let tail_str =
            crate::reliability::utf8::lossy_trimmed_head(&out_tail, out_tail.len() >= tail_cap);
        let err_str =
            crate::reliability::utf8::lossy_trimmed_tail(&err_head, err_head.len() >= max_bytes)
                .trim()
                .to_owned();
        if !status.success() {
            let detail = if !err_str.is_empty() {
                err_str
            } else if !head_str.is_empty() {
                head_str
            } else {
                format!("exit status {status}")
            };
            let err = anyhow!("ego-browser command failed: {detail}");
            return if status.code().is_some() && detail.contains("PRE_MUTATION_ERROR:") {
                // Target resolution failed before entering any browser mutation.
                Err(ExecFailure::FailedBeforeOrWithoutUncertainState(err))
            } else {
                // Failed after entering the mutation or terminated externally; preserve Started receipt.
                Err(ExecFailure::UncertainAfterStart(err))
            };
        }
        let parsed_json =
            parse_last_json_line(&tail_str).or_else(|| parse_last_json_line(&head_str));
        Ok(BrowserExecOutput {
            head_text: head_str,
            parsed_json,
        })
    }
}

enum ExecFailure {
    FailedBeforeOrWithoutUncertainState(anyhow::Error),
    UncertainAfterStart(anyhow::Error),
}

impl ExecFailure {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::FailedBeforeOrWithoutUncertainState(e) | Self::UncertainAfterStart(e) => e,
        }
    }
}

struct BrowserExecOutput {
    head_text: String,
    parsed_json: Option<Value>,
}

async fn drain_pipe_head_and_tail<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    head_cap: usize,
    tail_cap: usize,
) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let mut head = Vec::new();
    let mut tail = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let slice = &chunk[..n];
        if head.len() < head_cap {
            let keep = slice.len().min(head_cap - head.len());
            head.extend_from_slice(&slice[..keep]);
        }
        if tail_cap > 0 {
            if slice.len() >= tail_cap {
                tail.clear();
                tail.extend_from_slice(&slice[slice.len() - tail_cap..]);
            } else {
                let overflow = (tail.len() + slice.len()).saturating_sub(tail_cap);
                if overflow > 0 {
                    tail.drain(..overflow);
                }
                tail.extend_from_slice(slice);
            }
        }
    }
    Ok((head, tail))
}

fn validate_browser_open_url(raw: &str) -> anyhow::Result<()> {
    let parsed = reqwest::Url::parse(raw)
        .map_err(|_| anyhow!("invalid browser URL `{raw}`: expected an absolute `http://` or `https://` URL"))?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "disallowed browser URL scheme `{}`: only `http://` and `https://` URLs are permitted",
        parsed.scheme()
    );
    Ok(())
}

fn require_space_id(space_id: Option<i64>, action: &str) -> anyhow::Result<i64> {
    space_id.ok_or_else(|| {
        anyhow!(
            "`space_id` is required for `browser(action=\"{action}\")` (obtain `space_id` from `open`)"
        )
    })
}

fn snapshot_options_js(scope: Option<&str>) -> &'static str {
    match scope.map(str::trim) {
        Some("full_page") => "{ scope: \"full_page\" }",
        _ => "",
    }
}

fn require_existing_space_js(space_id: i64) -> String {
    format!(
        "let task;\n\
         try {{\n\
           const entry = (await listTaskSpaces()).find((s) => s.id === {space_id});\n\
           if (!entry) {{ throw new Error(\"PRE_MUTATION_ERROR: browser taskSpace {space_id} does not exist\"); }}\n\
           task = entry.ownership === \"user\" ? await claimTaskSpace({space_id}) : entry.ownership === \"agentDelegatedToUser\" ? await takeOverTaskSpace({space_id}) : await taskSpace({space_id});\n\
         }} catch (preErr) {{\n\
           const msg = String(preErr && preErr.message ? preErr.message : preErr);\n\
           throw new Error(msg.includes(\"PRE_MUTATION_ERROR:\") ? msg : \"PRE_MUTATION_ERROR: \" + msg);\n\
         }}"
    )
}

fn require_existing_space_and_page_js(space_id: i64, page_label: &str) -> anyhow::Result<String> {
    let label_json = serde_json::to_string(page_label)?;
    Ok(format!(
        "{space_js}\n\
         let page;\n\
         try {{\n\
           const pages = await task.pages();\n\
           page = pages.find((p) => p.label === {label_json});\n\
           if (!page) {{ throw new Error(\"PRE_MUTATION_ERROR: browser page \" + {label_json} + \" not found in taskSpace {space_id}\"); }}\n\
         }} catch (prePageErr) {{\n\
           const msg = String(prePageErr && prePageErr.message ? prePageErr.message : prePageErr);\n\
           throw new Error(msg.includes(\"PRE_MUTATION_ERROR:\") ? msg : \"PRE_MUTATION_ERROR: \" + msg);\n\
         }}",
        space_js = require_existing_space_js(space_id),
    ))
}

fn open_space_and_page_js(
    space_id: Option<i64>,
    goal: &str,
    page_label: &str,
    explicit_page: bool,
) -> anyhow::Result<String> {
    let goal_json = serde_json::to_string(goal)?;
    let label_json = serde_json::to_string(page_label)?;
    Ok(match space_id {
        Some(id) if explicit_page => require_existing_space_and_page_js(id, page_label)?,
        Some(id) => format!(
            "{space_js}\n\
             let page;\n\
             try {{\n\
               const pages = await task.pages();\n\
               page = pages.find((p) => p.label === {label_json}) ?? pages[0];\n\
               if (!page) {{\n\
                 const tabs = await task.tabs();\n\
                 page = tabs[0]?.page ? await task.adopt(tabs[0].page) : await task.newPage();\n\
               }}\n\
             }} catch (prePageErr) {{\n\
               const msg = String(prePageErr && prePageErr.message ? prePageErr.message : prePageErr);\n\
               throw new Error(msg.includes(\"PRE_MUTATION_ERROR:\") ? msg : \"PRE_MUTATION_ERROR: \" + msg);\n\
             }}",
            space_js = require_existing_space_js(id),
        ),
        None if explicit_page && page_label != "p1" => format!(
            "throw new Error(\"PRE_MUTATION_ERROR: new taskSpace starts with page \\\"p1\\\"; cannot target nonexistent page \" + {label_json});"
        ),
        None => format!(
            "const task = await taskSpace({goal_json});\n\
             const pages = await task.pages();\n\
             const page = pages.find((p) => p.label === {label_json}) ?? pages[0] ?? await task.newPage();"
        ),
    })
}

fn parse_last_json_line(output: &str) -> Option<Value> {
    for line in output.lines().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with('{')
            && trimmed.ends_with('}')
            && let Ok(val) = serde_json::from_str::<Value>(trimmed)
        {
            return Some(val);
        }
    }
    None
}
