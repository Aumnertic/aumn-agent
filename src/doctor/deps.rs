//! Dependency-only preflight shared with doctor. Only the explicit install
//! subcommand may change the machine. Never infer a package from user input.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use tokio::process::Command;

use super::{Report, check_browser, check_mcp, program_is_executable, run_command};
use crate::config::{AcpCoderBackend, AgentConfig, CoderTool};
use crate::hooks::{BUILTIN_HOOK_PATH, SERVICE_HOOK_NAMES, hook_schedule_disabled};
use crate::store::{ServiceHookStatus, read_service_hook_statuses};

mod install;
mod releases;

#[derive(Debug, Default, clap::Subcommand)]
pub enum Action {
    /// Check local dependencies for the enabled features (default)
    #[default]
    Check,
    /// Install missing coding tools under ~/.aumn/agent/deps/bin and recheck
    Install {
        /// Show the plan without downloading or changing anything
        #[arg(long)]
        dry_run: bool,
        /// Also install system packages via Homebrew or Linux's package manager (sudo if needed)
        #[arg(long)]
        system: bool,
    },
}

#[derive(Default)]
pub(super) struct Plan {
    pub(super) bash_ready: bool,
    system: BTreeSet<&'static str>,
    tools: Vec<CoderTool>,
}

impl Plan {
    pub(super) fn hint(&self) {
        if !self.tools.is_empty() || !self.system.is_empty() {
            println!("[INFO] 运行 aumn-agent deps install --dry-run 预览补齐计划");
        }
    }
}

pub async fn run(cfg: &AgentConfig, action: Action) -> Result<()> {
    let hooks = read_service_hook_statuses(&cfg.db_path);
    let mut report = Report::default();
    let plan = inspect(&mut report, cfg, hooks.as_deref().ok()).await;
    let Action::Install { dry_run, system } = action else {
        plan.hint();
        return finish(report);
    };
    if cfg.models.acp_coder.enabled {
        cfg.models.acp_coder.validate_backend()?;
    }
    if plan.tools.is_empty() && plan.system.is_empty() {
        println!("[INFO] 无可自动补齐的依赖");
        return finish(report);
    }
    plan.describe();
    if dry_run {
        println!("[INFO] 仅预览，未执行安装");
        return Ok(());
    }
    let installed = plan.apply(system).await;
    println!("\n复查当前账号的运行依赖");
    let mut after = Report::default();
    let remaining = inspect(&mut after, cfg, hooks.as_deref().ok()).await;
    if installed {
        println!("[INFO] 已运行的 serve 请重启后使用新依赖");
    }
    // A missing adapter is harmless during preflight but an explicit request
    // to install it should not silently succeed if installation failed.
    if after.failures == 0 {
        ensure!(
            remaining.tools.is_empty(),
            "仍有工具未安装，请检查上面的补齐结果"
        );
    }
    finish(after)
}

fn finish(report: Report) -> Result<()> {
    ensure!(
        report.failures == 0,
        "有 {} 项运行依赖检查失败",
        report.failures
    );
    println!("[OK] 当前配置的必需依赖可用");
    Ok(())
}

pub(super) async fn inspect(
    report: &mut Report,
    cfg: &AgentConfig,
    hooks: Option<&[ServiceHookStatus]>,
) -> Plan {
    let mut plan = Plan::default();
    let path = std::env::var_os("PATH");
    let path = path.as_deref();
    let coder = &cfg.models.acp_coder;
    if coder.enabled {
        report.check(
            "编码子代理配置",
            coder
                .validate_backend()
                .map(|()| coder.sandbox_mode.as_str()),
            "检查 models.acp_coder 下的后端、权限模式和模型配置",
        );
    } else {
        report.skip("编码子代理", "models.acp_coder.enabled 已关闭");
    }
    let bash =
        run_command(clean_command("bash").args(["--noprofile", "--norc", "-c", "true"])).await;
    plan.bash_ready = bash.is_ok();
    report.check(
        "bash（shell 和 Hook）",
        bash,
        "安装 bash 并加入服务账号的 PATH",
    );
    if !available("bash", path) {
        plan.system.insert("bash");
    }
    #[cfg(target_os = "linux")]
    {
        let sandbox = crate::tools::workspace::bubblewrap_path();
        if sandbox.is_none() {
            plan.system.insert("bubblewrap");
        }
        report.check(
            "bwrap（Shell 沙箱程序）",
            sandbox
                .filter(|p| available(p, path))
                .context("未找到可执行的 bwrap"),
            "安装 bubblewrap 并检查执行权限",
        );
    }
    #[cfg(target_os = "macos")]
    report.check(
        "sandbox-exec（Shell 沙箱程序）",
        available("/usr/bin/sandbox-exec", path)
            .then_some("可执行")
            .context("缺少系统沙箱"),
        "检查 /usr/bin/sandbox-exec",
    );
    check_builtin_hooks(report, cfg, hooks, &mut plan).await;
    if cfg.memory.enabled
        || (coder.enabled
            && (coder.use_worktree
                || coder
                    .default_workspace
                    .canonicalize()
                    .is_ok_and(|dir| dir.ancestors().any(|dir| dir.join(".git").exists()))))
    {
        report.check(
            "Git（记忆或编码工作树）",
            run_command(clean_command("git").arg("--version")).await,
            "安装 git 并加入服务账号的 PATH",
        );
        if !available("git", path) {
            plan.system.insert("git");
        }
    } else {
        report.skip("Git", "当前配置未使用记忆 Git 或编码工作树");
    }

    if coder.enabled {
        if coder.enabled_backends().contains(&AcpCoderBackend::Codex) {
            check_tool(report, cfg, &mut plan, CoderTool::Codex).await;
            check_tool(report, cfg, &mut plan, CoderTool::CodexAcp).await;
        } else {
            report.skip("Codex CLI", "当前使用 Antigravity");
        }
        if coder.enabled_backends().contains(&AcpCoderBackend::Agy) {
            check_tool(report, cfg, &mut plan, CoderTool::Agy).await;
        } else {
            report.skip("Antigravity ACP", "当前使用 Codex");
        }
    }
    check_mcp(report, cfg, path);
    check_browser(report, cfg, path);
    plan.check_unpacker();
    plan
}

fn available(name: &str, path: Option<&OsStr>) -> bool {
    program_is_executable(name, Path::new("."), path)
}

async fn check_builtin_hooks(
    report: &mut Report,
    cfg: &AgentConfig,
    hooks: Option<&[ServiceHookStatus]>,
    plan: &mut Plan,
) {
    let label = "python3（内置 Hook 探针）";
    if SERVICE_HOOK_NAMES
        .iter()
        .all(|name| hook_schedule_disabled(cfg, name).is_some())
    {
        report.skip(label, "未启用内置 Hook 探针");
        return;
    }
    let Some(hooks) = hooks else {
        report.fail(label, "无法读取内置 Hook 状态", "检查 db_path 与读取权限");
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
    if !available("/bin/bash", None) {
        plan.system.insert("bash");
        report.fail("/bin/bash（内置 Hook）", "缺少可执行文件", "检查系统 Bash");
    }
    if !available("python3", Some(OsStr::new(BUILTIN_HOOK_PATH))) {
        plan.system.insert("python3");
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

fn clean_command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    for key in ["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd
}

async fn probe(tool: CoderTool, path: &Path) -> Result<&'static str> {
    // Even `codex --version` otherwise creates files under ~/.codex.
    let scratch = tempfile::tempdir()?;
    let mut cmd = clean_command(path);
    cmd.env("HOME", scratch.path()).current_dir(scratch.path());
    if tool == CoderTool::Agy {
        cmd.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .args(["acp", "--help"]);
    } else {
        cmd.arg("--version");
    }
    run_command(&mut cmd).await
}

fn node_script(path: &Path) -> bool {
    let mut header = [0; b"#!/usr/bin/env node".len()];
    path.is_file()
        && std::fs::File::open(path)
            .and_then(|mut f| f.read_exact(&mut header))
            .is_ok()
        && header == *b"#!/usr/bin/env node"
}

async fn check_tool(report: &mut Report, cfg: &AgentConfig, plan: &mut Plan, tool: CoderTool) {
    let coder = &cfg.models.acp_coder;
    let name = tool.configured(coder);
    let (label, fix) = match tool {
        CoderTool::Codex => (
            "Codex CLI（编码子代理）",
            "检查 models.acp_coder.codex_bin 与 PATH",
        ),
        CoderTool::CodexAcp => (
            "Codex ACP 适配器",
            "检查 models.acp_coder.codex_acp_bin 和 PATH，或留空使用 codex exec",
        ),
        CoderTool::Agy => (
            "Antigravity ACP（编码子代理）",
            "安装支持 ACP 的 agy，或设置 models.acp_coder.agy_bin",
        ),
    };
    if tool == CoderTool::CodexAcp && name.is_empty() {
        report.skip(label, "已明确选择 codex exec");
        return;
    }
    let resolved = tool.resolve(coder);
    let automatic = name == tool.name();
    let needs_node = resolved
        .as_deref()
        .map_or(tool == CoderTool::CodexAcp && automatic, node_script);
    if needs_node && !available("node", std::env::var_os("PATH").as_deref()) {
        plan.system.insert("nodejs");
        if resolved.is_some() {
            report.fail(label, "缺少 Node.js", "安装 Node.js 并加入服务账号的 PATH");
            return;
        }
        report.skip("Node.js", "安装 codex-acp 时需同时补齐 Node.js");
    }
    if let Some(path) = resolved {
        let result = probe(tool, &path).await.map(|_| path.display());
        let login_hint = tool == CoderTool::Agy && result.is_ok();
        report.check(label, result, fix);
        if login_hint {
            report.skip(
                "Antigravity 登录状态",
                &format!("首次使用请以服务账号运行 {} acp --login", path.display()),
            );
        }
        return;
    }
    if automatic {
        plan.tools.push(tool);
    }
    if tool == CoderTool::CodexAcp {
        if automatic {
            report.skip(label, "未安装 codex-acp，将使用 codex exec");
        } else {
            report.skip(
                label,
                "未找到自定义 codex_acp_bin，将使用 codex exec，请检查配置路径",
            );
        }
    } else {
        report.fail(
            label,
            if automatic {
                "未安装"
            } else {
                "未找到自定义命令"
            },
            fix,
        );
    }
}
