# aumn-agent 个人异步助理架构设计（DESIGN.md）

> **一句话定位**：独立运行在东京主力机（`tokyo`）上的异步个人助理守护进程——采用**基于 `Rig` 的异构双脑架构（Gemini 主脑说人话派单 + 自研原生子代理运行时吃 GPT 订阅免费池干苦力）**，通过可插拔 IM 通道（一期 Telegram Bot，二期 QQ/微信）协同日常。
>
> **v0.3 演进说明（2026-12-07 定稿，待实施）**：本文第 1~5 节记录当前已落地的 v0.2 实现；下一阶段 v0.3 将升级为 **Muse 式事件驱动唤醒内核（持久化事件队列 + `$AUMN_HOOK_RUNTIME` 自编写 Bash Hooks + Worker 核实 Handoff）+ Skill-First（二八工具分层 / 渐进式只追加工具 / 4h 空闲会话刷新）**，并将上游底座拆分为纯消息收件箱 [aumn-hub](../aumn-hub/DESIGN.md) 与独立统一大日历/Todo 服务 [aumn-cal](../aumn-cal/DESIGN.md)（取消跨进程 SSE 耦合）。完整 v0.3 改造规格见 [TODO.md §7](TODO.md)。

---

## 1. 核心设计哲学与项目独立边界

### 1.1 为什么与 `aumn-hub` 拆成两个独立仓库？
- **演化频率解耦**：`aumn-hub` 是稳如磐石的纯数据后端；而 `aumn-agent`（`~/projects/Self/aumn-agent`）会频繁迭代提示词、子代理角色、模型路由与 IM 交互实验。拆成独立仓库与独立服务（`aumn-agent.service` + 独占 `agent.db`）后，每天重启 `aumn-agent` 二十次也绝不影响手机日历 App 与钉钉 Webhook 收件。
- **纯标准契约通信**：`aumn-agent` 仅通过本机 Unix Domain Socket `/run/aumn-hub/hubd.sock`（本地开发时可配 HTTP `127.0.0.1:18081`）订阅 `aumn-hub` 的 SSE 事件流并调用日历/收件箱 API，不跨进程共享任何数据库文件。

### 1.2 异构双脑：解决“人味、干活质量与 API 账单”的不可能三角
1. **前台主脑绝不干慢活脏活（`MainAgent` = `Rig` + Google AI Studio Gemini Pro）**：
   - 只负责用自然松弛的人话和你聊天（`<1.5s` 秒回释放聊天窗口），以及充当**“甲方嘴替（Spec Compiler）”**替你把一句随口需求扩写成严苛的子代理工程说明书；
   - 直走 Google AI Studio（`GEMINI_API_KEY`），免去繁重的 GCP IAM / gRPC 鉴权；因上下文永远只有精简对话与子代理交回的百字结论（无海量文件与工具噪音），月均消耗仅几美元，完全由绑定 GCP 结算账户后的 **~$20/月 GCP 开发者赠金**（前 90 天累计有 ~$300 缓冲池）覆盖。
2. **后台苦力与高频巡检全走 $0 边际成本通道（统一自研 `Rig` 原生子代理运行时）**：
   - 依托 OpenAI 官方开放的订阅 OAuth 原生调用，在 Rust 进程内为 `Rig` 实现 **GPT 订阅 OAuth `CompletionModel` 适配器**（消耗 `ChatGPT Pro 20x` 免费池）；
   - 日常 95% 的巡检、群历史深挖、排期子代理全部跑在我们自己的纯内存 `Rig` 协程池里（**零外部 CLI 启动开销、零第三方默认提示词污染、微秒级调用进程内 `#[rig_tool]`、支持 `CancellationToken` 秒级取消**）；
   - 仅当遇到 5% 需要进 Git 仓库改代码、写页面、跑构建测试的重型软件工程任务时，才按需通过 **ACP（Agent Client Protocol）/ Codex** 委派给带 Worktree 隔离的编码沙箱。
3. **双向人话滤镜**：任何后台子代理均无权直接往你的 Telegram 发话；所有子代理产出统一回投主脑信箱，由主脑洗去防御性客服腔后汇报给你。

---

## 2. 项目目录结构与内部运行时拓扑

```text
~/projects/Self/aumn-agent/
├── Cargo.toml                   # edition = "2024"，依赖 rig / tokio / reqwest / rusqlite / jiff
├── DESIGN.md                    # 本设计文档
├── PLAN.md                      # Agent 独立落地计划
├── config/
│   └── prompts/                 # 角色提示词与共享人格，装配规则见 §4.6
│       ├── SOUL.md              # 对用户说话的共同语气和相处方式
│       ├── assistant.md         # 主对话、技能、行动范围和协作
│       ├── proactive_research.md # 后台寻找并核实开放问题
│       ├── proactive_delivery.md # 主动联系时机和消息正文
│       └── …                    # 其他角色各自的任务与输出格式
├── migrations/
│   └── 0001_init.sql            # agent.db 初始化 Schema
└── src/
    ├── main.rs                  # 组装 UDS SSE 监听、Heartbeat 定时器、TG 通道与 MainMailbox
    ├── config.rs                # agent.toml 解析
    ├── hub_client.rs            # aumn-hub 客户端（UDS/HTTP 请求 + 自动重连断点续拉 SSE 客户端）
    ├── gate.rs                  # UrgencyGate：0 Token 硬规则破窗判定 + 动态临时盯群规则匹配
    ├── patrol.rs                # HeartbeatPatrol：25m 定时批巡检（SQL 空转短路 + 全语境研判）
    ├── mailbox.rs               # MainEvent 枚举与串行主循环（确保主对话上下文绝对有序不竞态）
    ├── main_agent.rs            # 基于 Rig AgentBuilder 的前台主脑组装与历史 reasoning 剥离
    ├── subagents/
    │   ├── mod.rs               # 自研异步子代理运行时（tokio::spawn + CancellationToken + 回传）
    │   ├── providers.rs         # Rig 扩展：GPT 订阅 OAuth 原生流式 Provider + AI Studio Gemini
    │   ├── spec.rs              # SpecEnricher：按任务标签自动挂载审美/规范约束（如 AUMNERTIC_STYLE.md）
    │   └── acp_coder.rs         # 可选 ACP (Agent Client Protocol) / Codex 仓库级编码沙箱挂件
    ├── tools/                   # #[rig::rig_tool] 强类型工具集（严格区分主脑瞬时工具与子代理工具）
    ├── channels/                # Channel trait + telegram.rs（一期）+ onebot.rs（二期 QQ/微信预留）
    └── store.rs                 # agent.db 存储层
```

```text
  aumn-hub (/run/aumn-hub/hubd.sock)                        个人交互通道 (Channel Trait)
  GET /v1/internal/stream (常驻单向 SSE, 0% 空闲 CPU)          Telegram Bot (一期) / QQ (二期)
                  │                                                    │  ▲
                  ▼                                           用户消息/按钮  │  人话回复/确认卡片
      ┌───────────────────────┐                                        ▼  │
      │   UrgencyGate (0元)   │                              ┌─────────────────────┐
      │ - @我 / VIP私聊 / 急词 │                              │  CardRouter (0元)   │
      │ - 动态临时盯群规则      │                              │  按钮点击直调 hub   │
      └───┬───────────────┬───┘                              └─────────┬───────────┘
   未命中  │               │ 命中(1% 急事)                               │ 自然语言对话
  (99%常规)│               │ 秒级破窗!                                  │
          ▼               ▼                                            ▼
 ┌─────────────────┐   ┌───────────────────────────────────────────────────────────┐
 │pending_batch=1  │   │              MainMailbox (mpsc 串行事件信箱)               │
 │ 静默等待心跳闹钟  │   │  - UserChat          (你在 TG 说话)                        │
 └────────┬────────┘   │  - SubagentCompleted (后台工兵干完活回来交差)               │
          │            │  - PatrolEscalation  (巡检发现了真日程/急事，没事绝不进信箱!) │
  每20~30m│(夜间休眠)   │  - BriefingTick      (早晚简报/临期提醒到点)                 │
          ▼            └─────────────────────────────┬─────────────────────────────┘
 ┌─────────────────────────┐                         │ 唤醒 (仅在真有事时消耗少量 Token)
 │  HeartbeatPatrol (后台)  │                         ▼
 │ 1. SQL预检: 无新消息=0调 │           ┌───────────────────────────────┐
 │ 2. 攒批喂原生 Rig(GPT)   │──有干货──▶│   MainAgent (Rig + Gemini)    │
 │ 3. 若全水聊: 静默推游标! │           │ - 纯白盒 prompts/assistant.md │
 └─────────────────────────┘           │ - 替你扩写精确 Spec 派发子代理  │
                                       │ - 洗掉子代理 AI 爹味后回推 TG   │
                                       └──────────────┬────────────────┘
                                                      │ dispatch_subagent() -> 1ms 返回 task_id
                                                      ▼
                                ┌───────────────────────────────────────────┐
                                │   SubagentRuntime (进程内 Rig 原生并发池)   │
                                │                                           │
                                │  ┌─────────────────┐ ┌─────────────────┐  │
                                │  │ 原生 Rig 子代理  │ │ ACP / Codex 挂件│  │
                                │  │ (直挂GPT订阅OAuth│ │ (仅在改代码仓库/ │  │
                                │  │  或 Gemini Flash)│ │  跑构建沙箱时用) │  │
                                │  └────────┬────────┘ └────────┬────────┘  │
                                └───────────┼───────────────────┼───────────┘
                                            └─────────┬─────────┘
                                                      │ 跑完投递 SubagentCompleted
                                                      └──────────▶ 回到 MainMailbox
```

---

## 3. 双速主动感知机制（单向 SSE + 硬规则破窗 + 心跳批巡检）

1. **为什么单向常驻 SSE 优于给 Agent 开 Webhook？**
   `aumn-agent` 无需暴露任何监听端口，`aumn-hub` 也无需掺杂任何个人急缓判断逻辑。SSE 连接平时休眠占 0% CPU，新消息 `<0.5ms` 推入 `aumn-agent` 内存后，由 `UrgencyGate` 当场分流。
2. **1% 急事秒级破窗（`UrgencyGate`，0 Token）**：
   命中 `@本人`、VIP 私聊白名单、紧急词，或你在 TG 动态吩咐的临时规则（如*“今天下午盯紧美赛群，有消息立刻叫我”* ➔ 写入 `watch_rules` 带过期时间），经 3 秒防抖合并后立即拉起 `patrol` 子代理研判并唤醒主脑推 TG。
3. **99% 常规群聊静默攒批（`HeartbeatPatrol`，$0 订阅池）**：
   未命中破窗的消息仅置位 `pending_batch = true`。每 **25 分钟**（凌晨 `01:00–08:00` 免打扰休眠）：
   - 先做 0 成本游标比对：无未读积压且无临期日程 ➔ **0 模型调用直接跳过**；
   - 有积压时，将整段 25 分钟各群对话（天然包含群内中途改口上下文）+ 未来 14 天已有日程摘要喂给原生 `Rig` `patrol` 子代理（GPT 订阅 OAuth）；
   - **静默消纳**：若判 `has_findings: false`（纯水群），直接推进 `aumn-hub` 游标，**全程不唤醒 Gemini 主脑，手机零打扰**；仅在提取出新日程提案（写 `tentative`）或重要通知时才唤醒主脑发卡。

---

## 4. 主从分权工具体系与防污染交互

### 4.1 主脑极简 4 工具（全部 `<10ms` 瞬时返回，绝不卡死聊天框）
- `dispatch_subagent(role, title, spec)`：拉起后台子代理，立即返回 `task_id`；若涉及前端/代码任务，`SpecEnricher` 自动注入 `~/projects/Self/AUMNERTIC_STYLE.md` 等审美与工程护栏。
- `manage_subagents(action, task_id?)`：查看运行中子代理状态或响应你的指令随时 `cancel`。
- `calendar_quick_act(op, ...)`：仅用于要素齐全的一步快查快记（如“看下明天课表”、“明晚八点加个跑步”），直调本机 `aumn-hub` 5ms 秒结。
- `manage_watch_rule(op, ...)`：增删动态破窗盯群规则或修改群打扰策略 `policy`。

### 4.2 子代理角色池（`SubagentRuntime`）
- `patrol`（原生 `Rig` + GPT 订阅）：心跳攒批与破窗消息结构化研判；
- `assistant_worker`（原生 `Rig` + GPT 订阅 / Gemini Flash）：挂载 `inbox_search`、`calendar_query`、`calendar_propose` 执行多步检索与排期分析；
- `acp_coder`（ACP / Codex 沙箱）：在指定仓库独立 Git Worktree 中执行写代码、改页面与跑单测任务；
- `briefing_writer`（原生 `Rig`）：生成每日 `08:30` 早报与 `21:30` 晚间日结。

### 4.3 日历防污染与 0 Token 按钮直通车（`CardRouter`）
- **群聊被动提取** ➔ 写 `aumn-hub` `tentative` 状态，TG 推 `[✅ 确认] [🕒 改期] [🗑 忽略]`；若疑似改动已有 `confirmed` 日程，绝不自动覆盖，改推变更对比确认卡。
- **本人主动指令** ➔ 直接写 `confirmed` 生效，卡片附 `[↩️ 撤回]`。
- **0 Token 按钮回调**：点击确认、忽略、撤回时，由 `CardRouter` 在 `<10ms` 内直接调 `aumn-hub` 完成变更并原位刷新 TG 按钮状态，不消耗任何模型 Token。

### 4.4 Telegram 私聊命令

新命令要求发送者为白名单内的人类用户，且更新来自私聊。群聊、机器人、转发和未获准的命令更新会被丢弃。命令支持 `/help@本Bot用户名` 形式，发给其他 Bot 的同名命令会被忽略。`/help` 和 Telegram 私聊菜单取自同一份命令表。`/pair` 仍用于私聊配对，`/stop` 可立即中止正在运行的对话，`/thinking` 调整思考强度，`/skills` 列出可用技能。

命令和对话按同一聊天的入站顺序处理。命令的状态变更和待发回复同时落盘，更新重放沿用原回复。

| 命令 | 行为 |
| --- | --- |
| `/new` | 结束当前会话并建立空白会话，清掉会话衔接、临时解锁工具和待续的改期上下文。原会话保留为归档记录，长期记忆继续按已有后台流程整理。 |
| `/clear` | 立即建立空白会话，从后续记忆采集中排除旧会话及当前闲置衔接所继承的上一段会话。操作不可撤销。 |
| `/compact` | 使用会话摘要流程压缩较早历史，保留近期原文和归档用的原始记录。任何一批摘要失败都会保留原有上下文。 |
| `/status` | 显示会话代数、原文消息数、摘要和衔接状态、历史窗口配置、后台任务与最近巡检、免打扰状态，以及配置和最近观察到的前台模型路由。上下文用量以消息为单位。 |
| `/model`、`/model <别名>`、`/model default` | 查看选择、覆盖本聊天的前台主模型、恢复默认。覆盖随本聊天保存在数据库中，并持续到恢复默认；沿用全局的 `models.main_fallback`。 |
| `/tasks` | 各显示最多 10 项运行中和最近结束的子任务，以通知目标为范围。默认 Telegram 聊天也能查看发给默认目标的后台任务。 |
| `/dnd`、`/dnd <时长>`、`/dnd off` | 查看、限时开启和关闭本聊天的免打扰。支持 `status`、`on <时长>` 和等价命令 `/mute`。时长形如 `30m`、`2h`，单位为 `s`、`m`、`h`、`d`，最长 7 天。 |
| `/today`、`/todo` | 直接查询日历服务，分别显示配置时区的当天行程（已确认与待确认）和状态为 `todo` 的待办。服务错误会返回读取失败。 |
| `/help` | 查看命令和参数。 |

`/clear` 的范围是后续会话上下文与后台记忆采集资格。已写入长期记忆的内容、已进入持久化归档日志的批次、此前 `/new` 归档的会话和数据库原始记录均保留。进入归档日志的批次可能已部分写入文件，按现有恢复流程完成。清除会使尚未写入归档日志的旧计划失效，后续归档重新筛选证据。已经读取或提交给摘要模型的资料无法撤回。

免打扰期间，例行简报、日历提醒、后台任务报告和提案卡片继续通过 Telegram 静音送达。命令回复、对话回复、包含紧急事项的巡检报告、紧急 Hook 的报告以及熔断告警正常送达。

在 `agent.toml` 中定义允许命令选择的模型别名。名称可用字母、数字、`_` 和 `-`，`default` 专用于恢复。别名使用与 `models.main` 相同的模型路由字段。历史窗口、工具轮次上限和闲置会话轮换使用 `models.main` 的设置。别名被移除后，相应聊天使用默认主模型。

```toml
[models.aliases.careful]
provider = "gemini"
model = "gemini-3.8-flash"
reasoning_effort = "high"
```

### 4.5 跨通道回合内多条回复

主助手无需绑定特定通道的发消息工具（保持跨通道统一的静态工具表与 Prefix KV-Cache）。需要分多条气泡发送时，模型在回复正文的围栏代码块（```` ``` ```` / `~~~`）之外以独立成行的 `---` 分隔各条消息；程序侧统一解析切分（忽略代码块内的 `---` 与空白片段，单轮最多拆分为 5 条气泡，超出部分自动合并入末条气泡以防误刷屏），走通用的 `Channel::send_outbox_texts` 按顺序投递，单条超过通道长度上限（如 Telegram 4096 字符）时继续按上限分段。

会话历史（以双换行归并保存清爽正文）、入站完成状态和待发回复在同一事务落盘。每条气泡（及超长分段）确认送达后，发件队列通过 `mark_outbox_text_part` 记录进度，故障或重启恢复时从首条未确认的消息断点续发。对于无投递幂等键的通道接口（如 Telegram `sendMessage`），若服务端已接收但响应在本地落盘前丢失，恢复时可能重发该条未确认片段。

---

### 4.6 人格、任务和个人背景

每次构建请求时从 `prompts_dir` 读取角色模板。标准目录是 `~/.aumn/agent/prompts/`，缺失或空白的模板回退到二进制内置版本。模板中的 `{{SOUL}}` 会就地展开一次，只有写了该标记的模板才引入 [SOUL.md](config/prompts/SOUL.md)。主对话还会读取同目录下可选的 `AGENTS.md`，只在这里放本人维护的工作约定。标准配置启动时升级未改动的内置文件，手改模板保留。已有自定义 `assistant.md` 可手动加上标记使用共享人格。

| 角色 | 模板 | 默认直接注入的个人背景 |
|---|---|---|
| 主对话 | `assistant.md` | 主动联系偏好、近期重心、个人背景、长期索引。另有技能目录、会话摘要和相关跟踪项 |
| 主动研究 | `proactive_research.md` 或 `research.prompt_file` | 偏好、重心、个人背景。另有当轮可研究事项、待办、日程和收件箱线索 |
| 跟踪与定时核查 | `tracking_worker.md`、`schedule_worker.md`、`cron.md` | 偏好和重心 |
| 消息选发、汇报与简报 | `proactive_delivery.md`、`schedule_delivery.md`、`background_report.md`、`briefing.md` | 偏好和重心。选发还会对照目标会话近期摘录、报告生成时间和当前时间 |
| 巡检、排期、记忆整理 | `patrol.md`、`worker_calendar.md`、`memory_archivist.md` | 各自的任务输入。排期按需查记忆，整理器比对原文和证据 |

在 `memory.repo_path` 下，`PROACTIVITY.md` 保存用户明确表达的联系条件、频率与例外，`ALIGNMENT.md` 保存阶段目标、优先取舍与有效期限。两个文件都可缺省，整理器首次写入时需要用户消息 ID，通过原有写入校验。模型判断证据与正文是否相符，代码检查 ID 和替换前的快照。一次性拒绝、群聊线索和模型建议不能直接当作长期偏好。

启动和记忆归档后刷新共享快照。`memory.enabled = false` 时不注入。四份记忆的注入总量受 `memory.preamble_max_bytes` 限制。两份新增文件各最多占四分之一，只取完整行，重要约定放在前面并每行写清适用范围。余量按顺序给 `USER_CONTEXT.md` 和 `MEMORY.md`。模板热加载和记忆快照刷新分别生效。

以“寒假可能参加两个比赛”为例，已知赛事且规则尚待发布时，AA 可以用已有 `tracking` 记录“同一核心项目能否复用”，在 `current_state` 注明参赛未定。跟踪的对象是这个问题。创建前查重，遵守 `research.default_bind_tracking`，不因此自动创建参赛目标或报名。研究模型的 `worth_handoff` 表示有值得分享的结果，主 Agent 再决定现在说、稍后说或跳过。天气类建议要有可靠的地点、意愿和有效预报，超过时间窗就跳过。明确约定的提醒走独立的定时选发规则。模板不改变研究唤醒条件、工具可用性或调度预算。

## 5. `agent.db` 核心表结构

```sql
CREATE TABLE subagent_tasks (
  task_id        TEXT PRIMARY KEY,
  role           TEXT NOT NULL,
  title          TEXT NOT NULL,
  spec_prompt    TEXT NOT NULL,
  status         TEXT NOT NULL CHECK (status IN ('running', 'completed', 'failed', 'cancelled')),
  origin_chat_id TEXT,
  result_json    TEXT,
  error_msg      TEXT,
  started_at_ms  INTEGER NOT NULL,
  finished_at_ms INTEGER
);

CREATE TABLE watch_rules (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  source          TEXT,
  conversation_id TEXT,
  keyword_regex   TEXT,
  note            TEXT NOT NULL,
  expires_at_ms   INTEGER,
  created_at_ms   INTEGER NOT NULL
);

CREATE TABLE patrol_runs (
  id              TEXT PRIMARY KEY,
  trigger_kind    TEXT NOT NULL CHECK (trigger_kind IN ('heartbeat', 'break_glass', 'manual_replay')),
  from_event_id   INTEGER NOT NULL,
  to_event_id     INTEGER NOT NULL,
  events_count    INTEGER NOT NULL,
  backend         TEXT NOT NULL,
  has_findings    INTEGER NOT NULL DEFAULT 0,
  main_woken      INTEGER NOT NULL DEFAULT 0,
  duration_ms     INTEGER NOT NULL DEFAULT 0,
  report_json     TEXT NOT NULL DEFAULT '{}',
  created_at_ms   INTEGER NOT NULL
);

CREATE TABLE channel_cards (
  card_id        TEXT PRIMARY KEY,                    -- 10 位短码，压缩 TG callback_data <= 16B
  channel        TEXT NOT NULL,
  chat_id        TEXT NOT NULL,
  message_id     TEXT NOT NULL,
  card_kind      TEXT NOT NULL,
  target_id      TEXT NOT NULL,
  target_version INTEGER NOT NULL,
  payload_json   TEXT NOT NULL DEFAULT '{}',
  status         TEXT NOT NULL DEFAULT 'open',
  created_at_ms  INTEGER NOT NULL,
  updated_at_ms  INTEGER NOT NULL
);

CREATE TABLE chat_messages (
  id              TEXT PRIMARY KEY,
  session_key     TEXT NOT NULL,
  role            TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'tool', 'background_summary')),
  content_json    TEXT NOT NULL,
  reasoning       TEXT,
  tool_calls_json TEXT,
  created_at_ms   INTEGER NOT NULL
);

CREATE TABLE digest_buffer (
  id                 INTEGER PRIMARY KEY AUTOINCREMENT,
  inbox_event_id     INTEGER NOT NULL UNIQUE,
  conversation_title TEXT,
  summary            TEXT NOT NULL,
  importance         INTEGER NOT NULL DEFAULT 1,
  flushed_at_ms      INTEGER,
  created_at_ms      INTEGER NOT NULL
);

CREATE TABLE dismissed_clues (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  source          TEXT NOT NULL,
  conversation_id TEXT,
  pattern_summary TEXT NOT NULL,
  sample_title    TEXT,
  created_at_ms   INTEGER NOT NULL
);

CREATE TABLE reminder_dispatches (
  event_id         TEXT NOT NULL,
  event_version    INTEGER NOT NULL,
  trigger_at_ms    INTEGER NOT NULL,
  status           TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'sent')),
  claimed_at_ms    INTEGER NOT NULL,
  dispatched_at_ms INTEGER,
  PRIMARY KEY (event_id, event_version, trigger_at_ms)
);

CREATE TABLE inbound_updates (
  channel        TEXT NOT NULL,
  update_id      INTEGER NOT NULL,
  kind           TEXT NOT NULL CHECK (kind IN ('message', 'callback')),
  chat_id        TEXT NOT NULL,
  user_id        TEXT NOT NULL,
  callback_id    TEXT,
  payload_text   TEXT NOT NULL,
  status         TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'done', 'failed')),
  created_at_ms  INTEGER NOT NULL,
  updated_at_ms  INTEGER NOT NULL,
  PRIMARY KEY (channel, update_id)
);

CREATE TABLE outbound_deliveries (
  delivery_id    TEXT PRIMARY KEY,
  kind           TEXT NOT NULL CHECK (kind IN ('patrol_escalation', 'subagent_completed', 'chat_reply')),
  payload_json   TEXT NOT NULL,
  status         TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'sent')),
  created_at_ms  INTEGER NOT NULL,
  updated_at_ms  INTEGER NOT NULL
);
```

---

### 新安装与兼容行为

- 普通用户从[快速开始](README.md)初始化。首次生成标准档案时使用 `AgentConfig::standalone()`，前台为 `workspace-write`，后台和巡检的 `provider = "main"` 沿用默认主模型。晨晚简报和主动研究默认关闭。
- `hub.enabled`、`cal.enabled` 和 `models.acp_coder.enabled` 可单独设置。关闭日历会停止提醒和日历同步，SQLite 定时任务仍可运行。已有档案和显式 TOML 缺少这些键时沿用旧版开启行为。下述部署使用带有外部服务的配置。

## 6. 东京 `tokyo` 独立部署约定

GitHub Actions 构建与 GitHub Release 发布流程见 [Linux x86_64 发布](RELEASE.md)。

- 在 Mac 上运行 `./publish.sh` 即可构建当前工作树并发布 CLI。本机需要 Cargo、`x86_64-unknown-linux-musl` Rust 目标、Zig、jq 和 Rex。首次可用 `rustup target add x86_64-unknown-linux-musl` 安装 Rust 目标。脚本可从 PATH 或 Rex.app 找到 Rex，也可用 `REX_BIN` 指定路径。
- 发布通过 Rex 的 `gcp` 主机和 `tokyo` 会话传输。服务器校验 SHA-256，在 `~/releases/aumn-agent/<SHA-256 前 16 位>/aumn-agent` 归档，通过 `sudo -n` 原子安装到 `/usr/local/bin/aumn-agent`，然后验证已安装的命令。服务启停由 systemd 单独管理。
- `aumn-agent init` 在当前账号的 `~/.aumn/agent/` 生成私有目录。首次使用默认配置启动 `serve` 也会初始化。重复执行 init 会补齐缺失的内置 Skill 和提示词，并保留已编辑的文件。
- `agent.toml` 保存主配置，里面的相对路径以该目录为基准。`secrets.env` 由 CLI 和 systemd 服务使用同一套加载逻辑读取，已导出的环境变量优先。可在此配置 `GEMINI_API_KEY`、`TELEGRAM_BOT_TOKEN`、`AUMN_CAL_AGENT_TOKEN`、`AUMN_HUB_TOKEN` 或 MCP 需要的密钥。带字面量美元符的值请用单引号。`aumn-agent auth login` 将此账号的独立订阅凭据写入 `codex_auth.json`，旁边的锁协调跨进程刷新。
- `data/agent.db` 保存会话、配对、待发通知、任务与调度记录。`data/hooks/` 保存探针状态。`memory/` 是记忆 Git 仓，`workspace/` 是默认工作目录，持久化任务工作树位于 `data/coder-worktrees/`。
- `skills/<名称>/SKILL.md` 和 `prompts/` 可直接编辑。`mcp/config.toml` 的顶层包含 `enabled`、`approval_mode`、`[[servers]]` 和 `[[rules]]`，其中 stdio 的相对工作目录以 `mcp/` 为基准。该文件存在时提供完整的 MCP 设置。旧的内联 `[mcp]` 可以通过 init 导出到单独的文件。
- `--config /path/to/agent.toml` 仍可显式选择其他配置。独立配置保留原有的内联 MCP、进程环境与相对路径行为。
- 用运行 `serve` 的账号执行 `aumn-agent doctor`，检查当前进程的 PATH、配置、目录权限和依赖。只复查内部服务时运行 `aumn-agent doctor --services-only`。如果 `serve` 带有 `--config`，复查也应选择同一份配置并使用相同的服务账号环境。
- 两种模式都用实际客户端并行请求 Hub 的配置消费者游标和 Cal 的一分钟 agenda（仅查日程）。每个只读请求设有 5 秒超时和 64 KiB 响应体上限。优先选用配置的 UDS，套接字缺失时使用配置的 HTTP 后备地址。HTTP 后备只接受环回 HTTP 或 HTTPS，请求不跟随重定向。
- `只读 API 访问通过` 表示该请求成功且响应格式符合预期。报告区分不可达、超时、HTTP 401（凭据）、HTTP 403（访问权限）、HTTP 5xx（服务故障）及异常响应，并给出对应的检查步骤。输出不包含凭据或服务返回内容。
- `doctor` 以只读方式读取现有数据库中的 `hub-urgent`、`hub-digest`、`cal-reminders`，显示熔断、启用状态、连续失败次数和最近结果。按当前配置应运行的 Hook 若已熔断，即使 API 恢复也会报告失败并返回非零。修复后，先以服务账号复查只读 API，再请主 Agent 调用 `manage_hooks`，对相应 Hook 执行 `enable` 以复位熔断。CLI 检查按需运行，自动熔断和告警复用现有 Hook。
- `[models.main_fallback]` 可配置备用模型。例如设置 `provider = "codex_oauth"` 和 `model = "gpt-6.2-sol"`，使用 Agent 专用 Codex 登录。备用 Gemini 接入使用自己的 `api_base_url` 和 `AUMN_MAIN_FALLBACK_API_KEY`。当主模型暂时不可用，同一回合续用工具结果，冷却 30 秒后用真实请求检查恢复。Telegram 会话实际切到备用或切回主路时，发件队列会发送一条包含模型名的通知。
- 主模型和各个别名可分别给 Gemini、DeepSeek 或 OpenAI 兼容服务指定 `api_base_url`。默认主模型要留意对应的 `GEMINI_BASE_URL`、`DEEPSEEK_BASE_URL` 或 `OPENAI_BASE_URL` 环境变量覆盖。使用 `codex_oauth` 时走 `models.worker.codex_endpoint`。
- 达到 `models.main.max_history_messages` 时，会话将较早消息合并为一条摘要并保留近期原文。摘要和覆盖位置保存在 `agent.db`，原始消息仍供检索和归档。
- `[models.acp_coder]` 默认使用 Codex。默认 `model = "gpt-6.2-sol"`、`reasoning_effort = "max"`。省略 `service_tier` 时，6.2 Sol 用 `ultrafast`，6.2 Astra 用 `fast`。可显式配置 `service_tier` 和 `reasoning_effort`，档位由 Codex 按登录账号的可用权限处理。[Codex 配置参考](https://learn.chatgpt.com/docs/config-file/config-reference)
- `models.acp_coder.backend` 指定默认编码后端。旧配置只启用该后端。在 `aumn-agent config` 的“启用编码后端”中用空格多选，或设置 `enabled_backends = ["codex", "agy"]`。列表必须包含默认后端。保存并重启 `serve` 后生效。
- `dispatch_subagent(role="acp_coder", backend="agy", interactive=true)` 为该任务选择 Agy，省略 `backend` 使用默认值。可并行派发独立任务，每个任务使用自己的后端。用 `manage_subagents` 和原 `task_id` 读取输出、等待输入时追问或关闭会话。交互会话空闲等待 `max(timeout_secs, 900)` 秒。服务重启后只能查看记录。迁移 0019 保存实际选用的后端，`/tasks` 可见，历史任务保留原有角色。
- `models.acp_coder.allow_outside_workspace` 默认关闭。启用后，派单可指定默认工作目录或 `allowed_roots` 之外的仓库，仍会检查保护路径、Git 工作区和后端权限模式。
- Codex 任务优先使用 [`@agentclientprotocol/codex-acp`](https://github.com/agentclientprotocol/codex-acp)。服务账号需能启动 Codex CLI，默认从 PATH 查找 `codex-acp`，也可以用 `codex_acp_bin` 指定路径。适配器用 `codex_bin` 启动 App Server，使用任务专属的临时 `CODEX_HOME`。同一交互任务复用 ACP 会话，支持流式输出。已验证的适配器版本为 2.14.0。
- 找不到适配器或 `codex_acp_bin = ""` 时沿用 `codex exec --ephemeral`，每轮使用已有工作目录和对话记录。适配器可用但启动失败、未接受 `aumn_worker` 权限配置或任务报错时直接返回失败，防止重复执行。可用 `aumn-agent doctor` 查看当前选择。活跃会话的 `session.backend` 分别标为 `codex_acp`、`codex_interactive`（exec）和 `agy_acp`。
- Agy 使用 `agy acp --sandbox`。可用 `agy_bin` 指定可执行文件，并以服务账号运行 `agy acp --login`。Agy 支持 `workspace-write` 和 `danger-full-access`，两种模式均保留 Antigravity 终端沙箱。需要 `read-only` 时只启用 Codex。[Antigravity ACP](https://antigravity.google/docs/ide/extensions/acp/)
- `danger-full-access` 下 Codex 可联网、跨目录操作，使用自动审查并排除 AA 的私有文件。对明确指向工作区内普通文件读写、检索的 ACP 授权请求，AA 只选 `allow_once`。其他请求在交互会话中由主 Agent 通过 `respond_permission` 处理，非交互会话拒绝。受保护路径不能手动放行，显式只读模式拒绝提权。
- 从旧安装迁移时，先退出旧进程，将 SQLite 库连同尚存的 WAL、记忆仓的 `.git`、OAuth 文件及其锁一并迁入对应位置。旧主配置中的路径按新目录调整。运行 `aumn-agent init` 可从已有主配置提取内联 MCP 设置，再用 `aumn-agent stats` 验证数据库。
- `aumn-agent.service` 设置 `After=aumn-hub.service` 与 `Wants=aumn-hub.service`。收件箱通过本机 UDS REST 按需调用。

下例让 Codex 默认使用 6.2 Astra，允许单个任务指定 Agy，并给主 Agent 增加一个 OpenAI 兼容的 Chat Completions 别名。将别名的 URL 和模型替换为实际值，使用 `OPENAI_API_KEY` 提供密钥。Telegram 发送 `/model local` 切换当前聊天，发送 `/model default` 恢复默认路由。

```toml
[models.acp_coder]
backend = "codex"
enabled_backends = ["codex", "agy"]
model = "gpt-6.2-astra"
service_tier = "fast"
reasoning_effort = "max"

[models.aliases.local]
provider = "openai"
model = "my-model"
api_base_url = "https://gateway.example.com/v1"
```

### 6.1 检测与补齐运行依赖

用运行 `serve` 的账号、工作目录、PATH 和 `--config` 执行。默认配置尚未初始化时，`deps` 按默认值检查。显式指定的配置必须存在。

| 命令 | 行为 |
|---|---|
| `aumn-agent deps check` 或 `aumn-agent deps` | 只检查本地程序。按配置检查 Bash、系统沙箱、Git、内置 Hook 的 Python 3、启用的编码后端、浏览器和 stdio MCP。必需项失败时返回非零 |
| `aumn-agent deps install --dry-run` | 显示缺失的程序、版本、目标路径和系统安装命令，不下载或安装 |
| `aumn-agent deps install` | 为启用的后端补齐缺失的 Codex CLI、codex-acp、Agy，安装后重新检查。可重复执行 |
| `aumn-agent deps install --system` | 额外允许安装缺失的系统包，包括适配器所需的 Node.js、解包所需的 tar 和 gzip。支持 Homebrew、apt-get、dnf、pacman 和 apk。Linux 普通账号通过 sudo 执行固定的包管理命令，非交互模式使用 sudo -n |

AA 优先使用配置指定的程序。默认命令名先查 PATH 中的绝对目录，再查当前账号的 `~/.aumn/agent/deps/bin/`。安装器使用[固定版本和 SHA-256](src/doctor/deps/releases.rs)，校验、解包、试运行通过后才写入最终路径。已有文件保留。运行中的 `serve` 需重启以重新选择编码工具。

- [Codex CLI](https://github.com/openai/codex) 和 [Agy](https://antigravity.google/docs/cli/getting-started/) 支持 macOS 和 Linux 的 x86_64、arm64。安装后的 Agy 首次登录可用 `~/.aumn/agent/deps/bin/agy acp --login`。
- [codex-acp](https://github.com/agentclientprotocol/codex-acp) 使用独立的 JS 文件和服务账号 PATH 中的 Node.js。缺失时 `deps check` 提示回退到 `codex exec`。若请求安装后仍缺失，`deps install` 返回非零。设 `codex_acp_bin = ""` 可明确只用 exec 并跳过安装。
- 自定义命令、[ego-browser](https://lite.ego.app/download) 和 stdio MCP 只做检查。请自行完成应用设置与登录。检查时不会启动 MCP 服务、请求模型或访问 Hub、Cal。完整的沙箱、凭据和服务探测仍使用 `aumn-agent doctor`。

## 7. 主 Agent 定时核查

在可信的 `agent.toml` 中加入任务并重启 `serve`。每项需要唯一的 `id`、五段 `cron`、IANA `timezone` 和核查 `prompt`。`id` 可用 1 至 64 个 ASCII 字母、数字、连字符或下划线。以下任务在上海时间每个工作日 09:15 核查日程。

```toml
[[scheduler.cron_tasks]]
id = "weekday-calendar"
cron = "15 9 * * MON-FRI"
timezone = "Asia/Shanghai"
prompt = "核查今天已确认的日程，简要汇报时间安排和冲突。"
```

- 五段依次为分钟、小时、月中日期、月份和星期，支持通配符、列表、范围和步长。月份和星期支持英文缩写。月中日期和星期都有限制时，默认匹配任意一项。
- `scheduler.cron_tasks` 默认为空。`scheduler.enabled = false` 会停用定时核查。计划和指令只从本地配置读取。核查使用主模型，以及现有的 `calendar_query`、`inbox_search`、`inbox_context` 只读工具。
- Scheduler 每 10 秒检查当前分钟。停机或延迟期间已经过去且尚未入队的分钟直接跳过，启动时仍可触发当前分钟。夏令时跳过的本地时间不会触发，回拨时同一个本地分钟对应两个 UTC 时刻，各可触发一次。
- 持久化唤醒队列以任务 ID 和计划 UTC 毫秒去重，覆盖重复 tick 和重启。重启后按当前配置恢复已入队任务。任务已删除、时刻已不匹配或 Scheduler 已关闭时跳过。失败沿用唤醒队列的重试策略，已生成的报告由发件队列继续投递。
- 定时核查在巡检静默时段内仍可运行。非空报告通过持久化发件箱发给主通道的默认会话，遵循该会话现有的免打扰设置。
- `scheduler.cron_tool` 默认为 `true`（存量配置加载即生效，`aumn-agent config migrate` 也会自动补齐），主 Agent 挂载 `cron` 工具，支持用户在对话中动态 `create`、`list`、`get` 与 `cancel` 五段 cron 任务（持久化于 `scheduled_cron_tasks`）。动态任务默认采用当前配置的时区与发起会话的目标通道/聊天 ID，到点同样投递至 `wakeup_events` 并支持关联跨会话跟踪项自动联动取消。

## 8. 入站四通道异步事件分发

- 入站队列 `inbound_updates` 按事件是否依赖主 Agent 推理划分为四条通道（`inbound_lane`）：
  - `callback`：已有日程/待办卡片按钮操作与私聊 `/pair`，在入站分发器内直接执行并写入 `callback_receipt`；
  - `direct`：无需模型推理的本地命令（`/skills`、`/thinking`、`/model`、`/dnd`、`/mute`、`/tasks`、`/today`、`/todo`、`/status`、`/help`）以及无原生按钮通道上的活跃降级卡片数字快回，绕过同一聊天中正在运行或排队的 `agent` 回合，进入按 `(channel, chat_id)` 保序的 `DirectControl` 独立 FIFO 通道立即返回；
  - `barrier`：会话边界与摘要命令（`/new`、`/clear`、`/compact`），与同聊天前序对话和本地设置严格保序；
  - `agent`：常规自然语言与多模态回合，进入主 Agent 唤醒队列。
- `/stop` 继续在入站落库阶段立即定位并中断当前运行中的 `agent` 回合（不受早先重试中的回调行遮蔽）。同一 `update_id` 重投时直接复用已落库的 `outbound_deliveries` 或 `callback_receipt` 回执，零额外模型与下游写操作。

## 9. 跨会话跟踪项与后台研究策略

- `tracking.enabled` 默认为 `true`（存量配置加载即生效，`aumn-agent config migrate` 也会自动补齐），主 Agent 挂载 `tracking` 工具，使用 `tracked_items` 与只追加子表 `tracked_item_updates` 管理跨会话事项：
  - 时间线按 `(effective_at_ms DESC, seq DESC)` 倒序读取；追加进展与重算顶层 `current_state` 在同一 SQLite 事务内原子完成，迟到的旧通知可按实际 `effective_at` 补入历史位置而不覆盖更新的更正结论；
  - 按 `(item_id, source_kind, source_event_id)` 唯一索引幂等去重，每条进展保留可追溯的 `source_ref`；
  - 每轮对话检索当前聊天少量活跃相关项摘要，以 `<active_tracked_items>` 注入当轮上下文，跨越 `/new`、`/clear`、历史压缩与进程重启。
- 后台跟进通过 `tracked_item_subscriptions` 绑定共享 Hook（如 `hub-digest` 关键词/会话过滤，合并唤醒批次内逐条匹配）、专属 Hook 或联动 `cron` 计划：
  - 默认采用 `debounced_batch_and_due`（防抖合并批查 + 到期兜底复查）策略：合并群内短时连续更正、避让前台活跃聊天，无论是 Hook 触发还是关联 `cron` 到点复查均由只读 Rig Worker 核查进展并在 `tracking_research_runs` 审计记录追加条数、`notify` / `skip` / `inactive_abort` 决定及实际送达状态（普通进展静默入库，截止变更或需决策时提醒）；
  - 调用 `set_status(status="completed", reason)` 结项时，同一事务停用无其他活跃订阅者的非内置专属 Hook、取消关联 `cron` 与排队唤醒并解除共享 Hook 订阅；已在途的后台核查在启动前、落库前与入发件箱前均复核 `active` 状态，迟到结果零写入、零打扰。

## 10. 外部工具暴露模式、多模态与模型协同扩展

- **MCP 三种暴露方式（`mcp.exposure_mode`）**：
  - `direct`（默认）：会话构建时直接挂载角色可见的 `mcp__<server>__<tool>`；
  - `namespace`：首轮暴露 `load_tool_namespace`（以及各服务 `resident_tools` 指定的常驻函数），调用后通过 Rig `ToolServerHandle::add_dynamic_tool` 在主 Agent 或 `assistant_worker` 当轮动态挂载其余按需函数并记入当前会话（同会话后续轮次直接单轮调用）；
  - `search`：暴露 `tool_search`、`tool_describe`、`tool_call` 三把元工具按需检索 schema 并校验必填项、类型与枚举参数后转发。三种模式共享统一的 stdio/HTTP 凭据展开、同名工具消歧、断线重连以及角色与 `McpApprovalMode` 审批门禁。
- **浏览器、联网搜索、贴纸模态与顾问协同**：
  - `browser.enabled = true`（或配置 `AUMN_BROWSER_ENABLED` / `EGO_BROWSER_ENABLED`、`AUMN_BROWSER_BIN` / `EGO_BROWSER_BIN`、`AUMN_BROWSER_SERVER_NAME` / `EGO_BROWSER_SERVER_NAME`）时挂载 `browser` 工具，封装 `ego-browser nodejs -e` SDK（支持 `open`、`snapshot`、`click`、`fill`、`screenshot`、`finish`），剥离敏感环境变量、对超大 DOM 快照做 JSON 内限长与管道排空防死锁，并限制截图写入工作区允许根目录；
  - 配置 `tavily.api_key`（或 `TAVILY_API_KEY`）时挂载 `web_search`（`TavilySearchTool`）；
  - Telegram `Message.sticker` 自动将静态 `.webp` 作为内联图片模态输入，矢量动画 `.tgs` 与视频贴纸 `.webm` 提取 `thumbnail` 缩略图并嗅探真实图片魔数，同时附带 `emoji` 与 `set_name` 语义元数据（无缩略图时优雅降级为纯元数据描述）；
  - `[models.main_fallback]` 支持 `provider = "deepseek"`（设置 `DEEPSEEK_API_KEY` 时自动生成后备路由并暴露 `/model deepseek` 手动切换别名）以保持主模型 503 切换时的中文对话语气一致；当默认 Codex OAuth（`codex_auth.json` -> `gpt-6.2-astra`）已就绪，或显式配置 `[models.advisor]` / `AUMN_ADVISOR_API_KEY`（设 `provider = "disabled"` 可关闭）时，主 Agent 自动挂载 `ask_advisor` 工具，向强推理顾问模型请教复杂架构与排错推演后再以自身语气回复用户。

## 11. 跨通道 `---` 多气泡切分与一站式交互配置中心

- **跨通道 `---` 多气泡回复**：主 Agent 不暴露通道耦合的发消息工具（保持全通道统一的工具 Schema 前缀），而是在出箱与通道层通过 `split_reply_messages` 将 CommonMark 围栏代码块（```` ``` ```` / `~~~`）与缩进代码块之外**独立成行的 `---`** 解析为多条顺序气泡（单轮最多 5 条，超出自动合并至末条），经 `Channel::send_outbox_texts` 与 `mark_outbox_text_part` 持久化游标支持逐段断点续发与单段超长自动分块。
- **交互式配置中心（`aumn-agent config`）**：
  - `aumn-agent config`（默认无子命令）启动基于原生 `termios` 的 10 大分类方向键交互面板（支持 `/` 中英文及键名实时检索、枚举单选、列表编辑、密钥隐藏输入与脱敏变更预览）；
  - `aumn-agent config wizard` 提供快捷和逐项两种设置方式，预览页可按 `t` 试连当前主模型和 Telegram，按 Enter 才写入设置；
  - `aumn-agent config show`（别名 `list`）、`get`、`set`（支持 `--stdin` 与 `--prompt` 隐藏输入）、`unset`（别名 `reset`）与 `migrate` 支持命令行及脚本管理；
  - 标准 Profile 模式下自动将普通配置、`0600 secrets.env` 凭据与 `0600 mcp/config.toml` 无损分流落盘（保留 TOML 与 `.env` 原有注释，乐观并发防覆盖，保存前执行全量 Schema / 时区 / Cron / URL / Auth 隔离校验），显式 `--config` 则严格保持与 `~/.aumn/agent` 隔离。
