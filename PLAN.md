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
  - 已就绪 `deploy/aumn-agent.service` 与 `deploy/secrets.env.example`；待联调后通过 `rex -S gcp` 上线独立服务，核验 `patrol_runs` 统计与 GCP 赠金日均消耗。
