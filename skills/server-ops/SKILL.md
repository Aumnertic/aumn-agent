---
name: server-ops
description: 远程或本地主机 systemd 服务、日志与磁盘资源排障流程
allowed_roles: [main, assistant_worker, acp_coder]
---

# 服务器与服务运维排障

当需要排查服务健康、端口连通性、磁盘水位或 systemd 单元状态时，按以下只读优先顺序执行：

1. **本机 / 指定主机基础体检**：
   - 资源：`df -h`、`free -m`、`uptime`
   - 单元与日志：`systemctl status <service> --no-pager`、`journalctl -u <service> -n 100 --no-pager`
   - 若涉及东京主力服务器（`gcp`），**默认一律优先走 Rex CLI（`-S gcp`）**，保持与本地 Rex 客户端同屏可见、会话持久化；仅在 Rex 服务本身异常需底层排障，或其他常规远端 SSH alias 主机时，才使用单条非交互只读命令 `ssh -o BatchMode=yes <host> "..."`，禁止尝试未授权提权或读取密钥文件。
2. **本地 Daemon（aumn-hub / aumn-cal / aumn-agent）核查**：
   - 通过 `curl --unix-socket ...` 检查 `/healthz`，核对 `/run/aumn/` socket 是否存在与权限是否正确。
3. **写操作护栏**：
   - 服务重启（`systemctl restart`）、配置覆盖或清理旧文件属于副作用操作：先定位根因并核对备份/影响面，必要时派 `acp_coder` 修改代码或向用户确认后再动手。
