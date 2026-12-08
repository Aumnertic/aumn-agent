# aumn-agent 演进待办（TODO.md）

> v0.3 已在本地实现。东京实机联调与 72 小时观察待办。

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

- [x] **独立私有 Git 记忆仓库（每个账号使用 `~/.aumn/agent/memory/`，与代码仓彻底解耦）**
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
- [x] **引入备用 Agent，主模型暂时不可用时自动接管**
  - 切换到 Gemini 4 Neon 后，`probe-llm` 收到 HTTP 503。日常对话也需要能从这类故障中恢复。
  - 在 `[models.main_fallback]` 配置独立的模型服务。主模型返回 503、超时或暂时不可用时，单次调用最多等待 30 秒，然后交给备用模型。冷却后用下一次真实请求确认主模型恢复。
  - 接管时沿用当前会话、工具权限和已完成的工具结果，避免重复发消息、写日历或派单。主备都不可用时提示用户，并保留入站消息供恢复后处理。
  - 验收用模拟 503 覆盖首条回复前和工具已执行后两个场景，确认切换后能在同一会话完成回复，已完成的操作只执行一次。
- [ ] **与 `aumn-hub` 实机联调上线东京 `tokyo`**
  - 上线前用 `aumn-agent doctor` 检查服务账号与本机 `/run/aumn-hub/hubd.sock` 的 REST 连接。上线后观察 72 小时真实账单与唤醒比。
  - 东京服务账号访问 Hub 游标已返回 HTTP 200。新版 CLI、systemd 服务交接和观察窗口仍待上线。[部署记录](PLAN.md#phase-3早晚简报调度器--acp-仓库编码挂件--生产常驻)

---

## 6. 试用反馈（2026-12-06）

- [x] **补齐主 Agent 的基础工具并提高工具循环上限**
  - 给 `MainAgent` 补齐 `read`、`write`、`shell` 等基础工具，提高 `models.main.max_tool_turns`。让主 Agent 直接完成常规操作，复杂或耗时的任务再交给 workers。
- [x] **新增运行环境检查命令 `aumn-agent doctor`**
  - 按 `serve` 的配置和目录解析规则检查运行账号的 PATH、配置是否可读、凭据是否配置，以及数据目录和工作目录的权限。凭据只显示配置状态。
  - 按当前配置检查实际需要的依赖。Shell 检查 `bash`，Linux 沙箱模式用 `bwrap` 跑一次最小命令。根据启用的功能检查 Git、Codex 和 stdio MCP 启动命令，以及 Hub 和 Cal 的连接。
  - 逐项显示通过、失败或跳过。失败时说明影响的功能并给出安装或配置提示，未启用的功能标记为跳过。
- [x] **调整主 Agent 的系统提示词**
  - `config/prompts/assistant.md` 明确常规操作由主 Agent 直接完成并验证，长任务派单后按实际进度和回执汇报。历史摘要仅供续聊参考。
- [x] **调整 ACP 连接 Codex 时的权限模式**
  - `acp_coder` 默认以 Full access 启动 `codex exec`，由 `auto_review` 处理审批请求。已用本机 Codex CLI 和模拟模型验证审批路径。
  - Codex 的模型、服务档和思考强度可配置。默认 6.2 Sol 用 Ultrafast + Max，切换为 6.2 Astra 后默认用 Fast + Max。按需启用 `allow_outside_workspace` 派单到工作区外的仓库。
- [x] **通过 ACP 接入 Antigravity（`agy`）**
  - 设置 `models.acp_coder.backend = "agy"` 使用 Antigravity 的 ACP 服务。继续走现有派单、工作树、取消和结果回传流程。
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

- [ ] **为主 Agent 添加 `cron` 工具，支持定时执行任务**
  - 用户可以说“每周五 18:00 汇总本周待办”，对应 `0 18 * * 5`。按配置的时区调度，到点将任务投递到 `wakeup_events`。用户可查看或取消已安排的任务。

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
- [x] **历史消息达到上限时做 `compact`**
  - 达到 `models.main.max_history_messages` 时，将较早的一批消息压成一条摘要，给后续对话留出空间，并保留近期消息原文。摘要放在原文之前，占用一个历史消息名额。上限为 32 时，最多带 1 条摘要和 31 条历史原文。
  - 按会话保存摘要及其覆盖位置。下次 `compact` 时，将已有摘要和新一批旧消息合并为一条新摘要。原始聊天记录仍保存在 `agent.db`。
- [x] **`CardRouter` 泛化与清理重型 `hub_client.rs`**
  - 将 TG 0-Token 内联按钮回调解耦为基于 `agent.db` 本地记录的受控动作执行（保留 `<10ms` 确认/改期/忽略/撤回体验），移除旧版 900 行 SSE 流式 `hub_client.rs`。

### 7.4 多通道交互抽象（`Channel` 多端接入预留）

- [x] **收敛通道无关的 `Channel` 抽象，后续平滑扩展 Slack / 飞书 / 微信**
  - 将当前 `MainAgent` 中残留的 Telegram 专属控制与卡片细节进一步下沉到通道适配层，使入站统一投递持久化 `wakeup_events`（携带 `(channel, chat_id)` 路由源），出站按通道能力声明自适应降级（如 Telegram / Slack / 飞书渲染原生交互按钮卡片，无原生按钮通道如微信自动降级为编号快捷回复匹配），确保多通道并行在线时核心内核零改动。

---

## 8. Telegram 多模态输入与文件附件

- [x] **图片和音视频作为原生模型输入**
  - 下载 `photo`、`voice`、`audio`、`video`、`video_note` 对应的媒体。用 Rig 构造图片、音频或视频内容块，和 `caption` 一起传给主 Agent。相同 `media_group_id` 的媒体进入同一轮对话。
  - 主备切换时保留本轮的媒体和文字。备用模型无法读取相应模态时，告知用户本轮有哪些附件未能处理。
  - 已用本地模拟的 Telegram Bot API 和模型端点验证跨轮询、重启和主备切换。Telegram 为相册逐条发送更新，接收端在最后一项到达 1.5 秒后认领回合。已认领后才到达的成员会单独处理。[相册与附件回归](tests/regressions/telegram_media.rs)
- [x] **文件统一落盘，按需读取**
  - `document` 统一保存到主 Agent 可访问的工作区附件目录，例如 `<workspace>/attachments/telegram/<chat_id>/<message_id>/<filename>`。按文件发送的原图和 PDF 也走这条链路。
  - 将文件名、MIME 类型、保存路径和 `caption` 告知模型。需要查看内容时，用 `read` 读取 UTF-8 文件，用对应的解析工具处理 PDF 和其他二进制文件。

---

## 9. 跨会话跟踪项（参考 Muse）

用户说“帮我跟一下寒假比赛报名”后，隔几天应当能直接问“比赛怎么样了”，知道目前在等什么、上次进展来自哪条消息。现有 Hook、后台核查和 `wakeup_events` 可以复用。建议先做事项记录和跨会话查询，再接自动跟进。后者的难点是把新消息归到正确的事项，以及判断哪次变化值得提醒。[Hook 实现](src/hooks.rs) · [唤醒分发](src/wakeup.rs)

- [ ] **由主 Agent 创建、更新、查询和结束跟踪项**
  - 在 `agent.db` 用 `tracked_items` 保存事项 ID、标题、背景、状态（`active` / `completed`）和供主 Agent 快速读取的 `current_state`。具体行动可关联 `aumn-cal` 的 Todo 或日程，背景材料可引用项目记忆、工作区的 `GOAL.md` 或附件。
  - Muse 的接口把一项下的多条进展返回为 `updates`，日常通过 `create_entry` 追加。用户提供的工具清单还列有 `update_entry` 和 `delete_entry`，内部的存储方式未知。本项目首版建议用只追加的子表 `tracked_item_updates`，用 `item_id` 关联事项。每条含 `update_id`、`title`、`current_state`（截至这次进展的结论）、`description`、`effective_at`（生效时间）、`created_at`（入库时间）和来源引用。更正时追加新记录，另行评估用户编辑、撤回条目的需求。
  - 时间线默认最新在前。本项目建议先按生效时间、再按写入先后倒序读取。追加记录与维护顶层 `current_state` 在同一事务内完成，事项摘要取最新有效进展的结论。迟到的旧消息可补入实际发生的位置。
  - 用户点名要跟，或对话中已明确约定后续时，主 Agent 先查已有事项，再决定更新或新建。用户可以列出所有活跃项，按项查看完整时间线。每轮只把当前用户少量相关事项的摘要放进当轮上下文，会话轮转、历史压缩或服务重启后都能续查。
- [ ] **把后台核查绑定到具体事项**
  - 群消息可复用 Hub 巡检和 Hook。用户明确要求按时复查时，可关联 §7.2 规划的 `cron`。后台按事项 ID、来源和来源事件 ID 去重，进展能追溯到原消息。普通进展静默记录，截止时间变更或需要用户决定时再提醒。自动核查的触发策略见 §11。
  - 参考 Muse 的 `tracking.set_status(goal_id, status, reason)`，记录用户可见的状态变更原因。事情结束或用户说“不用跟了”时，停用专属检查并解除对共享 Hook 的订阅。已经排队的结果在写入和通知前都要复核事项状态。
- [ ] **用一次比赛报名验收**
  - 从“已组队，等校内通知”建项。先收到“延期到周日”的更正，再补录“原定周五截止”的旧通知。两条进展均可追溯，更正排在前面。换个会话追问，应答周日并给出更正来源。
  - 同一通知重复投递只产生一条进展。结项后再交付一条先前排队的不同消息，新增进展和提醒均为零。

---

## 10. 外部工具如何接入 Agent（开源实现与 Rig 对照）

Muse 的工具清单（用户提供，2026-12-08）给出了一组可观察的行为。主 Agent 可以查 connector 提供哪些账号能力、查 Skill 的操作说明，再通过 `load_tool_namespace` 展开工具的完整参数。同一命名空间内也可以同时有常驻和按需加载的函数。研究时沿一把工具追到实际调用，分别核对工具由谁注册、模型何时看到 schema、凭据由谁提供、哪个组件执行和返回结果。

| 开源 Agent | 源码中的做法 | aumn-agent 可以验证什么 |
| --- | --- | --- |
| OpenClaw | Diffs 插件通过 `api.registerTool` 注册工厂。宿主提供调用上下文，工厂构造工具。SDK 支持在插件清单里声明可选工具，用户将其加入允许列表后才向模型提供。 [插件注册](https://github.com/openclaw/openclaw/blob/9d4034a63d2310f558adeda67c81f7d4b146c4e3/extensions/diffs/src/plugin.ts#L88) · [可选工具](https://github.com/openclaw/openclaw/blob/9d4034a63d2310f558adeda67c81f7d4b146c4e3/docs/plugins/tool-plugins.md#L193) | 对照原生 `cal`、`inbox` 和 Skill 脚本工具。明确参数、执行处理器与宿主配置的归属。 |
| goose | 会话启用 MCP 扩展时先启动连接，成功后记入该会话。宿主解析凭据，MCP 客户端负责列出工具和调用。 [扩展管理](https://github.com/aaif-goose/goose/blob/f49f860f4be727bec73925dd2609510da8bdeae0/crates/goose/src/agents/extension_manager/mod.rs#L310) · [MCP 客户端](https://github.com/aaif-goose/goose/blob/f49f860f4be727bec73925dd2609510da8bdeae0/crates/oi-kit-agent/src/mcp/client.rs#L114) | 用同一 MCP 服务验证 stdio 和 HTTP、凭据注入、角色可见性，以及连接失败后能否重新发现工具。 |
| Hermes Agent | 延迟暴露的 MCP 和插件工具可经 `tool_search` 找到，用 `tool_describe` 取 schema，再由 `tool_call` 校验参数并转给原调用入口。 [工具发现与分发](https://github.com/NousResearch/hermes-agent/blob/64d67d4caec30086317f720827bc05d0b69e3b8d/tools/deferral.py#L3) | 与 Muse 的按命名空间展开、Rig 会话内追加真实工具做对照，测首轮上下文和首次调用轮数。 |

本项目锁定 Rig 0.47.2。`McpManager` 已用 `rig-rmcp` 连接 stdio 或 Streamable HTTP，把 `tools/list` 返回的定义转成 `mcp__<server>__<tool>` 命名的 `DynamicTool`。构建 Agent 回合时会挂入角色可见的 MCP 工具，执行时再检查调用策略。Skill 另有按需解锁路径，已能在同一回合追加工具。这两处是复现实验的起点。[MCP 适配](src/mcp/mod.rs) · [调用策略](src/mcp/policy.rs) · [Skill 解锁](src/skills/mod.rs) · [Rig 回合](src/main_agent/turn.rs)

- [ ] **用同一组外部工具比较三种暴露方式。** 复用现有 MCP 测试服务的 `read_item` 和 `write_item`，对照当前直接挂载、按命名空间展开 schema、通过搜索和通用调用入口执行。记录初始 schema 字节数、完成首次及再次调用所需的模型轮数、选错工具或参数的次数。对有成熟 CLI 的服务，同时记录经 Skill 调 CLI 的接入成本。
- [ ] **验证一次完整调用。** 从配置账号、发现工具、选择工具，一直走到返回业务结果。用模拟凭据验证 stdio 环境及 HTTP 请求头，覆盖同名工具、服务离线再恢复、只读角色尝试写入。三种暴露方式应执行同一套角色及调用策略。现有回归已覆盖 HTTP、stdio 重连与 Skill 同回合解锁。[MCP 回归](tests/v02_evolution.rs) · [按需解锁回归](tests/v03_muse_evolution.rs)
- [ ] **扩充主 Agent 可直接调用的工具。** 浏览器工具 `browser` 计划接入 `ego-browser` CLI，供主 Agent 打开网页、读取内容、点击和截图。其他常用工具按实际任务补充。

---

## 11. Agent 调度与主动通知研究

“周五查一下比赛是否开放报名，有变化再告诉我”需要分别决定何时检查来源、何时让 Agent 核查、何时通知用户。Muse 的工具表分别列有 `cron`、`hooks` 和 `proactivity.read/select`，后者读取候选内容并记录发送或跳过的决定。本项目已有队列优先级、事件合并与重启恢复。目前 `timer_task` 把已有摘要交给通知链，定时启动一次带工具的核查还需设计。[唤醒分发](src/wakeup.rs) · [后台核查](src/hooks.rs)

- [ ] **比较逐事件核查、定时批查和按事项到期复查。** 用相同的带时间戳事件回放群里连续更正、长期没有新消息、前台正在聊天、离线错过检查和已结项但结果迟到等情况。现有 14 条巡检样例中，10 条定时巡检有 3 条标注应唤醒主 Agent，4 条紧急触发有 2 条标注应静默。扩充样例时分别标注是否应研究、追加进展、通知用户，以及最迟通知时间。[现有标注](tests/fixtures/eval_patrol_corpus.jsonl)
- [ ] **用 §9 的比赛报名走完一次后台研究。** 试用 Tokio 和 SQLite 领取或合并核查任务，让 Rig Worker 读取事项与来源，返回进展和可选的通知理由。分别记录追加进展、选发或跳过、实际投递的结果。用漏报、误报、通知延迟、对前台响应的影响和模型调用量选择默认策略。

---

## 12. 交互体验与能力演进（2026-12-08 讨论）

- [ ] **Telegram 表情贴纸（Sticker）模态输入**
  - 接入 `Message.sticker`：静态 `.webp` 贴纸直接作为图片模态传给模型；矢量动画 `.tgs` 与视频贴纸 `.webm` 提取 `thumbnail` 缩略图，并附带 `emoji` 与 `set_name` 元信息，使模型能理解贴纸语义。
- [ ] **备用模型调整与 `advisor` 顾问模型机制**
  - **备用对话模型切换为 DeepSeek**：缓解主模型（Gemini）高峰期 HTTP 503 切备用时 GPT 语气生硬、角色扮演割裂的问题。
  - **新增 `advisor` 工具能力**：日常对话继续由主/备对话模型保持统一语气与人设；遇到复杂架构、疑难排错或深度推演问题时，由主 Agent 通过顾问工具（如 `ask_advisor`）向强推理模型（如 GPT Astra）求助，消化结论后再以自身语气回复用户。
- [ ] **接入 Tavily 联网搜索工具**
  - 直接通过 Tavily 为主 Agent 补充联网搜索工具（不自建搜索服务），补齐实时信息与外部资料检索能力。
- [ ] **Telegram Slash 命令体系完善**
  - **会话管理**：`/new`（归档当前对话并触发记忆整理，开启新会话）、`/clear`（直接清空当前上下文且不写记忆）、`/compact`（手动触发当前长对话压缩摘要）。
  - **状态与模型控制**：`/status`（查看当前模型、上下文占用及运行中的子代理与 Hook 状态）、`/model`（临时切换或锁定主对话模型，便于主模型高峰期 503 抖动时手动切至 DeepSeek 并在稳定后切回）。
  - **后台与打扰控制**：`/tasks`（直查运行中及近期子代理任务状态，无需经过模型推理）、`/dnd` / `/mute`（临时静音非紧急 Hook 与主动通知）。
  - **零延迟快查与帮助**：`/today` 与 `/todo`（直查本地库秒回当日日程和待办，省 token 且低延迟）、`/help`（输出完整命令列表与说明，并同步注册到 Telegram 左下角命令菜单）。

