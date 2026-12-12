use std::ffi::{CString, OsStr};
use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::process::Command;

use crate::cal_client::CalClient;
use crate::config::{AcpCoderBackend, AgentConfig, MainMode, McpTransport, ModelRouteConfig};
use crate::hooks::{
    BUILTIN_HOOK_PATH, SERVICE_HOOK_NAMES, SERVICE_HOOK_RECOVERY, hook_schedule_disabled,
};
use crate::inbox_client::InboxClient;
use crate::mcp::expand_env;
use crate::service_probe::{Failure, ProbeError, ProbeResult, Transport};
use crate::store::{ServiceHookStatus, read_service_hook_statuses};
use crate::subagents::acp_coder::AcpCoderRunner;
use crate::subagents::providers::{
    ModelRegistry, ProviderKind, classify_provider, valid_model_alias,
};
use crate::tools::workspace::WorkspacePolicy;

const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct Report {
    failures: usize,
}

impl Report {
    fn check(&mut self, label: &str, result: Result<impl std::fmt::Display>, fix: &str) {
        match result {
            Ok(detail) => println!("[PASS] {label} · {detail}"),
            Err(error) => self.fail(label, error, fix),
        }
    }

    fn fail(&mut self, label: &str, detail: impl std::fmt::Display, fix: &str) {
        self.failures += 1;
        println!("[FAIL] {label} · {detail}. {fix}");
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
    run_checks(config_path, profile_environment, false).await
}

pub async fn run_services(
    config_path: &Path,
    profile_environment: Option<Result<()>>,
) -> Result<()> {
    run_checks(config_path, profile_environment, true).await
}

async fn run_checks(
    config_path: &Path,
    profile_environment: Option<Result<()>>,
    services_only: bool,
) -> Result<()> {
    let mut report = Report::default();
    let path = std::env::var_os("PATH");
    // SAFETY: geteuid has no arguments or memory side effects.
    println!("aumn-agent doctor · UID {}", unsafe { libc::geteuid() });
    if !services_only {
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
        report.check(
            "PATH",
            (path_dirs > 0)
                .then(|| format!("{path_dirs} 个可用搜索目录"))
                .context("PATH 没有可用搜索目录"),
            "检查服务账号或 systemd 的 PATH",
        );
    }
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
            let readable = File::open(config_path)
                .and_then(|f| f.metadata())
                .is_ok_and(|metadata| metadata.is_file());
            let missing = if services_only {
                "需要已有的可读配置文件"
            } else {
                "配置文件缺失或无法读取，以下使用默认配置检查"
            };
            report.check(
                "配置",
                readable.then(|| config_path.display()).context(missing),
                "运行 aumn-agent init 或检查 --config",
            );
            if services_only && !readable {
                report.skip("内部服务探测", "需要先选定配置");
                return report.finish();
            }
            cfg
        }
        Err(error) => {
            report.check("配置", Err::<&str, _>(error), "检查 agent.toml 和 MCP 配置");
            let label = if services_only {
                "内部服务探测"
            } else {
                "运行依赖"
            };
            report.skip(label, "需要可解析的配置");
            return report.finish();
        }
    };

    let hooks = read_service_hook_statuses(&cfg.db_path);
    if !services_only {
        check_runtime(&mut report, &cfg, path.as_deref(), hooks.as_deref().ok()).await;
    }
    check_services(&mut report, &cfg).await;
    check_service_hooks(&mut report, &cfg, hooks.as_deref());
    report.finish()
}

async fn check_runtime(
    report: &mut Report,
    cfg: &AgentConfig,
    path: Option<&OsStr>,
    hooks: Option<&[ServiceHookStatus]>,
) {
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
    if cfg.research.enabled {
        let prompt_path = cfg.prompts_dir.join(&cfg.research.prompt_file);
        report.check(
            "主动研究提示词与预算",
            (prompt_path.is_file()
                && cfg.research.interval_secs > 0
                && cfg.research.max_daily_runs > 0
                && cfg.research.max_daily_runs_per_item > 0)
                .then(|| {
                    format!(
                        "{}（心跳 {}s，每日预算 {} 次）",
                        prompt_path.display(),
                        cfg.research.interval_secs,
                        cfg.research.max_daily_runs
                    )
                })
                .context("主动研究提示词缺失或预算参数无效"),
            "运行 aumn-agent init 同步内置提示词，或检查 [research] 配置段",
        );
    } else {
        report.skip("主动研究提示词与预算", "research.enabled 已关闭");
    }

    let policy = WorkspacePolicy::background(cfg);
    report.check("前台访问模式", Ok(cfg.workspace.main_mode.as_str()), "");
    let cwd = policy.default_cwd();
    report.check(
        "主 Agent 工作目录",
        cwd.as_ref()
            .map_err(|_| anyhow::anyhow!("找不到允许的工作目录"))
            .and_then(|dir| writable_dir(dir, false)),
        "检查 workspace.allowed_roots，或运行 aumn-agent init",
    );
    check_shell(report, cfg, &policy, cwd.ok().as_deref()).await;
    check_builtin_python(report, cfg, hooks).await;
    check_coder(report, cfg).await;
    check_mcp(report, cfg, path);
    check_browser(report, cfg, path);
    check_credentials(report, cfg);
    let models = ModelRegistry::new(cfg.clone());
    let worker_kind = classify_provider(&cfg.models.worker.provider);
    let ready = models.worker_model().is_ok()
        && (worker_kind != ProviderKind::CodexOAuth
            || models.codex_auth().credentials_configured());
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
    let pty_label = "PTY（交互式终端）";
    if !cfg.workspace.pty_enabled {
        report.skip(pty_label, "workspace.pty_enabled 已关闭");
    } else if let Some(cwd) = cwd.filter(|_| ready) {
        let pty_res = crate::tools::pty::probe_pty_sandbox(&foreground, cwd)
            .await
            .map(|()| "openpty 与受控 TTY 沙箱可用");
        report.check(
            pty_label,
            pty_res,
            "检查宿主机 devpts / openpty 权限及 Shell 沙箱配置",
        );
    } else {
        report.skip(pty_label, "需要先修复 bash 或主 Agent 工作目录");
    }
}

async fn check_builtin_python(
    report: &mut Report,
    cfg: &AgentConfig,
    hooks: Option<&[ServiceHookStatus]>,
) {
    let label = "python3（内置 Hook 探针）";
    if !cfg.hooks.enabled || (!cfg.patrol.enabled && !cfg.scheduler.enabled) {
        report.skip(label, "未启用内置 Hook 探针");
        return;
    }
    let Some(hooks) = hooks else {
        report.skip(label, "无法读取内置 Hook 状态");
        return;
    };
    let needed = SERVICE_HOOK_NAMES.into_iter().any(|name| {
        hook_schedule_disabled(cfg, name).is_none()
            && hooks
                .iter()
                .find(|hook| hook.name == name)
                .map_or(cfg.hooks.seed_builtins, |hook| {
                    hook.recognized && hook.enabled && !hook.circuit_open
                })
    });
    if !needed {
        report.skip(label, "未启用内置 Hook 探针");
        return;
    }
    let result = run_command(
        Command::new("python3")
            .env_clear()
            .env("PATH", BUILTIN_HOOK_PATH)
            .args([
                "-IS",
                "-c",
                "import http.client, json, socket, urllib.parse",
            ]),
    )
    .await;
    report.check(label, result, "检查 Hook 配置并在系统路径中安装 Python 3");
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
    if coder.enabled_backends().contains(&AcpCoderBackend::Codex) {
        report.check(
            "Codex CLI（编码子代理）",
            run_command(Command::new(&coder.codex_bin).arg("--version")).await,
            "检查 models.acp_coder.codex_bin 与 PATH",
        );
        if let Some(adapter) = coder.codex_adapter() {
            report.check(
                "Codex ACP 适配器",
                run_command(Command::new(&adapter).arg("--version")).await,
                "检查 models.acp_coder.codex_acp_bin 和 PATH，或留空使用 codex exec",
            );
        } else {
            report.skip("Codex ACP 适配器", "未启用或未安装，将使用 codex exec");
        }
    } else {
        report.skip("Codex CLI", "当前使用 Antigravity");
    }
    if coder.enabled_backends().contains(&AcpCoderBackend::Agy) {
        report.check(
            "Antigravity ACP（编码子代理）",
            run_command(Command::new(&coder.agy_bin).args(["acp", "--help"])).await,
            "安装支持 ACP 的 agy，或设置 models.acp_coder.agy_bin",
        );
        report.skip(
            "Antigravity 登录状态",
            "由 agy 管理。首次使用请以服务账号运行 agy acp --login",
        );
    } else {
        report.skip("Antigravity ACP", "当前使用 Codex");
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

fn check_browser(report: &mut Report, cfg: &AgentConfig, path: Option<&OsStr>) {
    let label = "ego-browser（浏览器工具）";
    if !cfg.browser.enabled {
        report.skip(label, "browser.enabled 已关闭");
        return;
    }
    let ready = (|| {
        if let Some(server) = cfg
            .browser
            .server_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            ensure!(
                server.len() <= 64
                    && server
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
                "browser.server_name 格式无效"
            );
        }
        let bin = crate::config::expand_tilde(Path::new(&cfg.browser.ego_browser_bin));
        ensure!(
            program_is_executable(&bin.to_string_lossy(), Path::new("."), path),
            "找不到可执行的 ego-browser 命令"
        );
        Ok("启动命令可用")
    })();
    report.check(
        label,
        ready,
        "检查 browser.ego_browser_bin（或 AUMN_BROWSER_BIN / EGO_BROWSER_BIN）与 PATH",
    );
}

fn check_credentials(report: &mut Report, cfg: &AgentConfig) {
    let configured = |value: &Option<String>| {
        value
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
    };
    let models = ModelRegistry::new(cfg.clone());
    let codex_ready = models.codex_auth().credentials_configured();
    let route_ready = |route: &ModelRouteConfig, built_ok: bool| {
        built_ok && (classify_provider(&route.provider) != ProviderKind::CodexOAuth || codex_ready)
    };
    report.credential(
        "主模型配置与凭据",
        route_ready(&cfg.models.main, models.main_model().is_ok()),
        "检查 models.main（Gemini 可配置 GEMINI_API_KEY，DeepSeek 可配置 DEEPSEEK_API_KEY，Codex OAuth 运行 aumn-agent auth login）",
    );
    match (&cfg.models.main_fallback, models.main_fallback_model()) {
        (Some(route), _) if classify_provider(&route.provider) == ProviderKind::Disabled => {
            report.skip("备用模型", "models.main_fallback 已禁用");
        }
        (Some(route), Some(model)) => {
            let fix = match classify_provider(&route.provider) {
                ProviderKind::DeepSeek => {
                    "检查 models.main_fallback，DeepSeek 备用密钥可配置 DEEPSEEK_API_KEY 或 AUMN_MAIN_FALLBACK_API_KEY"
                }
                ProviderKind::CodexOAuth => {
                    "检查 models.main_fallback，以服务账号运行 aumn-agent auth login"
                }
                ProviderKind::OpenAi => {
                    "检查 models.main_fallback，OpenAI 兼容备用密钥可配置 AUMN_MAIN_FALLBACK_API_KEY 或 OPENAI_API_KEY"
                }
                ProviderKind::Gemini => {
                    "检查 models.main_fallback，Gemini 备用密钥使用 AUMN_MAIN_FALLBACK_API_KEY"
                }
                ProviderKind::Disabled | ProviderKind::Unknown => {
                    "检查 models.main_fallback.provider（支持 deepseek、gemini、openai、codex_oauth）及对应凭据（如 DEEPSEEK_API_KEY / AUMN_MAIN_FALLBACK_API_KEY）"
                }
            };
            report.credential(
                "备用模型配置与凭据",
                route_ready(route, model.is_ok()),
                fix,
            );
        }
        _ => report.skip(
            "备用模型",
            "未配置 models.main_fallback（可在 secrets.env 设置 DEEPSEEK_API_KEY 自动启用 DeepSeek 备用模型）",
        ),
    }
    match &cfg.models.advisor {
        Some(route) if classify_provider(&route.provider) == ProviderKind::Disabled => {
            report.skip("顾问模型", "models.advisor 已禁用");
        }
        Some(route) => {
            let fix = match classify_provider(&route.provider) {
                ProviderKind::CodexOAuth => {
                    "检查 models.advisor，以服务账号运行 aumn-agent auth login"
                }
                ProviderKind::DeepSeek => {
                    "检查 models.advisor，配置 AUMN_ADVISOR_API_KEY 或 DEEPSEEK_API_KEY"
                }
                ProviderKind::Gemini => {
                    "检查 models.advisor，配置 AUMN_ADVISOR_API_KEY 或 GEMINI_API_KEY"
                }
                ProviderKind::OpenAi => {
                    "检查 models.advisor，配置 AUMN_ADVISOR_API_KEY 或 OPENAI_API_KEY"
                }
                ProviderKind::Disabled | ProviderKind::Unknown => {
                    "检查 models.advisor.provider（支持 codex_oauth、openai、deepseek、gemini）及对应凭据（如 AUMN_ADVISOR_API_KEY）"
                }
            };
            report.credential(
                "顾问模型配置与凭据",
                route_ready(route, models.advisor_model().is_ok()),
                fix,
            );
        }
        None if models.is_advisor_available() => {
            report.credential(
                "顾问模型配置与凭据",
                true,
                "以服务账号运行 aumn-agent auth login 或配置 AUMN_ADVISOR_API_KEY",
            );
        }
        None => report.skip(
            "顾问模型",
            "未显式配置 models.advisor 且未登录 Codex OAuth（ask_advisor 未挂载）",
        ),
    }
    for (name, route) in &cfg.models.aliases {
        if !valid_model_alias(name) {
            report.fail(
                "模型别名配置",
                "存在格式无效的 models.aliases 键名（不可为 default，仅允许 ASCII 字母、数字、-、_）",
                "检查 agent.toml 中的 [models.aliases.*]",
            );
            continue;
        }
        let kind = classify_provider(&route.provider);
        if kind == ProviderKind::Disabled {
            report.skip(&format!("模型别名 [{name}]"), "已禁用");
            continue;
        }
        let fix = match kind {
            ProviderKind::CodexOAuth => {
                "检查 models.aliases，以服务账号运行 aumn-agent auth login"
            }
            ProviderKind::DeepSeek => {
                "检查 models.aliases，配置 api_key 或 DEEPSEEK_API_KEY"
            }
            ProviderKind::Gemini => {
                "检查 models.aliases，配置 api_key 或 GEMINI_API_KEY"
            }
            ProviderKind::OpenAi => {
                "检查 models.aliases，配置 model 与 api_key（或 OPENAI_API_KEY）"
            }
            ProviderKind::Disabled | ProviderKind::Unknown => {
                "检查 models.aliases.*.provider（支持 gemini、deepseek、openai、codex_oauth）及对应凭据"
            }
        };
        report.credential(
            &format!("模型别名 [{name}] 配置与凭据"),
            route_ready(route, models.foreground_model(Some(name)).is_ok()),
            fix,
        );
    }
    if cfg.patrol.enabled {
        let patrol_kind = classify_provider(&cfg.models.patrol.provider);
        let patrol_ready = models.patrol_model().is_ok()
            && (patrol_kind != ProviderKind::CodexOAuth || codex_ready);
        let fix = match patrol_kind {
            ProviderKind::Gemini => "检查 models.patrol，配置 GEMINI_API_KEY",
            ProviderKind::DeepSeek => "检查 models.patrol，配置 DEEPSEEK_API_KEY",
            ProviderKind::OpenAi => "检查 models.patrol，配置 model 与 OPENAI_API_KEY",
            ProviderKind::CodexOAuth => "检查 models.patrol，以服务账号运行 aumn-agent auth login",
            ProviderKind::Disabled | ProviderKind::Unknown => {
                "检查 models.patrol.provider（支持 gemini、deepseek、openai、codex_oauth）及对应凭据"
            }
        };
        report.credential("后台巡检模型凭据", patrol_ready, fix);
    } else {
        report.skip("后台巡检模型", "patrol.enabled 已关闭");
    }
    if !cfg.research.enabled {
        report.skip("主动研究模型", "research.enabled 已关闭");
    } else if cfg.models.research.is_disabled() {
        report.skip("主动研究模型", "models.research 已显式禁用");
    } else {
        let research_ready = models.is_research_model_ready();
        let route_label = models.research_route_label();
        report.check(
            "主动研究模型配置与凭据",
            research_ready
                .then(|| format!("已配置（{route_label}）"))
                .context("缺少可用主动研究模型凭据"),
            "检查 [models.research]（默认 inherit 回退 worker/main；独立配置可设 AUMN_RESEARCH_API_KEY 或对应服务商凭据）",
        );
    }
    let uses_codex = |provider: &str| classify_provider(provider) == ProviderKind::CodexOAuth;
    if cfg
        .models
        .acp_coder
        .enabled_backends()
        .contains(&AcpCoderBackend::Codex)
        || uses_codex(&cfg.models.worker.provider)
        || (cfg.patrol.enabled && uses_codex(&cfg.models.patrol.provider))
        || (cfg.research.enabled
            && !cfg.models.research.is_inherit()
            && uses_codex(&cfg.models.research.provider))
        || uses_codex(&cfg.models.main.provider)
        || cfg
            .models
            .main_fallback
            .as_ref()
            .is_some_and(|route| uses_codex(&route.provider))
        || match &cfg.models.advisor {
            Some(route) => uses_codex(&route.provider),
            None => models.is_advisor_available(),
        }
        || cfg
            .models
            .aliases
            .values()
            .any(|route| uses_codex(&route.provider))
    {
        report.credential(
            "Codex OAuth（订阅模型与编码）",
            codex_ready,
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
        let client = InboxClient::validated(&cfg.hub).map_err(|_| ProbeError::configuration())?;
        client.probe_cursor(&cfg.hub.consumer_id).await
    };
    let cal = async {
        let client = CalClient::new(&cfg.cal).map_err(|_| ProbeError::configuration())?;
        client.probe_agenda().await
    };
    let (inbox, cal) = tokio::join!(inbox, cal);
    show_service(report, "aumn-hub（收件箱）", "hub", "AUMN_HUB_TOKEN", inbox);
    show_service(
        report,
        "aumn-cal（日历和待办）",
        "cal",
        "AUMN_CAL_AGENT_TOKEN",
        cal,
    );
}

fn show_service(report: &mut Report, label: &str, config: &str, token: &str, result: ProbeResult) {
    let error = match result {
        Ok(transport) => {
            report.check(label, Ok(format!("{transport} · 只读 API 访问通过")), "");
            return;
        }
        Err(error) => error,
    };
    let (issue, fix) = match error.failure {
        Failure::Configuration => (
            "配置无效".into(),
            format!("核对 {config}.http_base_url 以及 {token} 的配置格式"),
        ),
        Failure::SocketInspection | Failure::SocketPermission => (
            if error.failure == Failure::SocketInspection {
                "无法检查 UDS"
            } else {
                "服务账号连接 UDS 的权限不足"
            }
            .into(),
            format!("核对 {config}.uds_path、父目录权限和服务账号的附加组"),
        ),
        Failure::Unreachable => (
            "连接不可达".into(),
            if matches!(error.transport, Some(Transport::Uds)) {
                format!("核对 {config}.uds_path 和套接字监听状态")
            } else {
                format!("核对 {config}.http_base_url、服务监听和 TLS 配置")
            },
        ),
        Failure::Timeout => (
            "请求超时".into(),
            "检查服务负载、日志和连接路径，再运行 doctor 复查".into(),
        ),
        Failure::Status(reqwest::StatusCode::UNAUTHORIZED) => (
            "认证失败（HTTP 401）".into(),
            format!("核对服务账号加载的 {token} 是否有效"),
        ),
        Failure::Status(reqwest::StatusCode::FORBIDDEN) => (
            "授权被拒绝（HTTP 403）".into(),
            format!("核对 {token} 的 API 权限和服务端访问策略"),
        ),
        Failure::Status(status) if status.is_server_error() => (
            format!("服务故障（HTTP {}）", status.as_u16()),
            "检查对应服务日志及其依赖，再运行 doctor 复查".into(),
        ),
        Failure::Status(status) => (
            format!("API 返回非预期状态（HTTP {}）", status.as_u16()),
            format!("核对 {config}.http_base_url 的路径前缀、API 版本和服务日志"),
        ),
        Failure::InvalidResponse => (
            "服务响应格式无效".into(),
            "核对服务版本、配置的 API 地址和服务日志".into(),
        ),
        Failure::ResponseTooLarge => (
            "服务响应超过 64 KiB 探测上限".into(),
            "检查服务返回的数据量和 API 配置".into(),
        ),
        Failure::Protocol => (
            "服务响应或连接协议异常".into(),
            "检查服务日志和 HTTP/TLS 协议配置".into(),
        ),
    };
    let detail = match error.transport {
        Some(transport) => format!("{transport} · {issue}"),
        None => issue,
    };
    report.fail(label, detail, &fix);
}

fn check_service_hooks(
    report: &mut Report,
    cfg: &AgentConfig,
    hooks: Result<&[ServiceHookStatus], &anyhow::Error>,
) {
    let Ok(hooks) = hooks else {
        report.fail(
            "内部服务 Hook 状态",
            "无法读取 Hook 状态",
            "检查 db_path、数据库读权限和 SQLite 状态",
        );
        return;
    };
    for name in SERVICE_HOOK_NAMES {
        let label = format!("Hook {name}");
        let Some(hook) = hooks.iter().find(|hook| hook.name == name) else {
            report.skip(&label, "数据库尚无该 Hook 的记录");
            continue;
        };
        if !hook.recognized {
            report.skip(&label, "该名称由自定义 Hook 占用");
            continue;
        }
        let state = if hook.circuit_open { "open" } else { "closed" };
        let enabled = if hook.enabled { "启用" } else { "停用" };
        let outcome = match hook.last_outcome.as_deref() {
            Some("wake") => "wake",
            Some("silent") => "silent",
            Some("fault") => "fault",
            _ => "无记录",
        };
        let detail = format!(
            "熔断 {state} · {enabled} · 连续失败 {}/{} · 最近结果 {outcome}",
            hook.consecutive_failures, hook.max_consecutive_failures
        );
        if let Some(reason) = hook_schedule_disabled(cfg, name) {
            report.skip(&label, &format!("{detail} · {reason}"));
        } else if hook.circuit_open {
            report.fail(&label, detail, SERVICE_HOOK_RECOVERY);
        } else if !hook.enabled {
            report.skip(&label, &detail);
        } else {
            report.check(&label, Ok(detail), "");
        }
    }
}
