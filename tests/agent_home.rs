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

#[cfg(unix)]
#[test]
fn update_parses_and_errors_without_accessing_the_profile() -> Result<()> {
    use std::fs::{File, FileTimes};
    use std::os::unix::fs::MetadataExt;
    use std::time::{Duration, UNIX_EPOCH};

    #[cfg(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    ))]
    let expected_check_error = "invalid AUMN_AGENT_UPDATE_TOKEN";
    #[cfg(not(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    )))]
    let expected_check_error = "update requires 64-bit Linux x86-64";

    let dir = TempDir::new()?;
    let home = dir.path().join("empty-home");
    let cwd = dir.path();
    assert!(output(agent(&home, cwd).args(["update", "--help"]))?.contains("--check"));
    assert_eq!(
        output(agent(&home, cwd).arg("--version"))?.trim(),
        concat!("aumn-agent ", env!("CARGO_PKG_VERSION"))
    );
    let check = agent(&home, cwd)
        .env("AUMN_AGENT_UPDATE_TOKEN", "invalid explicit token")
        .args(["update", "--check"])
        .output()?;
    assert_eq!(check.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&check.stderr);
    assert!(stderr.contains(expected_check_error), "{stderr}");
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

    let check = agent(&home, cwd)
        .env("AUMN_AGENT_UPDATE_TOKEN", "invalid explicit token")
        .args(["update", "--check"])
        .output()?;
    assert_eq!(check.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&check.stderr);
    assert!(stderr.contains(expected_check_error), "{stderr}");
    assert!(!stderr.contains("would-read-profile"));

    #[cfg(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    ))]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        for token in [
            OsStr::new("fixture-invalid\nvalue"),
            OsStr::from_bytes(b"fixture-invalid\xffvalue"),
        ] {
            let invalid = agent(&home, cwd)
                .env("AUMN_AGENT_UPDATE_TOKEN", token)
                .args(["update", "--check"])
                .output()?;
            assert_eq!(invalid.status.code(), Some(1));
            let stderr = String::from_utf8_lossy(&invalid.stderr);
            assert!(
                stderr.contains("invalid AUMN_AGENT_UPDATE_TOKEN"),
                "{stderr}"
            );
            assert!(!stderr.contains("fixture-invalid"));
        }
        if rustix::process::geteuid() != rustix::fs::Uid::ROOT {
            let bare = agent(&home, cwd).arg("update").output()?;
            assert_eq!(bare.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&bare.stderr).contains("effective UID 0"));
        }
    }
    for args in [
        ["--config", "absent.toml", "update", "--check"],
        ["update", "--check", "--config", "absent.toml"],
    ] {
        let conflict = agent(&home, cwd).args(args).output()?;
        assert_eq!(conflict.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&conflict.stderr).contains("cannot be used with --config"));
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
fn memory_cli_searches_by_scope_and_reads_the_original_lines() -> Result<()> {
    let dir = TempDir::new()?;
    let home = dir.path().join("user");
    let run = || agent(&home, dir.path());
    output(run().args(["memory", "init"]))?;
    let profile = home.join(".aumn/agent");
    let repo = profile.join("memory");
    fs::write(
        repo.join("projects/项目.md"),
        "# Project\nintro\n## needle\n时间线\n",
    )?;
    fs::write(repo.join("projects/other.md"), "body needle")?;
    fs::write(repo.join("people/needle.md"), "contact")?;
    let read = ["memory", "read", "projects/项目.md", "--start-line", "3"];
    assert_eq!(
        output(run().args(read).args(["--end-line", "3"]))?,
        "## needle\n"
    );
    assert!(!profile.join("data/agent.db").exists());

    let search = ["memory", "search", "needle"];
    let text = output(run().args(search))?;
    assert!(text.contains("people/needle.md:1-1 ("));
    assert!(text.contains("projects/other.md:1-1 ("));
    let result = output(
        run()
            .env("RUST_LOG", "trace")
            .args(search)
            .args(["--scope", "projects", "--limit", "1", "--json"]),
    )?;
    let hits: Vec<serde_json::Value> = serde_json::from_str(&result)?;
    assert_eq!(hits.len(), 1);
    let hit = &hits[0];
    assert_eq!(hit["rel_path"], "projects/项目.md");
    assert_eq!(
        (hit["start_line"].as_u64(), hit["end_line"].as_u64()),
        (Some(3), Some(4))
    );
    let lines: serde_json::Value = serde_json::from_str(&output(run().args(read).arg("--json"))?)?;
    assert_eq!(lines["content"], "## needle\n时间线\n");
    assert_eq!(lines["start_line"], hit["start_line"]);
    assert_eq!(lines["end_line"], hit["end_line"]);
    assert_eq!(
        output(run().args(search).args(["--scope", "daily", "--json"]))?.trim(),
        "[]"
    );
    for args in [["--scope", "other"], ["--limit", "0"], ["--limit", "101"]] {
        assert!(!run().args(search).args(args).output()?.status.success());
    }
    fs::write(repo.join("projects/long.md"), "line\n".repeat(201))?;
    let long = ["memory", "read", "projects/long.md"];
    let result = output(run().args(long).args(["--end-line", "201", "--json"]))?;
    let capped: serde_json::Value = serde_json::from_str(&result)?;
    assert_eq!(capped["end_line"], 200);
    assert_eq!(capped["content"], "line\n".repeat(200));
    for range in [["0", "1"], ["3", "2"]] {
        assert!(
            !run()
                .args(long)
                .args(["--start-line", range[0], "--end-line", range[1]])
                .output()?
                .status
                .success()
        );
    }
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
    assert!(stdout.contains("认证失败（HTTP 401）"));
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

#[tokio::test]
async fn services_only_uses_bounded_protected_gets_on_the_configured_transport() -> Result<()> {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::body::{Body, Bytes};
    use axum::extract::{Path as RoutePath, Query};
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use axum::{Json, Router, routing::get};
    use serde_json::{Value, json};
    use tokio::net::{TcpListener, TcpSocket, UnixListener};

    #[derive(Clone, Copy)]
    enum Reply {
        Healthy,
        Status(StatusCode),
        Invalid,
        Large,
        Timeout,
        Redirect,
    }

    async fn respond(reply: Reply, healthy: Value) -> Response {
        match reply {
            Reply::Healthy => Json(healthy).into_response(),
            Reply::Status(StatusCode::UNAUTHORIZED) => (
                StatusCode::UNAUTHORIZED,
                Body::from_stream(futures::stream::pending::<std::io::Result<Bytes>>()),
            )
                .into_response(),
            Reply::Status(status) => (status, "fixture-sensitive-response").into_response(),
            Reply::Invalid => Json(json!({"error":"fixture-sensitive-invalid"})).into_response(),
            Reply::Large => vec![b'x'; 64 * 1024 + 1].into_response(),
            Reply::Timeout => std::future::pending().await,
            Reply::Redirect => (
                StatusCode::FOUND,
                [(header::LOCATION, "/configured/unexpected")],
                "fixture-sensitive-redirect",
            )
                .into_response(),
        }
    }

    let replies = Arc::new(Mutex::new([Reply::Healthy; 2]));
    let calls = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/v1/consumers/{id}",
            get({
                let replies = Arc::clone(&replies);
                let calls = Arc::clone(&calls);
                move |RoutePath(id): RoutePath<String>, headers: HeaderMap| {
                    let reply = replies.lock().unwrap()[0];
                    calls.fetch_add(1, Ordering::Relaxed);
                    async move {
                        assert_eq!(id, "fixture");
                        assert_eq!(
                            headers[header::AUTHORIZATION],
                            "Bearer fixture-sensitive-hub"
                        );
                        respond(reply, json!({"consumer_id":id,"last_event_id":7})).await
                    }
                }
            }),
        )
        .route(
            "/v1/agenda",
            get({
                let replies = Arc::clone(&replies);
                let calls = Arc::clone(&calls);
                move |Query(query): Query<HashMap<String, String>>, headers: HeaderMap| {
                    let reply = replies.lock().unwrap()[1];
                    calls.fetch_add(1, Ordering::Relaxed);
                    async move {
                        assert_eq!(
                            headers[header::AUTHORIZATION],
                            "Bearer fixture-sensitive-cal"
                        );
                        assert_eq!(query["include_todos"], "0");
                        assert_eq!(
                            query["to_ms"].parse::<i64>().unwrap()
                                - query["from_ms"].parse::<i64>().unwrap(),
                            60_000
                        );
                        respond(reply, json!({"events":[]})).await
                    }
                }
            }),
        )
        .fallback({
            let calls = Arc::clone(&calls);
            move || {
                calls.fetch_add(1, Ordering::Relaxed);
                async { StatusCode::NOT_FOUND }
            }
        });
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let http_app = Router::new().nest("/configured", app.clone());
    let http = tokio::spawn(async move { axum::serve(listener, http_app).await.unwrap() });

    let dir = TempDir::new_in("/tmp")?;
    let config = dir.path().join("settings.toml");
    let socket = dir.path().join("mock.sock");
    let db_path = dir.path().join("unused/agent.db");
    let url = format!("http://{addr}");
    let write_config = |hub_url: &str| {
        fs::write(
            &config,
            format!(
                r#"
db_path = "{db_path}"
[hub]
uds_path = "{socket}"
http_base_url = "{hub_url}"
consumer_id = "fixture"
[cal]
uds_path = "{socket}"
http_base_url = "{url}/configured"
"#,
                db_path = db_path.display(),
                socket = socket.display(),
            ),
        )
    };
    let configured = format!("{url}/configured");
    write_config(&configured)?;
    let check = async |success: bool| {
        let before = fs::read(&config)?;
        let mut cmd = agent(&dir.path().join("home"), dir.path());
        cmd.env("AUMN_HUB_TOKEN", "fixture-sensitive-hub")
            .env("AUMN_CAL_AGENT_TOKEN", "fixture-sensitive-cal")
            .arg("--config")
            .arg(&config)
            .args(["doctor", "--services-only"]);
        let out = tokio::time::timeout(
            Duration::from_secs(12),
            tokio::process::Command::from(cmd)
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        let stdout = String::from_utf8(out.stdout)?;
        let stderr = String::from_utf8(out.stderr)?;
        assert_eq!(out.status.success(), success, "{stdout}\n{stderr}");
        assert!(!stdout.contains("fixture-sensitive"));
        assert!(!stderr.contains("fixture-sensitive"));
        assert!(!stdout.contains("命令审查模型"));
        assert_eq!(fs::read(&config)?, before);
        assert!(!db_path.parent().unwrap().exists());
        Ok::<_, anyhow::Error>(stdout)
    };

    let stdout = check(true).await?;
    assert!(stdout.contains("HTTP（配置的 UDS 缺失，使用后备地址） · 只读 API 访问通过"));
    for (modes, expected) in [
        (
            [
                Reply::Status(StatusCode::UNAUTHORIZED),
                Reply::Status(StatusCode::FORBIDDEN),
            ],
            ["认证失败（HTTP 401）", "授权被拒绝（HTTP 403）"],
        ),
        (
            [
                Reply::Status(StatusCode::SERVICE_UNAVAILABLE),
                Reply::Invalid,
            ],
            ["服务故障（HTTP 503）", "服务响应格式无效"],
        ),
        (
            [Reply::Large, Reply::Timeout],
            ["服务响应超过 64 KiB", "请求超时"],
        ),
        (
            [Reply::Redirect, Reply::Healthy],
            ["API 返回非预期状态（HTTP 302）", "[PASS] aumn-cal"],
        ),
    ] {
        *replies.lock().unwrap() = modes;
        let stdout = check(false).await?;
        for message in expected {
            assert!(stdout.contains(message), "{stdout}");
        }
    }
    assert_eq!(calls.load(Ordering::Relaxed), 10);

    let unlistening = TcpSocket::new_v4()?;
    unlistening.bind("127.0.0.1:0".parse()?)?;
    let unlistening_addr = unlistening.local_addr()?;
    // Darwin XNU silently drops SYN to a TCPS_CLOSED bound TCP PCB instead of sending RST.
    #[cfg(target_os = "macos")]
    drop(unlistening);
    write_config(&format!("http://{unlistening_addr}/configured"))?;
    let stdout = check(false).await?;
    assert!(stdout.contains("连接不可达"), "{stdout}");
    assert_eq!(calls.load(Ordering::Relaxed), 11);

    write_config(&format!("http://fixture-sensitive-user@{addr}/configured"))?;
    let stdout = check(false).await?;
    assert!(stdout.contains("配置无效"), "{stdout}");
    assert_eq!(calls.load(Ordering::Relaxed), 12);
    write_config(&configured)?;

    *replies.lock().unwrap() = [Reply::Healthy; 2];
    let uds = UnixListener::bind(&socket)?;
    let uds = tokio::spawn(async move { axum::serve(uds, app).await.unwrap() });
    let stdout = check(true).await?;
    assert_eq!(
        stdout.matches("UDS · 只读 API 访问通过").count(),
        2,
        "{stdout}"
    );
    *replies.lock().unwrap() = [Reply::Status(StatusCode::UNAUTHORIZED), Reply::Large];
    let stdout = check(false).await?;
    assert!(stdout.contains("UDS · 认证失败（HTTP 401）"), "{stdout}");
    assert!(stdout.contains("UDS · 服务响应超过 64 KiB"), "{stdout}");
    assert_eq!(calls.load(Ordering::Relaxed), 16);
    uds.abort();
    let _ = uds.await;
    let stdout = check(false).await?;
    assert!(stdout.contains("UDS · 连接不可达"), "{stdout}");
    assert_eq!(
        calls.load(Ordering::Relaxed),
        16,
        "an existing socket must not fail over"
    );
    http.abort();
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
        fresh.contains("main_mode = \"workspace-write\"")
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

#[test]
fn init_and_migrate_upgrade_unmodified_bundled_prompts_while_preserving_custom_edits() -> Result<()>
{
    let tmp = TempDir::new()?;
    let home = tmp.path().join("account");
    let root = home.join(".aumn/agent");
    output(agent(&home, tmp.path()).arg("init"))?;

    let prompts = root.join("prompts");
    let assistant_path = prompts.join("assistant.md");
    let worker_path = prompts.join("worker_calendar.md");
    let manifest_path = prompts.join(".bundled-manifest.json");
    let skill_path = root.join("skills/spec-compiler/SKILL.md");

    let bundled_assistant = include_str!("../config/prompts/assistant.md");
    assert_eq!(fs::read_to_string(&assistant_path)?, bundled_assistant);
    assert!(manifest_path.is_file());
    assert_eq!(
        fs::metadata(&manifest_path)?.permissions().mode() & 0o777,
        0o600
    );

    // 1. Pre-manifest historical bundled assistant.md versions (58d7cda & 68a0fb9) upgrade cleanly,
    //    while user-edited prompt files and skill files are never overwritten.
    fs::write(&worker_path, "# user-customized worker prompt\n")?;
    fs::write(&skill_path, "# user-customized skill\n")?;

    for (rev, legacy_bytes) in [
        (
            "58d7cda",
            include_bytes!("fixtures/legacy_assistant_58d7cda.md").as_slice(),
        ),
        (
            "68a0fb9",
            include_bytes!("fixtures/legacy_assistant_68a0fb9.md").as_slice(),
        ),
    ] {
        let _ = fs::remove_file(&manifest_path);
        fs::write(&assistant_path, legacy_bytes)?;
        assert_ne!(fs::read_to_string(&assistant_path)?, bundled_assistant);

        if rev == "58d7cda" {
            output(agent(&home, tmp.path()).arg("init"))?;
        } else {
            output(agent(&home, tmp.path()).args(["config", "migrate"]))?;
        }

        assert_eq!(
            fs::read_to_string(&assistant_path)?,
            bundled_assistant,
            "unmodified historical bundled prompt {rev} should upgrade"
        );
        assert_eq!(
            fs::read_to_string(&worker_path)?,
            "# user-customized worker prompt\n"
        );
        assert_eq!(fs::read_to_string(&skill_path)?, "# user-customized skill\n");
    }

    // 2. Manifest-recorded prior bundled content upgrades even if not in static legacy table,
    //    whereas user-modified assistant.md is strictly preserved.
    let prior_release_bytes = b"# simulated prior bundled release\n";
    let prior_hash = {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(prior_release_bytes))
    };
    fs::write(&assistant_path, prior_release_bytes)?;
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "assistant.md": prior_hash
        }))?,
    )?;
    output(agent(&home, tmp.path()).args(["config", "migrate"]))?;
    assert_eq!(fs::read_to_string(&assistant_path)?, bundled_assistant);

    // 3. Hand-edited assistant.md diverges from manifest and must NOT be clobbered by init or migrate.
    let custom_assistant = "# my custom persona prompt\nkeep me\n";
    fs::write(&assistant_path, custom_assistant)?;
    output(agent(&home, tmp.path()).arg("init"))?;
    assert_eq!(fs::read_to_string(&assistant_path)?, custom_assistant);
    output(agent(&home, tmp.path()).args(["config", "migrate"]))?;
    assert_eq!(fs::read_to_string(&assistant_path)?, custom_assistant);

    Ok(())
}

#[test]
fn ensure_runtime_dirs_auto_upgrades_unmodified_bundled_prompts_on_existing_profile_startup()
-> Result<()> {
    let tmp = TempDir::new()?;
    let home = tmp.path().join("account");
    let root = home.join(".aumn/agent");
    output(agent(&home, tmp.path()).arg("init"))?;

    let prompts = root.join("prompts");
    let assistant_path = prompts.join("assistant.md");
    let worker_path = prompts.join("worker_calendar.md");
    let manifest_path = prompts.join(".bundled-manifest.json");
    let bundled_assistant = include_str!("../config/prompts/assistant.md");

    // Simulate an already-initialized legacy profile (`agent.toml` exists, so startup calls `ensure_runtime_dirs()`)
    let _ = fs::remove_file(&manifest_path);
    fs::write(
        &assistant_path,
        include_bytes!("fixtures/legacy_assistant_68a0fb9.md"),
    )?;
    fs::write(&worker_path, "# user-edited worker prompt\n")?;
    assert_ne!(fs::read_to_string(&assistant_path)?, bundled_assistant);

    // Normal runtime launch (`stats` goes through `ensure_runtime_dirs()`, NOT `init` or `config migrate`)
    output(agent(&home, tmp.path()).arg("stats"))?;
    assert_eq!(fs::read_to_string(&assistant_path)?, bundled_assistant);
    assert_eq!(
        fs::read_to_string(&worker_path)?,
        "# user-edited worker prompt\n"
    );

    // User-edited assistant.md MUST remain untouched across subsequent `ensure_runtime_dirs()` calls (`stats` & `config show`)
    let custom_assistant = "# customized assistant persona\ndo not overwrite\n";
    fs::write(&assistant_path, custom_assistant)?;
    output(agent(&home, tmp.path()).arg("stats"))?;
    assert_eq!(fs::read_to_string(&assistant_path)?, custom_assistant);
    output(
        agent(&home, tmp.path())
            .args(["config", "show", "--section", "timezone"]),
    )?;
    assert_eq!(fs::read_to_string(&assistant_path)?, custom_assistant);

    Ok(())
}
