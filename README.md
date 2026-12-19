# Aumn Agent

[![CI](https://github.com/bysunlits/aumn-agent/actions/workflows/ci.yml/badge.svg)](https://github.com/bysunlits/aumn-agent/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/bysunlits/aumn-agent)](https://github.com/bysunlits/aumn-agent/releases)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A self-hosted personal assistant in Rust. Chat on Telegram, delegate work, and schedule follow-ups that survive a restart.

AA 是一个常驻在你自己电脑或服务器上的个人助理。你可以在 Telegram 里跟它聊天，让它整理工作目录里的资料，或者约好下周再看一件事。任务、对话和投递状态保存在本机，关闭 Telegram 后后台仍能继续工作。

> 本文对应当前分支。独立运行、快捷向导和匿名更新尚未包含在 `v0.4.1` 发布包中。体验这些功能请从源码构建。

## 第一次对话

准备一个支持工具调用的模型和一个 Telegram Bot。可以使用 Gemini、DeepSeek、OpenAI 兼容接口，或使用独立的 Codex OAuth 登录。用 [@BotFather](https://t.me/BotFather) 创建机器人后，保管好它给你的 Bot Token。

### 1. 从源码安装

支持 macOS 和 Linux。准备 Rust stable、Git 和 Bash。Linux 还需要可用的 Bubblewrap，Debian 或 Ubuntu 上对应的软件包为 `bubblewrap`。

```sh
git clone https://github.com/bysunlits/aumn-agent.git
cd aumn-agent
cargo install --locked --path .
aumn-agent init
aumn-agent config wizard
```

如果找不到命令，检查 `~/.cargo/bin` 是否在 `PATH` 中。向导需要交互式终端。

### 2. 配置主模型和 Telegram

选择**快捷设置**，确认时区和称呼，选择模型服务商，填写账号可用的模型 ID、密钥和 Bot Token。使用 OpenAI 兼容服务时可指定 API 根地址。选择 Codex OAuth 时，保存后运行 `aumn-agent auth login`。

在预览页按 `t` 可试连主模型和 Telegram。试连会发出一条可能计费的短模型请求，并调用 Telegram 的 `getMe`，不会发送聊天消息。按 Enter 保存，按 `b` 返回修改，按 Esc 取消。

```sh
aumn-agent deps check
aumn-agent serve
```

让这个终端保持运行。一个 Bot 同时只交给一个轮询进程。

### 3. 配对

私聊机器人发送 `/pair`，在 **运行 AA 的同一台机器、同一系统账号** 下另开一个终端，运行下面的命令，按提示输入五分钟内有效的配对码。

```sh
aumn-agent telegram pair
```

再发送 `/status` 检查会话，然后发一条普通消息验证模型回复。可以从这个任务开始试用。

> 在工作目录里创建一份 reading.md，记下我想了解 Rust 异步运行时。明天下午三点提醒我读一读，并把定时任务的 ID 告诉我。

## 运行模式

新安装默认独立运行。聊天、文件工具、记忆、普通后台任务和定时任务可直接使用。普通 Worker 和巡检的 `provider = "main"` 会沿用主模型的地址、模型名和凭据。编码子代理、日历、收件箱、主动研究和定时简报默认关闭。

已有配置升级时保留原来的服务和权限。**重复运行 `init` 不会覆盖已有的 `agent.toml`**。旧配置中省略的服务开关仍按开启处理。快捷向导只修改身份、主模型及 Telegram，其他设置保持原样。

运行 `aumn-agent config` 打开配置面板。按 `/` 搜索配置键，按 `w` 启动向导，按 `s` 预览变更并保存。修改后重启已有的 `serve` 进程。

| 想用的功能 | 配置入口 | 还需要什么 |
| --- | --- | --- |
| 收件箱巡检 | `hub.enabled`、`patrol.enabled` | 运行中的 aumn-hub，配置套接字或 HTTP 地址 |
| 日历、待办和提醒 | `cal.enabled` | 运行中的 aumn-cal 和 Agent Token |
| 编码任务 | `models.acp_coder.enabled` | 选择并登录 Codex 或 Agy，按需配置工作目录 |
| 主动跟进事项 | `research.enabled` | 检查研究频率和每日预算，可能产生后台模型费用 |
| 晨晚简报 | `scheduler.morning_briefing_time`、`scheduler.evening_briefing_time` | 设置当地时间，例如 `08:30`，留空关闭 |
| 搜索和浏览器 | `tavily.api_key`、`browser.enabled` | 分别需要 Tavily 密钥和 ego-browser |

也可以通过 CLI 修改单项设置，使用 `--prompt` 隐藏密钥输入。下面展示如何把旧配置切换为仅依赖主模型的基础设置。已单独配置的备用模型、顾问、MCP 或其他可选服务仍沿用各自设置。

```sh
aumn-agent config set hub.enabled false
aumn-agent config set cal.enabled false
aumn-agent config set models.acp_coder.enabled false
aumn-agent config set models.worker.provider main
aumn-agent config set models.patrol.provider main
aumn-agent config set research.enabled false
```

## 日常使用

| Telegram 命令 | 用途 |
| --- | --- |
| `/help`、`/status` | 查看可用命令、当前模型和会话状态 |
| `/tasks`、`/stop` | 查看后台任务、停止当前对话回合 |
| `/model`、`/compact`、`/new` | 选择模型、压缩旧消息、另开会话 |
| `/dnd 2h` | 将非紧急通知静音两小时 |
| `/today`、`/tomorrow`、`/agenda 2027-01-31` | 接入 aumn-cal 后，按配置时区查看今天、明天或指定日期的日程 |
| `/todo` | 接入 aumn-cal 后查看未完成的待办 |

定时任务可以直接用自然语言创建、查询、暂停和取消。AA 将任务定义、每次执行和报告分别保存。生成报告后，即使在投递前重启，也能继续处理已有报告。电脑休眠或关机期间无法准时执行任务，建议把需要长期运行的任务交给常在线的机器。

## 数据和权限

默认目录为 `~/.aumn/agent/`。每个系统账号有自己的配置和历史记录。需要在同一台 Linux 主机上为多个用户分别运行实例时，可使用 `sudo aumn-agent instance add <user>` 配置基于 `aumn-agents` 组与 POSIX ACL 的家目录底线隔离，详见[多实例部署指南](MULTI_INSTANCE.md)。

| 路径 | 内容 |
| --- | --- |
| `agent.toml`、`secrets.env` | 普通设置和单独保存的密钥 |
| `mcp/config.toml`、`codex_auth.json` | MCP 配置及可选的独立 OAuth 登录 |
| `data/agent.db` | SQLite 会话、后台任务、报告与投递状态 |
| `memory/`、`workspace/` | Markdown 记忆、工作文件和收到的附件 |
| `prompts/`、`skills/` | 可编辑的角色提示词和技能 |

新安装的前台默认使用 `workspace-write`。启用 `full-access` 会扩大对系统账号可访问文件的操作范围。编码子代理另有独立权限配置，启用前请检查。只配对自己信任的账号。

模型请求会把相关对话和工具结果发给所选服务商。请勿提交运行目录、凭据、数据库或含私聊内容的日志。显式使用 `--config` 时，部分密钥可以直接保存在指定的 TOML 里。

## 在终端查阅记忆

不需要启动 `serve`。先按范围找出相关片段，再按返回的相对路径和行号查看原文：

```sh
aumn-agent memory search "里程碑" --scope projects --limit 3 --json
aumn-agent memory read projects/example.md --start-line 12 --end-line 24
```

`--scope` 可选 `all`（默认）、`daily`、`people`、`projects`、`core`。不传 `--limit` 时沿用 `memory.search_top_k`，显式指定时支持 1–100 条。搜索会同步本地索引。阅读直接打开记忆库内的 Markdown，不依赖索引；行号从 1 开始，包含结束行，每次最多 200 行。两个命令都支持 `--json`。

## 诊断与开发

- `aumn-agent deps check` 检查启用功能的本地依赖。`aumn-agent deps install --dry-run` 预览安装计划。
- `aumn-agent doctor --services-only` 只检查内部服务和 Hook，已关闭的服务会跳过。
- `aumn-agent doctor` 还会检查工作目录、执行环境和模型凭据，并可能向审查模型发出测试请求。
- Linux x86-64 标准安装支持 `aumn-agent update --check`。源码安装请在更新源码后重新构建。详见[发布说明](RELEASE.md)。

```sh
cargo check --locked --all-targets
cargo test --locked
```

[变更记录](CHANGELOG.md) · [架构设计](DESIGN.md) · [路线图](ROADMAP.md) · [待办](TODO.md) · [MIT 许可](LICENSE)
