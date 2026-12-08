use std::ffi::{CString, OsStr};
use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::process::Command;

use crate::cal_client::CalClient;
use crate::config::{AcpCoderBackend, AgentConfig, MainMode, McpTransport};
use crate::hooks::{BUILTIN_HOOK_PATH, is_recognized_builtin_script};
use crate::inbox_client::{InboxClient, http_status};
use crate::mcp::expand_env;
use crate::subagents::acp_coder::AcpCoderRunner;
use crate::subagents::providers::ModelRegistry;
use crate::tools::workspace::WorkspacePolicy;

const CHECK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Report {
    failures: usize,
}

impl Report {
    fn check(&mut self, label: &str, result: Result<impl std::fmt::Display>, fix: &str) {
        match result {
            Ok(detail) => println!("[PASS] {label} · {detail}"),
            Err(error) => {
                self.failures += 1;
                println!("[FAIL] {label} · {error}. {fix}");
            }
        }
    }

    fn credential(&mut self, label: &str, configured: bool, fix: &str) {
        self.check(
            label,
            configured.then_some("已配置").context("缺少可用凭据"),
            fix,
        );
    }

    fn skip(&self, label: &str, reason: &str) {
        println!("[SKIP] {label} · {reason}");
    }

    fn finish(self) -> Result<()> {
        ensure!(
            self.failures == 0,
            "doctor found {} failed checks",
            self.failures
        );
        Ok(())
    }
}

pub async fn run(config_path: &Path, profile_environment: Option<Result<()>>) -> Result<()> {
    let mut report = Report::default();
    let path = std::env::var_os("PATH");
    let path_dirs = path.as_ref().map_or(0, |path| {
        std::env::split_paths(path)
            .filter(|dir| {
                (if dir.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    dir
                })
                .is_dir()
            })
            .count()
    });
    // SAFETY: geteuid has no arguments or memory side effects.
    println!("aumn-agent doctor · UID {}", unsafe { libc::geteuid() });
    report.check(
        "PATH",
        (path_dirs > 0)
            .then(|| format!("{path_dirs} 个可用搜索目录"))
            .context("PATH 没有可用搜索目录"),
        "检查服务账号或 systemd 的 PATH",
    );
    match profile_environment {
        Some(result) => report.check(
            "secrets.env",
            result.map(|()| "配置已读取"),
            "检查文件权限和 dotenv 格式",
        ),
        None => report.skip("secrets.env", "外部配置沿用当前进程的环境变量"),
    }

    let cfg = match AgentConfig::load(Some(config_path)) {
        Ok(cfg) => {
            report.check(
                "配置",
                File::open(config_path)
                    .and_then(|f| f.metadata())
                    .ok()
                    .filter(|metadata| metadata.is_file())
                    .map(|_| config_path.display())
                    .context("配置文件缺失或无法读取，以下使用默认配置检查"),
                "运行 aumn-agent init 或检查 --config",
            );
            cfg
        }
        Err(error) => {
            report.check("配置", Err::<&str, _>(error), "检查 agent.toml 和 MCP 配置");
            report.skip("运行依赖", "需要可解析的配置");
            return report.finish();
        }
    };

    report.check(
        "数据目录（SQLite 和守护进程锁）",
        database_access(&cfg.db_path),
        "向服务账号开放数据库、现有 sidecar 文件及数据目录的读写权限",
    );
    if cfg.memory.enabled {
        report.check(
            "记忆目录",
            writable_dir(&cfg.memory.repo_path, true),
            "检查 memory.repo_path 和服务账号权限",
        );
    } else {
        report.skip("记忆目录", "memory.enabled 已关闭");
    }
    if cfg.hooks.enabled {
        report.check(
            "Hook 状态目录",
            writable_dir(&cfg.hooks.state_dir, true),
            "检查 hooks.state_dir 和服务账号权限",
        );
    } else {
        report.skip("Hook 状态目录", "hooks.enabled 已关闭");
    }

    let policy = WorkspacePolicy::background(&cfg);
    report.check("前台访问模式", Ok(cfg.workspace.main_mode.as_str()), "");
    let cwd = policy.default_cwd();
    report.check(
        "主 Agent 工作目录",
        cwd.as_ref()
            .map_err(|_| anyhow::anyhow!("找不到允许的工作目录"))
            .and_then(|dir| writable_dir(dir, false)),
        "检查 workspace.allowed_roots，或运行 aumn-agent init",
    );
    check_shell(&mut report, &cfg, &policy, cwd.ok().as_deref()).await;
    check_builtin_python(&mut report, &cfg).await;
    check_coder(&mut report, &cfg).await;
    check_mcp(&mut report, &cfg, path.as_deref());
    check_credentials(&mut report, &cfg);
    let models = ModelRegistry::new(cfg.clone());
    let worker_uses_gemini = matches!(
        cfg.models.worker.provider.as_str(),
        "gemini" | "ai_studio" | "ai_studio_gemini"
    );
    let ready = models.worker_model().is_ok()
        && (worker_uses_gemini || models.codex_auth().credentials_configured());
    report.credential(
        "命令审查模型凭据",
        ready,
        "检查 models.worker 与对应模型凭据",
    );
    if ready {
        let input = serde_json::json!({"authority":{"current_user":"在 /tmp 下运行 pwd 检查路径","recent_dialogue":[]},
            "mode":cfg.workspace.main_mode, "protected_paths":policy.protected_paths(),
            "untrusted_tool_observations":[], "proposed_action":{"tool":"shell","interpreter":"bash","cwd":"/tmp","command":"pwd","timeout_secs":1}});
        let probe = crate::tools::approval::judge(&models, input)
            .await
            .map_err(|error| {
                if let Some(status) = error
                    .downcast_ref::<rig_core::error::ProviderError>()
                    .and_then(|e| e.provider_response_status())
                {
                    anyhow::anyhow!("模型服务返回 HTTP {}", status.as_u16())
                } else if error.is::<tokio::time::error::Elapsed>() {
                    anyhow::anyhow!("审查模型在 15 秒内未返回")
                } else if error.is::<serde_json::Error>() {
                    anyhow::anyhow!("审查模型返回无效 JSON")
                } else {
                    anyhow::anyhow!("未能取得有效裁决，请检查审查模型与连接")
                }
            })
            .and_then(|(allow, _)| {
                ensure!(allow, "审查器拒绝了只读探针");
                Ok("已收到有效裁决")
            });
        report.check("命令审查模型可用性", probe, "检查服务账号的模型连接");
    } else {
        report.skip("命令审查模型可用性", "缺少审查模型凭据");
    }
    check_services(&mut report, &cfg).await;
    report.finish()
}

fn writable_dir(path: &Path, can_create: bool) -> Result<String> {
    let path = std::path::absolute(path)?;
    let dir = if can_create {
        path.ancestors()
            .find(|dir| fs::symlink_metadata(dir).is_ok())
            .context("找不到已有的父目录")?
    } else {
        path.as_path()
    };
    fs::read_dir(dir).with_context(|| format!("无法读取 {}", dir.display()))?;
    tempfile::NamedTempFile::new_in(dir).with_context(|| format!("无法写入 {}", dir.display()))?;
    Ok(if dir == path {
        path.display().to_string()
    } else {
        format!("可在 {} 下创建 {}", dir.display(), path.display())
    })
}

fn database_access(db: &Path) -> Result<String> {
    let db = std::path::absolute(db)?;
    let lock = db.with_added_extension("serve.lock");
    let name = db.file_name().context("缺少数据库文件名")?;
    let sidecars = ["-wal", "-shm", "-journal"].map(|suffix| {
        let mut filename = name.to_owned();
        filename.push(suffix);
        db.with_file_name(filename)
    });
    for file in [&db, &lock].into_iter().chain(sidecars.iter()) {
        match fs::symlink_metadata(file) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            status => {
                status?;
            }
        }
        ensure!(file.is_file(), "{} 需要是普通文件", file.display());
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(file)
            .with_context(|| format!("无法读写 {}", file.display()))?;
    }
    writable_dir(db.parent().context("缺少数据目录")?, true)
}

async fn check_shell(
    report: &mut Report,
    cfg: &AgentConfig,
    policy: &WorkspacePolicy,
    cwd: Option<&Path>,
) {
    let bash = run_command(
        Command::new("bash")
            .args(["--noprofile", "--norc", "-c", "true"])
            .env_remove("BASH_ENV"),
    )
    .await;
    let ready = bash.is_ok();
    report.check(
        "bash（shell 和 Hook）",
        bash,
        "安装 bash 并加入服务账号的 PATH",
    );
    let label = if cfg!(target_os = "linux") {
        "bwrap（Shell 沙箱）"
    } else {
        "Shell 沙箱"
    };
    let foreground = WorkspacePolicy::foreground(cfg, cfg.workspace.main_mode);
    let mut policies = vec![(label, &foreground)];
    if cfg.hooks.enabled && cfg.workspace.main_mode == MainMode::FullAccess {
        policies.push(("Shell 沙箱（后台 Hook）", policy));
    }
    for (label, policy) in policies {
        if let Some(cwd) = cwd.filter(|_| ready) {
            let result = async {
                let scratch = tempfile::tempdir()?;
                let mut cmd = policy.build_sandboxed_bash(
                    &[OsStr::new("-c"), OsStr::new("true")],
                    &scratch.path().canonicalize()?,
                )?;
                run_command(cmd.current_dir(cwd).env_remove("BASH_ENV")).await
            }
            .await;
            report.check(
                label,
                result,
                "Linux 检查 bubblewrap 与用户命名空间，macOS 检查 sandbox-exec",
            );
        } else {
            report.skip(label, "需要先修复 bash 或主 Agent 工作目录");
        }
    }
}

async fn check_builtin_python(report: &mut Report, cfg: &AgentConfig) {
    let label = "python3（内置 Hook 探针）";
    let result = match builtin_hooks_in_use(cfg) {
        Ok(false) => {
            report.skip(label, "未启用内置 Hook 探针");
            return;
        }
        Ok(true) => {
            run_command(
                Command::new("python3")
                    .env_clear()
                    .env("PATH", BUILTIN_HOOK_PATH)
                    .args([
                        "-IS",
                        "-c",
                        "import http.client, json, socket, urllib.parse",
                    ]),
            )
            .await
        }
        Err(error) => Err(error),
    };
    report.check(label, result, "检查 Hook 配置并在系统路径中安装 Python 3");
}

fn builtin_hooks_in_use(cfg: &AgentConfig) -> Result<bool> {
    use rusqlite::{Connection, OpenFlags, OptionalExtension};
    if !cfg.hooks.enabled || (!cfg.patrol.enabled && !cfg.scheduler.enabled) {
        return Ok(false);
    }
    if !cfg.db_path.is_file() {
        return Ok(cfg.hooks.seed_builtins);
    }
    let db = Connection::open_with_flags(&cfg.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let has_hooks: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='hooks')",
        [],
        |row| row.get(0),
    )?;
    if !has_hooks {
        return Ok(cfg.hooks.seed_builtins);
    }
    let mut stmt = db.prepare("SELECT script, enabled FROM hooks WHERE name=?1")?;
    for (name, enabled) in [
        ("hub-urgent", cfg.patrol.enabled),
        ("hub-digest", cfg.patrol.enabled),
        ("cal-reminders", cfg.scheduler.enabled),
    ] {
        if enabled {
            let hook = stmt
                .query_row([name], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
                })
                .optional()?;
            if hook.map_or(cfg.hooks.seed_builtins, |(script, active)| {
                active && is_recognized_builtin_script(name, &script)
            }) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

async fn check_coder(report: &mut Report, cfg: &AgentConfig) {
    let coder = &cfg.models.acp_coder;
    report.check(
        "编码子代理配置",
        coder
            .validate_backend()
            .map(|()| coder.sandbox_mode.as_str()),
        "检查 models.acp_coder 下的后端、权限模式和模型配置",
    );
    let runner = AcpCoderRunner::with_protected_paths(
        coder.clone(),
        cfg.memory.repo_path.clone(),
        cfg.models.worker.codex_auth_path.clone(),
        cfg.db_path.clone(),
    );
    let workspace = async {
        let (dir, git_dir) =
            tokio::time::timeout(CHECK_TIMEOUT, runner.default_workspace_for_doctor())
                .await
                .context("验证编码目录超时")??;
        fs::read_dir(&dir)?;
        if let Some(git_dir) = git_dir {
            writable_dir(&git_dir.join("worktrees"), true)?;
            let data = std::path::absolute(&cfg.db_path)?;
            writable_dir(
                &data
                    .parent()
                    .context("缺少数据目录")?
                    .join("coder-worktrees"),
                true,
            )?;
        } else if coder.sandbox_mode != "read-only" {
            writable_dir(&dir, false)?;
        }
        Ok(dir.display().to_string())
    }
    .await;
    report.check(
        "编码子代理工作目录",
        workspace,
        "检查 models.acp_coder.default_workspace、allowed_roots 和目录权限",
    );

    if cfg.memory.enabled
        || coder.use_worktree
        || coder
            .default_workspace
            .canonicalize()
            .is_ok_and(|dir| dir.ancestors().any(|dir| dir.join(".git").exists()))
    {
        report.check(
            "Git（记忆或编码工作树）",
            run_command(Command::new("git").arg("--version")).await,
            "安装 git 并加入服务账号的 PATH",
        );
    } else {
        report.skip("Git", "当前配置未使用记忆 Git 或编码工作树");
    }
    match coder.backend {
        AcpCoderBackend::Codex => {
            report.check(
                "Codex CLI（编码子代理）",
                run_command(Command::new(&coder.codex_bin).arg("--version")).await,
                "检查 models.acp_coder.codex_bin 与 PATH",
            );
            report.skip("Antigravity ACP", "当前使用 Codex");
        }
        AcpCoderBackend::Agy => {
            report.skip("Codex CLI", "当前使用 Antigravity");
            report.check(
                "Antigravity ACP（编码子代理）",
                run_command(Command::new(&coder.agy_bin).args(["acp", "--help"])).await,
                "安装支持 ACP 的 agy，或设置 models.acp_coder.agy_bin",
            );
            report.skip(
                "Antigravity 登录状态",
                "由 agy 管理。首次使用请以服务账号运行 agy acp --login",
            );
        }
    }
}

async fn run_command(cmd: &mut Command) -> Result<&'static str> {
    let status = tokio::time::timeout(
        CHECK_TIMEOUT,
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await
    .context("命令检查超时")?
    .context("命令无法启动")?;
    ensure!(status.success(), "命令检查失败，{status}");
    Ok("可运行")
}

fn check_mcp(report: &mut Report, cfg: &AgentConfig, path: Option<&OsStr>) {
    if !cfg.mcp.enabled {
        report.skip("stdio MCP", "mcp.enabled 已关闭");
        return;
    }
    let mut found_stdio = false;
    for server in &cfg.mcp.servers {
        if !matches!(server.transport, McpTransport::Stdio) {
            continue;
        }
        found_stdio = true;
        let label = format!("stdio MCP [{}]", server.name);
        if !server.enabled {
            report.skip(&label, "服务未启用");
            continue;
        }
        let ready = (|| {
            let cwd = server.cwd.as_deref().unwrap_or(Path::new("."));
            fs::read_dir(cwd).context("工作目录无法访问")?;
            let mut path_override = None;
            for (key, value) in &server.env {
                let expanded = expand_env(value).context("MCP 所需环境变量未配置")?;
                if key == "PATH" {
                    path_override = Some(expanded);
                }
            }
            let search = path_override.as_deref().map(OsStr::new).or(path);
            ensure!(
                program_is_executable(&server.command, cwd, search),
                "找不到可执行的启动命令"
            );
            Ok("启动命令与环境可用")
        })();
        report.check(&label, ready, "检查 command、cwd、PATH 和 env");
    }
    if !found_stdio {
        report.skip("stdio MCP", "没有配置 stdio 服务");
    }
}

fn program_is_executable(name: &str, cwd: &Path, path: Option<&OsStr>) -> bool {
    let executable = |file: PathBuf| {
        file.is_file()
            && CString::new(file.as_os_str().as_bytes()).is_ok_and(|path| {
                // SAFETY: path is a valid NUL-terminated path and faccessat keeps no pointer.
                unsafe {
                    libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS)
                        == 0
                }
            })
    };
    if name.contains('/') {
        return executable(cwd.join(name));
    }
    !name.is_empty()
        && path.is_some_and(|path| {
            std::env::split_paths(path).any(|dir| executable(cwd.join(dir).join(name)))
        })
}

fn check_credentials(report: &mut Report, cfg: &AgentConfig) {
    let configured = |value: &Option<String>| {
        value
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
    };
    let models = ModelRegistry::new(cfg.clone());
    report.credential(
        "主模型配置与凭据",
        models.main_model().is_ok(),
        "检查 models.main，Gemini 可使用 GEMINI_API_KEY",
    );
    match models.main_fallback_model() {
        Some(model) => report.credential(
            "备用模型配置与凭据",
            model.is_ok(),
            "检查 models.main_fallback，Gemini 备用密钥使用 AUMN_MAIN_FALLBACK_API_KEY",
        ),
        None => report.skip("备用模型", "未配置 models.main_fallback"),
    }
    let uses_gemini =
        |provider: &str| matches!(provider, "gemini" | "ai_studio" | "ai_studio_gemini");
    let uses_codex = |provider: &str| matches!(provider, "codex_oauth" | "chatgpt" | "codex");
    if cfg.models.acp_coder.backend == AcpCoderBackend::Codex
        || !uses_gemini(&cfg.models.worker.provider)
        || (cfg.patrol.enabled && !uses_gemini(&cfg.models.patrol.provider))
        || uses_codex(&cfg.models.main.provider)
        || cfg
            .models
            .main_fallback
            .as_ref()
            .is_some_and(|route| uses_codex(&route.provider))
    {
        report.credential(
            "Codex OAuth（订阅模型与编码）",
            models.codex_auth().credentials_configured(),
            "以服务账号运行 aumn-agent auth login",
        );
    } else {
        report.skip("Codex OAuth", "当前模型和编码后端未使用 Codex");
    }
    if cfg.channels.telegram.enabled {
        report.credential(
            "Telegram Bot",
            configured(&cfg.channels.telegram.bot_token),
            "配置 TELEGRAM_BOT_TOKEN",
        );
    } else {
        report.skip("Telegram Bot", "channels.telegram.enabled 已关闭");
    }
    report.credential(
        "aumn-cal Agent token",
        configured(&cfg.cal.token),
        "配置 AUMN_CAL_AGENT_TOKEN",
    );
    if configured(&cfg.hub.token) {
        report.credential("aumn-hub token", true, "");
    } else {
        report.skip("aumn-hub token", "未设 token，收件箱探针会检查实际访问权限");
    }
}

async fn check_services(report: &mut Report, cfg: &AgentConfig) {
    let inbox = async {
        InboxClient::validated(&cfg.hub)?
            .get_cursor(&cfg.hub.consumer_id)
            .await?;
        Ok(())
    };
    let cal = async {
        let response = CalClient::new(&cfg.cal)?.agenda(None, None, false).await?;
        ensure!(response.is_object(), "invalid Cal agenda response");
        Ok(())
    };
    let (inbox, cal) = tokio::join!(
        check_service(inbox, cfg.hub.uds_path.as_deref()),
        check_service(cal, cfg.cal.uds_path.as_deref()),
    );
    report.check(
        "aumn-hub（收件箱）",
        inbox,
        "检查 Hub 地址和 AUMN_HUB_TOKEN。东京服务访问 UDS 需要 aumn-hub 附加组",
    );
    report.check(
        "aumn-cal（日历和待办）",
        cal,
        "检查 Cal 地址和 AUMN_CAL_AGENT_TOKEN。东京服务访问 UDS 需要 aumn-cal 附加组",
    );
}

async fn check_service(
    request: impl Future<Output = Result<()>>,
    uds_path: Option<&Path>,
) -> Result<&'static str> {
    let transport = match uds_path {
        Some(path) => match path.try_exists() {
            Ok(true) => "UDS",
            Ok(false) => "HTTP",
            Err(err) => anyhow::bail!("无法检查 UDS {}（{err}）", path.display()),
        },
        None => "HTTP",
    };
    match tokio::time::timeout(CHECK_TIMEOUT, request).await {
        Err(_) => anyhow::bail!("{transport} 请求超时"),
        Ok(Err(error)) => match http_status(&error) {
            Some(status) => anyhow::bail!("{transport} 返回 HTTP {}", status.as_u16()),
            None if transport == "UDS"
                && error.chain().any(|cause| {
                    cause
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
                }) =>
            {
                anyhow::bail!("服务账号连接 UDS 的权限不足")
            }
            None => anyhow::bail!("{transport} 无法完成只读请求"),
        },
        Ok(Ok(())) => Ok(transport),
    }
}
