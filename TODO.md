# aumn-agent 待办

原设计文档引用的章节号见[历史清单（68a0fb9）](https://github.com/Aumnertic/aumn-agent/blob/68a0fb9b2a4ac028402f9bae74613afd2ab355aa/TODO.md)。

## 东京服务验收

- [ ] **完成东京服务上线后的 72 小时观察**
  - 从 2026-12-08 新版接管起，核对 `patrol_runs` 唤醒比和 GCP 实际日均费用，记录完整观察窗口的结果。

## 主 Agent 定时任务与 Telegram 回复

- [x] **为主 Agent 添加 `cron` 工具，支持定时执行任务**（PR #4 已合并，待 `v0.3.0` 实机验收）
  - 用户可以说“每周五 18:00 汇总本周待办”，对应 `0 18 * * 5`。按配置的时区调度，到点将任务投递到 `wakeup_events`。用户可查看或取消已安排的任务。

- [x] **让主 Agent 在同一轮主动发送多条 Telegram 消息**（PR #5 已合并，待 `v0.3.0` 实机验收）
  - 由主 Agent 决定一轮回复发几条、每条说什么，Telegram 按顺序发送。单条消息超过 4096 个字符时复用现有的长文本拆分逻辑。
  - 用两条短消息验收，聊天中应依次出现两个独立气泡。模拟第一条已确认送达、第二条发送失败，重启后应从第二条续发。

## 事件分发

- [ ] **让无需 Agent 的事件独立异步执行并返回结果**
  - 在各通道和后台事件的分发入口，按处理是否需要 Agent 分流。本地查询、已有日程卡片的按钮操作、已生成回复的投递等，由对应处理器独立领取和执行。同一聊天的 Agent 仍在等待模型或工具时，这些事件就能完成并按需返回结果。需要 Agent 判断的事件进入 Agent 队列。
  - 对有先后依赖的操作保序，例如同一聊天的连续对话、先改思考档位再查档位。沿用事件鉴权、持久化和按事件 ID 去重的回执机制，`/stop` 继续在入站时取消当前回合。
  - 2026-12-08 东京服务的 `/skills` 曾在入站队列等待 23.96 秒，进入唤醒队列后 0.99 秒就收到 Telegram 发送回执。[入站领取逻辑](src/store.rs#L1683)
  - 验收时挂起一次 Agent 工具调用，在同一聊天发 `/skills` 并点击另一张已有日程卡的“忽略”。两项操作都应在放行工具前完成并给出回执，额外模型调用为零。随后原回合正常回复，重投同一事件可复用已有回执。

## 跨会话跟踪项（参考 Muse）

用户说“帮我跟一下寒假比赛报名”后，隔几天应当能直接问“比赛怎么样了”，知道目前在等什么、上次进展来自哪条消息。现有 Hook、后台核查和 `wakeup_events` 可以复用。建议先做事项记录和跨会话查询，再接自动跟进。后者的难点是把新消息归到正确的事项，以及判断哪次变化值得提醒。[Hook 实现](src/hooks.rs) · [唤醒分发](src/wakeup.rs)

- [ ] **由主 Agent 创建、更新、查询和结束跟踪项**
  - 在 `agent.db` 用 `tracked_items` 保存事项 ID、标题、背景、状态（`active` / `completed`）和供主 Agent 快速读取的 `current_state`。具体行动可关联 `aumn-cal` 的 Todo 或日程，背景材料可引用项目记忆、工作区的 `GOAL.md` 或附件。
  - Muse 的接口把一项下的多条进展返回为 `updates`，日常通过 `create_entry` 追加。用户提供的工具清单还列有 `update_entry` 和 `delete_entry`，内部的存储方式未知。本项目首版建议用只追加的子表 `tracked_item_updates`，用 `item_id` 关联事项。每条含 `update_id`、`title`、`current_state`（截至这次进展的结论）、`description`、`effective_at`（生效时间）、`created_at`（入库时间）和来源引用。更正时追加新记录，另行评估用户编辑、撤回条目的需求。
  - 时间线默认最新在前。本项目建议先按生效时间、再按写入先后倒序读取。追加记录与维护顶层 `current_state` 在同一事务内完成，事项摘要取最新有效进展的结论。迟到的旧消息可补入实际发生的位置。
  - 用户点名要跟，或对话中已明确约定后续时，主 Agent 先查已有事项，再决定更新或新建。用户可以列出所有活跃项，按项查看完整时间线。每轮只把当前用户少量相关事项的摘要放进当轮上下文，会话轮转、历史压缩或服务重启后都能续查。
- [ ] **把后台核查绑定到具体事项**
  - 群消息可复用 Hub 巡检和 Hook。用户明确要求按时复查时，可关联主 Agent 的 `cron` 计划。后台按事项 ID、来源和来源事件 ID 去重，进展能追溯到原消息。普通进展静默记录，截止时间变更或需要用户决定时再提醒。[调度策略研究](#agent-调度与主动通知研究)
  - 参考 Muse 的 `tracking.set_status(goal_id, status, reason)`，记录用户可见的状态变更原因。事情结束或用户说“不用跟了”时，停用专属检查并解除对共享 Hook 的订阅。已经排队的结果在写入和通知前都要复核事项状态。
- [ ] **用一次比赛报名验收**
  - 从“已组队，等校内通知”建项。先收到“延期到周日”的更正，再补录“原定周五截止”的旧通知。两条进展均可追溯，更正排在前面。换个会话追问，应答周日并给出更正来源。
  - 同一通知重复投递只产生一条进展。结项后再交付一条先前排队的不同消息，新增进展和提醒均为零。

---

## 外部工具如何接入 Agent（开源实现与 Rig 对照）

Muse 的工具清单（用户提供，2026-12-08）给出了一组可观察的行为。主 Agent 可以查 connector 提供哪些账号能力、查 Skill 的操作说明，再通过 `load_tool_namespace` 展开工具的完整参数。同一命名空间内也可以同时有常驻和按需加载的函数。研究时沿一把工具追到实际调用，分别核对工具由谁注册、模型何时看到 schema、凭据由谁提供、哪个组件执行和返回结果。

| 开源 Agent | 源码中的做法 | aumn-agent 可以验证什么 |
| --- | --- | --- |
| OpenClaw | Diffs 插件通过 `api.registerTool` 注册工厂。宿主提供调用上下文，工厂构造工具。SDK 支持在插件清单里声明可选工具，用户将其加入允许列表后才向模型提供。 [插件注册](https://github.com/openclaw/openclaw/blob/9d4034a63d2310f558adeda67c81f7d4b146c4e3/extensions/diffs/src/plugin.ts#L88) · [可选工具](https://github.com/openclaw/openclaw/blob/9d4034a63d2310f558adeda67c81f7d4b146c4e3/docs/plugins/tool-plugins.md#L193) | 对照原生 `cal`、`inbox` 和 Skill 脚本工具。明确参数、执行处理器与宿主配置的归属。 |
| goose | 会话启用 MCP 扩展时先启动连接，成功后记入该会话。宿主解析凭据，MCP 客户端负责列出工具和调用。 [扩展管理](https://github.com/aaif-goose/goose/blob/f49f860f4be727bec73925dd2609510da8bdeae0/crates/goose/src/agents/extension_manager/mod.rs#L310) · [MCP 客户端](https://github.com/aaif-goose/goose/blob/f49f860f4be727bec73925dd2609510da8bdeae0/crates/oi-kit-agent/src/mcp/client.rs#L114) | 用同一 MCP 服务验证 stdio 和 HTTP、凭据注入、角色可见性，以及连接失败后能否重新发现工具。 |
| Hermes Agent | 延迟暴露的 MCP 和插件工具可经 `tool_search` 找到，用 `tool_describe` 取 schema，再由 `tool_call` 校验参数并转给原调用入口。 [工具发现与分发](https://github.com/NousResearch/hermes-agent/blob/64d67d4caec30086317f720827bc05d0b69e3b8d/tools/deferral.py#L3) | 与 Muse 的按命名空间展开、Rig 会话内追加真实工具做对照，测首轮上下文和首次调用轮数。 |

本项目锁定 Rig 0.47.2。`McpManager` 已用 `rig-rmcp` 连接 stdio 或 Streamable HTTP，把 `tools/list` 返回的定义转成 `mcp__<server>__<tool>` 命名的 `DynamicTool`。构建 Agent 回合时会挂入角色可见的 MCP 工具，执行时再检查调用策略。Skill 另有按需解锁路径，已能在同一回合追加工具。这两处是复现实验的起点。[MCP 适配](src/mcp/mod.rs) · [调用策略](src/mcp/policy.rs) · [Skill 解锁](src/skills/mod.rs) · [Rig 回合](src/main_agent/turn.rs)

- [ ] **用同一组外部工具比较三种暴露方式。** 复用现有 MCP 测试服务的 `read_item` 和 `write_item`，对照当前直接挂载、按命名空间展开 schema、通过搜索和通用调用入口执行。记录初始 schema 字节数、完成首次及再次调用所需的模型轮数、选错工具或参数的次数。对有成熟 CLI 的服务，同时记录经 Skill 调 CLI 的接入成本。
- [ ] **验证按命名空间加载和通过搜索调用工具的完整流程。** 用直接挂载的现有回归作对照，从配置账号、发现工具到返回业务结果。用模拟凭据验证 stdio 环境及 HTTP 请求头，覆盖同名工具、服务离线再恢复和只读角色尝试写入，核对三种方式的角色及调用策略。[MCP 回归](tests/v02_evolution.rs) · [按需解锁回归](tests/v03_muse_evolution.rs)
- [ ] **扩充主 Agent 可直接调用的工具。** 浏览器工具 `browser` 计划接入 `ego-browser` CLI，供主 Agent 打开网页、读取内容、点击和截图。其他常用工具按实际任务补充。

---

## Agent 调度与主动通知研究

“周五查一下比赛是否开放报名，有变化再告诉我”需要分别决定何时检查来源、何时让 Agent 核查、何时通知用户。Muse 的工具表分别列有 `cron`、`hooks` 和 `proactivity.read/select`，后者读取候选内容并记录发送或跳过的决定。本项目已有队列优先级、事件合并与重启恢复。目前 `timer_task` 把已有摘要交给通知链，定时启动一次带工具的核查还需设计。[唤醒分发](src/wakeup.rs) · [后台核查](src/hooks.rs)

- [ ] **比较逐事件核查、定时批查和按事项到期复查。** 用相同的带时间戳事件回放群里连续更正、长期没有新消息、前台正在聊天、离线错过检查和已结项但结果迟到等情况。现有 14 条巡检样例中，10 条定时巡检有 3 条标注应唤醒主 Agent，4 条紧急触发有 2 条标注应静默。用真实巡检记录扩充回放样例，分别标注是否应研究、追加进展、通知用户，以及最迟通知时间。[现有标注](tests/fixtures/eval_patrol_corpus.jsonl)
- [ ] **用比赛报名跟踪项走完一次后台研究。** 试用 Tokio 和 SQLite 领取或合并核查任务，让 Rig Worker 读取事项与来源，返回进展和可选的通知理由。分别记录追加进展、选发或跳过、实际投递的结果。用漏报、误报、通知延迟、对前台响应的影响和模型调用量选择默认策略。

---

## 交互体验与能力演进（2026-12-08 讨论）

- [ ] **Telegram 表情贴纸（Sticker）模态输入**
  - 接入 `Message.sticker`：静态 `.webp` 贴纸直接作为图片模态传给模型；矢量动画 `.tgs` 与视频贴纸 `.webm` 提取 `thumbnail` 缩略图，并附带 `emoji` 与 `set_name` 元信息，使模型能理解贴纸语义。
- [ ] **备用模型调整与 `advisor` 顾问模型机制**
  - **备用对话模型切换为 DeepSeek**：缓解主模型（Gemini）高峰期 HTTP 503 切备用时 GPT 语气生硬、角色扮演割裂的问题。
  - **新增 `advisor` 工具能力**：日常对话继续由主/备对话模型保持统一语气与人设；遇到复杂架构、疑难排错或深度推演问题时，由主 Agent 通过顾问工具（如 `ask_advisor`）向强推理模型（如 GPT Astra）求助，消化结论后再以自身语气回复用户。
- [ ] **接入 Tavily + Cloudflare Browser Rendering 联网搜索与网页抓取工具**
  - **Tavily（Search + Extract）**：负责联网搜索与常规静态网页正文抽取（直接输出干净 Markdown）。
  - **Cloudflare Browser Rendering**：利用 Workers Paid 无头浏览器额度兜底强依赖 JS 渲染或 SPA 的页面（优先直接调用 REST API）。
  - **暴露方式**：给主 Agent 做成原生工具（schema 精简、省 token），给 Codex 侧通过 MCP 暴露复用。
- [ ] **Telegram Slash 命令体系完善**（基础私聊命令已由 PR #2 合并，以下待补齐）
  - **运维控制**：`/restart`（通过 Telegram 安全触发服务重启）。
  - **会话管理**：`/new`（归档当前对话并触发记忆整理，开启新会话）、`/clear`（直接清空当前上下文且不写记忆）、`/compact`（手动触发当前长对话压缩摘要）。
  - **状态与模型控制**：`/status`（查看当前模型、上下文占用及运行中的子代理与 Hook 状态）、`/model`（临时切换或锁定主对话模型，便于主模型高峰期 503 抖动时手动切至 DeepSeek 并在稳定后切回）。
  - **后台与打扰控制**：`/tasks`（直查运行中及近期子代理任务状态，无需经过模型推理）、`/dnd` / `/mute`（临时静音非紧急 Hook 与主动通知）。
  - **零延迟快查与帮助**：`/today` 与 `/todo`（直查本地库秒回当日日程和待办，省 token 且低延迟）、`/help`（输出完整命令列表与说明，并同步注册到 Telegram 左下角命令菜单）。

## 2026-12-09 讨论与后续规划

- [ ] **为 `aumn-agent` 添加智能模型路由**
  - 调研可用的服务探针，后台起常驻线程持续监控各模型/端点健康度与延迟采样；在用户输入或后台唤醒 Agent 时自动选择当前最优模型端点（可与已合入 PR #6 的服务探测和熔断机制协同）。
- [ ] **动态配置子代理超时**
  - 支持按任务类型或配置动态调整子代理超时时间，避免长任务被固定上限误杀。
- [ ] **修复 Telegram Markdown 渲染问题**
  - 改进回复消息的 Markdown 格式化与转义处理，提升 Telegram 客户端阅读体验。
- [ ] **评估放宽 `aumn-agent update` 的网络与证书策略**
  - 在保持安全边界的前提下，评估是否允许按显式配置支持代理、自定义 CA 或更灵活的重定向策略。
- [ ] **`v0.5` 开源与开箱体验（`config guide` + `serve` 自动创建 systemd）**
  - **`config guide`**：交互式最小闭环配置引导（仅先询问核心项，写配置前做连通性校验，高级项走默认值，支持重复运行修改）。
  - **`serve` 自动托管 systemd**：支持自动生成并注册 systemd 服务单元（优先用户级 `systemd --user` 并提示 `loginctl enable-linger`，兼顾 `--system` 全局模式）。
  - **开源准备**：最小模式运行（无需配齐 Tavily/CF/全部外部服务即可启动）、开源前凭证/隐私与 Git 历史清扫、面向新用户的快速上手文档。
- [ ] **多端与群聊演进**
  - 开发 `aumn-agent` WebUI 试验性分支。
  - 规划与实现 `aumn-agent` 手机端 App。
  - 调研并改造 Telegram 群聊交互体验。
