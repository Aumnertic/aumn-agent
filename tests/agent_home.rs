use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use anyhow::Result;
use tempfile::TempDir;

fn agent(home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aumn-agent"));
    cmd.env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .current_dir(cwd);
    cmd
}

fn output(cmd: &mut Command) -> Result<String> {
    let out = cmd.output()?;
    anyhow::ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?)
}

#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
#[test]
fn update_parses_and_errors_without_accessing_the_profile() -> Result<()> {
    use std::fs::{File, FileTimes};
    use std::os::unix::fs::MetadataExt;
    use std::time::{Duration, UNIX_EPOCH};

    let dir = TempDir::new()?;
    let home = dir.path().join("empty-home");
    let cwd = dir.path();
    assert!(output(agent(&home, cwd).args(["update", "--help"]))?.contains("--check"));
    assert_eq!(
        output(agent(&home, cwd).arg("--version"))?.trim(),
        concat!("aumn-agent ", env!("CARGO_PKG_VERSION"))
    );
    let check = agent(&home, cwd).args(["update", "--check"]).output()?;
    assert_eq!(check.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&check.stderr).contains("AUMN_AGENT_UPDATE_TOKEN"));
    assert!(!home.exists());

    let profile = home.join(".aumn/agent");
    fs::create_dir_all(profile.join("data"))?;
    let files: [(&str, &[u8]); 4] = [
        ("agent.toml", b"invalid profile!"),
        (
            "secrets.env",
            b"AUMN_AGENT_UPDATE_TOKEN='would-read-profile'\n",
        ),
        ("data/agent.db", b"sqlite fixture"),
        ("data/agent.db-wal", b"wal fixture"),
    ];
    let attributes = |path: &Path| -> Result<_> {
        let m = fs::metadata(path)?;
        Ok((
            m.dev(),
            m.ino(),
            m.len(),
            m.accessed()?,
            m.modified()?,
            m.ctime(),
            m.ctime_nsec(),
        ))
    };
    let mut before = Vec::new();
    for (name, bytes) in files {
        let path = profile.join(name);
        fs::write(&path, bytes)?;
        File::options()
            .write(true)
            .open(&path)?
            .set_times(FileTimes::new().set_accessed(UNIX_EPOCH + Duration::from_secs(1)))?;
        before.push(attributes(&path)?);
    }

    let check = agent(&home, cwd).args(["update", "--check"]).output()?;
    assert_eq!(check.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&check.stderr);
    assert!(stderr.contains("set AUMN_AGENT_UPDATE_TOKEN"));
    assert!(!stderr.contains("would-read-profile"));
    let invalid = agent(&home, cwd)
        .env("AUMN_AGENT_UPDATE_TOKEN", "fixture-invalid\nvalue")
        .args(["update", "--check"])
        .output()?;
    assert_eq!(invalid.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(stderr.contains("invalid AUMN_AGENT_UPDATE_TOKEN"));
    assert!(!stderr.contains("fixture-invalid"));
    for args in [
        ["--config", "absent.toml", "update", "--check"],
        ["update", "--check", "--config", "absent.toml"],
    ] {
        let conflict = agent(&home, cwd).args(args).output()?;
        assert_eq!(conflict.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&conflict.stderr).contains("cannot be used with --config"));
    }
    if rustix::process::geteuid() != rustix::fs::Uid::ROOT {
        let bare = agent(&home, cwd).arg("update").output()?;
        assert_eq!(bare.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&bare.stderr).contains("effective UID 0"));
    }
    assert!(output(agent(&home, cwd).args(["update", "--help"]))?.contains("--check"));

    for ((name, bytes), before) in files.into_iter().zip(before) {
        let path = profile.join(name);
        assert_eq!(attributes(&path)?, before);
        assert_eq!(fs::read(path)?, bytes);
    }
    assert_eq!(fs::read_dir(&profile)?.count(), 3);
    Ok(())
}

#[test]
fn profile_is_private_repeatable_and_independent_of_cwd() -> Result<()> {
    let dir = TempDir::new()?;
    let home = dir.path().join("user");
    let other = dir.path().join("elsewhere");
    fs::create_dir_all(other.join("config"))?;
    fs::write(other.join("config/agent.toml"), "invalid!")?;
    // First launch without an init command must also work.
    output(agent(&home, &other).arg("stats"))?;
    let root = home.join(".aumn/agent");
    for path in [
        "",
        "data",
        "memory",
        "workspace",
        "skills",
        "prompts",
        "mcp",
    ] {
        assert_eq!(
            fs::metadata(root.join(path))?.permissions().mode() & 0o777,
            0o700
        );
    }
    for path in ["agent.toml", "secrets.env", "mcp/config.toml"] {
        assert_eq!(
            fs::metadata(root.join(path))?.permissions().mode() & 0o777,
            0o600
        );
    }
    let db = root.join("data/agent.db");
    assert_eq!(fs::metadata(&db)?.permissions().mode() & 0o777, 0o600);
    rusqlite::Connection::open(&db)?.execute(
        "INSERT INTO patrol_runs (id, trigger_kind, from_event_id, to_event_id, events_count, backend, created_at_ms)
         VALUES ('cross-directory-record', 'heartbeat', 0, 0, 0, 'fixture', 0)", [],
    )?;
    assert!(output(agent(&home, dir.path()).arg("stats"))?.contains("cross-directory-record"));
    assert!(!other.join("data").exists());
    let config = fs::read_to_string(root.join("agent.toml"))?;
    let settings: toml::Table = toml::from_str(&config)?;
    assert_eq!(settings["db_path"].as_str(), Some("data/agent.db"));
    assert!(!settings.contains_key("mcp"));
    let skill = root.join("skills/spec-compiler/SKILL.md");
    fs::write(&skill, "user-owned skill")?;
    fs::write(
        root.join("secrets.env"),
        "CHATGPT_ACCESS_TOKEN='test$only'\nCHATGPT_ACCOUNT_ID=from-file\n",
    )?;
    output(agent(&home, dir.path()).arg("init"))?;
    assert_eq!(fs::read_to_string(skill)?, "user-owned skill");
    assert_eq!(fs::read_to_string(root.join("agent.toml"))?, config);
    let status = output(agent(&home, dir.path()).args(["auth", "status"]))?;
    assert!(status.contains(root.join("codex_auth.json").to_str().unwrap()));
    assert!(status.contains("from-file"));
    let status = output(
        agent(&home, &other)
            .env("CHATGPT_ACCOUNT_ID", "exported")
            .args(["auth", "status"]),
    )?;
    assert!(status.contains("exported"));

    fs::write(
        root.join("secrets.env"),
        "INVALID credential-do-not-log=oops\n",
    )?;
    let failed = agent(&home, &other).arg("stats").output()?;
    assert!(!failed.status.success());
    assert!(!String::from_utf8_lossy(&failed.stderr).contains("credential-do-not-log"));
    Ok(())
}

#[test]
fn mcp_uses_profile_directory_and_explicit_config_stays_isolated() -> Result<()> {
    let dir = TempDir::new()?;
    let home = dir.path().join("user");
    let root = home.join(".aumn/agent");
    fs::create_dir_all(&root)?;
    fs::create_dir(root.join("legacy-helper"))?;
    fs::write(
        root.join("agent.toml"),
        r#"
[mcp]
connect_timeout_secs=3
[[mcp.servers]]
name = "legacy-fixture"
command = "/bin/sh"
args = ["-c", "printf migrated > marker"]
cwd = "legacy-helper"
"#,
    )?;
    output(agent(&home, dir.path()).arg("init"))?;
    let mcp = root.join("mcp");
    assert_eq!(toml::from_str::<toml::Table>(&fs::read_to_string(mcp.join("config.toml"))?)?["connect_timeout_secs"].as_integer(), Some(3));
    output(agent(&home, dir.path()).args(["mcp", "list"]))?;
    assert_eq!(
        fs::read_to_string(root.join("legacy-helper/marker"))?,
        "migrated"
    );
    fs::create_dir(mcp.join("helper"))?;
    fs::write(root.join("secrets.env"), "FIXTURE_CREDENTIAL=test-value\n")?;
    fs::write(
        mcp.join("config.toml"),
        r#"
connect_timeout_secs = 2
[[servers]]
name = "fixture"
command = "/bin/sh"
args = ["-c", "printf '%s' \"$PROBE\" > marker"]
cwd = "helper"
env = { PROBE = "${FIXTURE_CREDENTIAL}" }
"#,
    )?;
    output(agent(&home, dir.path()).args(["mcp", "list"]))?;
    assert_eq!(fs::read_to_string(mcp.join("helper/marker"))?, "test-value");
    fs::write(
        mcp.join("config.toml"),
        "connect_timeout_secs='credential-do-not-log'",
    )?;
    let failed = agent(&home, dir.path()).args(["mcp", "list"]).output()?;
    assert!(!failed.status.success());
    assert!(!String::from_utf8_lossy(&failed.stderr).contains("credential-do-not-log"));
    let custom = dir.path().join("isolated.toml");
    fs::write(&custom, "[mcp]\nenabled=false\n")?;
    output(
        agent(&home, dir.path())
            .arg("--config")
            .arg(&custom)
            .args(["mcp", "list"]),
    )?;
    for cwd in [dir.path().join("launch-a"), dir.path().join("launch-b")] {
        fs::create_dir(&cwd)?;
        output(agent(&home, &cwd).arg("--config").arg(&custom).arg("stats"))?;
        assert!(cwd.join("data/agent.db").is_file());
    }
    assert!(!root.join("data/agent.db").exists());
    Ok(())
}

#[tokio::test]
async fn doctor_uses_the_service_profile_and_reports_failures_without_echoing_credentials()
-> Result<()> {
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::{Json, Router, routing::get};
    use serde_json::json;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let app = Router::new()
            .route("/v1beta/models/{action}", axum::routing::post(|| async {
                Json(json!({"candidates":[{"content":{"role":"model","parts":[{"text":r#"{"allow":true,"reason":"pwd authorized"}"#}]},"finishReason":"STOP"}]}))
            }))
            .route(
                "/v1/consumers/{id}",
                get(|| async { Json(json!({"consumer_id":"fixture","last_event_id":0})) }),
            )
            .route(
                "/v1/agenda",
                get(|headers: HeaderMap| async move {
                    if headers
                        .get("authorization")
                        .is_some_and(|h| h == "Bearer private-cal-test-token")
                    {
                        return Json(json!({"events":[]})).into_response();
                    }
                    (StatusCode::UNAUTHORIZED, "private-response-body").into_response()
                }),
            );
        axum::serve(listener, app).await.unwrap();
    });

    let dir = TempDir::new()?;
    let home = dir.path().join("fake-account");
    let root = home.join(".aumn/agent");
    output(agent(&home, dir.path()).arg("init"))?;
    fs::write(
        root.join("agent.toml"),
        format!(
            r#"
db_path = "other-data/agent.db"
[hub]
uds_path = "missing-hub.sock"
http_base_url = "http://{addr}"
[cal]
uds_path = "missing-cal.sock"
http_base_url = "http://{addr}"
[models.main]
api_base_url = "http://{addr}"
[models.worker]
provider = "gemini"
[models.acp_coder]
default_workspace = "workspace"
codex_bin = "/usr/bin/true"
use_worktree = false
[workspace]
main_mode = "full-access"
[memory]
enabled = false
[hooks]
enabled = false
[patrol]
enabled = false
[channels.telegram]
enabled = false
"#
        ),
    )?;
    fs::write(
        root.join("secrets.env"),
        r#"
GEMINI_API_KEY=private-fixture-gemini-token
AUMN_CAL_AGENT_TOKEN=private-cal-test-token
CHATGPT_ACCESS_TOKEN=private-fixture-codex-token
MCP_TOKEN=private-fixture-mcp-token
"#,
    )?;
    fs::write(
        root.join("mcp/config.toml"),
        r#"
[[servers]]
name = "fixture"
command = "/bin/sh"
env = { TOKEN = "${MCP_TOKEN}" }
[[servers]]
name = "disabled"
enabled = false
command = "missing-disabled-command"
"#,
    )?;
    let cmd = agent(&home, dir.path());
    let run = |cmd: Command| async move {
        tokio::process::Command::from(cmd)
            .arg("doctor")
            .output()
            .await
    };
    let ok = run(cmd).await?;
    let stdout = String::from_utf8(ok.stdout)?;
    assert!(
        ok.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(stdout.contains("[PASS] bash"));
    assert!(stdout.contains("[SKIP] python3（内置 Hook 探针）"));
    assert!(stdout.contains("[PASS] stdio MCP [fixture]"));
    assert!(stdout.contains("[SKIP] stdio MCP [disabled]"));
    assert!(stdout.contains("[SKIP] Git"));
    assert!(stdout.contains("[PASS] aumn-cal（日历和待办） · HTTP"));
    assert!(stdout.contains("[PASS] aumn-hub（收件箱） · HTTP"));
    assert!(stdout.contains(root.join("workspace").canonicalize()?.to_str().unwrap()));
    assert!(stdout.contains(root.join("other-data").to_str().unwrap()));
    assert!(
        !root.join("other-data").exists(),
        "doctor must not initialize the data directory"
    );
    assert!(!stdout.contains("private-"));
    assert!(!String::from_utf8_lossy(&ok.stderr).contains("private-"));

    let mut bad = agent(&home, dir.path());
    bad.env("AUMN_CAL_AGENT_TOKEN", "private-wrong-token");
    let failed = run(bad).await?;
    let stdout = String::from_utf8(failed.stdout)?;
    assert!(!failed.status.success());
    assert!(stdout.contains("[FAIL] aumn-cal"));
    assert!(stdout.contains("HTTP 401"));
    assert!(!stdout.contains("private-"));
    assert!(!String::from_utf8_lossy(&failed.stderr).contains("private-"));

    // A healthy HTTP fallback cannot certify a configured socket whose path can't be inspected.
    // A symlink loop triggers a metadata error even on CI running as root.
    let hub_socket = root.join("missing-hub.sock");
    std::os::unix::fs::symlink("missing-hub.sock", &hub_socket)?;
    let inaccessible = run(agent(&home, dir.path())).await?;
    fs::remove_file(&hub_socket)?;
    assert!(!inaccessible.status.success());
    let stdout = String::from_utf8(inaccessible.stdout)?;
    assert!(stdout.contains("[FAIL] aumn-hub（收件箱） · 无法检查 UDS"));
    assert!(stdout.contains("[PASS] aumn-cal（日历和待办） · HTTP"));

    let config = root.join("agent.toml");
    let settings = fs::read_to_string(&config)?.replace(
        "[memory]\nenabled = false",
        "[memory]\nenabled = false\nrepo_path = \"workspace\"",
    );
    fs::write(config, settings)?;
    let rejected = run(agent(&home, dir.path())).await?;
    let stdout = String::from_utf8(rejected.stdout)?;
    assert!(!rejected.status.success());
    assert!(stdout.contains("[FAIL] 编码子代理工作目录"));
    assert!(stdout.contains("overlaps the protected memory repository"));
    Ok(())
}

#[test]
fn migrate_rejects_legacy_at_load_and_atomically_preserves_other_settings() -> Result<()> {
    let tmp = TempDir::new()?;
    let home = tmp.path().join("account");
    let root = home.join(".aumn/agent");
    output(agent(&home, tmp.path()).arg("init"))?;
    let path = root.join("agent.toml");
    let fresh = fs::read_to_string(&path)?;
    assert!(
        fresh.contains("main_mode = \"full-access\"")
            && !fresh.contains("allow_unrestricted_shell")
    );
    let legacy = "# keep this comment\n[workspace]\nallow_unrestricted_shell = false\nshell_timeout_secs = 19\n[cal]\ntoken = 'migration-fixture-secret'\n";
    fs::write(&path, legacy)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
    for cmd in ["doctor", "stats"] {
        let bad = agent(&home, tmp.path()).arg(cmd).output()?;
        assert!(!bad.status.success());
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&bad.stdout),
            String::from_utf8_lossy(&bad.stderr)
        );
        assert!(log.contains("config migrate") && !log.contains("migration-fixture-secret"));
    }
    let migrate = || output(agent(&home, tmp.path()).args(["config", "migrate"]));
    migrate()?;
    let upgraded = fs::read_to_string(&path)?;
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o7777, 0o600);
    assert!(
        upgraded.contains("# keep this comment")
            && upgraded.contains("shell_timeout_secs = 19")
            && upgraded.contains("main_mode = \"full-access\"")
            && !upgraded.contains("allow_unrestricted_shell")
    );
    assert!(upgraded.contains("migration-fixture-secret"));
    migrate()?;
    assert_eq!(fs::read_to_string(&path)?, upgraded);
    fs::write(&path, upgraded.replace("full-access", "workspace-write"))?;
    migrate()?;
    assert!(fs::read_to_string(&path)?.contains("workspace-write"));
    fs::write(&path, "[invalid\ntoken='migration-fixture-secret'")?;
    let bad = agent(&home, tmp.path())
        .args(["config", "migrate"])
        .output()?;
    assert!(!bad.status.success());
    assert!(!String::from_utf8_lossy(&bad.stderr).contains("migration-fixture-secret"));
    Ok(())
}
