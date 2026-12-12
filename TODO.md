# aumn-agent 待办

已发布版本与未发布变更见 [CHANGELOG.md](CHANGELOG.md) 与 [v0.3.0 清单快照](https://github.com/Aumnertic/aumn-agent/blob/v0.3.0/TODO.md)，更早设计章节索引见[历史清单（68a0fb9）](https://github.com/Aumnertic/aumn-agent/blob/68a0fb9b2a4ac028402f9bae74613afd2ab355aa/TODO.md)。

## 东京服务验收

- [ ] **完成东京服务上线后的 72 小时观察**
  - 从 2026-12-08 新版接管（及 2026-12-09 晚 `v0.3.0` 升级）起，核对 `patrol_runs`、`tracking_research_runs` 唤醒比与 GCP 实际日均费用，记录完整观察窗口的结果。

---

## 调度体系与运行时主动研究

- [x] **持久化定时任务及分阶段投递**（`v0.4.0`）
  - [任务、期次与报告](src/store/schedule.rs)支持 cron、daily、once。已提交的报告可在重启后继续选发和投递。
- [x] **运行时主动研究与候选报告选发**（`v0.4.1`）
  - [主动研究](src/proactive_research.rs)支持冷却、预算、工作区草稿和动态预约。[选发](src/main_agent/schedule.rs)记录 notify / defer / skip 及理由。[简报](src/scheduler.rs)可合并本会话的延后报告。
- [ ] **实测并讨论调度策略**
  - 比较显式 schedule、Hook、巡检和后台心跳对同一事项的触发情况，核对重复工作、漏报与打扰频率。静态 cron、紧急通知等路径仍须单独核对。
  - 跟踪项默认加入主动研究，在 Hook 和巡检启用时还可自动订阅 hub-digest。可通过 `research.default_bind_tracking` 关闭新建时的默认绑定，后续根据实测讨论默认行为。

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

---

## 2026-12-09 讨论与后续规划

### 已合并

- [x] [#2](https://github.com/Aumnertic/aumn-agent/pull/2) 加入 Telegram 私聊基础命令。
- [x] [#4](https://github.com/Aumnertic/aumn-agent/pull/4) 加入定时任务工具，`v0.4.0` 起由 `schedule` 管理。
- [x] [#5](https://github.com/Aumnertic/aumn-agent/pull/5) 支持单轮多条 Telegram 消息。
- [x] `v0.4.0` 已加入 Telegram Markdown 转 HTML 和交互式配置向导，详见 [CHANGELOG.md](CHANGELOG.md)。

### 待评估

- [ ] **网页抓取与工具复用**。在现有 Tavily 搜索和 `ego-browser` 基础上，评估 Tavily Extract 提取静态正文、Cloudflare Browser Rendering 处理动态页面，以及主 Agent 原生工具和 Codex MCP 共用接口。
- [ ] **模型路由**。结合 [#6](https://github.com/Aumnertic/aumn-agent/pull/6) 的服务探测，评估按健康度和延迟为前台及后台任务选择模型端点。
- [ ] **子代理超时**。在已有配置基础上，按任务类型调整执行时限。
- [ ] **Telegram 交互**。评估私聊 `/restart` 运维命令和群聊交互。
- [ ] **自更新网络配置**。评估为 `aumn-agent update` 显式配置代理、自定义 CA 和重定向策略。
- [x] **开源与首次使用体验**。新增[快速开始](README.md)、MIT 许可、独立模式、快捷设置和可选试连。用空白档案和模拟服务验证启动与交互。
- [ ] **常驻服务安装**。评估为 `serve` 加入可选的用户级或系统级 systemd 安装。
- [ ] **多端原型**。按 [路线图](ROADMAP.md) 试验 WebUI 和手机端 App 的共同接口。
