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
