# Linux 多实例部署指南（一人一系统账号）

`aumn-agent` 采用**每个用户一个 Linux 系统账号、每个账号运行一个独立实例**的方式实现多用户部署。会话、数据库、记忆、工作区和密钥保存在各自家目录的 `~/.aumn/agent/` 下，由 Linux 内核权限与 POSIX ACL 保证隔离底线。

## 隔离模型与访问档位

- **不可逾越的底线**：所有登记为实例的系统账号都会加入附加组 `aumn-agents`。每个实例在启动时对自己的家目录（及可选的 `isolation.extra_private_roots`）自动写入拒绝型 POSIX ACL `g:aumn-agents:---`，并校验所有同类实例的家目录均不可进入。
  - 这条规则由内核强制执行，覆盖所有档位（`workspace-write`、`full-access`、Codex `danger-full-access`、MCP 服务器和 Hook）。
  - 未登记为实例的**普通系统用户**不在 `aumn-agents` 组内，其目录访问权限完全维持系统原有设置，不受影响。
- **防提权保护**：`serve` 启动时自动设置 `PR_SET_NO_NEW_PRIVS`（阻断整棵子进程树中的 `sudo`、`su`、`pkexec` 等 setuid 提权），并拒绝以 `root` 运行、拒绝加入等价于 root 的高危组（`docker`、`lxd`、`incus`、`libvirt`、`disk`）。
- **档位可自由调节**：每个用户仍可根据自身需要配置 `workspace-write` 或 `full-access`。`full-access` 不会开启 `ProtectHome` 遮蔽普通用户目录，也不会限制访问 `localhost`。
- **单实例兼容**：若主机上未创建 `aumn-agents` 组（或组内无成员），多实例 ACL 检查自动跳过，老部署升级零改动。

## 开通新用户实例

以下命令由系统管理员在 Linux 主机上执行（假设二进制已安装在 `/usr/local/bin/aumn-agent`）：

### 1. 登记（或创建）实例账号

```sh
# 若系统账号 alice 尚不存在，加上 --create-user 自动执行 useradd -m
sudo aumn-agent instance add alice --create-user

# 若系统账号 bob 已存在
sudo aumn-agent instance add bob
```

`instance add` 会自动完成：
1. 创建系统组 `aumn-agents`（若尚不存在）；
2. 校验账号主组不是 `aumn-agents`，且账号不属于 `docker` 等高危提权组；
3. 将账号作为附加组加入 `aumn-agents`；
4. 在该账号家目录上写入并校验 `g:<gid>:---` POSIX ACL；
5. 安装 `/etc/systemd/system/aumn-agent@.service` 模板单元（若该单元已在运行则自动重启以加载新附加组）。

### 2. 初始化实例配置与独立 Telegram Bot

**每个实例必须使用各自独立的 Telegram Bot Token。** 如果两个实例共用同一个 Bot Token，`getUpdates` 长轮询会发生 HTTP 409 冲突并退避告警。

```sh
sudo -u alice -H aumn-agent init
sudo -u alice -H aumn-agent config wizard
```

在向导中为 `alice` 填写独立的模型凭据和 Bot Token。

### 3. 启动服务并完成配对

```sh
sudo systemctl enable --now aumn-agent@alice
```

让 `alice` 在 Telegram 私聊自己的 Bot 发送 `/pair`，随后由管理员或 `alice` 本人在本机执行：

```sh
sudo -u alice -H aumn-agent telegram pair
```

首次配对会自动将该用户的私聊 ID 写入 `channels.telegram.default_chat_id`，确保晨晚简报、定时任务和后台报告始终确定地投递给本人。

### 4. 查看与移除实例

```sh
# 查看所有登记实例的家目录权限、ACL 状态、同类可达性与 systemd 状态
aumn-agent instance list

# 以实例账号运行自检
sudo -u alice -H aumn-agent doctor

# 移除实例登记（停用 systemd 单元、移出隔离组并移除隔离 ACL，保留系统账号与数据）
sudo aumn-agent instance remove alice
```

## 注意事项与边界说明

1. **禁止赋予实例账号 sudo 或高危组权限**：不要给运行 `aumn-agent` 的系统账号配置 `sudo`（尤其 `NOPASSWD`），也不要将其加入 `docker`、`lxd`、`incus`、`libvirt`、`disk` 组，否则启动自检会拒绝启动。
2. **外部收件箱（`aumn-hub`）与日历（`aumn-cal`）**：这两个模块是解耦的外部服务。默认套接字 `/run/aumn-hub/hubd.sock` 和 `/run/aumn-cal/cald.sock` 是单实例路径，`aumn-agent@.service` 模板默认**不挂载** `SupplementaryGroups=aumn-hub aumn-cal`。在为每个用户部署各自独立的 hub/cal 实例前，请保持 `hub.enabled = false` 和 `cal.enabled = false`。
3. **本机回环（`localhost`）服务鉴权**：多实例不隔离本地网络命名空间。如果某个实例在 `127.0.0.1` 上启动了 HTTP MCP 服务、浏览器调试端口（CDP）或其他本地监听端口，必须开启 Token/密钥鉴权或改用位于自身家目录内的 Unix Domain Socket。
4. **文件系统 POSIX ACL 支持**：实例家目录所在的文件系统需要支持 `system.posix_acl_access`（主流 Linux 本地文件系统 ext4、XFS、Btrfs、tmpfs 均原生支持）。若家目录挂载在不支持 POSIX ACL 的网络文件系统（如部分 NFS）上，需要将家目录权限设为 `chmod 700`（此时普通用户也无法进入该家目录）。
5. **实例之间共享文件**：不要通过放宽家目录权限在实例之间共享文件。如需共享，请创建专门的共享目录（例如 `/srv/shared`）并配置独立协作用户组；如需保护家目录之外的某块用户私有数据目录（例如 `/data/alice`），可在该用户的 `agent.toml` 中配置：
   ```toml
   [isolation]
   extra_private_roots = ["/data/alice"]
   ```
6. **二进制统一更新**：标准安装下 `/usr/local/bin/aumn-agent` 由管理员统一维护和更新（`aumn-agent update`），更新后按需执行 `sudo systemctl restart 'aumn-agent@*'`。
