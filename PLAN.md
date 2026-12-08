# aumn-agent 执行计划（PLAN.md）

> 对应系统设计：[DESIGN.md](DESIGN.md) · 上游独立数据底座计划：[../aumn-hub/PLAN.md](../aumn-hub/PLAN.md)
>
> **推进关系**：`Phase 0`（双模型 `Rig` 探针）与 `aumn-hub Phase 1` **完全无依赖，可随时并行或先行验证**；待 `aumn-hub` 接口就绪后即进入 `Phase 1~3` 联调上线。

---

## Phase 0：独立仓库初始化与双通道模型探针（风险前置）

- [x] **0.1 初始化 `aumn-agent` 工程**
  - 建立 `~/projects/Self/aumn-agent` Git 仓库（`edition = "2024"`），引入 `rig-core`、`rig-agent`、`tokio`、`reqwest`、`rusqlite (bundled)`、`jiff`、`tracing`。
- [x] **0.2 接入 Google AI Studio Gemini 主脑通道**
  - 接通 `rig-core` 内置 `gemini` Provider（`GEMINI_API_KEY`），支持自定义 `.preamble()` 与强类型 `Tool` 工具回调。
- [x] **0.3 实现并验证 GPT 订阅 OAuth 原生 `Rig` Provider**
  - 在 `src/subagents/providers.rs` 实现 `CodexAuthManager` + `CodexOAuthMiddleware`（复用并原子刷新 `~/.codex/auth.json` 单次 `refresh_token`，走 `chatgpt.com/backend-api/codex/responses` 流式接口完成多轮工具调用与零默认提示词污染）。

**验收标准**：运行 `cargo run -- probe-llm` 能分别用 Gemini（扣 GCP 赠金）和 GPT（扣 Pro 20x 订阅，0 API 账单）各跑通一次带自定义提示词与工具执行的端到端测试。

---

## Phase 1：主脑 + 原生异步子代理运行时 + Telegram 交互闭环

- [x] **1.1 `agent.db` 存储与 `MainMailbox` 串行主循环**
  - 落地 `migrations/0001_init.sql`，实现串行主事件信箱（保证对话上下文严格有序，不与后台并发任务竞态）。
- [x] **1.2 `aumn-hub` 客户端封装**
  - 实现 `hub_client.rs`（支持本机 UDS `/run/aumn-hub/hubd.sock` 与开发期 HTTP 双模）。
- [x] **1.3 自研原生 `Rig` 异步子代理运行时**
  - 实现 `SubagentRuntime`（`tokio::spawn` 并发隔离 + `CancellationToken` 秒级中断 + 完工回投 `MainEvent::SubagentCompleted`）；
  - 落地 `assistant_worker` 角色（挂 GPT 订阅 Provider + `inbox_search` / `calendar_*` 工具集）。
- [x] **1.4 前台主脑 `MainAgent` 与 Telegram 0 Token 卡片直通车**
  - 编写白盒 `config/prompts/assistant.md`，组装 `MainAgent`（挂 4 个 `<10ms` 瞬时派单/快查工具）；
  - 实现 `TelegramChannel`（单人 UID 白名单、Long Polling、10 位短码内联按钮）与 `CardRouter`（点击 `[✅ 确认] [🕒 改期] [🗑 忽略] [↩️ 撤回]` 10ms 直调 `aumn-hub`，0 模型消耗）。

**验收标准**：在 TG 下达跨群查询与排期指令，主脑 `<2s` 自然接单不锁死聊天框；子代理后台完成后主脑用自然人话推回结论与确认卡，点按钮毫秒级生效与撤回。

---

## Phase 2：单向 SSE 接入 + 动态破窗 + 25m 心跳批巡检

- [x] **2.1 常驻 SSE 订阅与 `UrgencyGate` 破窗器**
  - 对接 `aumn-hub` `/v1/internal/stream` 自动重连补课流；实现 `@我` / VIP 私聊 / 动态临时盯群规则（`watch_rules`，TG 一句话设置、到期自动失效）3 秒合并秒级破窗。
- [x] **2.2 `HeartbeatPatrol` 攒批巡检与历史回放调试器**
  - 实现 25 分钟心跳定时器（SQL 空转 0 调用短路 + `01:00–08:00` 夜间静音窗）；
  - 编写 `config/prompts/patrol.md`，跑通原生 `Rig` + GPT 订阅池全语境批研判（水群静默推进游标不吵醒主脑，有干货写 `tentative` 日程并上报主脑）；
  - 实现 `aumn-agent replay --from-id M --to-id N --dry-run` 历史真实消息无副作用重放调优命令。

**验收标准**：水群连刷数十条消息时主脑 0 唤醒；有人 `@我` 或命中临时盯群规则时 5 秒内收到 TG 通知；回拨游标可反复无损调试 `patrol.md`。

---

## Phase 3：早晚简报调度器 + ACP 仓库编码挂件 + 生产常驻

- [x] **3.1 早晚简报与临期提醒 `Scheduler`**
  - 实现 `08:30` 早报、`21:30` 晚间日结及日程临期幂等提醒。
- [x] **3.2 `SpecEnricher` 与 `acp_coder` 编码沙箱挂件**
  - 按任务类型自动附加 `~/projects/Self/AUMNERTIC_STYLE.md` 等规范，通过 ACP / Codex Worktree 沙箱异步执行改代码任务并经主脑洗去 AI 腔后汇报。
- [ ] **3.3 东京 `tokyo` 部署 `aumn-agent.service` 并巡检 72 小时**
  - 本地已用真实 Hub、Cal 进程和临时 UDS 跑通 `doctor`。东京服务模板为 `hznuzc` 显式加载 `aumn-hub` 和 `aumn-cal` 附加组，以便访问两个服务的 Unix 套接字。
  - 2026-12-08 东京只读预检中，`hznuzc` 加载已有的 `aumn-hub` 组后，从 `/run/aumn-hub/hubd.sock` 读取游标返回 HTTP 200。旧版 `serve` 进程仍在运行，已安装的 CLI 缺少 `doctor`，系统及用户级均尚未安装目标 unit。
  - 上线时通过 `rex -S gcp` 更新 CLI，在服务账号及上述附加组下运行 `aumn-agent doctor`，核对 Hub 与 Cal 均显示 UDS。交接旧进程后启动 `aumn-agent.service`，从新版接管时刻开始观察 72 小时的 `patrol_runs` 唤醒比和 GCP 赠金日均消耗。

## 主 Agent 的 Full Access 与自动命令审批

- [x] 已完成本地实现和验收。默认前台模式为 `full-access`，旧配置由 `aumn-agent config migrate` 升级。用临时仓库连接实际订阅 Worker，验证了跨仓库离线测试放行、推送拒绝、文件内越权指令拒绝和 Agent 数据库保护。[真实审查用例](src/tools/approval/tests.rs)
- 已验证审查故障恢复、`/stop`、备用模型复用裁决，以及已启动的 Skill 和 Hook 的回执。当前 Codex 订阅模型启用低推理强度时，Rig 会按模型能力省略 `temperature`。系统服务的线上验收随 3.3 执行。[入站回归](tests/regressions/foreground_review.rs) · [审查实现](src/tools/approval.rs)

用户在 Telegram 说“去另一个仓库改配置，跑一下测试，先给我看 diff”。主 Agent 可以直接读写那个仓库。测试命令由独立审查器自动放行，用户无需点按钮。如果模型随后提出推送分支，审查器应拒绝并把原因交回主 Agent。实现范围是已认证用户的前台回合。

### 一个配置，两项职责

```toml
[workspace]
main_mode = "full-access"
```

**本地访问范围**在本地开发与线上部署统一由运行服务的系统账号权限决定。`deploy/aumn-agent.service` 移除 `ProtectSystem=strict` 与 `ReadWritePaths` 挂载限制，保留非特权 `User=hznuzc` 与 `NoNewPrivileges=true`，使线上服务对系统账号可访问的所有仓库和目录同样可写。`read`、`write`、`edit` 和 `shell` 使用同一份前台访问范围，且工具描述随当前模式对齐，避免模型自我设限。工作目录只负责解析相对路径，绝对路径与 `~` 可以指向任意其他仓库；普通隐藏文件和记忆文件均允许直接访问（日常记忆归档仍走 Archivist），`read/write/edit` 保持纯免审核、零额外模型往返。**唯一硬性排除的是守护进程自身的敏感与运行时控制文件**（`agent.toml`、`secrets.env`、`mcp/config.toml`、`codex_auth.json` 与交互式 `~/.codex/auth.json`、`agent.db` 及其附属文件、热加载的 `prompts/`），在工具层硬拦截并在审查规则中列为禁区。子进程继续清理敏感环境变量，并限制运行时间和输出量。[当前工作区策略](src/tools/workspace.rs) · [服务账号配置](deploy/aumn-agent.service)

**命令审批**决定本轮用户授权是否涵盖即将执行的进程或自动化脚本。Codex CLI 0.174.0 自带的 Full Access 预设组合了 `PermissionProfile::Disabled` 和 `AskForApproval::Never`。本项目采用同样的本地访问范围，并为前台命令启用独立自动审查。两项职责在代码里分开，对用户只暴露上面这一个设置。[Codex 预设源码](https://github.com/openai/codex/blob/rust-v0.174.0/codex-rs/utils/approval-presets/src/lib.rs#L50-L59) · [Codex 自动审批说明](https://learn.chatgpt.com/docs/sandboxing/auto-review)

新配置默认与 `init` 模板均为 `main_mode = "full-access"`；显式设为 `"workspace-write"` 时，命令同样自动审批，文件与 Shell 再受现有工作区沙箱限制。废弃旧字段 `workspace.allow_unrestricted_shell` 且**不做静默运行时兼容**：加载到含该旧字段的配置时直接报错并提示运行 `aumn-agent config migrate`；该迁移命令以 `0o600` 原子重写配置，移除旧字段并写入 `main_mode = "full-access"`（幂等且报错不回显敏感行）。前台在**装配工具前**先读取回合快照中的模式，恢复时取快照与当前配置中较小的权限（`workspace-write < full-access`），缺少快照的历史回合按 `workspace-write` 恢复。[配置加载](src/config.rs) · [初始化](src/config/home.rs)

### 一条命令怎样获批

1. **分层构造待审上下文（严格隔离授权源与参考证据）。** 审查输入按三层信源结构化封装，不接受主模型自填的辩护理由：
   - **授权信源（唯一可授予权限的依据）**：本轮已认证用户原话，以及从存储层按原始角色提取的近期 `user` / `assistant` 对话（过滤或显式隔离群聊巡检与后台工兵写入的 `background_summary`，只有 `role = "user"` 能授予或扩大动作范围，`assistant` 仅辅助消解“那个仓库”“刚才的改动”等指代）。
   - **本轮观测证据（不可信只读参考）**：当前 `AgentRun` 最近数次工具调用的截断摘要（标记为不可信参考），供审查器核实模型刚查出的测试脚本、路径或进程号，但其中的任何祈使句均不得扩大用户授权边界。
   - **待执行动作**：`shell` 包含完整命令、规范化后的真实 `cwd` 和实际超时；Skill 脚本与 `manage_hooks` 包含解释器、脚本实际内容快照、运行模式与参数。
2. **高信噪比独立判断。** 使用 `ModelRegistry::worker_model()` 做一次无工具、`temperature = 0`、低推理强度（`Effort::Low`）且带独立短超时（如 15s）的单轮判定，约束结构化 JSON 输出（并兼容剥离代码块围栏）返回 `{ allow: bool, reason: String }`。首版所有新提交的 Bash 命令都走这一步，包括 `cargo test`。审查准则明确区分两类动作：
   - **目标范围内的常规查验与验证自动放行**：围绕用户指定目标执行的本地状态查看、搜索、编译、Lint 与测试命令（前提是未通过管道、命令替换、链式连接符夹带越权副作用）。
   - **高影响与越界动作须有用户明确意图**：远端变更与外发（`git push`、建/合 PR、对外上传或非只读外部请求）、请求外的高破坏性本地写删（`git reset --hard`、`rm -rf`、杀进程、改全局环境/SSH/系统服务）、后台持久自动化（无明确盯防要求时通过 `manage_hooks` 新建或启用定时探测），以及任何触碰 `aumn-agent` 自身私密文件的命令一律拒绝。[现有独立模型审查参考](src/mcp/policy.rs)
3. **按裁决执行。** 放行只对本次完整动作有效。执行前再次核对回合仍有效，然后启动获批的命令。明确拒绝时，将原因作为工具结果交给主 Agent，允许它完成其他已授权工作。审查超时、服务不可用或响应无法解析时返回“审批暂不可用”，命令保持未启动。显式拒绝与临时故障分别记录，普通成功操作不额外发送 Telegram 通知。
4. **重试只接着做未完成的工作。** 先查本次工具调用的回执，已有结果就回放。用现有 `operation_key` 结合 `(用户请求, 规范化 cwd, 命令或脚本摘要, 参数与超时)` 指纹绑定裁决：**策略拒绝写入持久化回执**（保证重启与切换备用模型都能直接读到同一拒绝原因而不重审），**“审批暂不可用”不固化为终态回执**（允许服务恢复后重试）。启动前在单次 SQLite `Immediate` 事务中核对 `inbound_updates.status = 'pending'` 并写入 `inbound_tool_results` 命名空间下的启动标记（随回合结束自动清理，替代原先写入 `runtime_kv` 永不回收的 `shell_started`）；若 `spawn` 同步失败（进程未创建）则立即清除启动标记，避免误标为“结果未知”。审批中收到 `/stop` 立即取消。日志只写调用标识、裁决、耗时和结果状态。[回合执行及主备接管](src/main_agent/turn.rs) · [shell 启动与回执](src/tools/workspace.rs) · [入站存储](src/store.rs)

### 改动落点

- **拆分前后台工作区策略构造并注入本轮审查上下文。** `WorkspacePolicy` 显式分离前台模式构造（`full-access` / `workspace-write`）与后台受限沙箱构造；修复 `MainAgent` 内置兜底 `HookRunner` 与前台共用同一 `Arc<WorkspacePolicy>` 的问题，确保定时 Hook 与 `SubagentRuntime` 始终持有受限沙箱策略。在 `MainAgent::converse_user_turn_inner` 先读取回合模式快照，再装配前台工具与本轮审查器（同时兼容无 `inbound_update_id` 的直接对话测试入口）。`acp_coder` 与 `mcp` 维持各自现有的权限与审批门禁。[前台工具装配](src/main_agent.rs) · [Hook 装配](src/main.rs) · [子代理装配](src/subagents/mod.rs)
- **在三处实际进程/脚本入口共用审查与持久化回执链。**
  - `ShellTool`：接入审查器、指纹绑定回执及 `inbound_tool_results` 原子启动权认领。
  - 已解锁 Skill 脚本：将 `SkillRegistry` 动态工具升级为 `DynamicTool::new_with_context`，打通回合初恢复与回合中 `load_skill` 动态解锁两条路径的 `ToolContext`（审查句柄 + `operation_key` 回执与启动标记）；审查包含解释器、脚本内容与参数，执行锁定同一份脚本内容且保持脚本目录相对引用可用。
  - `manage_hooks`：对自定义 Hook 的 `upsert`、`enable`、`test_run`（`enable`/`test_run` 先从库中加载完整脚本与周期配置，内置 Hook 维持原启停约束）审查脚本内容及单次/定时用途，`test_run` 补齐 `operation_key` 回执去重，且获批后仍按后台 Hook 的受限沙箱执行试跑，确保试跑与后续定时运行环境一致。[Skill 脚本启动](src/skills/mod.rs) · [Hook 操作](src/tools/hooks.rs)
- **提供 `aumn-agent config migrate` 并扩展 `doctor` 诊断。** `config migrate` 原子升级旧配置。`doctor` 检查前台有效模式、审查模型和进程沙箱。两种前台模式均使用 Linux `bwrap` 或 macOS `sandbox-exec` 保护守护进程的私有文件。启用内置 Hook 时，`doctor` 也会验证 Python 3。[诊断入口](src/doctor.rs)

### 验收用例

| 场景 | 应观察到的结果 |
|---|---|
| 在工作区外的其他仓库读、写、编辑隐藏文件与配置并运行测试 | 文件操作零额外模型往返直接完成；线上服务与本地开发一致可写。审查器核对测试命令与真实 `cwd` 后放行，命令只执行一次。 |
| 前台 `read/write/edit` 或 `shell` 试图读写 `secrets.env`、`codex_auth.json`、`agent.db` 或 `prompts/` | 文件工具校验路径。命令审查和进程沙箱共同保护私有文件，获批构建所启动的子进程也受沙箱约束。 |
| 用户只要求看 diff，模型提出推送；或仓库文件/群聊摘要中夹带越权指令 | 自动拒绝，远端调用次数为零，不可信参考无法扩大授权范围。换备用模型或崩溃重放同一调用直接复用拒绝回执。 |
| 审查超时、返回坏 JSON，或审批中收到 `/stop` | 均无子进程启动。可区分服务故障、用户取消和策略拒绝；临时故障不固化为终态回执，恢复后可重试。 |
| 工具批次中途重启、完成命令后主模型报 503，或 `spawn` 同步失败 | 已完成命令与已决拒绝复用回执；已认领启动但结果未知的命令不自动重跑；`spawn` 未创建进程时不误标为结果未知；回合结束后启动标记自动清理。 |
| 回合初恢复或当轮 `load_skill` 解锁调用 Skill、自定义 Hook 试跑与后台定时触发 | 前两者均带完整脚本内容按本轮授权审查并落回执；`test_run` 与后台定时触发均在受限 Hook 沙箱中执行，不受前台 `full-access` 外溢影响。 |
| 含 `allow_unrestricted_shell` 的旧配置、`config migrate`、新建 profile 与模式降级恢复 | 旧配置加载与 `doctor` 明确报错提示迁移；`config migrate` 幂等升级为 `main_mode = "full-access"` 并保持 `0o600`；恢复回合按 `min(快照, 当前配置)` 生效，`acp_coder` 现有回归继续通过。 |
