use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::Result;
use serde_json::Value as JsonValue;
use tempfile::TempDir;

use aumn_agent::config::AgentConfig;
use aumn_agent::config::manager::ConfigWorkspace;
use aumn_agent::config::term::{KeyEvent, ScriptedTermBackend, display_width};
use aumn_agent::config::tui::{TuiOutcome, run_tui};
use aumn_agent::config::wizard::{WizardOutcome, run_wizard};

fn agent(home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aumn-agent"));
    cmd.env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .current_dir(cwd);
    cmd
}

fn run_ok(cmd: &mut Command) -> Result<String> {
    let out = cmd.output()?;
    anyhow::ensure!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?)
}

fn assert_mode_0600(path: &Path) -> Result<()> {
    let mode = fs::metadata(path)?.permissions().mode() & 0o7777;
    assert_eq!(
        mode,
        0o600,
        "expected 0600 permissions on {}, got {:o}",
        path.display(),
        mode
    );
    Ok(())
}

#[test]
fn non_interactive_pipe_exits_cleanly_with_actionable_chinese_guidance() -> Result<()> {
    let tmp = TempDir::new()?;
    let home = tmp.path().join("home");

    for args in [vec!["config"], vec!["config", "wizard"]] {
        let out = agent(&home, tmp.path()).args(&args).output()?;
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("非交互式终端"), "stderr was: {stderr}");
        assert!(stderr.contains("aumn-agent config show"), "stderr was: {stderr}");
        assert!(stderr.contains("aumn-agent config set"), "stderr was: {stderr}");
        assert!(
            stderr.contains("aumn-agent config wizard"),
            "stderr was: {stderr}"
        );
    }
    Ok(())
}

#[test]
fn cli_set_get_show_unset_preserves_comments_permissions_and_masks_tricky_secrets() -> Result<()> {
    let tmp = TempDir::new()?;
    let home = tmp.path().join("home");
    let root = home.join(".aumn/agent");

    // Initialize profile and inject comments + legacy plaintext token + loose permissions to verify hardening.
    run_ok(agent(&home, tmp.path()).arg("init"))?;

    let agent_toml = root.join("agent.toml");
    let secrets_env = root.join("secrets.env");
    let mcp_toml = root.join("mcp/config.toml");

    fs::write(
        &agent_toml,
        "\
# 顶部用户注释：主配置文件
timezone = \"Asia/Shanghai\" # 行内时区注释

[identity]
# 身份块注释
owner_name = \"aumn\"

[channels.telegram]
enabled = true
bot_token = \"legacy-plaintext-tg-token\"
",
    )?;
    fs::write(
        &secrets_env,
        "\
# 密钥保险箱顶部注释
EXISTING_CUSTOM='keep$literal' # 行内密钥注释

# 底部注释
",
    )?;
    fs::write(
        &mcp_toml,
        "\
# MCP 顶部注释
enabled = true
exposure_mode = \"direct\" # 暴露策略行内注释

[[servers]]
# fixture server 注释
name = \"fixture\"
command = \"/bin/sh\"
cwd = \"helper\"
",
    )?;

    // Intentionally loosen permissions to 0644 to verify `config set` restores 0600.
    for p in [&agent_toml, &secrets_env, &mcp_toml] {
        fs::set_permissions(p, fs::Permissions::from_mode(0o644))?;
    }

    // 1. Tricky secret round-trip via `--stdin` + credential routing (`channels.telegram.bot_token` -> `TELEGRAM_BOT_TOKEN`
    //    and `models.main.api_key` -> `GEMINI_API_KEY`), stripping plaintext `bot_token` from `agent.toml`!
    let tricky_secret = r#"pa$$w0rd!#123 'quoted' "double" \slash"#;
    {
        let mut child = agent(&home, tmp.path())
            .env("w0rd", "SHOULD_NEVER_EXPAND")
            .env("slash", "SHOULD_NEVER_EXPAND")
            .args(["config", "set", "GEMINI_API_KEY", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        writeln!(child.stdin.take().unwrap(), "{tricky_secret}")?;
        let out = child.wait_with_output()?;
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stdout.contains("pa$$w0rd"));
        assert!(!stderr.contains("pa$$w0rd"));
    }

    let tg_secret = "998877:AAH-top-secret-tg-token";
    let set_tg_out = run_ok(agent(&home, tmp.path()).args([
        "config",
        "set",
        "channels.telegram.bot_token",
        tg_secret,
    ]))?;
    assert!(!set_tg_out.contains(tg_secret));
    assert!(set_tg_out.contains("TELEGRAM_BOT_TOKEN"));

    // Plaintext bot_token MUST be removed from agent.toml!
    let updated_agent_toml = fs::read_to_string(&agent_toml)?;
    assert!(!updated_agent_toml.contains("legacy-plaintext-tg-token"));
    assert!(!updated_agent_toml.contains("bot_token"));

    // Set non-secret fields, negative Telegram group chat_id, CJK arrays, enums, aliases, and MCP settings
    run_ok(agent(&home, tmp.path()).args(["config", "set", "timezone", "UTC"]))?;
    run_ok(agent(&home, tmp.path()).args([
        "config",
        "set",
        "channels.telegram.default_chat_id",
        "-100987654321",
    ]))?;
    run_ok(agent(&home, tmp.path()).args([
        "config",
        "set",
        "identity.mention_keywords",
        r#"["@小明", "@全体成员"]"#,
    ]))?;
    run_ok(agent(&home, tmp.path()).args([
        "config",
        "set",
        "channels.telegram.allowed_user_ids",
        "10001, 20002",
    ]))?;
    run_ok(agent(&home, tmp.path()).args([
        "config",
        "set",
        "workspace.main_mode",
        "workspace-write",
    ]))?;
    run_ok(agent(&home, tmp.path()).args([
        "config",
        "set",
        "tracking.default_strategy",
        "periodic_batch",
    ]))?;
    run_ok(agent(&home, tmp.path()).args([
        "config",
        "set",
        "models.advisor.provider",
        "deepseek",
    ]))?;
    run_ok(agent(&home, tmp.path()).args([
        "config",
        "set",
        "models.aliases.fast.provider",
        "gemini",
    ]))?;
    run_ok(agent(&home, tmp.path()).args([
        "config",
        "set",
        "models.aliases.fast.model",
        "gemini-3.8-flash",
    ]))?;
    run_ok(agent(&home, tmp.path()).args(["config", "set", "mcp.exposure_mode", "search"]))?;
    run_ok(agent(&home, tmp.path()).args([
        "config",
        "set",
        "mcp.servers.fixture.resident_tools",
        "search_docs, read_doc",
    ]))?;

    // Verify 0600 permissions on all 3 files!
    for p in [&agent_toml, &secrets_env, &mcp_toml] {
        assert_mode_0600(p)?;
    }

    // Verify all comments & untouched lines were preserved, and `[mcp]` was NEVER written to standard `agent.toml`!
    let agent_raw = fs::read_to_string(&agent_toml)?;
    assert!(agent_raw.contains("# 顶部用户注释：主配置文件"));
    assert!(agent_raw.contains("# 行内时区注释"));
    assert!(agent_raw.contains("# 身份块注释"));
    let parsed_agent_tbl: toml::Table = toml::from_str(&agent_raw)?;
    assert!(!parsed_agent_tbl.contains_key("mcp"));

    let secrets_raw = fs::read_to_string(&secrets_env)?;
    assert!(secrets_raw.contains("# 密钥保险箱顶部注释"));
    assert!(secrets_raw.contains("EXISTING_CUSTOM='keep$literal' # 行内密钥注释"));
    assert!(secrets_raw.contains("# 底部注释"));

    let mcp_raw = fs::read_to_string(&mcp_toml)?;
    assert!(mcp_raw.contains("# MCP 顶部注释"));
    assert!(mcp_raw.contains("# 暴露策略行内注释"));
    assert!(mcp_raw.contains("# fixture server 注释"));
    // Verify `cwd = "helper"` in mcp/config.toml was NOT double-prefixed with `mcp/`!
    assert!(mcp_raw.contains("cwd = \"helper\""));
    assert!(!mcp_raw.contains("mcp/helper"));

    // 2. Verify `get` masks secrets by default and reveals with `--reveal` (even with hostile env vars in parent)
    let masked_get = run_ok(
        agent(&home, tmp.path())
            .env("w0rd", "EXPANDED_BAD")
            .args(["config", "get", "GEMINI_API_KEY"]),
    )?;
    assert_eq!(masked_get.trim(), "********");

    let revealed_get = run_ok(
        agent(&home, tmp.path())
            .env("w0rd", "EXPANDED_BAD")
            .args(["config", "get", "secrets.GEMINI_API_KEY", "--reveal"]),
    )?;
    assert_eq!(revealed_get.trim_end_matches('\n'), tricky_secret);

    assert_eq!(
        run_ok(agent(&home, tmp.path()).args(["config", "get", "timezone"]))?.trim(),
        "UTC"
    );
    assert_eq!(
        run_ok(agent(&home, tmp.path()).args([
            "config",
            "get",
            "channels.telegram.default_chat_id"
        ]))?
        .trim(),
        "-100987654321"
    );
    assert_eq!(
        run_ok(agent(&home, tmp.path()).args(["config", "get", "models.advisor.model"]))?.trim(),
        "deepseek-reasoner"
    );
    assert_eq!(
        run_ok(agent(&home, tmp.path()).args(["config", "get", "models.aliases.fast.model"]))?
            .trim(),
        "gemini-3.8-flash"
    );
    assert_eq!(
        run_ok(agent(&home, tmp.path()).args(["config", "get", "mcp.exposure_mode"]))?.trim(),
        "search"
    );
    assert_eq!(
        run_ok(agent(&home, tmp.path()).args(["config", "get", "mcp.servers.fixture.cwd"]))?
            .trim(),
        "helper"
    );

    // 3. Verify `show` / `list` and `show --json` mask all secrets unless `--reveal-secrets` is explicitly passed,
    //    and report `[env]` shadowing when a process env var overrides a file value!
    let show_plain = run_ok(
        agent(&home, tmp.path())
            .env("TELEGRAM_BOT_TOKEN", "env-override-tg-secret")
            .args(["config", "list"]),
    )?;
    assert!(!show_plain.contains("pa$$w0rd"));
    assert!(!show_plain.contains(tg_secret));
    assert!(!show_plain.contains("env-override-tg-secret"));
    assert!(!show_plain.contains("keep$literal"));
    assert!(show_plain.contains("[agent.toml]"));
    assert!(show_plain.contains("[secrets.env]"));
    assert!(show_plain.contains("[mcp/config.toml]"));
    assert!(show_plain.contains("[env]"));

    let show_json_str = run_ok(
        agent(&home, tmp.path())
            .env("TELEGRAM_BOT_TOKEN", "env-override-tg-secret")
            .args(["config", "show", "--json", "--section", "secrets"]),
    )?;
    assert!(!show_json_str.contains("pa$$w0rd"));
    assert!(!show_json_str.contains(tg_secret));
    assert!(!show_json_str.contains("env-override-tg-secret"));
    let show_json: JsonValue = serde_json::from_str(&show_json_str)?;
    let entries = show_json["entries"].as_array().unwrap();
    let tg_entry = entries
        .iter()
        .find(|e| e["key"] == "secrets.TELEGRAM_BOT_TOKEN")
        .unwrap();
    assert_eq!(tg_entry["value"], "********");
    assert_eq!(tg_entry["source"], "env");
    assert_eq!(tg_entry["shadowed_file_source"], "secrets.env");

    let revealed_json_str = run_ok(agent(&home, tmp.path()).args([
        "config",
        "show",
        "--json",
        "--section",
        "GEMINI_API_KEY",
        "--reveal-secrets",
    ]))?;
    let revealed_json: JsonValue = serde_json::from_str(&revealed_json_str)?;
    assert_eq!(revealed_json["entries"][0]["value"], tricky_secret);

    // 4. Verify `unset` (and alias `reset`) reverts overrides to `[default]`, preserves top-of-file
    //    header comments attached above the removed key, and deletes aliases & secrets!
    run_ok(agent(&home, tmp.path()).args(["config", "reset", "timezone"]))?;
    let tz_json: JsonValue = serde_json::from_str(&run_ok(
        agent(&home, tmp.path()).args(["config", "get", "timezone", "--json"]),
    )?)?;
    assert_eq!(tz_json["value"], "Asia/Shanghai");
    assert_eq!(tz_json["source"], "default");
    let agent_after_reset = fs::read_to_string(&agent_toml)?;
    assert!(
        agent_after_reset.contains("# 顶部用户注释：主配置文件"),
        "top-of-file header comment must survive unsetting the first root key:\n{agent_after_reset}"
    );
    assert!(agent_after_reset.contains("# 身份块注释"));

    run_ok(agent(&home, tmp.path()).args(["config", "unset", "models.aliases.fast"]))?;
    assert!(
        !agent(&home, tmp.path())
            .args(["config", "get", "models.aliases.fast.model"])
            .output()?
            .status
            .success()
    );

    run_ok(agent(&home, tmp.path()).args(["config", "unset", "GEMINI_API_KEY"]))?;
    assert!(
        !agent(&home, tmp.path())
            .args(["config", "get", "GEMINI_API_KEY"])
            .output()?
            .status
            .success()
    );
    Ok(())
}

#[test]
fn validation_gate_rejects_invalid_settings_without_modifying_files_and_explicit_config_stays_isolated()
-> Result<()> {
    let tmp = TempDir::new()?;
    let home = tmp.path().join("isolated-home");
    let custom_dir = tmp.path().join("custom");
    fs::create_dir_all(&custom_dir)?;
    let custom_cfg = custom_dir.join("my_agent.toml");

    // 1. `--config` mode edits `[mcp]` in `custom_cfg` and places secrets in `custom_dir/secrets.env`
    //    without EVER creating `~/.aumn/agent`!
    run_ok(
        agent(&home, tmp.path())
            .arg("--config")
            .arg(&custom_cfg)
            .args(["config", "set", "timezone", "Asia/Tokyo"]),
    )?;
    run_ok(
        agent(&home, tmp.path())
            .arg("--config")
            .arg(&custom_cfg)
            .args(["config", "set", "mcp.exposure_mode", "namespace"]),
    )?;
    assert!(!home.join(".aumn").exists());
    assert!(!custom_dir.join("secrets.env").exists());
    assert_mode_0600(&custom_cfg)?;

    let custom_raw = fs::read_to_string(&custom_cfg)?;
    assert!(custom_raw.contains("[mcp]"));
    assert!(custom_raw.contains("exposure_mode = \"namespace\""));

    run_ok(
        agent(&home, tmp.path())
            .arg("--config")
            .arg(&custom_cfg)
            .args(["config", "set", "secrets.CUSTOM_ISO_KEY", "iso-secret-123"]),
    )?;
    assert!(!home.join(".aumn").exists());
    assert_mode_0600(&custom_dir.join("secrets.env"))?;

    // 2. Reject invalid timezone, invalid cron expression, invalid enum, and incompatible acp_coder backend+sandbox
    //    WITHOUT modifying any file on disk!
    run_ok(
        agent(&home, tmp.path())
            .arg("--config")
            .arg(&custom_cfg)
            .args(["config", "set", "models.acp_coder.sandbox_mode", "read-only"]),
    )?;
    let snapshot_toml = fs::read_to_string(&custom_cfg)?;
    let snapshot_secrets = fs::read_to_string(custom_dir.join("secrets.env"))?;

    let invalid_cases: &[&[&str]] = &[
        &["config", "set", "timezone", "Mars/Olympus_Mons"],
        &[
            "config",
            "set",
            "scheduler.cron_tasks.bad",
            r#"{"cron":"not a cron","timezone":"UTC","prompt":"hi"}"#,
        ],
        &["config", "set", "models.acp_coder.backend", "agy"],
        &["config", "set", "workspace.main_mode", "invalid-mode"],
    ];

    for args in invalid_cases {
        let out = agent(&home, tmp.path())
            .arg("--config")
            .arg(&custom_cfg)
            .args(*args)
            .output()?;
        assert!(
            !out.status.success(),
            "expected failure for args {args:?}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("iso-secret-123"));
        assert_eq!(fs::read_to_string(&custom_cfg)?, snapshot_toml);
        assert_eq!(
            fs::read_to_string(custom_dir.join("secrets.env"))?,
            snapshot_secrets
        );
    }

    assert!(!home.join(".aumn").exists());
    Ok(())
}

#[test]
fn scripted_tui_session_covers_navigation_cjk_search_enums_secrets_validation_and_80_col_safety()
-> Result<()> {
    let tmp = TempDir::new()?;
    let cfg_dir = tmp.path().join("tui_profile");
    fs::create_dir_all(cfg_dir.join("mcp"))?;
    let cfg_path = cfg_dir.join("agent.toml");
    let mcp_path = cfg_dir.join("mcp/config.toml");
    fs::write(
        &cfg_path,
        "# TUI comment preserved\ntimezone = \"Asia/Shanghai\"\n\n[channels.telegram]\nbot_token = \"legacy-plaintext-in-toml\"\n",
    )?;
    fs::write(&mcp_path, "# MCP file comment preserved\nenabled = true\n")?;

    let mut ws = ConfigWorkspace::open_profile_root_with_env(&cfg_dir, BTreeMap::new())?;
    let mut term = ScriptedTermBackend::new(80, 26);

    let super_secret = "sk-tui-never-render-plaintext-999";

    // 1. Navigate to Category 2 ("基础与身份" -> index 1: Down once, Enter),
    //    move down to `identity.mention_keywords` (index 5: 5x Down), press Enter, clear & type CJK keywords!
    term.push_keys([KeyEvent::Down, KeyEvent::Enter]);
    term.push_keys([
        KeyEvent::Down,
        KeyEvent::Down,
        KeyEvent::Down,
        KeyEvent::Down,
        KeyEvent::Down,
        KeyEvent::Enter,
    ]);
    term.push_key(KeyEvent::Ctrl('u'));
    term.type_str("@王小明, @研发全员");
    term.push_keys([KeyEvent::Backspace, KeyEvent::Backspace]);
    term.type_str("团队");
    term.push_key(KeyEvent::Enter);
    // Back to categories
    term.push_key(KeyEvent::Esc);

    // 2. Global search `/` with Chinese query "访问模式" -> edits `workspace.main_mode` enum to `workspace-write`!
    term.push_key(KeyEvent::Char('/'));
    term.type_str("访问模式");
    term.push_keys([KeyEvent::Enter, KeyEvent::Down, KeyEvent::Enter]); // choose `workspace-write`
    term.push_key(KeyEvent::Esc); // exit search

    // 3. Global search `/` by env var "TELEGRAM_BOT_TOKEN" -> enter secret (must NEVER appear in any frame!)
    term.push_key(KeyEvent::Char('/'));
    term.type_str("TELEGRAM_BOT_TOKEN");
    term.push_key(KeyEvent::Enter);
    term.type_str(super_secret);
    term.push_key(KeyEvent::Enter);
    term.push_key(KeyEvent::Esc);

    // 4. Open Category 3 ("主模型、备用与顾问" -> index 2 from cursor 1: Down, Enter),
    //    enable `models.main_fallback` with Space, and add a new model alias `deep`!
    term.push_keys([KeyEvent::Down, KeyEvent::Enter]);
    // Move to `models.main_fallback.enabled` (index 9): 9x Down, Space to toggle ON!
    for _ in 0..9 {
        term.push_key(KeyEvent::Down);
    }
    term.push_key(KeyEvent::Char(' '));
    // Jump to last item `+ 新增模型别名` via Up from top? Or navigate to bottom:
    // After enabling fallback, let's go Esc -> Categories -> `/` search "+ 新增模型别名"!
    term.push_key(KeyEvent::Esc);
    term.push_key(KeyEvent::Char('/'));
    term.type_str("新增模型别名");
    term.push_key(KeyEvent::Enter);
    term.type_str("deep");
    term.push_key(KeyEvent::Enter);
    // Provider picker -> Down twice (`deepseek`), Enter
    term.push_keys([KeyEvent::Down, KeyEvent::Down, KeyEvent::Enter]);
    // Suggested model `deepseek-reasoner` -> Enter
    term.push_key(KeyEvent::Enter);
    term.push_key(KeyEvent::Esc);

    // 5. Search `+ 新增 MCP 服务` and add a `stdio` MCP server `local-docs`
    term.push_key(KeyEvent::Char('/'));
    term.type_str("新增 MCP 服务");
    term.push_key(KeyEvent::Enter);
    term.type_str("local-docs");
    term.push_key(KeyEvent::Enter);
    term.push_key(KeyEvent::Enter); // transport = stdio
    term.type_str("/usr/bin/env");
    term.push_key(KeyEvent::Enter);
    term.type_str("mcp-docs, --readonly");
    term.push_key(KeyEvent::Enter);
    term.push_key(KeyEvent::Esc);

    // 6. Test unsaved-changes quit prompt: press `q`, verify prompt appears, press `n` to stay in editor!
    term.push_key(KeyEvent::Char('q'));
    term.push_key(KeyEvent::Char('n'));

    // 7. Press `s` to open masked diff preview, press `Enter` to validate & save, then `q` to quit cleanly!
    term.push_key(KeyEvent::Char('s'));
    term.push_key(KeyEvent::Enter);
    term.push_key(KeyEvent::Char('q'));

    let outcome = run_tui(&mut ws, &mut term)?;
    assert_eq!(outcome, TuiOutcome::Saved);

    // Verify NO rendered frame ever contained the plaintext secret AND every single line fits within 80 columns!
    assert!(
        term.plain_frames().len() > 20,
        "expected rich multi-step frame history"
    );
    let saw_quit_prompt = term
        .plain_frames()
        .iter()
        .any(|f| f.contains("尚未保存的配置变更"));
    assert!(saw_quit_prompt, "expected dirty quit confirmation frame");
    let saw_diff_preview = term
        .plain_frames()
        .iter()
        .any(|f| f.contains("脱敏变更预览"));
    assert!(saw_diff_preview, "expected masked diff preview frame");

    for (idx, frame) in term.plain_frames().iter().enumerate() {
        assert!(
            !frame.contains(super_secret) && !frame.contains("never-render-plaintext"),
            "plaintext secret leaked in TUI frame #{idx}:\n{frame}"
        );
        for line in frame.lines() {
            let w = display_width(line);
            assert!(
                w <= 80,
                "frame #{idx} line exceeded 80 columns (width={w}): `{line}`"
            );
        }
    }

    // Verify saved files on disk preserve comments, have 0600 permissions, strip legacy plaintext
    // credentials from agent.toml, keep [mcp] out of standard profile agent.toml, and write MCP servers to mcp/config.toml!
    assert_mode_0600(&cfg_path)?;
    assert_mode_0600(&cfg_dir.join("secrets.env"))?;
    assert_mode_0600(&mcp_path)?;
    let saved_toml = fs::read_to_string(&cfg_path)?;
    assert!(saved_toml.contains("# TUI comment preserved"));
    assert!(
        !saved_toml.contains("legacy-plaintext-in-toml") && !saved_toml.contains("bot_token"),
        "TUI credential edit in profile mode must strip legacy plaintext bot_token from agent.toml:\n{saved_toml}"
    );
    let parsed_agent_tbl: toml::Table = toml::from_str(&saved_toml)?;
    assert!(
        !parsed_agent_tbl.contains_key("mcp"),
        "standard profile agent.toml must never contain [mcp]"
    );

    let saved_mcp = fs::read_to_string(&mcp_path)?;
    assert!(saved_mcp.contains("# MCP file comment preserved"));
    let parsed_mcp: aumn_agent::config::McpConfig = toml::from_str(&saved_mcp)?;
    assert_eq!(parsed_mcp.servers.len(), 1);
    assert_eq!(parsed_mcp.servers[0].name, "local-docs");
    assert_eq!(parsed_mcp.servers[0].command, "/usr/bin/env");

    let eff = ws.effective_config()?;
    assert_eq!(
        eff.identity.mention_keywords,
        vec!["@王小明".to_string(), "@研发团队".to_string()]
    );
    assert_eq!(eff.workspace.main_mode.as_str(), "workspace-write");
    assert!(eff.models.main_fallback.is_some());
    assert_eq!(
        eff.models.aliases.get("deep").unwrap().model,
        "deepseek-reasoner"
    );
    assert_eq!(
        eff.channels.telegram.bot_token.as_deref(),
        Some(super_secret)
    );
    assert_eq!(
        ws.secrets_doc().get("TELEGRAM_BOT_TOKEN"),
        Some(super_secret)
    );
    Ok(())
}

#[test]
fn scripted_wizard_session_produces_valid_config_and_never_leaks_secrets() -> Result<()> {
    let tmp = TempDir::new()?;
    let wiz_dir = tmp.path().join("wiz");
    fs::create_dir_all(&wiz_dir)?;
    let cfg_path = wiz_dir.join("agent.toml");

    let mut ws = ConfigWorkspace::open_with_process_env(&cfg_path, BTreeMap::new())?;
    let mut term = ScriptedTermBackend::new(80, 24);

    let main_secret = "AIza-wizard-secret-do-not-echo";
    let tg_secret = "123456:ABC-wizard-tg-secret";
    let hub_secret = "hub-wizard-secret-token";
    let cal_secret = "cal-wizard-secret-token";

    term.push_key(KeyEvent::Enter); // Full setup for legacy configs
    // Step 1.1: Timezone — test invalid timezone rejection first, then valid "Asia/Shanghai"!
    term.push_key(KeyEvent::Ctrl('u'));
    term.type_str("Invalid/Zone");
    term.push_key(KeyEvent::Enter); // rejected inline!
    term.push_key(KeyEvent::Ctrl('u'));
    term.type_str("Asia/Shanghai");
    term.push_key(KeyEvent::Enter);

    // Step 1.2: Owner name
    term.push_key(KeyEvent::Ctrl('u'));
    term.type_str("林舟");
    term.push_key(KeyEvent::Enter);

    // Step 1.3: Mention keywords
    term.push_key(KeyEvent::Ctrl('u'));
    term.type_str("@林舟, @所有人");
    term.push_key(KeyEvent::Enter);

    // Step 2.1: Main provider -> gemini (default selected -> Enter)
    term.push_key(KeyEvent::Enter);
    // Step 2.2: Main model -> keep default gemini-3.8-flash -> Enter
    term.push_key(KeyEvent::Enter);
    // Step 2.3: Main API key -> masked input
    term.type_str(main_secret);
    term.push_key(KeyEvent::Enter);

    // Step 3.1: Fallback enable -> default false -> Down to choose true? Wait: options are [("true", ...), ("false", ...)]
    // Current is false (selected idx 1), Up selects "true", Enter!
    term.push_keys([KeyEvent::Up, KeyEvent::Enter]);
    // Step 3.1a: Fallback provider -> deepseek (idx 0) -> Enter
    term.push_key(KeyEvent::Enter);
    // Step 3.1b: Fallback model -> deepseek-chat -> Enter
    term.push_key(KeyEvent::Enter);
    // Step 3.1c: Fallback API key -> skip (Enter)
    term.push_key(KeyEvent::Enter);

    // Step 3.2: Advisor enable -> keep false -> Enter
    term.push_key(KeyEvent::Enter);

    // Step 4.1: Telegram enable -> default true -> Enter
    term.push_key(KeyEvent::Enter);
    // Step 4.1a: TELEGRAM_BOT_TOKEN -> masked input
    term.type_str(tg_secret);
    term.push_key(KeyEvent::Enter);
    // Step 4.1b: Telegram default_chat_id
    term.type_str("88990011");
    term.push_key(KeyEvent::Enter);
    // Step 4.1c: Telegram allowed_user_ids
    term.type_str("88990011, 77665544");
    term.push_key(KeyEvent::Enter);

    // Step 4.2: OneBot enable -> default false -> Enter
    term.push_key(KeyEvent::Enter);

    term.push_key(KeyEvent::Enter); // Hub enabled
    // Step 5.1: Hub URL -> Enter
    term.push_key(KeyEvent::Enter);
    // Step 5.2: Hub Token -> masked
    term.type_str(hub_secret);
    term.push_key(KeyEvent::Enter);
    term.push_key(KeyEvent::Enter); // Cal enabled
    // Step 5.3: Cal URL -> Enter
    term.push_key(KeyEvent::Enter);
    // Step 5.4: Cal Token -> masked
    term.type_str(cal_secret);
    term.push_key(KeyEvent::Enter);
    term.push_key(KeyEvent::Enter); // Coder enabled
    // Step 5.5: Tavily enable -> set false (Down, Enter)
    term.push_keys([KeyEvent::Down, KeyEvent::Enter]);
    // Step 5.6: Browser enable -> keep false -> Enter
    term.push_key(KeyEvent::Enter);

    // Step 6: Masked diff preview -> Enter to validate & atomically save!
    term.push_key(KeyEvent::Enter);

    let outcome = run_wizard(&mut ws, &mut term)?;
    assert_eq!(outcome, WizardOutcome::Saved);

    // Verify invalid timezone error appeared in rendered frames and NO secret ever appeared in ANY frame!
    assert!(
        term.plain_frames()
            .iter()
            .any(|f| f.contains("无效的 IANA 时区"))
    );
    for (idx, frame) in term.plain_frames().iter().enumerate() {
        for secret in [main_secret, tg_secret, hub_secret, cal_secret] {
            assert!(
                !frame.contains(secret),
                "wizard leaked secret in frame #{idx}:\n{frame}"
            );
        }
        let line_count = frame.split('\n').count();
        assert!(
            line_count <= 24,
            "wizard frame #{idx} exceeded 24 rows (got {line_count}):\n{frame}"
        );
        for line in frame.lines() {
            let w = display_width(line);
            assert!(
                w <= 80,
                "wizard frame #{idx} line exceeded 80 columns (width={w}): `{line}`"
            );
        }
    }

    assert_mode_0600(&cfg_path)?;
    assert_mode_0600(&wiz_dir.join("secrets.env"))?;

    let _ = AgentConfig::load(Some(&cfg_path))?;
    let parsed_on_disk: AgentConfig = toml::from_str(&fs::read_to_string(&cfg_path)?)?;
    assert_eq!(parsed_on_disk.timezone, "Asia/Shanghai");
    assert_eq!(parsed_on_disk.identity.owner_name, "林舟");
    assert_eq!(
        parsed_on_disk.identity.mention_keywords,
        vec!["@林舟".to_string(), "@所有人".to_string()]
    );
    assert_eq!(
        parsed_on_disk.models.main.api_key.as_deref(),
        Some(main_secret),
        "explicit --config wizard must write main api_key to agent.toml"
    );
    assert_eq!(
        parsed_on_disk.channels.telegram.bot_token.as_deref(),
        Some(tg_secret),
        "explicit --config wizard must write telegram bot_token to agent.toml"
    );
    assert_eq!(parsed_on_disk.channels.telegram.default_chat_id, "88990011");
    assert_eq!(
        parsed_on_disk.channels.telegram.allowed_user_ids,
        vec![88990011, 77665544]
    );
    assert!(parsed_on_disk.models.main_fallback.is_some());
    assert!(!parsed_on_disk.tavily.enabled);
    Ok(())
}

#[test]
fn credential_routing_infers_provider_env_keys_and_repeated_mcp_saves_never_double_prefix_cwd()
-> Result<()> {
    let tmp = TempDir::new()?;
    let home = tmp.path().join("home");
    let root = home.join(".aumn/agent");

    // First invocation without pre-existing `init` must auto-initialize standard profile!
    run_ok(agent(&home, tmp.path()).args(["config", "set", "models.main.api_key", "gem-key-1"]))?;
    assert_eq!(
        run_ok(agent(&home, tmp.path()).args(["config", "get", "GEMINI_API_KEY", "--reveal"]))?
            .trim(),
        "gem-key-1"
    );

    // Switch main provider to deepseek -> models.main.api_key routes to DEEPSEEK_API_KEY
    run_ok(agent(&home, tmp.path()).args(["config", "set", "models.main.provider", "deepseek"]))?;
    run_ok(agent(&home, tmp.path()).args(["config", "set", "models.main.api_key", "ds-key-2"]))?;
    assert_eq!(
        run_ok(agent(&home, tmp.path()).args(["config", "get", "DEEPSEEK_API_KEY", "--reveal"]))?
            .trim(),
        "ds-key-2"
    );

    // Switch main provider to openai -> models.main.api_key routes to OPENAI_API_KEY
    run_ok(agent(&home, tmp.path()).args(["config", "set", "models.main.provider", "openai"]))?;
    run_ok(agent(&home, tmp.path()).args(["config", "set", "models.main.api_key", "oa-key-3"]))?;
    assert_eq!(
        run_ok(agent(&home, tmp.path()).args(["config", "get", "OPENAI_API_KEY", "--reveal"]))?
            .trim(),
        "oa-key-3"
    );

    // Switch main provider to codex_oauth -> models.main.api_key is rejected with auth login hint without echoing secret
    run_ok(
        agent(&home, tmp.path()).args(["config", "set", "models.main.provider", "codex_oauth"]),
    )?;
    let bad_oauth_key = agent(&home, tmp.path())
        .args(["config", "set", "models.main.api_key", "do-not-echo-me"])
        .output()?;
    assert!(!bad_oauth_key.status.success());
    let stderr = String::from_utf8_lossy(&bad_oauth_key.stderr);
    assert!(stderr.contains("auth login"));
    assert!(!stderr.contains("do-not-echo-me"));

    // Route tavily.api_key, hub.token, cal.token, channels.onebot.access_token to secrets.env
    for (field, env_key, val) in [
        ("tavily.api_key", "TAVILY_API_KEY", "tvly-secret-1"),
        ("hub.token", "AUMN_HUB_TOKEN", "hub-secret-2"),
        ("cal.token", "AUMN_CAL_AGENT_TOKEN", "cal-secret-3"),
        (
            "channels.onebot.access_token",
            "ONEBOT_ACCESS_TOKEN",
            "ob-secret-4",
        ),
    ] {
        let out = run_ok(agent(&home, tmp.path()).args(["config", "set", field, val]))?;
        assert!(!out.contains(val));
        assert_eq!(
            run_ok(agent(&home, tmp.path()).args(["config", "get", env_key, "--reveal"]))?.trim(),
            val
        );
    }
    let agent_raw = fs::read_to_string(root.join("agent.toml"))?;
    for val in [
        "gem-key-1",
        "ds-key-2",
        "oa-key-3",
        "tvly-secret-1",
        "hub-secret-2",
        "cal-secret-3",
        "ob-secret-4",
    ] {
        assert!(!agent_raw.contains(val));
    }

    // Repeated MCP server edits in standard profile MUST keep relative stdio `cwd` clean (`sub-helper`),
    // never double-prefixing `mcp/`!
    run_ok(agent(&home, tmp.path()).args([
        "config",
        "set",
        "mcp.servers.my_stdio.command",
        "/bin/echo",
    ]))?;
    run_ok(agent(&home, tmp.path()).args([
        "config",
        "set",
        "mcp.servers.my_stdio.cwd",
        "sub-helper",
    ]))?;
    run_ok(agent(&home, tmp.path()).args(["config", "set", "mcp.connect_timeout_secs", "20"]))?;
    run_ok(agent(&home, tmp.path()).args(["config", "set", "mcp.call_timeout_secs", "90"]))?;

    let mcp_raw = fs::read_to_string(root.join("mcp/config.toml"))?;
    assert!(mcp_raw.contains("cwd = \"sub-helper\""));
    assert!(!mcp_raw.contains("mcp/sub-helper"));
    assert_eq!(
        run_ok(agent(&home, tmp.path()).args(["config", "get", "mcp.servers.my_stdio.cwd"]))?
            .trim(),
        "sub-helper"
    );
    Ok(())
}

#[test]
fn tui_recovers_from_validation_error_in_editor_and_supports_cron_custom_secrets_and_unset()
-> Result<()> {
    let tmp = TempDir::new()?;
    let cfg_dir = tmp.path().join("tui_recovery");
    fs::create_dir_all(&cfg_dir)?;
    let cfg_path = cfg_dir.join("agent.toml");
    fs::write(&cfg_path, "timezone = \"UTC\"\n")?;

    let mut ws = ConfigWorkspace::open_with_process_env(&cfg_path, BTreeMap::new())?;
    let mut term = ScriptedTermBackend::new(96, 28);

    let custom_secret_val = "ghp_custom_vault_secret_777";

    // 1. Search `acp_coder.sandbox_mode` -> set `read-only` (Down twice, Enter)
    term.push_key(KeyEvent::Char('/'));
    term.type_str("acp_coder.sandbox_mode");
    term.push_keys([
        KeyEvent::Enter,
        KeyEvent::Down,
        KeyEvent::Down,
        KeyEvent::Enter,
        KeyEvent::Esc,
    ]);

    // 2. Search `acp_coder.backend` -> set `agy` (Down once, Enter) -> incompatible with `read-only`!
    term.push_key(KeyEvent::Char('/'));
    term.type_str("acp_coder.backend");
    term.push_keys([KeyEvent::Enter, KeyEvent::Down, KeyEvent::Enter, KeyEvent::Esc]);

    // 3. Attempt save (`s` -> `Enter`) -> MUST fail validation gate without crashing or exiting TUI!
    term.push_keys([KeyEvent::Char('s'), KeyEvent::Enter]);

    // 4. Fix `acp_coder.sandbox_mode` in-place to `workspace-write`!
    term.push_key(KeyEvent::Char('/'));
    term.type_str("acp_coder.sandbox_mode");
    term.push_keys([KeyEvent::Enter, KeyEvent::Up, KeyEvent::Enter, KeyEvent::Esc]);

    // 5. Add a cron task via `+ 新增定时任务`
    term.push_key(KeyEvent::Char('/'));
    term.type_str("新增定时任务");
    term.push_key(KeyEvent::Enter);
    term.type_str("morning-sync");
    term.push_key(KeyEvent::Enter);
    term.push_key(KeyEvent::Ctrl('u'));
    term.type_str("30 8 * * 1-5");
    term.push_key(KeyEvent::Enter);
    term.push_key(KeyEvent::Enter); // keep default timezone UTC
    term.type_str("汇总今日重点邮件与日程冲突");
    term.push_key(KeyEvent::Enter);
    term.push_key(KeyEvent::Esc);

    // 6. Add a custom secret via `+ 新增自定义密钥`
    term.push_key(KeyEvent::Char('/'));
    term.type_str("新增自定义密钥");
    term.push_key(KeyEvent::Enter);
    term.type_str("GITHUB_MCP_TOKEN");
    term.push_key(KeyEvent::Enter);
    term.type_str(custom_secret_val);
    term.push_key(KeyEvent::Enter);
    term.push_key(KeyEvent::Esc);

    // 7. Open Category 2 ("基础与身份" -> Down, Enter) -> `timezone` is selected -> press `u` to reset `timezone` to default (`Asia/Shanghai`)!
    term.push_keys([
        KeyEvent::Down,
        KeyEvent::Enter,
        KeyEvent::Char('u'),
        KeyEvent::Esc,
    ]);

    // 8. Save (`s` -> `Enter`) and quit (`q`)!
    term.push_keys([KeyEvent::Char('s'), KeyEvent::Enter, KeyEvent::Char('q')]);

    let outcome = run_tui(&mut ws, &mut term)?;
    assert_eq!(outcome, TuiOutcome::Saved);

    assert!(
        term.plain_frames()
            .iter()
            .any(|f| f.contains("保存校验未通过")),
        "expected validation failure banner before fixing sandbox_mode"
    );
    for frame in term.plain_frames() {
        assert!(!frame.contains(custom_secret_val));
    }

    let loaded = AgentConfig::load(Some(&cfg_path))?;
    assert_eq!(loaded.timezone, "Asia/Shanghai");
    assert_eq!(loaded.models.acp_coder.sandbox_mode, "workspace-write");
    assert_eq!(loaded.scheduler.cron_tasks.len(), 1);
    assert_eq!(loaded.scheduler.cron_tasks[0].id, "morning-sync");
    assert_eq!(loaded.scheduler.cron_tasks[0].cron, "30 8 * * 1-5");
    assert_eq!(
        ws.secrets_doc().get("GITHUB_MCP_TOKEN"),
        Some(custom_secret_val)
    );
    Ok(())
}

#[test]
fn real_pty_end_to_end_exercises_raw_tty_backend_csi_arrows_utf8_and_hidden_prompt() -> Result<()> {
    use std::os::fd::FromRawFd;
    use std::time::{Duration, Instant};

    fn open_pty_pair() -> Result<(fs::File, fs::File)> {
        let mut master: libc::c_int = -1;
        let mut slave: libc::c_int = -1;
        let mut ws = libc::winsize {
            ws_row: 28,
            ws_col: 90,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ws,
            )
        };
        anyhow::ensure!(rc == 0, "openpty failed: {}", std::io::Error::last_os_error());
        let master_file = unsafe { fs::File::from_raw_fd(master) };
        let slave_file = unsafe { fs::File::from_raw_fd(slave) };
        Ok((master_file, slave_file))
    }

    fn wait_for_pty_substr(
        master: &mut fs::File,
        captured: &mut Vec<u8>,
        needle: &str,
        timeout: Duration,
    ) -> Result<()> {
        use std::os::fd::AsRawFd;
        let fd = master.as_raw_fd();
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 4096];
        loop {
            loop {
                let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    captured.extend_from_slice(&buf[..n as usize]);
                } else {
                    break;
                }
            }
            if String::from_utf8_lossy(captured).contains(needle) {
                return Ok(());
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "timed out waiting for `{needle}` on PTY; got so far:\n{}",
                String::from_utf8_lossy(captured)
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn drain_pty_until_exit(
        master: &mut fs::File,
        mut captured: Vec<u8>,
        mut child: std::process::Child,
        timeout: Duration,
    ) -> Result<(std::process::ExitStatus, String)> {
        use std::os::fd::AsRawFd;
        let fd = master.as_raw_fd();
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 4096];
        let status = loop {
            loop {
                let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    captured.extend_from_slice(&buf[..n as usize]);
                } else {
                    break;
                }
            }
            if let Some(st) = child.try_wait()? {
                loop {
                    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if n > 0 {
                        captured.extend_from_slice(&buf[..n as usize]);
                    } else {
                        break;
                    }
                }
                break st;
            }
            anyhow::ensure!(Instant::now() < deadline, "PTY child timed out");
            std::thread::sleep(Duration::from_millis(15));
        };
        Ok((status, String::from_utf8_lossy(&captured).into_owned()))
    }

    let tmp = TempDir::new()?;
    let home = tmp.path().join("pty-home");
    let custom_dir = tmp.path().join("pty-cfg");
    fs::create_dir_all(&custom_dir)?;
    let custom_cfg = custom_dir.join("agent.toml");

    // 1. Test `config set --prompt` over real PTY: secret MUST NOT be echoed back on the TTY!
    {
        let (mut master, slave) = open_pty_pair()?;
        let slave_in = slave.try_clone()?;
        let slave_out = slave.try_clone()?;
        let child = agent(&home, tmp.path())
            .arg("--config")
            .arg(&custom_cfg)
            .args(["config", "set", "secrets.PTY_SECRET_TOKEN", "--prompt"])
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave))
            .spawn()?;

        let mut captured = Vec::new();
        wait_for_pty_substr(
            &mut master,
            &mut captured,
            "请输入",
            Duration::from_secs(8),
        )?;
        master.write_all(b"pty-hidden-secret-value-42\n")?;
        master.flush()?;

        let (status, pty_out) =
            drain_pty_until_exit(&mut master, captured, child, Duration::from_secs(8))?;
        assert!(status.success(), "PTY --prompt failed:\n{pty_out}");
        assert!(
            !pty_out.contains("pty-hidden-secret-value-42"),
            "hidden prompt echoed secret onto PTY:\n{pty_out}"
        );
    }

    assert_eq!(
        run_ok(
            agent(&home, tmp.path())
                .arg("--config")
                .arg(&custom_cfg)
                .args(["config", "get", "secrets.PTY_SECRET_TOKEN", "--reveal"])
        )?
        .trim(),
        "pty-hidden-secret-value-42"
    );

    // 2. Test full `aumn-agent config` interactive TUI over real PTY using raw ANSI CSI arrow sequence `\x1b[B`,
    //    multi-byte UTF-8 Chinese characters, masked diff preview `s`, save `\r`, and quit `q`!
    {
        let (mut master, slave) = open_pty_pair()?;
        let slave_in = slave.try_clone()?;
        let slave_out = slave.try_clone()?;
        let child = agent(&home, tmp.path())
            .arg("--config")
            .arg(&custom_cfg)
            .arg("config")
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave))
            .spawn()?;

        let mut captured = Vec::new();
        wait_for_pty_substr(
            &mut master,
            &mut captured,
            "配置中心",
            Duration::from_secs(8),
        )?;
        // Send `/` search -> "owner_name" -> Enter -> Wait for edit modal -> Ctrl-U -> UTF-8 "测试主人" -> Enter
        master.write_all(b"/owner_name\r")?;
        master.flush()?;
        wait_for_pty_substr(
            &mut master,
            &mut captured,
            "编辑配置项",
            Duration::from_secs(5),
        )?;
        master.write_all("\x15测试主人\r".as_bytes())?;
        master.flush()?;
        wait_for_pty_substr(
            &mut master,
            &mut captured,
            "已暂存",
            Duration::from_secs(5),
        )?;
        // Standalone ESC (wait >35ms poll window so RawTtyBackend classifies it as KeyEvent::Esc!)
        master.write_all(b"\x1b")?;
        master.flush()?;
        std::thread::sleep(Duration::from_millis(60));
        // Move down with CSI arrow `\x1b[B`, then press `s` -> `\r` -> `q`
        master.write_all(b"\x1b[Bs\rq")?;
        master.flush()?;

        let (status, pty_out) =
            drain_pty_until_exit(&mut master, captured, child, Duration::from_secs(8))?;
        assert!(status.success(), "PTY TUI exited non-zero:\n{pty_out}");
        // Verify alternate screen enter & clean exit restoration sequences were emitted!
        assert!(pty_out.contains("\x1b[?1049h"));
        assert!(pty_out.contains("\x1b[?1049l"));
        assert!(!pty_out.contains("pty-hidden-secret-value-42"));
    }

    let loaded = AgentConfig::load(Some(&custom_cfg))?;
    assert_eq!(loaded.identity.owner_name, "测试主人");
    assert!(!home.join(".aumn").exists());

    // 3. Test pressing Ctrl-C (`\x03`) during `config set --prompt` over a real PTY:
    //    MUST NOT leave ECHO disabled on the slave TTY and MUST NOT modify disk!
    {
        use std::os::fd::AsRawFd;
        let (mut master, slave) = open_pty_pair()?;
        let slave_check = slave.try_clone()?;
        let slave_in = slave.try_clone()?;
        let slave_out = slave.try_clone()?;
        let child = agent(&home, tmp.path())
            .arg("--config")
            .arg(&custom_cfg)
            .args(["config", "set", "secrets.ABORTED_SECRET", "--prompt"])
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave))
            .spawn()?;

        let mut captured = Vec::new();
        wait_for_pty_substr(
            &mut master,
            &mut captured,
            "请输入",
            Duration::from_secs(8),
        )?;
        // Type partial secret + arrow key escape + Ctrl-C (`\x03`)!
        master.write_all(b"partial-do-not-save\x1b[D\x03")?;
        master.flush()?;

        let (status, pty_out) =
            drain_pty_until_exit(&mut master, captured, child, Duration::from_secs(8))?;
        assert!(!status.success(), "Ctrl-C during --prompt should exit non-zero");
        assert!(
            !pty_out.contains("partial-do-not-save"),
            "partial secret must not echo onto PTY:\n{pty_out}"
        );

        let mut after_termios: libc::termios = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::tcgetattr(slave_check.as_raw_fd(), &mut after_termios) };
        assert_eq!(rc, 0, "tcgetattr on slave PTY failed");
        assert_ne!(
            after_termios.c_lflag & libc::ECHO,
            0,
            "Ctrl-C during --prompt left slave terminal without ECHO!"
        );
    }

    assert!(
        !agent(&home, tmp.path())
            .arg("--config")
            .arg(&custom_cfg)
            .args(["config", "get", "secrets.ABORTED_SECRET"])
            .output()?
            .status
            .success(),
        "aborted --prompt must not persist ABORTED_SECRET"
    );
    Ok(())
}

#[test]
fn mcp_headers_and_env_secrets_never_leak_in_diff_preview_or_get_clobbered_by_tui_edits()
-> Result<()> {
    let tmp = TempDir::new()?;
    let profile_dir = tmp.path().join("mcp_secret_profile");
    fs::create_dir_all(profile_dir.join("mcp"))?;

    let bearer_secret = "Bearer sk-live-mcp-header-secret-9000";
    let cookie_secret = "sid=cookie-super-secret-value";
    let db_pass_secret = "pg-db-pass-secret-777";

    let mut ws = ConfigWorkspace::open_profile_root_with_env(&profile_dir, BTreeMap::new())?;
    ws.set_key("mcp.servers.remote_api.transport", "streamable_http")?;
    ws.set_key("mcp.servers.remote_api.url", "https://mcp.example.com/v1")?;
    let hdr_out = ws.set_key(
        "mcp.servers.remote_api.headers.Authorization",
        bearer_secret,
    )?;
    assert!(
        hdr_out.secret,
        "setting sensitive Authorization header must mark SetOutcome.secret = true"
    );
    let cookie_out = ws.set_key("mcp.servers.remote_api.headers.Cookie", cookie_secret)?;
    assert!(
        cookie_out.secret,
        "setting Cookie header must mark SetOutcome.secret = true"
    );

    ws.set_key("mcp.servers.local_db.transport", "stdio")?;
    ws.set_key("mcp.servers.local_db.command", "/usr/bin/env")?;
    let env_out = ws.set_key("mcp.servers.local_db.env.DB_PASS", db_pass_secret)?;
    assert!(
        env_out.secret,
        "setting DB_PASS env must mark SetOutcome.secret = true"
    );

    // 1. Masked diff preview BEFORE saving must NEVER contain any plaintext header/env secret!
    let diffs = ws.masked_diff_groups()?;
    let diff_dump = format!("{diffs:?}");
    for secret in [
        "sk-live-mcp-header-secret-9000",
        cookie_secret,
        db_pass_secret,
    ] {
        assert!(
            !diff_dump.contains(secret),
            "masked_diff_groups leaked MCP secret `{secret}`:\n{diff_dump}"
        );
    }
    ws.save()?;

    // 2. Open TUI, edit `MCP [remote_api] 请求头 (headers)` whose initial buffer shows `"********"`
    //    for masked headers, add `"X-Client":"aumn"`, preview diff (`s`), and save (`Enter`)!
    //    Existing secrets MUST NOT be overwritten on disk with literal `"********"`!
    let mut ws2 = ConfigWorkspace::open_profile_root_with_env(&profile_dir, BTreeMap::new())?;
    let mut term = ScriptedTermBackend::new(80, 24);
    term.push_key(KeyEvent::Char('/'));
    term.type_str("remote_api.headers");
    term.push_key(KeyEvent::Enter);
    // Replace buffer with JSON keeping Authorization & Cookie as "********" while adding X-Client!
    term.push_key(KeyEvent::Ctrl('u'));
    term.type_str(
        r#"{"Authorization":"********","Cookie":"********","X-Client":"aumn-agent"}"#,
    );
    term.push_key(KeyEvent::Enter);
    term.push_key(KeyEvent::Esc);
    term.push_keys([KeyEvent::Char('s'), KeyEvent::Enter, KeyEvent::Char('q')]);

    let outcome = run_tui(&mut ws2, &mut term)?;
    assert_eq!(outcome, TuiOutcome::Saved);

    for (idx, frame) in term.plain_frames().iter().enumerate() {
        for secret in [
            "sk-live-mcp-header-secret-9000",
            cookie_secret,
            db_pass_secret,
        ] {
            assert!(
                !frame.contains(secret),
                "TUI frame #{idx} leaked MCP secret `{secret}`:\n{frame}"
            );
        }
    }

    let (_, saved_mcp) = ws2.raw_configs()?;
    let remote = saved_mcp
        .servers
        .iter()
        .find(|s| s.name == "remote_api")
        .unwrap();
    assert_eq!(
        remote.headers.get("Authorization").map(String::as_str),
        Some(bearer_secret),
        "editing headers in TUI must preserve existing masked Authorization secret instead of overwriting with ********"
    );
    assert_eq!(
        remote.headers.get("Cookie").map(String::as_str),
        Some(cookie_secret),
        "editing headers in TUI must preserve existing masked Cookie secret"
    );
    assert_eq!(
        remote.headers.get("X-Client").map(String::as_str),
        Some("aumn-agent")
    );
    Ok(())
}

#[test]
fn explicit_config_tui_writes_credentials_to_toml_and_supports_mcp_rules_crud() -> Result<()> {
    let tmp = TempDir::new()?;
    let custom_dir = tmp.path().join("explicit_tui");
    fs::create_dir_all(&custom_dir)?;
    let custom_cfg = custom_dir.join("custom.toml");

    let tg_tok = "777888:XYZ-explicit-config-tg-tok";
    let mut ws = ConfigWorkspace::open_with_process_env(&custom_cfg, BTreeMap::new())?;
    let mut term = ScriptedTermBackend::new(80, 24);

    // 1. Edit `channels.telegram.bot_token` in Category 5 (via search `telegram.bot_token`)
    term.push_key(KeyEvent::Char('/'));
    term.type_str("telegram.bot_token");
    term.push_key(KeyEvent::Enter);
    term.type_str(tg_tok);
    term.push_key(KeyEvent::Enter);
    term.push_key(KeyEvent::Esc);

    // 2. Add an MCP approval rule via `+ 新增 MCP 审批规则`
    term.push_key(KeyEvent::Char('/'));
    term.type_str("新增 MCP 审批规则");
    term.push_key(KeyEvent::Enter);
    term.push_key(KeyEvent::Enter); // server = "*"
    term.push_key(KeyEvent::Ctrl('u'));
    term.type_str("read_*");
    term.push_key(KeyEvent::Enter);
    term.push_key(KeyEvent::Enter); // action = "allow"
    term.push_key(KeyEvent::Esc);

    // 3. Save & quit
    term.push_keys([KeyEvent::Char('s'), KeyEvent::Enter, KeyEvent::Char('q')]);
    let outcome = run_tui(&mut ws, &mut term)?;
    assert_eq!(outcome, TuiOutcome::Saved);

    for frame in term.plain_frames() {
        assert!(!frame.contains(tg_tok));
    }

    // In explicit `--config` mode, `custom.toml` on disk (and a clean-env `aumn-agent --config` subprocess)
    // MUST load `bot_token` AND `mcp.rules`!
    let _ = AgentConfig::load(Some(&custom_cfg))?;
    let parsed_on_disk: AgentConfig = toml::from_str(&fs::read_to_string(&custom_cfg)?)?;
    assert_eq!(
        parsed_on_disk.channels.telegram.bot_token.as_deref(),
        Some(tg_tok),
        "AgentConfig on explicit --config must receive bot_token set in TUI Category 5"
    );
    assert_eq!(parsed_on_disk.mcp.rules.len(), 1);
    assert_eq!(parsed_on_disk.mcp.rules[0].server, "*");
    assert_eq!(parsed_on_disk.mcp.rules[0].tool_glob, "read_*");
    assert_eq!(
        run_ok(
            agent(&tmp.path().join("iso_home"), tmp.path())
                .arg("--config")
                .arg(&custom_cfg)
                .args(["config", "get", "channels.telegram.bot_token", "--reveal"])
        )?
        .trim(),
        tg_tok
    );
    assert!(
        !custom_dir.join("secrets.env").exists(),
        "explicit --config mode should not create secrets.env when no secrets.* env entry was edited"
    );
    Ok(())
}

#[test]
fn inline_tables_duplicate_env_precedence_optimistic_concurrency_and_small_terminal_safety()
-> Result<()> {
    let tmp = TempDir::new()?;
    let home = tmp.path().join("home");
    let root = home.join(".aumn/agent");
    run_ok(agent(&home, tmp.path()).arg("init"))?;

    // 1. Hand-crafted TOML with inline table containing plaintext `bot_token` + multi-line cron prompt
    //    + comma-containing mention keyword, plus duplicate keys in `secrets.env`!
    fs::write(
        root.join("agent.toml"),
        "\
# Top file comment before only root key
timezone = \"UTC\"
identity = { owner_name = \"aumn\", mention_keywords = [\"hello, world\", \"@aumn\"] }
channels = { telegram = { enabled = true, bot_token = \"inline-legacy-secret\" } }

[[scheduler.cron_tasks]]
id = \"multi\"
cron = \"0 9 * * *\"
timezone = \"UTC\"
prompt = \"\"\"第一行指令
第二行\t带制表符\"\"\"
",
    )?;
    fs::write(
        root.join("secrets.env"),
        "\
GEMINI_API_KEY=first_effective_key
GEMINI_API_KEY=second_shadowed_duplicate
EMPTY_FIRST=
EMPTY_FIRST=non_empty_second
QUOTED_COMMENT=\"val1\"#tight_comment
",
    )?;

    // Verify duplicate env key precedence matches `load_profile_environment()` (first non-empty wins)!
    assert_eq!(
        run_ok(agent(&home, tmp.path()).args(["config", "get", "GEMINI_API_KEY", "--reveal"]))?
            .trim(),
        "first_effective_key"
    );
    assert_eq!(
        run_ok(agent(&home, tmp.path()).args(["config", "get", "EMPTY_FIRST", "--reveal"]))?
            .trim(),
        "non_empty_second"
    );

    // Updating QUOTED_COMMENT preserves `#tight_comment` even without space before `#`!
    run_ok(agent(&home, tmp.path()).args(["config", "set", "QUOTED_COMMENT", "val2"]))?;
    let sec_text = fs::read_to_string(root.join("secrets.env"))?;
    assert!(
        sec_text.contains("#tight_comment"),
        "inline comment immediately after quote should be preserved:\n{sec_text}"
    );

    // Routing `channels.telegram.bot_token` MUST strip `bot_token` even from an inline table!
    run_ok(agent(&home, tmp.path()).args([
        "config",
        "set",
        "channels.telegram.bot_token",
        "new-routed-tg-secret",
    ]))?;
    let toml_after_route = fs::read_to_string(root.join("agent.toml"))?;
    assert!(
        !toml_after_route.contains("inline-legacy-secret")
            && !toml_after_route.contains("bot_token"),
        "plaintext bot_token inside inline table must be stripped:\n{toml_after_route}"
    );

    // 2. Optimistic compare-on-save: concurrent external modification to `agent.toml` while
    //    `ConfigWorkspace` is open MUST be detected and rejected without clobbering external edit!
    {
        let mut stale_ws = ConfigWorkspace::open_profile_root_with_env(&root, BTreeMap::new())?;
        stale_ws.set_key("identity.owner_name", "stale-writer")?;
        // Simulate concurrent `telegram pair` modifying `agent.toml` on disk
        let external_edit = format!("{toml_after_route}\n# concurrent external pairing note\n");
        fs::write(root.join("agent.toml"), &external_edit)?;
        let err = stale_ws
            .save()
            .expect_err("expected optimistic concurrency failure");
        assert!(
            err.to_string().contains("已被其他进程修改"),
            "unexpected error: {err}"
        );
        assert_eq!(fs::read_to_string(root.join("agent.toml"))?, external_edit);
    }

    // 3. Reject `codex_auth_path = "~/.codex/auth.json"` and URL with embedded credentials (without echoing password)!
    {
        let bad_auth = agent(&home, tmp.path())
            .args([
                "config",
                "set",
                "models.worker.codex_auth_path",
                "~/.codex/auth.json",
            ])
            .output()?;
        assert!(!bad_auth.status.success());

        let bad_url = agent(&home, tmp.path())
            .args([
                "config",
                "set",
                "hub.http_base_url",
                "https://user:url-secret-pass-999@example.com",
            ])
            .output()?;
        assert!(!bad_url.status.success());
        let stderr = String::from_utf8_lossy(&bad_url.stderr);
        assert!(
            !stderr.contains("url-secret-pass-999"),
            "URL userinfo password leaked in error: {stderr}"
        );
    }

    // 4. Ultra-small resized terminal (`28x9`, below `40x14`) + multi-line cron prompt + comma-in-keyword
    //    in BOTH TUI and Wizard: every rendered frame MUST fit `<= 28` cols and `<= 9` rows,
    //    and Wizard switching from `deepseek` (`https://api.deepseek.com`) to `gemini` resets `api_base_url`
    //    without baking transient process env `AUMN_HUB_URL` into `agent.toml`!
    {
        let mut proc_env = BTreeMap::new();
        proc_env.insert(
            "AUMN_HUB_URL".into(),
            "http://127.0.0.1:19999".into(),
        );
        let mut ws = ConfigWorkspace::open_profile_root_with_env(&root, proc_env)?;
        ws.set_key("models.main.provider", "deepseek")?;
        ws.set_key("models.main.api_base_url", "https://api.deepseek.com")?;
        ws.save()?;

        let mut term = ScriptedTermBackend::new(28, 9);
        // Open Category 8 (cron tasks with multi-line prompt), open Category 2 (comma keyword), preview diff, quit
        term.push_keys([
            KeyEvent::Down,
            KeyEvent::Enter,
            KeyEvent::Esc,
            KeyEvent::Char('/'),
        ]);
        term.type_str("multi");
        term.push_keys([KeyEvent::Esc, KeyEvent::Char('s'), KeyEvent::Esc, KeyEvent::Char('q')]);
        let outcome = run_tui(&mut ws, &mut term)?;
        assert_eq!(outcome, TuiOutcome::Quit);

        for (idx, frame) in term.plain_frames().iter().enumerate() {
            let row_count = frame.split('\n').count();
            assert!(
                row_count <= 9,
                "28x9 TUI frame #{idx} exceeded 9 rows (got {row_count}):\n{frame}"
            );
            for line in frame.lines() {
                let w = display_width(line);
                assert!(
                    w <= 28,
                    "28x9 TUI frame #{idx} line exceeded 28 cols (width={w}): `{line}`"
                );
            }
        }

        // Now run Wizard on 28x9 terminal switching `models.main.provider` from `deepseek` back to `gemini`:
        let mut wiz_term = ScriptedTermBackend::new(28, 9);
        wiz_term.push_key(KeyEvent::Enter); // Full setup
        // 1.1 timezone, 1.2 owner, 1.3 mention_keywords (contains `"hello, world"`!)
        wiz_term.push_keys([KeyEvent::Enter, KeyEvent::Enter, KeyEvent::Enter]);
        // 2.1 main provider: currently `deepseek` (idx 2) -> Up twice selects `gemini` (idx 0), Enter!
        wiz_term.push_keys([KeyEvent::Up, KeyEvent::Up, KeyEvent::Enter]);
        // 2.2 main model -> Enter (`gemini-3.8-flash`), 2.3 main key -> Enter
        wiz_term.push_keys([KeyEvent::Enter, KeyEvent::Enter]);
        // 3.1 fallback (false -> Enter), 3.2 advisor (false -> Enter)
        wiz_term.push_keys([KeyEvent::Enter, KeyEvent::Enter]);
        // 4.1 telegram (true -> Enter), token -> Enter, chat_id -> Enter, allowed_users -> Enter
        wiz_term.push_keys([
            KeyEvent::Enter,
            KeyEvent::Enter,
            KeyEvent::Enter,
            KeyEvent::Enter,
        ]);
        // 4.2 onebot (false -> Enter)
        wiz_term.push_key(KeyEvent::Enter);
        wiz_term.push_keys([KeyEvent::Enter, KeyEvent::Enter, KeyEvent::Enter]); // Hub, Cal, coder switches
        // 5.1 hub url -> Enter, 5.2 hub token -> Enter, 5.3 cal url -> Enter, 5.4 cal token -> Enter
        wiz_term.push_keys([
            KeyEvent::Enter,
            KeyEvent::Enter,
            KeyEvent::Enter,
            KeyEvent::Enter,
        ]);
        // 5.5 tavily (true -> Enter), tavily key -> Enter, 5.6 browser (false -> Enter)
        wiz_term.push_keys([KeyEvent::Enter, KeyEvent::Enter, KeyEvent::Enter]);
        // 6. Preview & save -> Enter!
        wiz_term.push_key(KeyEvent::Enter);

        let wiz_outcome = run_wizard(&mut ws, &mut wiz_term)?;
        assert_eq!(wiz_outcome, WizardOutcome::Saved);

        for (idx, frame) in wiz_term.plain_frames().iter().enumerate() {
            let row_count = frame.split('\n').count();
            assert!(
                row_count <= 9,
                "28x9 Wizard frame #{idx} exceeded 9 rows (got {row_count}):\n{frame}"
            );
            for line in frame.lines() {
                let w = display_width(line);
                assert!(
                    w <= 28,
                    "28x9 Wizard frame #{idx} line exceeded 28 cols (width={w}): `{line}`"
                );
            }
        }

        let (raw_after_wiz, _) = ws.raw_configs()?;
        assert_eq!(raw_after_wiz.models.main.provider, "gemini");
        assert_eq!(
            raw_after_wiz.models.main.api_base_url,
            "https://generativelanguage.googleapis.com",
            "switching provider from deepseek to gemini in wizard must reset stale api.deepseek.com base URL"
        );
        assert_eq!(
            raw_after_wiz.hub.http_base_url,
            "http://127.0.0.1:18080",
            "wizard must not bake transient AUMN_HUB_URL process env var into agent.toml"
        );
        assert_eq!(
            raw_after_wiz.identity.mention_keywords,
            vec!["hello, world".to_string(), "@aumn".to_string()],
            "comma inside mention_keywords item must round-trip losslessly through wizard"
        );
    }

    Ok(())
}

#[test]
fn acp_backend_multiselect_roundtrips_and_preserves_the_legacy_default() -> Result<()> {
    use aumn_agent::config::AcpCoderBackend::{Agy, Codex};
    let tmp = TempDir::new()?;
    let path = tmp.path().join("agent.toml");
    fs::write(&path, "[models.acp_coder]\nbackend = \"agy\"\n")?;
    let mut ws = ConfigWorkspace::open_with_process_env(&path, BTreeMap::new())?;
    let key = "models.acp_coder.enabled_backends";
    assert_eq!(ws.format_get_text(key, false)?, r#"["agy"]"#);
    let mut term = ScriptedTermBackend::new(96, 28);
    term.push_key(KeyEvent::Char('/'));
    term.type_str(key);
    term.push_keys([
        KeyEvent::Enter,
        KeyEvent::Down,
        KeyEvent::Char(' '),
        KeyEvent::Enter,
        KeyEvent::Esc,
        KeyEvent::Char('s'),
        KeyEvent::Enter,
        KeyEvent::Char('q'),
    ]);
    assert_eq!(run_tui(&mut ws, &mut term)?, TuiOutcome::Saved);
    let cfg = AgentConfig::load(Some(&path))?.models.acp_coder;
    assert_eq!(cfg.backend, Agy);
    assert_eq!(cfg.enabled_backends(), &[Codex, Agy]);

    let cli = |args: &[&str]| {
        let mut command = agent(tmp.path(), tmp.path());
        command.arg("--config").arg(&path).arg("config").args(args);
        command
    };
    run_ok(&mut cli(&["set", key, "agy,codex"]))?;
    assert_eq!(
        run_ok(&mut cli(&["get", key]))?.trim(),
        r#"["agy","codex"]"#
    );
    run_ok(&mut cli(&["set", "models.acp_coder.backend", "codex"]))?;
    let adapter = "models.acp_coder.codex_acp_bin";
    assert_eq!(run_ok(&mut cli(&["get", adapter]))?.trim(), "codex-acp");
    run_ok(&mut cli(&["set", adapter, "/my/codex-acp"]))?;
    assert_eq!(run_ok(&mut cli(&["get", adapter]))?.trim(), "/my/codex-acp");
    run_ok(&mut cli(&["unset", adapter]))?;
    let before = fs::read(&path)?;
    for (k, value) in [
        (key, "[]"),
        (key, "codex,codex"),
        (key, "agy"),
        (key, "unknown"),
        ("models.acp_coder.sandbox_mode", "read-only"),
    ] {
        assert!(
            !cli(&["set", k, value]).output()?.status.success(),
            "{k} {value}"
        );
        assert_eq!(fs::read(&path)?, before);
    }
    run_ok(&mut cli(&["unset", key]))?;
    assert_eq!(run_ok(&mut cli(&["get", key]))?.trim(), r#"["codex"]"#);
    Ok(())
}

#[test]
fn quick_setup_uses_one_model_preserves_advanced_settings_and_masks_secrets() -> Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("agent.toml");
    let mut cfg = AgentConfig::standalone();
    cfg.identity.owner_name = "Casey".to_owned();
    cfg.channels.telegram.allowed_user_ids = vec![123];
    cfg.hub.http_base_url = "https://hub.example.org".into();
    cfg.models.main_fallback = Some(AgentConfig::default().models.main);
    fs::write(&path, toml::to_string_pretty(&cfg)?)?;
    let mut ws = ConfigWorkspace::open_with_process_env(&path, BTreeMap::new())?;
    let mut term = ScriptedTermBackend::new(80, 18);
    // Shortcut, timezone, owner, OpenAI-compatible provider, model, endpoint.
    term.push_keys([KeyEvent::Enter, KeyEvent::Enter, KeyEvent::Enter]);
    term.push_keys([
        KeyEvent::Down,
        KeyEvent::Down,
        KeyEvent::Down,
        KeyEvent::Enter,
    ]);
    term.push_key(KeyEvent::Ctrl('u'));
    term.type_str("local-model");
    term.push_key(KeyEvent::Enter);
    term.type_str("http://127.0.0.1:8080/v1");
    term.push_key(KeyEvent::Enter);
    term.type_str("wizard-test-model-key");
    term.push_key(KeyEvent::Enter);
    term.type_str("wizard-test-bot-key");
    term.push_keys([KeyEvent::Enter, KeyEvent::Enter]);
    assert_eq!(run_wizard(&mut ws, &mut term)?, WizardOutcome::Saved);
    let frames = term.plain_frames().join("\n");
    assert!(frames.contains("快捷设置") && frames.contains("脱敏变更预览"));
    for hidden in [
        "wizard-test-model-key",
        "wizard-test-bot-key",
        "aumn-hub 收件箱 HTTP 地址",
    ] {
        assert!(!frames.contains(hidden));
    }
    let saved: AgentConfig = toml::from_str(&fs::read_to_string(&path)?)?;
    assert_eq!(saved.models.main.provider, "openai");
    assert_eq!(saved.models.main.api_base_url, "http://127.0.0.1:8080/v1");
    assert_eq!(saved.models.main.model, "local-model");
    assert_eq!(
        saved.models.main.api_key.as_deref(),
        Some("wizard-test-model-key")
    );
    assert_eq!(
        saved.channels.telegram.bot_token.as_deref(),
        Some("wizard-test-bot-key")
    );
    assert_eq!(saved.channels.telegram.allowed_user_ids, vec![123]);
    assert_eq!(saved.hub.http_base_url, cfg.hub.http_base_url);
    assert!(saved.models.main_fallback.is_some());
    assert!(!saved.hub.enabled && !saved.cal.enabled && !saved.models.acp_coder.enabled);
    let before = fs::read(&path)?;
    let mut rerun = ScriptedTermBackend::new(34, 10);
    rerun.push_keys([KeyEvent::Enter, KeyEvent::Enter, KeyEvent::Esc]);
    assert_eq!(run_wizard(&mut ws, &mut rerun)?, WizardOutcome::Cancelled);
    assert_eq!(before, fs::read(&path)?);
    Ok(())
}

#[test]
fn standalone_switches_are_independent_and_old_profiles_keep_their_defaults() -> Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("agent.toml");
    fs::write(&path, "[scheduler]\nschedule_tool = false\n")?;
    let mut ws = ConfigWorkspace::open_with_process_env(&path, BTreeMap::new())?;
    let cfg = ws.effective_config()?;
    assert!(cfg.hub.enabled && cfg.cal.enabled && cfg.models.acp_coder.enabled);
    assert_eq!(cfg.models.worker.provider, "codex_oauth");
    for key in ["hub.enabled", "models.acp_coder.enabled"] {
        ws.set_key(key, "false")?;
    }
    ws.set_key("models.worker.provider", "main")?;
    ws.set_key("models.patrol.provider", "main")?;
    ws.save()?;
    let cfg = AgentConfig::load(Some(&path))?;
    assert!(!cfg.hub.enabled && cfg.cal.enabled && !cfg.models.acp_coder.enabled);
    assert!(!cfg.scheduler.cron_tool);
    assert_eq!(cfg.models.worker.provider, "main");
    Ok(())
}
