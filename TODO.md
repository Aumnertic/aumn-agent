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
