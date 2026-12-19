use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{CommandFactory, Parser, Subcommand, ValueEnum, error::ErrorKind};
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing_subscriber::EnvFilter;

use aumn_agent::cal_client::CalClient;
use aumn_agent::channels::onebot::OneBotChannel;
use aumn_agent::channels::telegram::{TelegramChannel, confirm_pairing};
use aumn_agent::channels::{CardRouter, Channel, ChannelRegistry};
use aumn_agent::config::{AgentConfig, expand_tilde};
use aumn_agent::eval::{load_dataset, run_evaluation};
use aumn_agent::hooks::HookRunner;
use aumn_agent::inbox_client::InboxClient;
use aumn_agent::mailbox::{BriefingKind, MainMailbox};
use aumn_agent::main_agent::MainAgent;
use aumn_agent::mcp::McpManager;
use aumn_agent::memory::{
    MemoryRepo, MemorySystem, archivist::MemoryArchivist, indexer::SearchScope,
};
use aumn_agent::patrol::PatrolEngine;
use aumn_agent::scheduler::Scheduler;
use aumn_agent::store::{Store, now_ms};
use aumn_agent::subagents::SubagentRuntime;
use aumn_agent::subagents::providers::{ModelRegistry, ProbeTarget, run_llm_probe};
use aumn_agent::wakeup::WakeupDispatcher;

#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
mod update;

#[cfg(not(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
)))]
mod update {
    pub(super) fn run(_check: bool) -> anyhow::Result<()> {
        anyhow::bail!("update requires 64-bit Linux x86-64")
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "aumn-agent",
    version,
    about = "Self-hosted personal assistant with Telegram, background tasks and persistent scheduling"
)]
struct Cli {
    /// Path to agent.toml (default: ~/.aumn/agent/agent.toml)
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliProbeProvider {
    All,
    Gemini,
    Codex,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliBriefingKind {
    Morning,
    Evening,
}

#[derive(Debug, Subcommand)]
enum AuthSubcommands {
    /// Sign in via OpenAI Device Code OAuth to create an isolated `codex_auth.json` session
    /// (never touches or competes with interactive `~/.codex/auth.json`)
    Login,
    /// Verify or refresh the dedicated `codex_auth.json` token under cross-process `flock`
    Status,
}

#[derive(Debug, Subcommand)]
enum McpSubcommands {
    /// List tools exposed by enabled MCP servers
    List,
}

#[derive(Debug, Subcommand)]
enum TelegramSubcommands {
    /// Enter the code from /pair in a private chat with the running bot
    Pair,
}

#[derive(Debug, Subcommand)]
enum MemorySubcommands {
    /// Initialize the local Git-backed memory repository
    Init {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Refresh the derived FTS5 index
    Sync {
        #[arg(long)]
        rebuild: bool,
    },
    /// Search the local Markdown memory
    Search {
        query: String,
        /// Restrict the search to one collection
        #[arg(long, default_value = "all", value_parser = ["all", "daily", "people", "projects", "core"])]
        scope: String,
        /// Maximum number of hits, from 1 to 100 (default: memory.search_top_k)
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100))]
        limit: Option<u8>,
        /// Emit an array of ranked hits with paths and line numbers
        #[arg(long)]
        json: bool,
    },
    /// Read up to 200 lines from a Markdown path returned by memory search
    Read {
        rel_path: String,
        /// First line, starting at 1
        #[arg(long)]
        start_line: Option<usize>,
        /// Last line to include
        #[arg(long)]
        end_line: Option<usize>,
        /// Emit the path, actual line range and content as JSON
        #[arg(long)]
        json: bool,
    },
    /// Run the background archive planner manually
    Archive {
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
enum InstanceSubcommands {
    /// Register an existing (or newly created) Linux system account as an isolated aumn-agent instance
    Add {
        /// Target Linux system username (e.g. alice)
        user: String,
        /// Create the Linux user and home directory (`useradd -m`) if it does not exist yet
        #[arg(long)]
        create_user: bool,
    },
    /// Unregister an instance account, disable its `aumn-agent@<user>` unit, and remove the home deny ACL (keeps user & data)
    Remove {
        /// Target Linux system username
        user: String,
    },
    /// List registered instances in `isolation.group` with home mode, POSIX ACL, peer reachability, and systemd unit state
    List,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Initialize ~/.aumn/agent with private settings, bundled skills and prompts
    Init,
    /// Check or install a public GitHub release (optional AUMN_AGENT_UPDATE_TOKEN)
    Update {
        /// Report whether a newer release is available
        #[arg(long)]
        check: bool,
    },
    /// Interactive configuration center (TUI panel, setup wizard, show/get/set/unset/migrate)
    Config {
        #[command(subcommand)]
        action: Option<ConfigCommand>,
    },
    /// Run the persistent daemon (SSE stream + UrgencyGate + 25m HeartbeatPatrol + Scheduler + Telegram)
    Serve,
    /// Check the service account's configuration, credentials, directories and dependencies
    Doctor {
        /// Only check configured Hub and Cal APIs and their existing hook breakers
        #[arg(long)]
        services_only: bool,
    },
    /// Check or install runtime dependencies without contacting models, Hub or Cal
    Deps {
        #[command(subcommand)]
        action: Option<aumn_agent::doctor::deps::Action>,
    },
    /// Pair a Telegram user with this agent
    Telegram {
        #[command(subcommand)]
        action: TelegramSubcommands,
    },
    /// Manage dedicated ChatGPT OAuth credentials in ~/.aumn/agent/codex_auth.json
    Auth {
        #[command(subcommand)]
        action: AuthSubcommands,
    },
    /// Inspect configured MCP integrations
    Mcp {
        #[command(subcommand)]
        action: McpSubcommands,
    },
    /// Manage local Markdown memory and its derived index
    Memory {
        #[command(subcommand)]
        action: MemorySubcommands,
    },
    /// Evaluate patrol decisions against a local JSONL corpus
    Eval {
        #[arg(long, default_value = "./tests/fixtures/eval_patrol_corpus.jsonl")]
        dataset: PathBuf,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Phase 0 probe: verify Google AI Studio Gemini & ChatGPT Pro 20x OAuth tool-calling end-to-end
    ProbeLlm {
        #[arg(long, value_enum, default_value_t = CliProbeProvider::All)]
        provider: CliProbeProvider,
    },
    /// Phase 2 debugger: replay historical aumn-hub inbox events `[from_id, to_id]` on an isolated cursor
    Replay {
        #[arg(long)]
        from_id: i64,
        #[arg(long)]
        to_id: i64,
        /// Do not write tentative proposals or advance the isolated `<consumer>-replay` cursor
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        dry_run: bool,
        /// Rewind the isolated `<consumer>-replay` cursor (never touches production cursor)
        #[arg(long, default_value_t = false)]
        rewind: bool,
        /// When `--dry-run false`, also deliver any escalation to Telegram via MainAgent
        #[arg(long, default_value_t = false)]
        deliver: bool,
    },
    /// Preview a briefing or queue it for delivery with --dry-run false
    Briefing {
        #[arg(long, value_enum, default_value_t = CliBriefingKind::Morning)]
        kind: CliBriefingKind,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        dry_run: bool,
    },
    /// Manage Linux multi-instance accounts, `aumn-agents` group membership, home POSIX ACLs, and `aumn-agent@.service`
    Instance {
        #[command(subcommand)]
        action: InstanceSubcommands,
    },
    /// Inspect patrol_runs wakeup/delivery ratios, active watch_rules, and subagent task history
    Stats {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Guided step-by-step interactive setup wizard
    Wizard,
    /// Display effective settings across agent.toml, secrets.env, and mcp/config.toml
    #[command(visible_alias = "list")]
    Show {
        /// Filter output by dotted key prefix (e.g. models.main, channels.telegram, mcp, secrets)
        #[arg(long)]
        section: Option<String>,
        /// Emit structured JSON output
        #[arg(long)]
        json: bool,
        /// Reveal secret values instead of masking them (default: false)
        #[arg(long)]
        reveal_secrets: bool,
    },
    /// Read a single dotted config key or secret variable
    Get {
        /// Dotted config path (e.g. models.main.model, mcp.exposure_mode) or secret key (e.g. GEMINI_API_KEY)
        key: String,
        /// Reveal secret value instead of masking (default: false)
        #[arg(long)]
        reveal: bool,
        /// Emit structured JSON output
        #[arg(long)]
        json: bool,
    },
    /// Update a config key or secret with type validation and atomic persistence
    Set {
        /// Dotted config path or secret environment variable name
        key: String,
        /// Value to set (omit when using --stdin or --prompt)
        #[arg(allow_hyphen_values = true, conflicts_with_all = ["stdin", "prompt"])]
        value: Option<String>,
        /// Read value from standard input (trimming trailing newline)
        #[arg(long, conflicts_with_all = ["value", "prompt"])]
        stdin: bool,
        /// Read value from an interactive hidden terminal prompt
        #[arg(long, conflicts_with_all = ["value", "stdin"])]
        prompt: bool,
    },
    /// Remove an explicit override, dynamic alias/server/cron entry, or secret variable
    #[command(visible_alias = "reset")]
    Unset {
        /// Dotted config path or secret environment variable name
        key: String,
    },
    /// Upgrade the workspace policy in place, preserving other settings
    Migrate,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(Commands::Update { check }) = cli.command {
        if cli.config.is_some() {
            Cli::command()
                .error(
                    ErrorKind::ArgumentConflict,
                    "update cannot be used with --config",
                )
                .exit();
        }
        return update::run(check);
    }
    let config_path = AgentConfig::config_path(cli.config.as_deref());
    if let Some(Commands::Config { action }) = cli.command {
        return handle_config_command(&config_path, action);
    }
    if let Some(Commands::Instance { action }) = cli.command {
        return handle_instance_command(cli.config.as_deref(), action);
    }
    let standard =
        cli.config.is_none() || aumn_agent::config::home::is_profile_config(&config_path);
    if matches!(cli.command, Some(Commands::Init)) {
        anyhow::ensure!(standard, "init initializes ~/.aumn/agent");
        println!("{}", aumn_agent::config::home::initialize()?.display());
        return Ok(());
    }
    let checking = matches!(
        cli.command,
        Some(Commands::Doctor { .. } | Commands::Deps { .. })
    );
    let mut profile_environment = None;
    if standard {
        if checking {
            profile_environment = Some(load_profile_environment());
        } else {
            if !config_path.try_exists()? {
                aumn_agent::config::home::initialize()?;
            } else {
                aumn_agent::config::home::ensure_runtime_dirs()?;
            }
            load_profile_environment()?;
        }
    }
    run(cli, config_path, profile_environment)
}

fn handle_instance_command(
    explicit_config: Option<&std::path::Path>,
    action: InstanceSubcommands,
) -> Result<()> {
    let iso = match explicit_config {
        Some(path) => AgentConfig::load(Some(path))?.isolation,
        None => aumn_agent::config::IsolationConfig::default(),
    };
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (iso, action);
        anyhow::bail!("`aumn-agent instance` 仅支持 Linux 多实例部署");
    }
    #[cfg(target_os = "linux")]
    {
        use aumn_agent::isolation::instance;
        match action {
            InstanceSubcommands::Add { user, create_user } => instance::add_instance(
                &iso.group,
                &iso.root_equivalent_groups,
                &user,
                create_user,
            ),
            InstanceSubcommands::Remove { user } => instance::remove_instance(&iso.group, &user),
            InstanceSubcommands::List => instance::list_instances(&iso.group),
        }
    }
}

fn handle_config_command(config_path: &std::path::Path, action: Option<ConfigCommand>) -> Result<()> {
    use aumn_agent::config::manager::ConfigWorkspace;
    use aumn_agent::config::secrets_env::MASKED_SECRET;
    use aumn_agent::config::term::{RawTtyBackend, is_interactive_tty, read_hidden_prompt};
    use aumn_agent::config::tui::{TuiOutcome, run_tui};
    use aumn_agent::config::wizard::{WizardOutcome, run_wizard, setup_hints};
    use std::io::Read;

    match action {
        Some(ConfigCommand::Migrate) => {
            aumn_agent::config::home::migrate(config_path)?;
            println!("已检查并迁移 {}", config_path.display());
            Ok(())
        }
        None => {
            if !is_interactive_tty() {
                anyhow::bail!(
                    "检测到当前为非交互式终端或管道，无法打开分类交互配置面板。\n\
                     请使用以下非交互命令，或在交互式终端中运行：\n\
                     - 查看配置: aumn-agent config show [--section <prefix>] [--json]\n\
                     - 读取单项: aumn-agent config get <key>\n\
                     - 修改配置: aumn-agent config set <key> <value>（或配合 --stdin）\n\
                     - 终端向导: 在终端中运行 `aumn-agent config wizard` 或 `aumn-agent config`"
                );
            }
            let mut ws = ConfigWorkspace::open(config_path)?;
            let mut term = RawTtyBackend::enter()?;
            let outcome = run_tui(&mut ws, &mut term)?;
            drop(term);
            if outcome == TuiOutcome::Saved {
                println!("✓ 配置已更新并原子保存 ({})", ws.agent_toml_path().display());
            }
            Ok(())
        }
        Some(ConfigCommand::Wizard) => {
            if !is_interactive_tty() {
                anyhow::bail!(
                    "检测到当前为非交互式终端或管道，无法启动交互式配置向导。\n\
                     请在交互式终端中运行 `aumn-agent config wizard`，或在脚本中使用 `aumn-agent config show` / `aumn-agent config set <key> <value>`。"
                );
            }
            let mut ws = ConfigWorkspace::open(config_path)?;
            let mut term = RawTtyBackend::enter()?;
            let outcome = run_wizard(&mut ws, &mut term)?;
            drop(term);
            match outcome {
                WizardOutcome::Saved => {
                    println!("✓ 配置已保存 ({})", ws.agent_toml_path().display());
                    if let Ok(cfg) = ws.effective_config() {
                        for hint in setup_hints(&ws, &cfg) {
                            println!("{hint}");
                        }
                    }
                    if ws.is_profile_mode() {
                        println!(
                            "运行 aumn-agent deps check 检查依赖，运行 aumn-agent serve 启动。已有服务需重启。"
                        );
                    }
                }
                WizardOutcome::Cancelled => {
                    println!("已取消快速配置向导（未修改磁盘文件）");
                }
            }
            Ok(())
        }
        Some(ConfigCommand::Show {
            section,
            json,
            reveal_secrets,
        }) => {
            let ws = ConfigWorkspace::open(config_path)?;
            if json {
                println!(
                    "{}",
                    ws.format_show_json(section.as_deref(), reveal_secrets)?
                );
            } else {
                print!(
                    "{}",
                    ws.format_show_text(section.as_deref(), reveal_secrets)?
                );
            }
            Ok(())
        }
        Some(ConfigCommand::Get { key, reveal, json }) => {
            let ws = ConfigWorkspace::open(config_path)?;
            if json {
                println!("{}", ws.format_get_json(&key, reveal)?);
            } else {
                println!("{}", ws.format_get_text(&key, reveal)?);
            }
            Ok(())
        }
        Some(ConfigCommand::Set {
            key,
            value,
            stdin,
            prompt,
        }) => {
            let raw_val = if stdin {
                let mut buf = String::new();
                std::io::stdin()
                    .read_to_string(&mut buf)
                    .context("从标准输入读取配置值失败")?;
                buf.strip_suffix("\r\n")
                    .or_else(|| buf.strip_suffix('\n'))
                    .unwrap_or(&buf)
                    .to_string()
            } else if prompt {
                read_hidden_prompt(&format!("请输入 `{key}` 的值: "))?
            } else if let Some(v) = value {
                v
            } else {
                anyhow::bail!(
                    "缺少配置值：请使用 `aumn-agent config set {key} <VALUE>`，或配合 `--stdin` / `--prompt`"
                );
            };

            let mut ws = ConfigWorkspace::open(config_path)?;
            let out = ws.set_key(&key, &raw_val)?;
            ws.save()?;

            if out.secret {
                if let Some(from) = out.routed_from {
                    println!(
                        "已安全更新凭据 `{from}` -> `{}` = {MASKED_SECRET} [{}]",
                        out.canonical_key, out.target_file
                    );
                } else {
                    println!(
                        "已安全更新密钥 `{}` = {MASKED_SECRET} [{}]",
                        out.canonical_key, out.target_file
                    );
                }
            } else {
                let shown = ws
                    .format_get_text(&out.canonical_key, false)
                    .unwrap_or_else(|_| "(已更新)".into());
                println!(
                    "已更新 `{}` = {} [{}]",
                    out.canonical_key, shown, out.target_file
                );
            }
            if out.shadowed_by_process_env {
                eprintln!(
                    "提示: 当前进程环境变量中存在同名设置，正在覆盖 {} 中的文件值。",
                    out.target_file
                );
            }
            Ok(())
        }
        Some(ConfigCommand::Unset { key }) => {
            let mut ws = ConfigWorkspace::open(config_path)?;
            let out = ws.unset_key(&key)?;
            ws.save()?;
            if out.removed {
                println!("已重置/移除 `{}` [{}]", out.canonical_key, out.target_file);
            } else {
                println!(
                    "`{}` 当前未在 {} 中显式设置（已处于默认状态）",
                    out.canonical_key, out.target_file
                );
            }
            Ok(())
        }
    }
}

fn load_profile_environment() -> Result<()> {
    for (key, value) in aumn_agent::config::home::read_secrets()? {
        if !value.is_empty() && std::env::var_os(&key).is_none() {
            // SAFETY: main is still single-threaded; Tokio and tracing start in run().
            unsafe { std::env::set_var(key, value) };
        }
    }
    Ok(())
}

#[tokio::main]
async fn run(
    cli: Cli,
    config_path: PathBuf,
    profile_environment: Option<Result<()>>,
) -> Result<()> {
    let subscriber = tracing_subscriber::fmt().with_env_filter(
        EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new("info,aumn_agent=debug")),
    );
    if matches!(cli.command, Some(Commands::Memory { .. })) {
        // Keep stdout machine-readable even when verbose tracing is enabled.
        subscriber.with_writer(std::io::stderr).init();
    } else {
        subscriber.init();
    }

    if let Some(Commands::Doctor { services_only }) = cli.command {
        if services_only {
            return aumn_agent::doctor::run_services(&config_path, profile_environment).await;
        }
        return aumn_agent::doctor::run(&config_path, profile_environment).await;
    }
    if let Some(Commands::Deps { action }) = cli.command {
        if let Some(result) = profile_environment {
            result?;
        }
        if !config_path.try_exists()? {
            anyhow::ensure!(
                cli.config.is_none(),
                "找不到指定配置 {}",
                config_path.display()
            );
            println!("[INFO] 尚未初始化，按默认配置检查依赖");
        }
        let cfg = AgentConfig::load(Some(&config_path))?;
        return aumn_agent::doctor::deps::run(&cfg, action.unwrap_or_default()).await;
    }
    let cfg = AgentConfig::load(Some(&config_path))?;

    match cli.command.unwrap_or(Commands::Serve) {
        Commands::Init
        | Commands::Update { .. }
        | Commands::Config { .. }
        | Commands::Instance { .. }
        | Commands::Deps { .. }
        | Commands::Doctor { .. } => {
            unreachable!("handled before loading the service")
        }
        Commands::Telegram {
            action: TelegramSubcommands::Pair,
        } => {
            let db_path = std::path::absolute(&cfg.db_path)?;
            anyhow::ensure!(
                db_path.is_file(),
                "找不到运行数据库 {}。请使用与 serve 相同的配置和工作目录。",
                db_path.display()
            );
            eprintln!("请输入 Telegram Bot 私聊中 /pair 返回的配对码。");
            let mut code = String::new();
            std::io::stdin().read_line(&mut code)?;
            let store = Store::open(&db_path)?;
            let had_default_chat = !cfg.channels.telegram.default_chat_id.trim().is_empty();
            let user_id = confirm_pairing(&store, &cfg.channels.telegram, &config_path, &code)
                .with_context(|| format!("配对使用的数据库为 {}", db_path.display()))?;
            if !had_default_chat && user_id > 0 {
                println!(
                    "已将 Telegram 用户 {user_id} 加入 {} 的白名单，并设为默认推送目标 (default_chat_id)。",
                    config_path.display()
                );
            } else {
                println!(
                    "已将 Telegram 用户 {user_id} 加入 {} 的白名单。",
                    config_path.display()
                );
            }
        }
        Commands::Memory { action } => run_memory_command(cfg, action).await?,
        Commands::Eval { dataset, output } => {
            let cases = load_dataset(&dataset)?;
            let report = run_evaluation(&cfg, &cases).await?;
            println!("total_cases\t{}", report.total_cases);
            println!("passed_cases\t{}", report.passed_cases);
            println!("pass_rate\t{:.2}%", report.pass_rate * 100.0);
            println!("FPR\t{:.2}%", report.false_positive_rate * 100.0);
            println!("FNR\t{:.2}%", report.false_negative_rate * 100.0);
            println!(
                "proposal_exact_match_rate\t{:.2}%",
                report.proposal_exact_match_rate * 100.0
            );
            println!("avg_latency_ms\t{:.2}", report.avg_latency_ms);
            for case in report.cases.iter().filter(|case| !case.passed) {
                println!("\n{} · {}", case.case_id, case.description);
                for difference in &case.differences {
                    println!("  - {difference}");
                }
            }
            if let Some(path) = output {
                let json = serde_json::to_string_pretty(&report)?;
                std::fs::write(path, format!("{json}\n"))?;
            }
        }
        Commands::Mcp {
            action: McpSubcommands::List,
        } => {
            let manager = McpManager::new(&cfg.mcp, ModelRegistry::new(cfg.clone()));
            let tools = manager.list().await;
            println!("MCP tools available: {}", tools.len());
            for tool in tools {
                println!(
                    "{} / {} → {}  readOnlyHint={:?} destructiveHint={:?}",
                    tool.server_name,
                    tool.raw_tool_name,
                    tool.alias,
                    tool.annotations.read_only_hint,
                    tool.annotations.destructive_hint,
                );
            }
        }
        Commands::Auth { action } => {
            let models = ModelRegistry::new(cfg);
            match action {
                AuthSubcommands::Login => {
                    models.codex_auth().login_device_flow().await?;
                }
                AuthSubcommands::Status => {
                    let creds = models.codex_auth().valid_credentials().await?;
                    println!(
                        "Dedicated store: {}\nAccount ID: {:?}\nExpires epoch: {:?}",
                        models.codex_auth().auth_path().display(),
                        creds.account_id,
                        creds.expires_at_epoch
                    );
                }
            }
        }
        Commands::ProbeLlm { provider } => {
            let target = match provider {
                CliProbeProvider::All => ProbeTarget::All,
                CliProbeProvider::Gemini => ProbeTarget::Gemini,
                CliProbeProvider::Codex => ProbeTarget::Codex,
            };
            run_llm_probe(&cfg, target).await?;
        }
        Commands::Replay {
            from_id,
            to_id,
            dry_run,
            rewind,
            deliver,
        } => {
            anyhow::ensure!(cfg.hub.enabled, "replay requires hub.enabled = true");
            let store = Store::open(&cfg.db_path)?;
            let inbox = InboxClient::validated(&cfg.hub)?;
            let cal = CalClient::new(&cfg.cal)?;
            if cfg.cal.enabled {
                store.attach_cal_client(cal.clone());
            }
            let models = ModelRegistry::new(cfg.clone());
            let (mailbox_tx, mut mailbox_rx) = MainMailbox::channel(16);
            let patrol = PatrolEngine::new(
                cfg.clone(),
                store.clone(),
                inbox.clone(),
                cal.clone(),
                models.clone(),
                mailbox_tx.clone(),
            );

            let mut outcome = patrol
                .replay_range(from_id, to_id, dry_run, rewind, deliver)
                .await?;

            if deliver && !dry_run && outcome.notification_queued {
                let subagents = SubagentRuntime::new(
                    cfg.clone(),
                    store.clone(),
                    inbox.clone(),
                    cal.clone(),
                    models.clone(),
                    mailbox_tx,
                );
                let card_router = Arc::new(CardRouter::new(
                    store.clone(),
                    cal.clone(),
                    cfg.timezone.clone(),
                ));
                let tg = Arc::new(TelegramChannel::new(
                    cfg.channels.telegram.clone(),
                    store.clone(),
                ));
                let main_agent = MainAgent::new(
                    cfg,
                    store.clone(),
                    inbox,
                    cal,
                    models,
                    subagents,
                    tg,
                    card_router,
                );
                if let Ok(ev) = mailbox_rx.try_recv() {
                    main_agent.handle_event(ev).await?;
                }
                outcome.notification_delivered =
                    store.is_outbox_sent(&format!("outbox_patrol_{}", outcome.run_id))?;
            }

            println!("{}", serde_json::to_string_pretty(&outcome)?);
        }
        Commands::Briefing { kind, dry_run } => {
            let store = Store::open(&cfg.db_path)?;
            let cal = CalClient::new(&cfg.cal)?;
            if cfg.cal.enabled {
                store.attach_cal_client(cal.clone());
            }
            let models = ModelRegistry::new(cfg.clone());
            let (mailbox_tx, _mailbox_rx) = MainMailbox::channel(8);
            let sched = Scheduler::new(cfg, store, cal, models, mailbox_tx);
            let bkind = match kind {
                CliBriefingKind::Morning => BriefingKind::Morning,
                CliBriefingKind::Evening => BriefingKind::Evening,
            };
            let rendered = sched.generate_briefing(bkind, dry_run).await?;
            println!("{rendered}");
        }
        Commands::Stats { limit } => {
            let store = Store::open(&cfg.db_path)?;
            let runs = store.list_patrol_runs(limit)?;
            let findings_count = runs.iter().filter(|r| r.has_findings).count();
            let delivered_count = runs.iter().filter(|r| r.notification_delivered).count();
            let rules = store.list_active_watch_rules(now_ms())?;
            let subagents = store.list_subagent_tasks(false, limit)?;
            println!(
                "=== Patrol Runs (showing {} recent, findings={}, delivered={}) ===",
                runs.len(),
                findings_count,
                delivered_count
            );
            for r in &runs {
                println!(
                    "  [{}] {} events={} ({}..={}) findings={} delivered={} {}ms ({})",
                    r.trigger_kind,
                    r.id,
                    r.events_count,
                    r.from_event_id,
                    r.to_event_id,
                    r.has_findings,
                    r.notification_delivered,
                    r.duration_ms,
                    r.backend
                );
            }
            println!("\n=== Active Watch Rules ({}) ===", rules.len());
            for rule in &rules {
                println!(
                    "  #{} source={:?} cid={:?} regex={:?} note={}",
                    rule.id, rule.source, rule.conversation_id, rule.keyword_regex, rule.note
                );
            }
            println!("\n=== Recent Subagent Tasks ({}) ===", subagents.len());
            for t in &subagents {
                println!("  [{}] {} ({}) — {}", t.status, t.task_id, t.role, t.title);
            }
        }
        Commands::Serve => {
            run_daemon(cfg, config_path).await?;
        }
    }

    Ok(())
}

async fn run_memory_command(mut cfg: AgentConfig, action: MemorySubcommands) -> Result<()> {
    if let MemorySubcommands::Init { path } = action {
        if let Some(path) = path {
            cfg.memory.repo_path = expand_tilde(&path);
        }
        let repo = MemoryRepo::new(cfg.memory);
        repo.ensure_initialized()?;
        println!("Memory repository ready at {}", repo.path().display());
        return Ok(());
    }
    if let MemorySubcommands::Read {
        rel_path,
        start_line,
        end_line,
        json,
    } = action
    {
        let lines = MemoryRepo::new(cfg.memory).read_lines(&rel_path, start_line, end_line)?;
        if json {
            println!("{}", serde_json::to_string_pretty(&lines)?);
        } else {
            print!("{}", lines.content);
        }
        return Ok(());
    }
    let store = Store::open(&cfg.db_path)?;
    let memory = Arc::new(MemorySystem::new(cfg.memory.clone(), store.clone()));
    match action {
        MemorySubcommands::Init { .. } | MemorySubcommands::Read { .. } => unreachable!(),
        MemorySubcommands::Sync { rebuild } => {
            let stats = if rebuild {
                memory.indexer.rebuild_all()?
            } else {
                memory.indexer.sync_incremental()?
            };
            println!("{}", serde_json::to_string_pretty(&stats)?);
        }
        MemorySubcommands::Search {
            query,
            scope,
            limit,
            json,
        } => {
            let hits = memory.indexer.search(
                &query,
                SearchScope::parse(&scope)?,
                limit.map(usize::from),
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&hits)?);
                return Ok(());
            }
            for hit in hits {
                println!(
                    "{}:{}-{} ({:.6})\n{}\n",
                    hit.rel_path, hit.start_line, hit.end_line, hit.score, hit.snippet
                );
            }
        }
        MemorySubcommands::Archive { dry_run } => {
            let models = ModelRegistry::new(cfg.clone());
            let archivist = MemoryArchivist::new(cfg, memory, store, models);
            let outcome = archivist.run_manual(dry_run).await?;
            println!("{}", serde_json::to_string_pretty(&outcome)?);
        }
    }
    Ok(())
}

async fn run_daemon(mut cfg: AgentConfig, config_path: PathBuf) -> Result<()> {
    let isolation_state = aumn_agent::isolation::IsolationState::preflight(&cfg)?;
    if isolation_state.active {
        tracing::info!(
            group = %isolation_state.group_name,
            gid = ?isolation_state.group_gid,
            peers = isolation_state.isolated_peer_homes.len(),
            no_new_privs = isolation_state.no_new_privs,
            "Linux multi-instance home directory ACL isolation active"
        );
        cfg.runtime_isolated_homes = Arc::clone(&isolation_state.isolated_peer_homes);
    }

    let store = Store::open(&cfg.db_path)?;
    let daemon_lock = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(cfg.db_path.with_added_extension("serve.lock"))?;
    daemon_lock
        .try_lock()
        .context("another serve process owns this database")?;
    let interrupted = store.fail_interrupted_subagents()?;
    if interrupted > 0 {
        tracing::warn!(interrupted, "marked interrupted subagents as failed");
    }
    let inbox = InboxClient::validated(&cfg.hub)?;
    let cal = CalClient::new(&cfg.cal)?;
    if cfg.cal.enabled {
        store.attach_cal_client(cal.clone());
    }
    let models = ModelRegistry::new(cfg.clone());
    let (mailbox_tx, mailbox_rx) = MainMailbox::channel(256);

    let subagents = SubagentRuntime::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        mailbox_tx.clone(),
    );

    let card_router = Arc::new(CardRouter::new(
        store.clone(),
        cal.clone(),
        cfg.timezone.clone(),
    ));

    if cfg.channels.telegram.enabled
        && cfg.channels.telegram.default_chat_id.trim().is_empty()
        && cfg.channels.telegram.allowed_user_ids.len() > 1
    {
        let fallback = cfg
            .channels
            .telegram
            .allowed_user_ids
            .iter()
            .copied()
            .find(|&uid| uid > 0);
        tracing::warn!(
            allowed_count = cfg.channels.telegram.allowed_user_ids.len(),
            ?fallback,
            "channels.telegram.allowed_user_ids contains multiple users while default_chat_id is empty; background notifications will deterministically target the first positive user ID"
        );
    }

    let tg_channel = Arc::new(
        TelegramChannel::new(cfg.channels.telegram.clone(), store.clone())
            .with_config_path(config_path),
    );
    let onebot_channel = Arc::new(OneBotChannel::new(cfg.channels.onebot.clone()));
    let channels = ChannelRegistry::new(tg_channel.clone() as Arc<dyn Channel>)
        .with_channel(onebot_channel.clone() as Arc<dyn Channel>);

    let patrol = PatrolEngine::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        mailbox_tx.clone(),
    );
    let memory = Arc::clone(subagents.memory());
    let scheduler = Scheduler::with_memory(
        cfg.clone(),
        store.clone(),
        cal.clone(),
        models.clone(),
        mailbox_tx.clone(),
        Arc::clone(&memory),
    );

    if cfg.memory.enabled {
        let memory_init = Arc::clone(&memory);
        tokio::task::spawn_blocking(move || {
            if let Err(err) = memory_init.repo.ensure_initialized() {
                tracing::warn!(%err, "memory repository initialization failed");
            }
            memory_init.refresh_context();
        });
    }

    let hook_runner = HookRunner::new(
        cfg.clone(),
        store.clone(),
        inbox.clone(),
        cal.clone(),
        models.clone(),
        Arc::clone(subagents.skills()),
        memory,
        Arc::new(aumn_agent::tools::workspace::WorkspacePolicy::background(
            &cfg,
        )),
    )?
    .with_patrol(patrol)
    .with_scheduler(Arc::clone(&scheduler));

    let main_agent = Arc::new(
        MainAgent::with_channels(
            cfg.clone(),
            store.clone(),
            inbox,
            cal,
            models,
            subagents,
            channels,
            card_router.clone(),
        )
        .with_hook_runner(Arc::clone(&hook_runner)),
    );

    let shutdown = CancellationToken::new();
    main_agent.spawn_outbox_recovery(mailbox_tx.clone(), shutdown.clone());

    if isolation_state.active {
        let iso_clone = isolation_state;
        let store_recheck = store.clone();
        let tx_recheck = mailbox_tx.clone();
        let tg_recheck = Arc::clone(&tg_channel);
        let sd_recheck = shutdown.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip immediate tick at t=0 since preflight just ran.
            tick.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = sd_recheck.cancelled() => return,
                    _ = tick.tick() => {}
                }
                match iso_clone.recheck() {
                    Ok(issues) if !issues.is_empty() => {
                        let summary = issues.join("；");
                        tracing::error!(
                            issues = %summary,
                            "multi-instance runtime isolation recheck detected a violation"
                        );
                        if tg_recheck.is_ready()
                            && let Some(chat_id) = tg_recheck.default_chat_id()
                        {
                            let hour_bucket = aumn_agent::store::now_ms() / 3_600_000;
                            let delivery_id = format!("outbox_isolation_alert_{hour_bucket}");
                            let payload = serde_json::json!({
                                "channel": "telegram",
                                "chat_id": chat_id,
                                "text": format!("⚠️ 多实例隔离巡检告警：{summary}"),
                            });
                            if let Ok(payload_json) = serde_json::to_string(&payload) {
                                let record = aumn_agent::store::OutboundDeliveryRecord {
                                    delivery_id: delivery_id.clone(),
                                    kind: "chat_reply".into(),
                                    payload_json,
                                    status: "pending".into(),
                                    created_at_ms: aumn_agent::store::now_ms(),
                                    updated_at_ms: aumn_agent::store::now_ms(),
                                };
                                if store_recheck.insert_outbound_delivery(&record).is_ok() {
                                    let _ = tx_recheck.try_send(
                                        aumn_agent::mailbox::MainEvent::OutboxReady { delivery_id },
                                    );
                                }
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::error!(%err, "multi-instance runtime isolation recheck failed");
                    }
                }
            }
        });
    }

    // 1. Start 08:30 / 21:30 Briefing & two-phase crash-safe Reminder Scheduler
    scheduler.spawn_background_loop(shutdown.clone());

    // 2. Start Telegram inbound Long-Poller + durable update recovery + 0-token CardRouter
    {
        let tg_clone = tg_channel;
        let tx = mailbox_tx.clone();
        let router = card_router.clone();
        let sd = shutdown.clone();
        tokio::spawn(async move {
            if let Err(err) = tg_clone.run_inbound_loop(tx, router, sd).await {
                tracing::error!(error = %err, "Telegram inbound loop exited with error");
            }
        });
    }

    // 3. Start OneBot inbound adapter when enabled
    if onebot_channel.is_enabled() {
        let tx = mailbox_tx;
        let router = card_router;
        let sd = shutdown.clone();
        tokio::spawn(async move {
            if let Err(err) = onebot_channel.run_inbound_loop(tx, router, sd).await {
                tracing::error!(error = %err, "OneBot inbound loop exited with error");
            }
        });
    }

    // Register before advertising readiness so an immediate service stop
    // enters the same drain path as an interactive Ctrl+C.
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let sd_sig = shutdown.clone();
    tokio::spawn(async move {
        #[cfg(unix)]
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = term.recv() => {},
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
        info!("received shutdown signal; stopping aumn-agent loops...");
        sd_sig.cancel();
    });

    info!("aumn-agent daemon initialized and serving via WakeupDispatcher");
    WakeupDispatcher::new(cfg, store, main_agent, hook_runner)
        .run_loop(mailbox_rx, shutdown)
        .await
}
