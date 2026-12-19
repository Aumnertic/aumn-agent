# Changelog

All notable changes to `aumn-agent` are documented in this file.

## [Unreleased]

### Added
- 新增中文快速开始指南与 MIT 许可。新档案默认独立运行，配置主模型和 Telegram 即可开始私聊。Hub、Cal 与编码子代理可以分别启用。
- 配置向导提供快捷设置、逐项设置、保存前缺项提示和可选的模型与 Telegram 试连。配置面板显示当前接入状态。内置身份提示词使用配置的称呼。
- 新增 Linux 多实例隔离与开通工具（`aumn-agent instance add|remove|list`、`deploy/aumn-agent@.service`、`[isolation]` 配置段与 `MULTI_INSTANCE.md`）：通过 `aumn-agents` 附加组与拒绝型 POSIX ACL（`g:aumn-agents:---`）在内核层阻断同类实例互访家目录（所有档位均生效，不影响普通系统用户），配合 `PR_SET_NO_NEW_PRIVS`、高危提权组拦截、每小时运行期复查与 `doctor` 多实例自检。无 `aumn-agents` 组的单实例主机自动跳过隔离检查。

### Changed
- 新档案使用工作区写入模式，后台 Worker 和巡检默认跟随主模型，主动研究及晨晚简报默认关闭。已有配置保留原来的服务和权限默认值。
- Linux x86-64 自更新默认匿名读取公开 Release，仍可通过环境变量提供令牌。
- **确定性后台推送目标**：移除 `default_chat_id` 为空时按“最近私聊消息”动态猜测收件人的兜底逻辑；首次 `telegram pair` 配对时若 `default_chat_id` 为空会自动写入配对用户的私聊 ID，未显式配置 `default_chat_id` 时固定回退到 `allowed_user_ids` 中第一个正数用户 ID。

### Fixed
- 处理 SIGTERM，让守护进程在停止时走与 Ctrl+C 相同的收尾流程。
- 识别 Telegram `getUpdates` 的 HTTP 409 冲突（多实例共用同一 Bot Token 或已启用 Webhook），输出明确错误提示并按 3s→60s 指数退避重试与 10 分钟限频日志。

## [0.4.1] - 2026-12-12

### Added
- Linux x86_64 新增 `aumn-agent update --check` 和 `aumn-agent update`，支持从 GitHub Release 校验并更新标准安装的可执行文件。常驻服务需单独重启。
- 新增共享人格 `prompts/SOUL.md`、可选的前台工作约定 `prompts/AGENTS.md`，以及按角色注入的 `memory/ALIGNMENT.md` 和 `memory/PROACTIVITY.md`。两份新记忆沿用本人消息证据校验。
- 新增 `aumn-agent deps check` 和 `deps install`。按已启用的功能检测依赖，支持 `--dry-run` 预览、校验后安装缺失的编码工具和安装后复查。显式添加 `--system` 可补齐系统包。
- 编码子代理可同时启用 Codex 和 Agy，每个任务通过 `backend` 独立选择。支持交互会话、并行派单、配置面板多选和依赖预检。迁移 0019 记录任务使用的后端，旧记录保留为空。
- 后台主动研究支持独立模型、冷却退避、每日预算、准备工作区草稿和预约复查。主动研究、跟踪复查与常规 Hook 报告经过主 Agent 选发，可延后并入简报。
- 新增 SQLite 迁移 0017 和 0018。前者保存主动研究状态和候选报告，后者记录每次研究对应的时间线更新 ID。旧报告只保留原始计数，不推测历史更新归属。

### Changed
- 主对话可主动发现并跟进尚未明确的具体问题，区分兴趣、意向与正式委托。后台研究、定时执行、选发和汇报分别使用独立模板。消息选发与简报结合报告生成时间判断内容是否仍然有效。
- Codex 优先通过 `codex-acp` 维护同一会话，找不到适配器或显式留空 `codex_acp_bin` 时沿用 `exec`。Full Access 保留自动审查和私有路径保护，工作区常规文件操作可按次自动授权。
- 主 Agent 优先加载与任务匹配的已有 Skill，区分提问、直接执行和多轮派单。统一简报、巡检、日程、跟踪、记忆整理和主动研究的证据要求及交接格式。保留用户编辑过的提示词。
- 跟踪事项及时间线由 Agent 单向投影至 aumn-cal。前台和 MCP 调整自动审批范围，内置提示词增加主动代办规则。
- 调用方构造 `TrackingTool` 时需传入 `default_bind_tracking`。关闭后新建事项不再自动加入主动研究或订阅 `hub-digest`，显式指定的 cron 仍可创建。

### Fixed
- 改期、暂停或取消后，旧 worker 和选发结果不能再关闭新任务或写入待发消息。同一周期任务的两期不会并发执行。重启保留延后时间，恢复 Hook 交接时避免重复选发。
- 简报预览及生成失败不会消耗待发报告。简报按会话取材，成功入队时才在同一事务中处理取材的报告。指定渠道缺失时等待渠道恢复。
- 主动研究兼容内置提示词的报告格式和旧格式。按选中的事项统计次数，模型调用失败也计入全局预算。创建跟踪项和指定 cron 冲突时一并回滚。
- PTY 空闲超时无需再次调用工具即可生效。Linux 回归测试通过子进程持有的管道检查退出，避免混用宿主机与沙箱 PID。

## [0.4.0] - 2026-12-10

### Added
- **三层持久化调度体系与 `schedule` 工具（参考 Muse 调度内核）**：
  - 新增 `scheduled_jobs`、`job_occurrences`、`job_worker_reports` 三层领域表（`0016_v04_schedule.sql`），将任务定义、单槽期次（周期积压时新期次自动 `superseded` 取代未启动旧期次，跨长停机按多级时间窗快进）与执行报告落盘同 `wakeup_events` 热派发队列解耦，并无损迁移兼容 `v0.3` 的 `scheduled_cron_tasks`；
  - 原 `cron` 工具升级为 `schedule`（支持 `cron` 五段式、`daily` 每日时刻/时间窗/`anytime`、`once` 一次性定点或延时任务，支持 `create / update / pause / resume / list / get / reports / cancel / set_timezone`），支持 `@user.current` 随行符号时区动态重算、整点/半点提前最多 5 分钟预备与 `natural` 自然随机感抖动投递，并在工作区自动同步 `schedules/<job_id>.md` 只读投影；
  - 执行与送达两段解耦：到点先由独立只读 Scheduled Job Worker（开放 `inbox`、`cal`、`memory`、`read`、`web_search` 与只读 MCP）产出持久化 Markdown 报告；再由主 Agent 结合目标会话近期对话、安静时段与免打扰状态执行 `notify / defer / skip` 选发裁决（自动避让同会话在途前台 `user_chat`），`notify` 决定与 `outbound_deliveries` 及会话历史原子提交，重启或渠道短暂不可用时无需重跑 Worker 即可直接恢复送达。
- **可交互子代理会话（Interactive ACP / Multi-turn Subagents）**：
  - `dispatch_subagent` 新增 `interactive = true` 模式，支持保持 `agy acp --sandbox` 持久 JSON-RPC 会话、`codex` 同一受管 Git Worktree 多轮上下文续写与 `assistant_worker` 多轮交互会话；
  - `manage_subagents` 新增 `send_input`（多轮追加指令）、`respond_permission`（处理 ACP 权限请求）、`read_output`（拉取流式输出）与 `close`（正常收尾），并通过同步协调器保证前台 `wait_ms` 超时后子代理进入 `waiting_permission / waiting_input` 时可靠补投后台唤醒事件。
- **沙箱化可交互伪终端工具（`pty`）**：
  - 新增基于原生 POSIX `openpty` 与受控终端（`setsid` + `TIOCSCTTY`）的 `pty` 工具（支持 `spawn / write / read / resize / list / kill`、命名控制按键、跨块 UTF-8 多字节完整性缓冲与 `TIOCGPGRP` 前台作业进程组清理），复用 macOS Seatbelt / Linux `bwrap` 沙箱与前台审批流；
  - 默认开箱启用（`workspace.pty_enabled = true`，支持 `AUMN_PTY_ENABLED`、`max_pty_sessions`、`pty_idle_timeout_secs`），并接入 `aumn-agent config` 交互面板与 `aumn-agent doctor` 沙箱 TTY 探针自检。
- **Telegram 通道专属程序化 Markdown 转 HTML 渲染**：
  - 在 `TelegramChannel` 出箱层内置零外部依赖的 CommonMark/GFM -> Telegram `HTML` 转换器（覆盖标题、粗斜体及嵌套强调、行内与带语言围栏代码块、引用块、列表/任务清单、表格 `<pre>` 化、安全链接/自动链接与 `||剧透||`，原子保护 `__dunder__`、`_path_` 与裸 URL 中的下划线）；
  - 实现 4096 字符上限内自动闭合与重开 HTML 标签栈的分片器，过滤零可见字符空标签气泡，并在 Telegram 返回实体解析错误时自动脱标签降级为纯文本发送。
- **`aumn-cal` 长周期目标（Goals）、扩展待办与 `tracking` 双向协同**：
  - `CalClient` 与 `cal` 工具新增 Goal 全生命周期操作（`list_goals / get_goal / add_goal / update_goal / complete_goal / pause_goal / reopen_goal / archive_goal / toggle_goal_milestone`）与待办增强操作（`update_todo / confirm_todo / dismiss_todo`，支持子任务 `parent_id`、`goal_id`、`tracked_item_id`）；
  - `tracking` 事项与进展时间线支持同步投影至 `aumn-cal` 的 Tracking / Goal 面板。

### Changed
- **主动多气泡通知遵循免打扰（DND）**：新增 `Channel::send_proactive_outbox_texts`，使主 Agent 选发拆分为多条 `---` 气泡的定时主动通知同样遵循 Telegram `/dnd` 静音设置。
- **内置提示词升级**：更新 `assistant.md` 工具路由决策树（接入 `schedule`、`pty`、可交互子代理及 `aumn-cal` Goal 管理），保留未修改旧版内置提示词的自动哈希识别升级。

### Fixed & Security
- 修复 Telegram 官方贴纸同时携带 `thumbnail` 与旧版 `thumb` 字段触发 `serde` `duplicate field` 导致整批 `getUpdates` 队头死锁的问题，并将 `getUpdates` 改为单条 Update 独立反序列化隔离畸形消息。
- 移除 `ScheduleToolArgs`、`SchedulerConfig` 与 `TrackingToolArgs` 中的 `serde(alias)` 同包双键冲突风险，支持新旧兼容字段同时传入及 `schedule_expr` 部分字段更新。
- 加固交互式 ACP `respond_permission` 路径校验，统一并入 `WorkspacePolicy` 受保护路径并解析工作区内相对软链，防止借相对符号链接越权读写 `agent.db`、`secrets.env` 或 `prompts` 目录。

## [0.3.0] - 2026-12-09

### Added
- **交互式一站式配置中心（`aumn-agent config`）**：
  - 默认无子命令启动基于原生 `termios` 的 10 大分类方向键交互面板（支持 `/` 中英文与键名实时搜索、开关切换、枚举选择器、列表编辑、MCP 服务/审批规则/模型别名/静态定时任务增删改、脱敏 diff 预览与未保存退出提醒）；
  - 新增 `aumn-agent config wizard` 6 步核心配置快速引导向导，以及 `show`（`list`）、`get`、`set`（支持 `--stdin` 与 `--prompt` 隐藏输入）、`unset`（`reset`）；
  - 标准 Profile 模式下自动将普通配置、`0600 secrets.env` 凭据（含清理 `agent.toml` 遗留明文 token）与 `0600 mcp/config.toml` 无损分流落盘（保留 TOML 与 `.env` 注释、乐观并发防覆盖、保存前全量校验），显式 `--config` 严格保持隔离。
- **跨会话事项跟踪（`tracking`）与后台核查闭环**：
  - 新增 `tracked_items` 与只追加子表 `tracked_item_updates`，按 `(effective_at_ms DESC, seq DESC)` 支持旧通知按实际生效时间乱序补录且不倒退顶层最新结论，支持游标翻页与按会话隔离注入 `<active_tracked_items>` 上下文摘要；
  - 支持 `bind_check` 绑定共享 Hook（`hub-digest` / `hub-urgent`）、专属 Hook 或关联 `cron`，默认采用 `debounced_batch_and_due`（防抖合并批查 + 到期兜底复查 + 避让前台活跃聊天）策略，由只读 Worker 核查并审计记录 `tracking_research_runs`，结项时设置三道状态复核防止迟到打扰。
- **主 Agent 动态 `cron` 工具**：支持在对话中动态创建、查询与取消五段式时区定时任务（`scheduled_cron_tasks`），到点持久化投递至 `wakeup_events`。
- **入站四车道异步事件分发**：`inbound_updates` 按 `callback` / `direct` / `barrier` / `agent` 分流，无需模型推理的本地斜杠命令与已有卡片按钮在同聊天 Agent 等待长耗时工具时可零 Token 即时超车返回，并保持同会话状态依赖保序。
- **MCP 三种暴露模式（`mcp.exposure_mode`）**：支持 `direct` 直接挂载、`namespace`（首轮仅暴露 `load_tool_namespace` 与 `resident_tools`，当轮按需动态挂载并记入会话）与 `search`（`tool_search` -> `tool_describe` -> `tool_call` 参数 Schema 校验转发）。
- **多模型协同、联网检索、浏览器与多模态贴纸**：
  - 支持配置 DeepSeek 作为主对话语气一致的故障备用路由与 `/model` 手动切换别名，同时新增高推理顾问工具 `ask_advisor`；
  - 新增 Tavily 联网搜索工具 `web_search` 与 `ego-browser` 浏览器工具 `browser`（支持 `open / snapshot / click / fill / screenshot / finish` 与变更动作回执恢复）；
  - Telegram `Message.sticker` 支持 `.webp` 静态贴纸及 `.tgs` / `.webm` 缩略图嗅探与 `emoji` / `set_name` 语义注入。
- **多通道运行时、三级唤醒漏斗与控制命令底座**：
  - `ChannelRegistry`（Telegram + OneBot 降级数字快回）、私聊 `/pair` 配对与完整斜杠命令体系（`/new`、`/clear`、`/compact`、`/status`、`/model`、`/thinking`、`/tasks`、`/dnd`、`/mute`、`/today`、`/todo`、`/skills`、`/help`、`/stop`）；
  - `HookRunner`（FD3 隔离与熔断器）、`WakeupDispatcher` 持久化优先级队列、受控工作区读写/Shell 审批流、渐进式 Skill 解锁与 `doctor --services-only` 服务诊断。

### Changed
- **跨通道 `---` 多气泡回复**：移除向主 Agent 暴露的 Telegram 专属发消息工具以保护跨通道静态工具前缀，统一在出箱层按代码块外的独立行 `---` 切分气泡（单轮上限 5 条，支持逐段 `mark_outbox_text_part` 断点续发与超长文本自动分片）。
- **内置提示词同步与自动升级**：更新内置系统提示词，并在 `init`、`config migrate` 及服务启动 `ensure_runtime_dirs` 时通过 `.bundled-manifest.json` 与历史内置 SHA-256 指纹无损升级未手工修改过的旧版内置提示词。
- **健康检查增强**：`aumn-agent doctor` 新增对 `main_fallback`、`advisor`、`patrol` 路由及 `browser` / `tavily` 依赖与凭据的脱敏检查。

### Fixed & Security
- 限制 `browser` 工具仅允许 `http` / `https` URL 并移除任意本地 Node 脚本执行动作，防止绕过工作区与命令审批边界读取宿主机私密文件。
- 修复 `GEMINI_BASE_URL` / `DEEPSEEK_BASE_URL` 覆盖显式自定义路由、`AUMN_ADVISOR_*` 切换 provider 时默认参数重建、仅对 loopback 地址豁免系统代理等问题。
- 修复跨会话 `TrackingTool` 可见性隔离、外部后台字段 `<untrusted_background_data>` 包装、`hub-digest` 超百条事件分页扫描、`DirectControl` 超车对 `pending_reschedules` 因果绑定的影响、`StreamableHttp` MCP 断线重连重挂载等边界问题。
