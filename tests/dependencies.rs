use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use anyhow::Result;
use tempfile::TempDir;

fn cli(root: &Path, args: &[&str]) -> Result<(bool, String)> {
    let result = Command::new(env!("CARGO_BIN_EXE_aumn-agent"))
        .env_clear()
        .env("HOME", root.join("home"))
        .env("PATH", format!("{}/bin:/usr/bin:/bin", root.display()))
        .current_dir(root)
        .args(args)
        .output()?;
    let output = format!(
        "{}{}",
        String::from_utf8(result.stdout)?,
        String::from_utf8(result.stderr)?
    );
    assert!(!output.contains("private-fixture"), "{output}");
    Ok((result.status.success(), output))
}

fn executable(path: &Path, script: &str) -> Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, format!("#!/bin/sh\nset -eu\n{script}\n"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[test]
fn preview_uses_enabled_backends_and_does_not_initialize_a_profile() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path();
    let (ok, out) = cli(root, &["deps", "install", "--dry-run", "--system"])?;
    assert!(
        ok && out.contains("[INSTALL] codex ") && out.contains("[INSTALL] codex-acp "),
        "{out}"
    );
    assert!(!out.contains("[INSTALL] agy ") && !out.contains("[GET]"));
    assert!(!root.join("home").exists());

    let args = ["--config", "other.toml", "deps", "install", "--dry-run"];
    let (ok, out) = cli(root, &args)?;
    assert!(
        !ok && out.contains("找不到指定配置") && !out.contains("[INSTALL]"),
        "{out}"
    );
    fs::write(
        root.join("other.toml"),
        r#"
[models.acp_coder]
enabled_backends = ["agy", "codex"]
codex_acp_bin = ""
use_worktree = false
[memory]
enabled = false
[hooks]
enabled = false
"#,
    )?;
    let (ok, out) = cli(root, &args)?;
    assert!(
        ok && out.contains("[INSTALL] agy ") && out.contains("[INSTALL] codex "),
        "{out}"
    );
    assert!(out.contains("已明确选择 codex exec") && !out.contains("[INSTALL] codex-acp "));
    assert!(out.contains("[SKIP] python3") && out.contains("[SKIP] Git"));
    assert!(!root.join("data").exists() && !root.join("home").exists());

    let (ok, out) = cli(root, &["deps", "check", "--config", "other.toml"])?;
    assert!(
        !ok && out.contains("[FAIL] Codex CLI") && out.contains("[FAIL] Antigravity ACP"),
        "{out}"
    );
    assert!(!out.contains("审查模型") && !out.contains("aumn-hub"));
    Ok(())
}

#[test]
fn codex_fallback_private_install_and_path_precedence_match_the_runner() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path();
    let profile = root.join("home/.aumn/agent");
    let managed = profile.join("deps/bin");
    executable(
        &managed.join("codex"),
        r#"
test "$1" = --version
echo probe > "$HOME/probe-cache"
"#,
    )?;
    fs::write(profile.join("agent.toml"), "")?;
    let (ok, out) = cli(root, &["deps"])?;
    assert!(
        ok && out.contains("deps/bin/codex") && out.contains("将使用 codex exec"),
        "{out}"
    );
    executable(&managed.join("codex-acp.mjs"), r#"test "$1" = --version"#)?;
    let (ok, out) = cli(root, &["deps", "install"])?;
    assert!(
        ok && out.contains("deps/bin/codex-acp.mjs") && !out.contains("[GET]"),
        "{out}"
    );
    executable(&root.join("bin/codex-acp"), "exit 9")?;
    let (ok, out) = cli(root, &["deps", "install"])?;
    assert!(
        !ok && out.contains("[FAIL] Codex ACP") && !out.contains("[GET]"),
        "{out}"
    );
    assert!(!out.contains("将使用 codex exec"));
    assert!(fs::read_to_string(root.join("bin/codex-acp"))?.contains("exit 9"));

    fs::write(
        profile.join("agent.toml"),
        "[models.acp_coder]\ncodex_acp_bin = \"missing-custom-adapter\"\n",
    )?;
    let (ok, out) = cli(root, &["deps", "install"])?;
    assert!(
        ok && out.contains("未找到自定义 codex_acp_bin") && !out.contains("[GET]"),
        "{out}"
    );
    assert!(!profile.join("data").exists());
    assert!(!root.join("home/probe-cache").exists());
    Ok(())
}

#[test]
fn manual_integrations_are_checked_without_installing_or_disclosing_secrets() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path();
    let profile = root.join("home/.aumn/agent");
    fs::create_dir_all(profile.join("mcp"))?;
    fs::write(
        profile.join("secrets.env"),
        "MCP_TOKEN=private-fixture\nEGO_BROWSER_BIN=missing-browser\n",
    )?;
    fs::write(
        profile.join("agent.toml"),
        r#"
[models.acp_coder]
backend = "agy"
agy_bin = "missing-customer-tool"
"#,
    )?;
    fs::write(
        profile.join("mcp/config.toml"),
        r#"
[[servers]]
name = "demo"
command = "fixture"
env = { TOKEN = "${MCP_TOKEN}", PATH = "./bin" }
[[servers]]
name = "missing"
command = "private-fixture-mcp"
[[servers]]
name = "inactive"
enabled = false
command = "never-run"
"#,
    )?;
    executable(&profile.join("mcp/bin/fixture"), "touch executed")?;
    let (ok, out) = cli(root, &["deps", "install"])?;
    assert!(
        !ok && out.contains("[SKIP] Codex CLI") && out.contains("[FAIL] Antigravity ACP"),
        "{out}"
    );
    assert!(
        out.contains("[FAIL] ego-browser") && out.contains("[PASS] stdio MCP [demo]"),
        "{out}"
    );
    assert!(
        out.contains("[FAIL] stdio MCP [missing]") && out.contains("[SKIP] stdio MCP [inactive]")
    );
    assert!(!out.contains("[GET]") && !profile.join("deps").exists());
    assert!(!profile.join("mcp/executed").exists() && !root.join("executed").exists());

    executable(
        &root.join("bin/missing-customer-tool"),
        r#"
test "$1" = acp && test "$2" = --help
test -z "${MCP_TOKEN:-}"
echo private-fixture >&2
"#,
    )?;
    let (_, out) = cli(root, &["deps", "check"])?;
    assert!(out.contains("[PASS] Antigravity ACP"), "{out}");
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn system_packages_are_opt_in_and_a_successful_installer_is_rechecked() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path();
    let home = root.join("home");
    let bin = home.join("bin");
    let profile = home.join(".aumn/agent");
    fs::create_dir_all(&profile)?;
    fs::write(
        profile.join("agent.toml"),
        "[hooks]\nenabled=false\n[models.acp_coder]\nbackend = \"agy\"\n",
    )?;
    executable(&bin.join("bash"), "exit 0")?;
    executable(&bin.join("agy"), "exit 0")?;
    executable(&bin.join("brew"), r#"echo "$@" >> "$HOME/installs""#)?;
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_aumn-agent"))
            .env_clear()
            .env("HOME", &home)
            .env("PATH", &bin)
            .current_dir(root)
            .args(["deps", "install"])
            .args(args)
            .output()
    };
    assert!(run(&["--system", "--dry-run"])?.status.success());
    assert!(!run(&[])?.status.success());
    assert!(!home.join("installs").exists());
    assert!(!run(&["--system"])?.status.success());
    assert_eq!(fs::read_to_string(home.join("installs"))?, "install git\n");
    executable(
        &bin.join("brew"),
        r#"
echo "$@" >> "$HOME/installs"
/bin/cp "$HOME/bin/bash" "$HOME/bin/git"
"#,
    )?;
    assert!(run(&["--system"])?.status.success());
    assert!(run(&["--system"])?.status.success());
    assert_eq!(
        fs::read_to_string(home.join("installs"))?,
        "install git\ninstall git\n"
    );
    Ok(())
}
