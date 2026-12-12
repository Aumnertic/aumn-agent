use super::*;
use aumn_agent::config::AcpCoderBackend;
use aumn_agent::mailbox::SubagentOutcome;
use aumn_agent::subagents::acp_coder::AcpCoderRunner;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[tokio::test]
async fn agy_dispatches_in_an_outside_worktree_returns_output_and_cancels() -> Result<()> {
    let tmp = TempDir::new()?;
    let workspace = tmp.path().join("workspace");
    let repo = tmp.path().join("project");
    let bin = tmp.path().join("fixture-agy");
    fs::create_dir(&workspace)?;
    fs::create_dir(&repo)?;
    for args in [
        vec!["init", "-q"],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "fixture",
        ],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()?
                .success()
        );
    }
    fs::write(
        &bin,
        r#"#!/bin/bash
set -eu
test "$*" = 'acp --sandbox'
test -z "${GEMINI_API_KEY:-}${CODEX_HOME:-}"
IFS= read -r msg
[[ "$msg" == *'"method":"initialize"'* ]]
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
IFS= read -r msg
[[ "$msg" == *'"method":"session/new"'* && "$msg" == *"$(pwd -P)"* ]]
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"fixture"}}'
IFS= read -r msg
[[ "$msg" == *'"method":"session/prompt"'* && "$msg" == *'"sessionId":"fixture"'* ]]
if [[ "$msg" == *cancel-me* ]]; then
  touch entered
  IFS= read -r msg
  [[ "$msg" == *'"method":"session/cancel"'* && "$msg" == *'"sessionId":"fixture"'* ]]
  touch cancelled
  printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled"}}'
else
  printf '%s\n' '{"jsonrpc":"2.0","id":"permission","method":"session/request_permission","params":{"sessionId":"fixture","options":[{"kind":"allow_once","optionId":"yes"},{"kind":"reject_once","optionId":"no"}]}}'
  IFS= read -r msg
  [[ "$msg" == *'"optionId":"no"'* && "$msg" == *'"id":"permission"'* ]]
  echo workspace-write > changed.txt
  printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"other","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"wrong session"}}}}'
  printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ACP 执行"}}}}'
  printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"完成"}}}}'
  printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
fi
"#,
    )?;
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700))?;

    let mut cfg = make_cfg(&tmp, "http://127.0.0.1:1")?;
    cfg.models.worker.codex_auth_path = tmp.path().join("missing-auth.json");
    cfg.models.acp_coder.backend = AcpCoderBackend::Agy;
    cfg.models.acp_coder.agy_bin = bin.to_string_lossy().into_owned();
    cfg.models.acp_coder.default_workspace = workspace;
    let runner = AcpCoderRunner::with_protected_paths(
        cfg.models.acp_coder.clone(),
        cfg.memory.repo_path.clone(),
        cfg.models.worker.codex_auth_path.clone(),
        cfg.db_path.clone(),
    );
    let path = repo.to_str().unwrap();
    let err = runner
        .execute(
            "outside",
            "write",
            Some(path),
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("inside an allowed root"));

    cfg.models.acp_coder.allow_outside_workspace = true;
    let store = Store::open(&cfg.db_path)?;
    let (tx, mut rx) = MainMailbox::channel(16);
    let runtime = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        InboxClient::new(&cfg.hub),
        CalClient::new(&cfg.cal)?,
        ModelRegistry::new(cfg.clone()),
        tx,
    );
    let dispatch = |prompt| {
        runtime.dispatch(
            "acp_coder",
            "ACP fixture",
            prompt,
            &[],
            Some(path),
            Some("10001".into()),
        )
    };
    let id = dispatch("complete-me")?;
    let checkout_root = tmp.path().join("coder-worktrees");
    let checkout = checkout_root.join(&id);
    let event = tokio::time::timeout(Duration::from_secs(6), rx.recv())
        .await?
        .unwrap();
    let MainEvent::SubagentCompleted {
        outcome: SubagentOutcome::Completed { summary, .. },
        ..
    } = event
    else {
        anyhow::bail!("unexpected ACP result: {event:?}");
    };
    assert!(summary.contains("ACP 执行完成"));
    assert!(!summary.contains("wrong session"));
    assert!(summary.contains(checkout.canonicalize()?.to_str().unwrap()));
    assert_eq!(store.get_subagent_task(&id)?.unwrap().status, "completed");
    assert_eq!(
        fs::read_to_string(checkout.join("changed.txt"))?.trim(),
        "workspace-write"
    );
    assert!(!repo.join("changed.txt").exists());

    let id = dispatch("cancel-me")?;
    let checkout = checkout_root.join(&id);
    tokio::time::timeout(Duration::from_secs(6), async {
        while !checkout.join("entered").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert!(runtime.cancel(&id)?);
    let event = tokio::time::timeout(Duration::from_secs(6), rx.recv())
        .await?
        .unwrap();
    assert!(matches!(
        event,
        MainEvent::SubagentCompleted {
            outcome: SubagentOutcome::Cancelled,
            ..
        }
    ));
    assert!(checkout.join("cancelled").exists());
    assert_eq!(store.get_subagent_task(&id)?.unwrap().status, "cancelled");
    Ok(())
}

#[tokio::test]
async fn concurrent_coders_keep_their_backend_for_dispatch_followups_and_history() -> Result<()> {
    use aumn_agent::tools::{DispatchSubagentArgs, DispatchSubagentTool};
    use rig_core::tool::{Tool, ToolContext};

    let tmp = TempDir::new()?;
    let mut cfg = make_cfg(&tmp, "http://127.0.0.1:1")?;
    let workspace = tmp.path().join("workspace");
    fs::create_dir(&workspace)?;
    let coder = &mut cfg.models.acp_coder;
    coder.default_workspace = workspace;
    let agy = tmp.path().join("fixture-agy");
    let codex = tmp.path().join("fixture-codex");
    fs::write(
        &agy,
        r#"#!/bin/bash
set -eu
test "$*" = 'acp --sandbox'
IFS= read -r msg
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
IFS= read -r msg
echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"fixture"}}'
for i in 3 4; do
  IFS= read -r msg || exit 0
  [[ "$msg" == *'"method":"session/prompt"'* ]]
  if [[ $i == 4 ]]; then [[ "$msg" == *agy-followup* ]]; fi
  echo '{"jsonrpc":"2.0","id":"edit","method":"session/request_permission","params":{"sessionId":"fixture","toolCall":{"kind":"edit","locations":[{"path":"src/local.rs"}]},"options":[{"kind":"allow_always","optionId":"always"},{"kind":"allow_once","optionId":"once"}]}}'
  IFS= read -r msg
  [[ "$msg" == *'"optionId":"once"'* ]]
  echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"agy-reply"}}}}'
  printf '{"jsonrpc":"2.0","id":%d,"result":{"stopReason":"end_turn"}}\n' "$i"
done
while IFS= read -r msg; do :; done
"#,
    )?;
    fs::write(
        &codex,
        r#"#!/bin/bash
set -eu
[[ " $* " == *" exec "* ]]
while [[ $# -gt 1 ]]; do
  if [[ "$1" == -o ]]; then out=$2; fi
  shift
done
[[ "$1" != *agy-followup* ]]
printf '%s' "codex-reply" > "$out"
"#,
    )?;
    for path in [&agy, &codex] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    coder.agy_bin = agy.to_string_lossy().into_owned();
    coder.codex_bin = codex.to_string_lossy().into_owned();
    coder.codex_acp_bin = tmp.path().join("absent-adapter").display().to_string();
    let store = Store::open(&cfg.db_path)?;
    let (tx, mut rx) = MainMailbox::channel(16);
    let build = |cfg: &AgentConfig| -> Result<_> {
        Ok(DispatchSubagentTool {
            runtime: SubagentRuntime::new(
                cfg.clone(),
                store.clone(),
                InboxClient::new(&cfg.hub),
                CalClient::new(&cfg.cal)?,
                ModelRegistry::new(cfg.clone()),
                tx.clone(),
            ),
            origin_chat_id: Some("telegram:10001".into()),
        })
    };
    let single = build(&cfg)?;
    assert_eq!(
        single.parameters()["properties"]["backend"]["enum"],
        json!(["codex"])
    );
    let args = |backend: Option<AcpCoderBackend>, interactive| DispatchSubagentArgs {
        role: "acp_coder".into(),
        title: "test".into(),
        spec: "first turn".into(),
        backend,
        tags: vec![],
        repo_path: None,
        interactive,
        wait_ms: Some(5000),
    };
    for interactive in [true, false] {
        assert!(
            single
                .call(
                    &mut ToolContext::new(),
                    args(Some(AcpCoderBackend::Agy), interactive)
                )
                .await
                .is_err()
        );
    }
    let mut worker = args(Some(AcpCoderBackend::Codex), false);
    worker.role = "assistant_worker".into();
    assert!(single.call(&mut ToolContext::new(), worker).await.is_err());
    assert!(store.list_subagent_tasks(false, 10)?.is_empty());

    cfg.models.acp_coder.enabled_backends =
        Some(vec![AcpCoderBackend::Codex, AcpCoderBackend::Agy]);
    let multi = build(&cfg)?;
    assert_eq!(
        multi.parameters()["properties"]["backend"]["enum"],
        json!(["codex", "agy"])
    );
    let mut ctx1 = ToolContext::new();
    let mut ctx2 = ToolContext::new();
    let (one, two) = tokio::try_join!(
        multi.call(&mut ctx1, args(None, true)),
        multi.call(&mut ctx2, args(Some(AcpCoderBackend::Agy), true)),
    )?;
    assert_eq!(one["backend"], "codex");
    assert_eq!(two["backend"], "agy");
    assert_eq!(one["session"]["backend"], "codex_interactive");
    assert_eq!(two["session"]["backend"], "agy_acp");
    assert_eq!(one["session"]["state"], "waiting_input", "{one}");
    assert_eq!(two["session"]["state"], "waiting_input", "{two}");
    let a = one["task_id"].as_str().unwrap();
    let b = two["task_id"].as_str().unwrap();
    assert_ne!(a, b);
    let (c, g) = tokio::try_join!(
        multi
            .runtime
            .send_interactive_input(a, "codex-followup", 5000, None),
        multi
            .runtime
            .send_interactive_input(b, "agy-followup", 5000, None),
    )?;
    assert_eq!(c.latest_reply.as_deref(), Some("codex-reply"));
    assert_eq!(g.latest_reply.as_deref(), Some("agy-reply"));
    assert_eq!((c.turns_completed, g.turns_completed), (2, 2));
    for id in [a, b] {
        multi.runtime.close_interactive(id, 5000, None).await?;
    }
    cfg.models.acp_coder.backend = AcpCoderBackend::Agy;
    let switched = build(&cfg)?;
    let explicit = switched
        .call(&mut ctx1, args(Some(AcpCoderBackend::Codex), false))
        .await?;
    let default = switched.call(&mut ctx2, args(None, false)).await?;
    let x = explicit["task_id"].as_str().unwrap();
    let y = default["task_id"].as_str().unwrap();
    let mut results = HashMap::new();
    tokio::time::timeout(Duration::from_secs(8), async {
        while results.len() < 2 {
            if let Some(MainEvent::SubagentCompleted {
                task_id, outcome, ..
            }) = rx.recv().await
                && (task_id == x || task_id == y)
            {
                let SubagentOutcome::Completed { summary, .. } = outcome else {
                    panic!("unexpected outcome {outcome:?}")
                };
                results.insert(task_id, summary);
            }
        }
    })
    .await?;
    assert!(results[x].contains("codex-reply"));
    assert!(results[y].contains("agy-reply"));
    let reopened = Store::open(&cfg.db_path)?;
    for (id, name) in [(a, "codex"), (b, "agy"), (x, "codex"), (y, "agy")] {
        assert_eq!(
            reopened.get_subagent_task(id)?.unwrap().backend.as_deref(),
            Some(name)
        );
    }
    Ok(())
}

fn coder_tool(cfg: &AgentConfig) -> Result<aumn_agent::tools::DispatchSubagentTool> {
    let (tx, _rx) = MainMailbox::channel(8);
    Ok(aumn_agent::tools::DispatchSubagentTool {
        runtime: SubagentRuntime::new(
            cfg.clone(),
            Store::open(&cfg.db_path)?,
            InboxClient::new(&cfg.hub),
            CalClient::new(&cfg.cal)?,
            ModelRegistry::new(cfg.clone()),
            tx,
        ),
        origin_chat_id: Some("telegram:10001".into()),
    })
}

fn codex_interactive_args() -> aumn_agent::tools::DispatchSubagentArgs {
    aumn_agent::tools::DispatchSubagentArgs {
        role: "acp_coder".into(),
        backend: Some(AcpCoderBackend::Codex),
        title: "ACP integration".into(),
        spec: "first turn".into(),
        tags: vec![],
        repo_path: None,
        interactive: true,
        wait_ms: Some(30_000),
    }
}

#[tokio::test]
async fn codex_adapter_reuses_session_honors_read_only_and_does_not_repeat_failed_tasks()
-> Result<()> {
    use rig_core::tool::{Tool, ToolContext};
    let tmp = TempDir::new()?;
    let mut cfg = make_cfg(&tmp, "http://127.0.0.1:1")?;
    let workspace = tmp.path().join("work");
    fs::create_dir(&workspace)?;
    let adapter = tmp.path().join("codex-acp");
    let codex = tmp.path().join("codex");
    fs::write(&codex, "#!/bin/sh\ntouch unexpected-exec\nexit 1\n")?;
    fs::write(
        &adapter,
        r#"#!/bin/bash
set -eu
test "$#" -eq 0
test -x "$CODEX_PATH"
test "$INITIAL_AGENT_MODE" = "permission-profile:aumn_worker"
test -s "$CODEX_HOME/auth.json"
test -z "${OPENAI_API_KEY:-}${CODEX_API_KEY:-}${DEFAULT_AUTH_REQUEST:-}"
conf="$CODEX_HOME/config.toml"
grep -q 'model = "gpt-6.2-sol"' "$conf"
grep -q 'model_reasoning_effort = "max"' "$conf"
grep -q 'service_tier = "ultrafast"' "$conf"
grep -q 'agent.db" = "deny"' "$conf"
echo start >> launches
IFS= read -r msg
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
IFS= read -r msg
if test -f wrong-profile; then
    echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"native","modes":{"currentModeId":"agent"}}}'
    if IFS= read -r msg; then touch unexpected-prompt; fi
    exit 1
fi
echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"native","modes":{"currentModeId":"permission-profile:aumn_worker"}}}'
for i in 3 4; do
    IFS= read -r msg || exit 0
    [[ "$msg" == *'"sessionId":"native"'* && "$msg" == *'"method":"session/prompt"'* ]]
    if [[ "$i" == 4 ]]; then
        [[ "$msg" == *'second turn'* && "$msg" != *'first turn'* ]]
    fi
    if test -f fail-turn; then
        echo '{"jsonrpc":"2.0","id":3,"error":{"code":-32603,"message":"fixture"}}'
        exit 1
    fi
    echo '{"jsonrpc":"2.0","id":"edit","method":"session/request_permission","params":{"sessionId":"native","tool":"write_file","path":"example.md","options":[{"kind":"allow_once","optionId":"once"}]}}'
    IFS= read -r msg
    if grep -q 'extends=":read-only"' "$conf"; then
        [[ "$msg" == *'"outcome":"cancelled"'* ]]
    else
        grep -q 'approvals_reviewer = "auto_review"' "$conf"
        [[ "$msg" == *'"optionId":"once"'* ]]
    fi
    echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"native","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"reply-'"$i"'"}}}}'
    printf '{"jsonrpc":"2.0","id":%d,"result":{"stopReason":"end_turn"}}\n' "$i"
done
while IFS= read -r msg; do :; done
"#,
    )?;
    for path in [&adapter, &codex] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    cfg.models.acp_coder.default_workspace = workspace.clone();
    cfg.models.acp_coder.codex_acp_bin = adapter.display().to_string();
    cfg.models.acp_coder.codex_bin = codex.display().to_string();
    let tool = coder_tool(&cfg)?;
    let mut ctx = ToolContext::new();
    let first = tool.call(&mut ctx, codex_interactive_args()).await?;
    assert_eq!(first["session"]["backend"], "codex_acp");
    assert_eq!(first["session"]["latest_reply"], "reply-3", "{first}");
    let id = first["task_id"].as_str().unwrap();
    let second = tool
        .runtime
        .send_interactive_input(id, "second turn", 5000, None)
        .await?;
    assert_eq!(second.latest_reply.as_deref(), Some("reply-4"));
    assert_eq!(second.acp_session_id.as_deref(), Some("native"));
    assert_eq!(fs::read_to_string(workspace.join("launches"))?, "start\n");
    tool.runtime.close_interactive(id, 5000, None).await?;
    let temp_home = TempDir::new()?;
    let isolated = ModelRegistry::new(cfg.clone())
        .codex_auth()
        .prepare_ephemeral_codex_home(temp_home.path())
        .await?;
    let runner = AcpCoderRunner::with_protected_paths(
        cfg.models.acp_coder.clone(),
        cfg.memory.repo_path.clone(),
        cfg.models.worker.codex_auth_path.clone(),
        cfg.db_path.clone(),
    );
    let single = runner
        .execute(
            "single",
            "single turn",
            None,
            Some(&isolated),
            CancellationToken::new(),
        )
        .await?;
    assert_eq!(single, "reply-3");
    cfg.models.acp_coder.sandbox_mode = "read-only".into();
    let restricted = coder_tool(&cfg)?;
    let read = restricted.call(&mut ctx, codex_interactive_args()).await?;
    assert_eq!(read["session"]["latest_reply"], "reply-3", "{read}");
    restricted
        .runtime
        .close_interactive(read["task_id"].as_str().unwrap(), 5000, None)
        .await?;
    for flag in ["fail-turn", "wrong-profile"] {
        fs::write(workspace.join(flag), "")?;
        let failed = tool.call(&mut ctx, codex_interactive_args()).await?;
        assert_eq!(failed["session"]["state"], "failed", "{failed}");
        assert!(!workspace.join("unexpected-exec").exists());
        assert!(!workspace.join("unexpected-prompt").exists());
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires Codex CLI and AUMN_CODEX_ACP_TEST_BIN pointing to @agentclientprotocol/codex-acp"]
async fn installed_codex_acp_preserves_two_turns_and_model_settings_on_local_responses()
-> Result<()> {
    use rig_core::tool::{Tool, ToolContext};
    let tmp = TempDir::new()?;
    let state = RegressionMockState::default();
    let url = start_regression_server(state.clone()).await?;
    let mut cfg = make_cfg(&tmp, &url)?;
    let catalog = fixture_codex_catalog(&tmp)?;
    let workspace = tmp.path().join("workspace");
    fs::create_dir(&workspace)?;
    let launcher = tmp.path().join("local-codex");
    fs::write(
        &launcher,
        format!(
            r#"#!/bin/sh
set -eu
export HOME='{home}' NO_PROXY=localhost,127.0.0.1 no_proxy=localhost,127.0.0.1
export HTTPS_PROXY=http://127.0.0.1:9 HTTP_PROXY=http://127.0.0.1:9 ALL_PROXY=http://127.0.0.1:9
cat >> "$CODEX_HOME/config.toml" <<'CONFIG'
model_catalog_json = "{catalog}"
openai_base_url = "{url}/fixture/v1"
chatgpt_base_url = "{url}/fixture/v1"
[features]
apps = false
enable_request_compression = false
CONFIG
exec codex "$@"
"#,
            home = tmp.path().display(),
            catalog = catalog.display()
        ),
    )?;
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700))?;
    cfg.models.acp_coder.default_workspace = workspace;
    cfg.models.acp_coder.codex_bin = launcher.display().to_string();
    cfg.models.acp_coder.codex_acp_bin = std::env::var("AUMN_CODEX_ACP_TEST_BIN")?;
    cfg.models.acp_coder.timeout_secs = 30;
    let tool = coder_tool(&cfg)?;
    let first = tool
        .call(&mut ToolContext::new(), codex_interactive_args())
        .await?;
    assert_eq!(first["session"]["backend"], "codex_acp");
    assert_eq!(first["session"]["state"], "waiting_input", "{first}");
    let id = first["task_id"].as_str().unwrap();
    let second = tool
        .runtime
        .send_interactive_input(id, "second turn", 30_000, None)
        .await?;
    assert_eq!(
        second.acp_session_id.as_deref(),
        first["session"]["acp_session_id"].as_str()
    );
    assert_eq!(second.turns_completed, 2, "{second:?}");
    assert!(
        second
            .latest_reply
            .as_deref()
            .unwrap()
            .contains("fixture worktree complete")
    );
    tool.runtime.close_interactive(id, 5000, None).await?;
    let requests = state.cli_responses.lock().unwrap();
    let main: Vec<_> = requests
        .iter()
        .filter(|r| r["model"] == "gpt-6.2-sol")
        .collect();
    assert_eq!(main.len(), 2);
    for request in main {
        assert_eq!(request["reasoning"]["effort"], "max");
        assert_eq!(request["service_tier"], "ultrafast");
    }
    Ok(())
}
