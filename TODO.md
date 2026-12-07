# aumn-agent 演进待办（TODO.md）

> 当前状态为 v0.2。M1 至 M5 已实现并通过本地验证，东京实机联调与 72 小时观察待办。

---

## 1. Skill 渐进式技能系统（Progressive Disclosure）

- [x] **定义本地 `skills/` 目录规范（兼容 `SKILL.md` 标准）**
  - 每个技能独立目录：`skills/<skill-name>/SKILL.md`（YAML frontmatter 含 `name`、`description`、`allowed_roles`，正文写具体 SOP、脚本用法与参考模板）。
- [x] **两级按需加载（避免撑爆主脑与工兵上下文）**
  - **Level 1（常驻目录索引）**：启动/每轮只把极简的 `<available_skills>`（名称 + 一句话触发条件，每项 ~30 tokens）拼入 Preamble；
  - **Level 2（按需展开）**：提供只读工具 `load_skill(name)`，仅当模型判断当前任务匹配某技能时才读取完整 `SKILL.md` 与附属参考文件。
- [x] **主从技能隔离**
  - 通过 frontmatter `allowed_roles: ["main"] | ["assistant_worker", "acp_coder"]` 区分“主脑交互/派单类技能”（如周计划复盘、特定项目 Spec 模板）与“工兵执行类技能”（如教务课表解析、特定仓库排障 SOP）。

---

## 2. MCP（Model Context Protocol）原生接入

- [x] **引入 `rig-rmcp`（`0.47.2`）接入外部 MCP Server**
  - 在 `agent.toml` 增加 `[[mcp.servers]]` 配置段，支持 `stdio`（本机工具进程）与 `streamable_http`（如 `https://mcp.aumnertic.top/mcp` + CF Access Service Token 请求头）。
- [x] **MCP 工具的主从分流与读写护栏**
  - 默认将外部多步/慢速 MCP 工具挂载给后台 `assistant_worker`，保持前台 `MainAgent` 聊天框毫秒级响应不阻塞；
  - 读取 MCP `ToolAnnotations`（`readOnlyHint` / `destructiveHint`）：对写操作或高危外部工具强制要求真实用户回合授权或生成确认卡片，严禁巡检/后台汇报链路直接触发破坏性 MCP 工具。

---

## 3. 系统提示词（System Prompts）专业化重构

- [x] **参考成熟 Agent（Claude Code / Codex / Antigravity）拆解分层架构**
  - 从当前的“规则罗列式初稿”升级为结构化分层提示词：
    1. **身份锚点与语气负样本对（Few-shot Contrastive Pairs）**：用具体的 `Bad vs Good` 对话对照替代笼统的“不要客服腔”；
    2. **认知诚实边界（Epistemic Humility）**：明确区分“刚查到的硬事实”、“记忆/上下文推断”与“缺失信息需追问”，杜绝脑补时间地点；
    3. **工具路由决策树（Decision Tree）**：什么时候直接快查秒回、什么时候先反问一句澄清、什么时候编译 Spec 派子代理；
    4. **动态用户画像与偏好槽位（`USER_CONTEXT.md` / 记忆层）**：把你的作息规律、常驻群简称、排课/编码习惯从静态代码指令里剥离成独立可演进的个人上下文层。
- [x] **建立真实语料回放评测集**
  - 利用已有的 `aumn-agent replay --dry-run` 收集真实钉钉群水聊、改口通知、模糊排期样本，量化对比每次改 `patrol.md` / `assistant.md` 后的误报率与漏报率。
  - 内置 14 条按规格编写的可复现场景。`aumn-agent eval --dataset <PATH>` 支持替换 JSONL 语料并导出评测结果。

---

## 4. 长期记忆系统（Git Markdown 唯一事实源 + BM25 派生索引 + 后台异步整理）

> 核心范式：**Markdown 文件是唯一事实源（Single Source of Truth），全部进 Git 版本控制**；SQLite FTS5 `bm25()` 仅作为可随时从文件重建的派生检索索引（Derived Index），你随时用 `nvim` 手改文件永远不会出现双写不一致。

- [x] **独立私有 Git 记忆仓库（本机 `~/projects/Self/aumn-memory` / 东京 `/var/lib/aumn-agent/memory`，与代码仓彻底解耦）**
  - 目录契约：
    - `MEMORY.md`：全局长期摘要与主索引（核心作息/偏好守则、当前活跃主线、高频人物/项目速览，每轮只读拼入主脑 Preamble）；
    - `memory/YYYY-MM-DD.md`：按天落盘的原始事件与关键对话轨迹（Episodic Trail）；
    - `people/<slug>.md`：人物档案页（导师、助教、队友、联系偏好与过往协作上下文）；
    - `projects/<slug>.md`：项目专页（背景、当前进度、关键决策与约定）。
  - 前台主脑对记忆库**纯只读**（0 写入工具、0 聊天延迟）；所有写入、归并与自动 `git commit` 100% 交给后台异步归档协程完成。
- [x] **派生式 BM25 索引器（Markdown Heading 切片 + `jieba-rs` + FTS5 `bm25()`）**
  - 按文件与二级标题（`##`）切块，计算文件 `mtime` / 内容哈希增量同步进 `agent.db` 的 FTS5 表；你手动编辑 `.md` 后自动增量刷新索引，删库也可毫秒级全量重建；
  - 结合字段权重（路径/标题/实体 > 正文）与日期新鲜度（优先新近 `YYYY-MM-DD.md` 与活跃项目页）做混合重排。
- [x] **后台异步记忆整理器（`memory_archivist`，跑 Codex 订阅池）**
  - 前台聊天热路径 0 停顿；静默窗口或晚间定时增量读取新对话与当日确认事项，更新 `memory/YYYY-MM-DD.md`，按需归并修订 `people/*.md`、`projects/*.md` 与顶层 `MEMORY.md`；
  - **防污染门禁（Write Gate）**：你在 TG 亲口确认的内容可直接入主档；群聊被动提取的线索仅记入当日轨迹或带待核实标记，绝不静默篡改 `MEMORY.md` 核心偏好。

---

## 5. 主脑验收工具集与传输/缓存体验打磨

- [x] **Prefix Cache 友好型时间戳注入**
  - 已将动态时间从 `MainAgent` 系统前缀移至每条用户消息头 `[YYYY-MM-DD HH:MM Weekday TZ]` 并原样持久化，保证 `preamble + 工具 Schema + 历史消息` 跨轮 100% 字节级稳定命中缓存。
- [x] **扩充 `MainAgent` 验收与核查工具集（Verification & Inspection Tools）**
  - 为主脑补充只读文件/Git diff 查看、测试/状态快查与子代理产出抽检工具，使主脑具备作为“甲方验收人”亲自核验子代理工作质量的能力（同时保持工具注册顺序固定以复用 Prefix Cache）。
- [x] **Gemini Live WebSocket（`BidiGenerateContent`）与思考预算调优**
  - 在 `src/subagents/providers.rs` 实验基于 `rig-tungstenite` 的长连接会话及 `Effort::Low`，进一步压低前台闲聊首字延迟。
- [ ] **与 `aumn-hub` 实机联调上线东京 `tokyo`**
  - 完成 `aumn-hub` 落地后接通本机 `/run/aumn-hub/hubd.sock` UDS 流，上线观察 72 小时真实账单与唤醒比。

---

## 6. 试用反馈（2026-12-06）

- [x] **补齐主 Agent 的基础工具并提高工具循环上限**
  - 给 `MainAgent` 补齐 `read`、`write`、`shell` 等基础工具，提高 `models.main.max_tool_turns`。让主 Agent 直接完成常规操作，复杂或耗时的任务再交给 workers。
- [ ] **调整主 Agent 的系统提示词**
  - `config/prompts/assistant.md` 的具体改法待进一步研究后确定。
- [x] **调整 ACP 连接 Codex 时的权限模式**
  - `acp_coder` 默认以 Full access 启动 `codex exec`，由 `auto_review` 处理审批请求。已用本机 Codex CLI 和模拟模型验证审批路径。
- [x] **在 Telegram 显示「正在输入」状态**
  - Agent 受理 Telegram 消息后发送 `typing` 状态，处理期间定期刷新，回复、失败或取消时停止。
- [x] **用配对码初始化 Telegram 用户白名单**
  - 配置 Bot Token 后，用户在 Telegram 私聊 Bot 发起配对。Bot 读取发起者的数字用户 ID（`message.from.id`），将与该 ID 关联的一次性配对码发到私聊。在本地输入并验证配对码后，自动把对应的数字 ID 写入 `channels.telegram.allowed_user_ids`。
  - 私聊发 `/pair`，在同一配置下运行 `aumn-agent telegram pair` 输入 5 分钟内有效的配对码。运行中的 Bot 会读取更新后的白名单。
- [x] **在 Telegram Bot 菜单添加常用命令**
  - `/thinking` 查看或调整主 Agent 的思考强度，所选档位在后续回合生效。
  - `/stop` 强制停止当前对话中正在运行的 Agent 循环。即使 Agent 正忙，命令也要立即生效。
  - `/skills` 列出可用 Skill 的名称和简短说明。

---

## 7. v0.3 架构升级设计（Muse 事件驱动内核 + Skill-First + 三服务解耦，2026-12-07 记录）

> 核心演进方向：将消息收件箱（[aumn-hub](../aumn-hub/DESIGN.md)）与统一大日历/Todo（[aumn-cal](../aumn-cal/DESIGN.md)）彻底剥离为两个完全不知晓 Agent 存在的纯数据与工具服务（取消跨进程常驻 SSE 耦合）；`aumn-agent` 升级为 **Muse 式事件驱动唤醒内核 + 二八工具分层（高频底座极薄原生工具 + 低频工作流 Skill/Shell CLI）+ 4h 空闲会话轮转**。

### 7.1 三服务边界与接口三形态

- [x] **解耦 `aumn-hub` 与新建独立服务 `aumn-cal`**
  - `aumn-hub`（`~/projects/Self/aumn-hub`）：收敛为纯消息聚合网关（各路 Webhook 幂等入库 + `jieba-rs` FTS5 + 游标记录，移除原设计的日历表与 SSE 流）。
  - `aumn-cal`（`~/projects/Self/aumn-cal`）：独立统一大日历 & 个人 Todo 服务（本地 `cal.db` 为唯一事实源，服务内后台自闭环双向同步 Google Calendar 与 Google Tasks，提供 `.ics` 订阅）。
  - **统一接口三形态**：两个服务均暴露 **① 本机 UDS / HTTP REST**、**② 同二进制薄 CLI（`--json`）**、**③ `/mcp` 端点**。
    - `aumn-agent` 主脑**不挂载它们的 MCP**（防止后端重启/离线造成动态 `tools/list` 变化而打穿 Prefix Cache），而是通过**极薄编译期固定原生工具**直调本机 UDS/REST；
    - Bash Hooks 与 Codex 沙箱直接调同二进制 CLI；
    - `/mcp` 专供桌面端 Claude Code / Antigravity 等外部客户端零配置直连。

### 7.2 Muse 式事件驱动唤醒内核（替代硬编码 SSE `hub_client` + `patrol` + `gate`）

- [x] **持久化事件队列（`wakeup_events`）+ 防抖与优先级调度器**
  - 所有唤醒来源（Telegram 用户发话、定时任务、Hook 触发、后台子代理完工 Handoff）先落盘写入 SQLite `wakeup_events` 表，保证进程重启/崩溃零丢事件；
  - 调度器对短时间窗口内的连续同类事件做合并防抖（Debounce / Coalesce），并按优先级（实时对话 / 紧急唤醒 vs 常规批处理 / 夜间静音窗）启动 Agent Turn。
- [x] **自编写 Bash `HookRunner`（`$AUMN_HOOK_RUNTIME` 契约）**
  - 每个 Hook 由 **`一段 Bash 轮询脚本 + poll_interval_secs + 唤醒后 prompt`**（及可选过期时间、Worker 权限档位）组成；
  - 运行时通过环境变量注入 `source "$AUMN_HOOK_RUNTIME"`，内置专属持久化状态文件路径 `$AUMN_HOOK_STATE_FILE` 及两个终结函数：
    - `wake "<summary>" "<json_payload>"`
    - `silent "<reason>" "<json_meta>"`
  - 结果经独立文件句柄回传以彻底隔离 `stdout/stderr` 杂音；**每次运行必须以 `wake` 或 `silent` 二选一结尾**，未调用、非零退出或超时均记为 Hook 故障（连续失败自动熔断/告警）；
  - **三级唤醒漏斗**：
    1. **Bash Hook（0 Token）**：高频探针检查条件（如调 `aumn-hub` / `aumn-cal` CLI 或外部接口），无事 `silent` 直接结束；
    2. **后台 Codex Worker（`$0` 订阅池）**：`wake` 载荷落盘入队后，先拉起受控 Worker 按该 Hook 的 `prompt` 核实上下文与去重处理；若判定不重要/水聊则静默结束；
    3. **前台 Gemini 主脑**：仅当 Worker 产出有效 Handoff 时才唤醒主脑，转换成自然人话或确认卡片推 Telegram。
  - 提供 `manage_hooks` 工具，支持 Agent 按口头吩咐自行编写、注册、启停监控 Hook；将原钉钉 `@我` 破窗、25m 群聊巡检、日程临期提醒（以及博客新评论等扩展盯梢）统一迁移为 Hooks。

### 7.3 二八工具分层、Skill-First 与渐进式工具披露

- [x] **20% 高频核心本能 ➔ 编译期固定常驻工具（免加载 Skill，1 跳秒回）**
  - 常驻工具集严格精简并保持固定顺序：
    1. 基础操作：`shell`、`read`、`write` / `edit`（承接 §6.1）；
    2. 个人高频底座极薄原生工具：`cal`（日程 + Todo 快查快改，直连 `aumn-cal` 并联动 TG 确认卡片）、`inbox`（消息检索与上下文，直连 `aumn-hub`）、`memory`（长期记忆检索）；
    3. 编排与演进：`load_skill`、`dispatch_subagent` / `manage_subagents`、`manage_hooks`。
  - 日常问日程/Todo/消息无需多走一轮 `load_skill`，聊天历史不掺杂说明文档，且即使后端服务重启也绝不抖动 `Tools` 前缀缓存与 `GeminiLiveWs` 会话。
- [x] **80% 低频领域工作流 ➔ `Skill + Shell CLI` 优先**
  - 如 Cloudflare（`cf` CLI）、服务器运维（`rex` CLI）、博客发布、代码仓排障等全部封装为 `skills/<name>/SKILL.md`；
  - 按需 `load_skill` 读取规程后直接用 `shell` 执行对应 CLI——主脑、进程内 Worker 与 `acp_coder`（Codex 沙箱）零连接器共享同一套 CLI，且不改变 `Tools` 定义前缀。
- [x] **渐进式工具披露扩展（只追加不卸载）+ 全局去重工具表**
  - 针对极少数无法做成纯 CLI 的特殊结构化工具，扩展 Skill 支持附带工具定义；
  - 运行时维护会话级全局有序工具表（按工具名去重）：`load_skill` 解锁新工具时**仅在列表末尾追加（Append-only，会话内绝不卸载）**，依托 `turn.rs` 每拍 `advertise_tools` 实现同回合原地可用，避免反复增删引发缓存抖动。
- [x] **4h 空闲会话自动轮转（重置工具表与上下文）**
  - 默认距上一轮对话超过 **4 小时**（此时云端大模型隐式 KV Prefix Cache 已自然过期，切换缓存损失为 0）自动开启新会话（轮转 `session_key`），将活跃工具列表重置回极简常驻基础集，并附带简短上轮衔接摘要防止跨时段追问断片。
- [x] **`CardRouter` 泛化与清理重型 `hub_client.rs`**
  - 将 TG 0-Token 内联按钮回调解耦为基于 `agent.db` 本地记录的受控动作执行（保留 `<10ms` 确认/改期/忽略/撤回体验），移除旧版 900 行 SSE 流式 `hub_client.rs`。

### 7.4 多通道交互抽象（`Channel` 多端接入预留）

- [x] **收敛通道无关的 `Channel` 抽象，后续平滑扩展 Slack / 飞书 / 微信**
  - 将当前 `MainAgent` 中残留的 Telegram 专属控制与卡片细节进一步下沉到通道适配层，使入站统一投递持久化 `wakeup_events`（携带 `(channel, chat_id)` 路由源），出站按通道能力声明自适应降级（如 Telegram / Slack / 飞书渲染原生交互按钮卡片，无原生按钮通道如微信自动降级为编号快捷回复匹配），确保多通道并行在线时核心内核零改动。
