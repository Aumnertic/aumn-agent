# Changelog

All notable changes to `aumn-agent` are documented in this file.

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
