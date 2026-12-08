# `aumn-agent update` 规格

基线为 `main` 的 `8bee82d4082c0e94fc222883459768ecd91d0374`。本文供后续实现与独立审查。GitHub Release 工作流由并行 CI 任务交付。

## 1. 已核对的基线

- Clap 从 Cargo 包版本生成 `aumn-agent --version`。`Cargo.toml` 和 `Cargo.lock` 均为 `0.2.0`，即使提交历史和设计文档已使用 v0.3 命名。当前 CLI 尚无 `update`，`main` 在常规命令分发前会解析配置路径并按需初始化 profile、载入 `secrets.env`。 [CLI](src/main.rs#L31) · [入口](src/main.rs#L182) · [Cargo.toml](Cargo.toml#L1) · [Cargo.lock](Cargo.lock#L130)
- `publish.sh` 用 `cargo build --locked --release --target x86_64-unknown-linux-musl` 和 Zig 构建，检查静态 x86-64 ELF，压缩快照并通过 Rex 传输，另行向安装脚本传递解压后字节的 SHA-256。基线树中没有 `.github/` 工作流。 [publish.sh](publish.sh)
- `install-release.sh` 用发布账号 home 下的 `~/releases/aumn-agent/.publish.lock` 锁定归档流程。比对传入摘要后试跑 `--help`，按摘要前 16 位归档，再通过 `sudo -n` 生成同目录临时文件并原子替换 `/usr/local/bin/aumn-agent`。最终校验摘要并执行 `--version`。归档锁与发布账号绑定。 [install-release.sh](deploy/install-release.sh)
- systemd 单元以服务账号运行 `ExecStart=/usr/local/bin/aumn-agent serve`，声明 `NoNewPrivileges=true`。发布脚本与服务重启是两个操作。`tests/agent_home.rs` 已演示用临时 home 和工作目录启动 CLI 并断言 profile 副作用。 [systemd 单元](deploy/aumn-agent.service) · [CLI 测试](tests/agent_home.rs)
- 用 GitHub 仓库元数据确认 `Aumnertic/aumn-agent` 为私有仓库，ID 为 `1488098128`，默认分支 `main`。 [仓库](https://github.com/Aumnertic/aumn-agent)

## 2. CLI 与版本判定

```text
aumn-agent update --check
/usr/local/bin/aumn-agent update
```

- v1 支持 Linux x86-64（64 位），仅写入 `/usr/local/bin/aumn-agent` 这一标准安装。裸 `update` 表示显式执行一次更新，需以已有管理员权限启动。CLI 在平台、权限或安装布局不符合时直接报错，进程始终使用调用者提供的权限。`--check` 可用任何位置的受支持构建运行，且无需管理员权限。
- `update` 在 Clap 解析之后、解析配置路径之前独立分发，拒绝与全局 `--config` 同用。两个模式均与 profile、`secrets.env`、SQLite 及 daemon 初始化隔离。`--check` 只发元数据请求，展示**当前执行文件**的版本，无资产下载、锁或文件写入。`update --help` 由 Clap 直接退出。
- 本地版本取编译时 `CARGO_PKG_VERSION`，与 `--version` 共用来源。远端版本来自固定仓库的 `/releases/latest`。用 SemVer 解析器按数字比较，仅接受本地 `MAJOR.MINOR.PATCH` 和远端标签 `vMAJOR.MINOR.PATCH` 的规范写法。draft、prerelease、预发布后缀、构建元数据、前导零和格式错误均为契约错误。`0.3.10` 大于 `0.3.9`。 [SemVer 2.0.0](https://semver.org/spec/v2.0.0.html)
- 两个模式先验证 Release 元数据及资产条目。候选版本严格大于当前版本才进入更新事务。CI 负责 latest 所指的稳定渠道版本，本地比较负责阻止同版覆盖和降级。`404`（包括渠道缺失或令牌不可见）属于查询失败。 [GitHub latest 端点](https://docs.github.com/en/rest/releases/releases#get-the-latest-release)

| 条件 | `--check` | `update` |
| --- | --- | --- |
| 远端版本更高 | 退出 `0`，报告有更新 | 验证并安装。完成目录同步后退出 `0`，报告旧版、新版、安装路径和备份路径与摘要 |
| 版本相等 | 退出 `0`，报告已是渠道版本 | 同 `--check`，跳过资产下载和写锁 |
| 本地版本更高 | 退出 `0`，报告本地领先 | 同 `--check`，跳过资产下载和写锁 |
| 平台、认证、元数据、网络、验证或安装失败 | 退出 `1`，stderr 说明阶段与原因 | 同左。替换后的持久性错误见第 5 节 |
| 参数错误 | 退出 `2` | 退出 `2` |

成功的版本比较均报告本地与远端版本。错误输出可包含 HTTP 状态码、固定仓库和本地路径。只记录经过解析的版本，避免输出原始响应、Authorization、令牌、签名下载 URL 或带这些值的网络库错误。

## 3. 并行 CI 的产物契约

1. 切稳定 tag 前，同一提交的 `Cargo.toml`、`Cargo.lock` 中包版本和构建出的 `aumn-agent --version` 必须一致，tag 为该版本加 `v`。首个带 updater 的目标版本为 `0.3.0`（`v0.3.0`）。若该版本已占用或渠道已有更高稳定版本，采用更高且未使用的稳定版本。基线的 `0.2.0` 无更新入口，首次安装见第 6 节。
2. 从该 tag 用锁定依赖构建静态 Linux x86-64 musl。CI 检查实际待上传字节的 ELF 结构和 `--version`。Release 同时提供两个资产，裸二进制 `aumn-agent-x86_64-unknown-linux-musl` 和 `aumn-agent-x86_64-unknown-linux-musl.sha256`。校验文件依次包含 64 个小写十六进制字符、两个 ASCII 空格、二进制资产名和一个 `LF`，对应在资产目录执行 `sha256sum -- aumn-agent-x86_64-unknown-linux-musl` 的输出。
3. 在 draft 中传完两件资产并校验后再发布。每个资产的 `state` 为 `uploaded`，REST 元数据包含有效的 `size`、资产 ID 与 `digest`。`digest` 为 `sha256:` 后接 64 个小写十六进制字符。字节数符合第 4 节上限。新版稳定 Release 显式设为 latest，补发旧版设为 `make_latest=false`。已发布稳定 tag 与资产视为不可变，同版修复另发更高版本。 [GitHub Release 发布参数](https://docs.github.com/en/rest/releases/releases#create-a-release) · [资产元数据](https://docs.github.com/en/rest/releases/assets#get-a-release-asset)

版本与字节的绑定由 CI 在发布前验证。Updater 依据可信 tag 比较版本，自己校验落盘字节并检查 ELF 标头，因此更新期间无需启动候选程序来查询版本。发布前检查应包含「旧版构建误配新 tag」的拒绝用例。

## 4. 固定来源、认证与网络边界

1. 固定 `https://api.github.com/repos/Aumnertic/aumn-agent`。先读取该仓库元数据并匹配 `id = 1488098128` 和 `full_name`（大小写不敏感），再 GET 同仓的 `/releases/latest`。两处只接受 `200`，拒绝重定向。GitHub API 请求设 `User-Agent`、`X-GitHub-Api-Version: 2026-03-10`，元数据请求用 `Accept: application/vnd.github+json`。Release 的 ID 为正整数，`published_at` 有值，`draft` 和 `prerelease` 均为 `false`，tag 符合稳定版本格式。两个指定资产各需恰好一个上传完成的条目，ID 为互异正整数，`size` 和 `digest` 符合契约。仅读取固定资产名，其他附件不参与选择。 [GitHub 仓库 API](https://docs.github.com/en/rest/repos/repos#get-a-repository) · [API 版本](https://docs.github.com/en/rest/about-the-rest-api/api-versions)
2. 两个模式都从进程环境读取 `AUMN_AGENT_UPDATE_TOKEN`。提供仅授权此仓库的 fine-grained PAT 或 GitHub App 安装令牌。仓库身份查询需要 `Metadata: read`，Release 查询和资产下载需要 `Contents: read`。仅在固定 `api.github.com` 请求上发 `Authorization: Bearer …`。缺失或语法无效的值在本地报错，GitHub 的 `401`、`403`、`404` 和 `429` 均以失败返回。凭据由操作者供应给当次调用，无命令行参数、磁盘持久化、`gh` 或通用令牌回退。 [仓库认证权限](https://docs.github.com/en/rest/repos/repos#get-a-repository) · [GitHub Release 认证权限](https://docs.github.com/en/rest/releases/releases#get-the-latest-release) · [资产下载认证权限](https://docs.github.com/en/rest/releases/assets#get-a-release-asset)
3. 从选定 Release 的资产 ID 构造同仓 `/releases/assets/<id>` 请求，使用 `Accept: application/octet-stream`。接受 `200` 原始正文，或一次 `302` 到 `https://release-assets.githubusercontent.com` 的绝对 URL。只接受一个 `Location`，要求精确主机、有效端口 `443`、无用户信息和片段，目标返回 `200`。向 CDN 新建无认证、Cookie 和 Referer 的请求。忽略响应中的 `url`、`browser_download_url` 与 Release 文本。使用独立 reqwest 客户端，开启 HTTPS 证书和主机名校验，使用编译入的 WebPKI 根，禁用环境代理、自动重定向、压缩解码和自动重试。 [GitHub 资产 `200`/`302` 行为](https://docs.github.com/en/rest/releases/assets#get-a-release-asset) · [Release CDN 域名](https://docs.github.com/en/actions/reference/runners/self-hosted-runners#accessible-domains-by-function)
4. 先下载 `.sha256`，比对其精确字节数与 API 提供的自身摘要，严格解析第 3 节的单行格式，再比对解析出的摘要与二进制资产 `digest`。一致才请求二进制。二进制流写入同目录私有暂存文件，验证实际字节数和 SHA-256 与两处摘要一致，并确认它至少有完整的 ELF64 小端标头，`e_machine = EM_X86_64`，类型为 `ET_EXEC` 或 `ET_DYN`。CI 负责静态 musl 检查。更新进程全程只读写字节。

| 边界 | v1 上限与处理 |
| --- | --- |
| 连接、读取、总时限 | 连接 5 秒，读取空闲 10 秒，每个 JSON 请求从发出到读完 15 秒。从首个请求起以单调时钟计算 120 秒总截止时间，包含 CDN 跳转和最终正文读取 |
| 请求数 | 检查或无新版最多 2 次 GET，有新版的写入模式最多 6 次 GET。无分页、续传或重试 |
| 正文大小 | 每份 JSON 256 KiB，`.sha256` 1 KiB，二进制 256 MiB。所有正文按流计数越界即停。资产元数据大小为正且符合上限，`.sha256` 的 `size` 须为规范单行的字节数。最终实际大小须精确匹配元数据 |
| HTTP 编码与长度 | 请求 `Accept-Encoding: identity`，仅接受无 `Content-Encoding` 或 `identity`。如提供 `Content-Length` 则校验格式、上限和最终字节数，并与资产声明大小一致。无长度头仍执行流上限与最终比对 |

信任边界是编译时固定的仓库身份、GitHub HTTPS/API 以及获准发布的维护者与 CI。资产摘要锚定到 API 取回的同一 Release。传输内容被篡改、截断或错配时立即中止。API 资产摘要与校验文件共享发布权限的信任。若要覆盖仓库或 GitHub 发布权限失陷，需另设独立发布签名和密钥管理。仅能使用代理或替换证书的环境可走现有手动安装路径。

## 5. 安装事务、权限与并发

1. **写入预检。** 裸 `update` 在联网前检查有效 UID 为 `0`。从 `/` 用目录文件描述符逐级打开 `/usr/local/bin`，要求每级目录真实、属主为 root、组和其他用户无写权限。以目录 FD 为锚点，不跟随 symlink 打开目标并检查属性，要求现有文件为 `root:root`、`0755`、单硬链接的普通文件且无附加文件能力。比较该文件与 `/proc/self/exe` 所指的运行文件的设备号和 inode。目录链或目标为 symlink、目标缺失、从另一个构建目录运行或属性不符时中止。启动别名只在运行文件与固定位置实际文件相同时有效。文件操作限定在受信目录的 FD 下，禁止对目标直接 truncate、chmod 或 in-place 写入。
2. **取得公共锁。** 元数据表明有新版后，在相同目录打开稳定锁文件 `.aumn-agent-update.lock`，要求 `root:root`、`0600`、单硬链接普通文件，禁止跟随 symlink 和截断。首次创建亦用这些权限。持 `flock(LOCK_EX | LOCK_NB)` 至事务结束。占用时退出 `1` 并报告忙。取得锁后重新校验目标的属性和设备号/inode，发现其他写方已替换则退出 `1`，提示从固定绝对路径重新运行。进程退出释放锁，锁文件本身保留。 [Linux `flock`](https://man7.org/linux/man-pages/man2/flock.2.html)
3. **暂存并验证。** 在安装目录中独占创建随机名临时文件，禁止跟随 symlink，初始 `0600`。流写入后在同一打开文件上验证实际字节、摘要和格式。验证通过才设置 `root:root` 和 `0755`，同步并关闭可写 FD，让提交后的新文件可立即启动。新文件以标准安装权限创建，包含自定义文件能力的安装交由管理员手动维护。
4. **保存回滚字节。** 从锁内确认过的旧目标 FD 复制完整字节，计算 SHA-256，并以 `root:root`、`0600` 保存到同目录 `.aumn-agent.previous.<sha256>`。先独占暂存并同步文件，再以不覆盖方式原子发布备份。若同名备份已存在，只有在校验为同摘要、同权限的普通单链接文件时才复用，并同步该文件。随后同步目录。备份字节或目录同步任何一步失败都中止。按内容去重，每次替换至多新增一个备份，由操作者按磁盘容量管理保留期限。
5. **提交替换。** 最后复核固定目录与目标仍指向已验证 inode，使用同目录 FD 的一次 `renameat` 将新文件原子替换到 `aumn-agent`，然后 `fsync` 该目录。`renameat` 是可见提交点。调用方在任一时刻可打开完整旧版或完整已验证新版，已运行进程仍持有旧 inode。范围限于支持这些语义的本地 Linux 文件系统。只读文件系统、目标挂载点等导致的写入或替换失败直接返回错误。 [Linux `renameat`](https://man7.org/linux/man-pages/man2/rename.2.html) · [Linux `fsync`](https://man7.org/linux/man-pages/man2/fsync.2.html)
6. **明确失败边界。** 提交前的错误保留安装目标的原 inode 与字节，清理本次未提交的临时文件。已安全落盘的锁和回滚快照可保留。进程被强制终止时可遗留暂存文件，已校验的候选可能已设为 `0755`。后续运行只认固定目标与校验通过的备份，管理员持同锁清理暂存。提交后若目录同步失败，退出 `1` 并明确报告「已替换，持久性未确认」及备份路径与摘要。此时不自动再次改写目标，由操作者在重启前复核磁盘上的目标与备份。

`install-release.sh` 的最终特权安装阶段持**同一把锁**，覆盖对目标的最后检查、原子替换和最终 SHA-256 校验。发布账号继续先持原有 `.publish.lock` 完成归档，再获取公共锁。脚本通过 `sudo -n /bin/bash` 在同一进程内持锁，归档构建的 `--help` 与 `--version` 由发布账号执行。脚本与 updater 对公共锁采用相同的文件属性检查和有限争用行为。现场仍在使用会绕过公共锁的旧脚本时，须由操作者串行管理两个入口。运行中的 `serve` 无需加入安装锁。该锁约束合作的写方，具备 root 权限的其他进程属于主机信任边界。

## 6. 首次安装、运行与回滚

- `0.2.0` 的现场安装先通过受信的现有发布路径安装带 `update` 的稳定构建。引导版与其后的共享锁安装器就绪后才开始使用自动比对和替换。操作者从绝对路径人工启动写入模式，维护 systemd 服务账号与更新调用的权限边界。Updater 不调用 `sudo`、`systemctl`、安装脚本或候选程序，也不发送守护进程信号。
- 更新成功只代表磁盘二进制已变更。操作者可在发布窗口检查绝对路径的 `--version`、摘要和服务状态，再显式决定何时重启。systemd 按现有策略触发的下次启动也会读取磁盘新版。配置、凭据、SQLite/WAL、记忆目录和 systemd 单元均不属于更新事务。
- 回滚是显式管理员操作。以更新结果记录的路径和摘要选择上一份已知可用二进制，或从既有 Rex 归档选取有可信完整 SHA-256 的版本。持同一安装锁，验证源为符合预期的普通文件并比对摘要，复制到安装目录的私有临时文件，设置 `root:root 0755`、同步文件、原子替换目标并同步目录。复核后由操作者决定服务重启。v1 不提供 `--force`、按 tag 安装或自动回滚命令。若新版已启动并迁移数据库，管理员恢复旧版之前需确认数据向后兼容性或使用其既有备份流程。

## 7. 实现交付与验收

实现从 CLI 早分发进入独立更新模块，复用锁定的 `reqwest`/Rustls、`sha2`，直接引用锁文件中已有的 `rustix`、`semver` 和 `webpki-root-certs`。锁与备份使用 Linux `renameat2(RENAME_NOREPLACE)` 发布，文件系统须支持该操作。部署侧改动限于旧安装脚本的最终互斥阶段。并行 CI 实现第 3 节的接口契约，首次发布带 updater 的版本时按该节对齐包版本与 tag。本次实现沿用 Cargo 基线版本 `0.2.0`。验收通过本地 HTTP 测试替身、临时目录和故障注入完成。测试注入的传输、目录、权限策略与时钟从测试代码构造，生产 CLI 无源地址或安装目录覆盖入口。

| 验收项 | 可观察结果 |
| --- | --- |
| CLI 与 profile 隔离 | 用空 home、无效 profile、预置配置/SQLite/WAL 作为夹具。检查、成功、失败及 `--help` 路径均无 profile 读写，预置文件的字节、inode 和时间戳不变。`--config` 组合为用法错误，既有命令回归通过 |
| 版本与稳定渠道 | 版本比较覆盖 `0.2.0` 到 `v0.3.0`、`0.3.9` 到 `v0.3.10`、同版、本地领先、坏 tag、预发布、构建元数据和 draft。非受支持平台在联网前失败。合法 `--check` 只查元数据，等版/旧版写入模式也无资产请求和目录写入 |
| 固定源与私仓访问 | 仓库 ID 错误、缺令牌、`401/403/404/429`、超时和 TLS 失败均为退出 `1`。覆盖 API `200` 流和 `302` CDN 流，断言认证仅到固定 API。拒绝元数据跳转和资产跨域、降级协议、非标准端口、多跳。stderr 无令牌或签名 URL |
| 产物与边界 | 覆盖缺失、重复、非 uploaded 资产，空或坏 API digest，错误文件名、伪造校验文件和摘要错配，压缩响应、错误长度、无 `Content-Length` 的合法与超限正文、断流、下载空闲或超过总时限、错误 ELF。拒绝用例均保留旧目标并清理暂存。可执行候选夹具带启动标记，验收成功和失败两条路径均未执行候选 |
| 原子、权限与互斥 | 两个写进程与持相同锁的旧安装器争用时只有一个写方。模拟先拿到旧元数据、再拿锁时目标 inode 已变，要求退出并复跑。分别覆盖权限不足、目录/锁/目标/备份 symlink、硬链接、非普通文件、磁盘满、写入/同步/rename 失败。提交前旧 inode 与字节相同。成功时新 inode 为 `root:root 0755`，观察者只能读到完整旧版或新版 |
| 崩溃、恢复与服务边界 | 注入 rename 前终止及 rename 后目录 `fsync` 失败，核对状态提示、旧备份字节和恢复路径。用同锁恢复已验证备份并比对摘要。模拟运行进程持续持旧 inode，验证无子进程启动、提权、服务信号或配置数据库变更 |

实现提交上在仓库根执行 `cargo check --locked --all-targets`、`cargo test --locked`、`cargo build --locked`、`bash -n deploy/install-release.sh`。另在 CI 或可用工具链的隔离沙箱构建 `x86_64-unknown-linux-musl`，检查静态 ELF、包版本对齐、产物名、长度与摘要。实现者回报变更文件、真实执行的检查及未验证项。独立审查者逐项核对 CLI 隔离、信任来源、网络上限、共享锁、提交点与回滚。本文提交仅交付规格，发布、部署与推送另行授权。
