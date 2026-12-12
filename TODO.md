# aumn-agent 待办

`v0.3.0` 已完成项见 [CHANGELOG.md](CHANGELOG.md) 与 [v0.3.0 清单快照](https://github.com/Aumnertic/aumn-agent/blob/v0.3.0/TODO.md)，更早设计章节索引见[历史清单（68a0fb9）](https://github.com/Aumnertic/aumn-agent/blob/68a0fb9b2a4ac028402f9bae74613afd2ab355aa/TODO.md)。

## 东京服务验收

- [ ] **完成东京服务上线后的 72 小时观察**
  - 从 2026-12-08 新版接管（及 2026-12-09 晚 `v0.3.0` 升级）起，核对 `patrol_runs`、`tracking_research_runs` 唤醒比与 GCP 实际日均费用，记录完整观察窗口的结果。

---

## 调度体系与运行时主动研究（`v0.4` 核心重点）

`v0.3.0` 已跑通动态 `cron`、`tracking` 账本与 `bind_check` 订阅核查，但当前后台主动性仍偏“显式规则驱动”（依赖建项时预先指定 `cron` 或群会话/关键词 Hook），且 `PatrolEngine`、`HookRunner`、`Scheduler`、`Tracking` 四条唤醒与通知链路各自半独立。对照 Muse 的三类主动干活来源（Agent 自设 `cron`、运行时自带的主动研究、Hook），`tracking` 应回归**纯被动状态账本（提供“有哪些事尚未闭环”的开放问题清单）**，由底层统一调度器按需唤醒核查与触达。[唤醒分发](src/wakeup.rs) · [唤醒队列](src/store/wakeup.rs) · [跟踪实现](src/tracking.rs) · [巡检引擎](src/patrol.rs)

- [ ] **解耦 `tracking` 状态账本与后台统一调度器**
  - 明确 `tracked_items` 仅负责维护事项状态、悬而未决的开放问题与可追溯进展时间线，建项不强制耦合 Hook 关键词或自动生成 `cron`；需要准点执行的任务按需单独建立 `cron` 并挂载归属（`tracked_item_id`），不需要准点盯梢的事项交由用户提及或运行时主动研究顺带推进。
  - 收敛 `PatrolEngine`、`HookRunner`、静态/动态 `cron` 与 `track_research` 在 `wakeup_events` 上的统一事件模型、优先级抢占、同会话前台活跃避让与崩溃租约恢复语义。

- [ ] **设计并实现运行时自带的主动研究（Ambient / Runtime Proactive Research）**
  - **挑活分拣（Triage）与冷却退避**：后台在低频/空闲窗口结合活跃 `tracked_items`、长期记忆（`memory`）与近期新收件箱/邮件摘要，先做极轻量分拣挑出 `0..=1` 个当前最值得推进的开放问题；无新线索或连续核查无果时按指数退避拉长冷却时间（`research_cooldown`），出现相关新事件时自动重置冷却，避免空转烧 Token。
  - **动态自预约唤醒（Adaptive Next-Wakeup）与预算护栏**：支持核查工兵根据外部明确时间线索（如“公告写明今晚 20:00 开放入口”）动态预约下一次一次性延时唤醒，并设置单事项单日最大主动研究次数与单次最大工具步数护栏防止死循环。
  - **只读外部研究工具箱**：在严格只读与 `<untrusted_background_data>` 隔离前提下，向后台研究工兵开放 `inbox`、`cal`、`memory`、`web_search`（Tavily）及只读角色可见的 MCP 工具，完成查证后产出结构化候选研究简报（Candidate Brief）。

- [ ] **建立统一的 `Proactivity` 主动触达选发门控（参考 `proactivity.read / select`）**
  - 后台主动研究与常规巡检产出的候选结果不再各自硬编码直发用户，统一进入候选池并交给主 Agent（或统一选发门控）结合近期对话语境、紧急度与免打扰状态做三向分流：**① 立即主动推送**、**② 折叠并入早晚简报或免打扰解禁汇总**、**③ 静默记入 `tracking` 等用户问起时秒答**。
  - 持久化审计每次候选内容的 `notify / defer / skip` 决定与理由，便于结合东京服务实测日志评估打扰率与漏报率。

- [ ] **加入 `recap` 功能（与调度体系联动）**
  - 与后台调度及主动回顾机制联动，具体定位、触发时机与交付形式待次日展开细化。

---

## 后续演进备忘（`v0.4` ～ `v0.5` ➔ `v1.0` 大重构铺垫）

- [ ] **上下文引擎与 Prefix KV-Cache 预算升级（8 块分层）**
  - 将按消息条数（`max_history_messages`）滑动截断升级为 **Token 高低双水位线 Compaction**（高水位触发一次压缩、保留低水位原文尾巴，最大化相邻轮次前缀缓存命中率），并在 `/status` 中展示上下文真实 Token 构成。
  - 工具超长输出改为“上下文内保留截断预览 + 完整输出自动落盘留路径供 `read` 按需分段追读”，并优化跨轮近期工具结果保留。
  - 扩充常驻 Standing Context（拆出人物/群组映射索引与主动打扰偏好专页）及运行态摘要（运行中子代理、`ego-browser` 活跃任务空间与 Connector 在线状态）。

- [ ] **面向 `v1.0`（同步上线手机 App 与 WebUI）的多端网关重构准备**
  - 在 `0.4` ～ `0.5` 打磨定型统一调度器、主动研究与上下文内核后，于 `1.0` 拆分为多 Crate Workspace，抽出平台无关的流式事件网关协议（支持手机 App、WebUI 与 IM 通道跨设备状态同步、主对话与支线 `Side chats`、原生审批卡片与跟踪时间线视图）。
