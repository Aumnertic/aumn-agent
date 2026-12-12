# Linux x86_64 发布

## 获取稳定版本

在 [Releases](https://github.com/Aumnertic/aumn-agent/releases/latest) 下载 Linux x86-64 二进制和同名 `.sha256` 校验文件。验证步骤见下文。源码安装与初始配置见[快速开始](README.md)。

标准安装可通过 `aumn-agent update --check` 检查新版本。更新命令要求管理员权限，目标为 `/usr/local/bin/aumn-agent`。替换后需要单独重启服务。当前分支的更新器支持匿名访问，显式设置 `AUMN_AGENT_UPDATE_TOKEN` 时才向 GitHub API 发送认证头。`v0.4.1` 发布包仍要求该变量。

## 下载 CI 构建

`Linux musl release` 在 PR 的合并结果上构建 `x86_64-unknown-linux-musl` release。合并工作流后，也可在 GitHub 的 **Actions → Linux musl release → Run workflow** 选择要构建的 ref。成功后从运行详情的 **Artifacts** 下载 `aumn-agent-x86_64-unknown-linux-musl-<run_attempt>`，保留期为 14 天。PR 和手动构建只具有 `contents: read` 权限。

构建使用 `ubuntu-24.04`、Rust `1.100.1`、校验过 SHA-256 的 Zig `0.17.1` 和 `Cargo.lock`。各 Action 固定到完整提交 SHA。CI 沿用 `publish.sh` 的 `deploy/zig-musl-cc` 和 `rust-lld`，用 `file` 和 `readelf` 检查待上传字节为静态 x86-64 ELF，且没有动态解释器及共享库依赖。CI 还会执行 `--help`，并比对 `--version`、`Cargo.toml` 和 `Cargo.lock` 中的包版本。

## 发布到 GitHub Release

1. 在仓库设置中启用覆盖 `v*` 的 tag ruleset。使用 **Restrict creations** 将创建权限限定于发布维护者，并限制更新和删除。工作流要求 tag 受保护，信任边界取决于 ruleset 的创建权限设置。 [GitHub tag ruleset 设置](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/creating-rulesets-for-a-repository)
2. 确认待发布提交已进入 `main`。正式 tag 使用 `vMAJOR.MINOR.PATCH`，各段只接受十进制且无多余前导零，版本必须与 Cargo 和待上传二进制一致。使用尚未发布且高于当前稳定版的版本号。
3. 经发布授权后，由维护者推送指向该提交的新 tag。发布 job 使用 `contents: write` 下载同一次构建的产物，复核校验文件和远端 tag 指向，并创建草稿。上传完成后从 Release API 读取草稿，核对恰好两个资产已上传，ID 均为互异的正整数，`size` 和 `sha256:` 格式的 `digest` 均与本地文件一致。再次确认远端 tag 仍指向构建提交后，才公开发布。 [GitHub Release API](https://docs.github.com/en/rest/releases/releases#update-a-release) · [资产元数据](https://docs.github.com/en/rest/releases/assets#get-a-release-asset)
4. 仓库内的发布 job 串行执行。候选版本高于所有已发布的稳定版本时显式设置 `make_latest=true`，首个稳定版本也设为 latest。补发旧版设置 `make_latest=false`。比较按版本各段的数值进行，例如 `v0.3.10` 大于 `v0.3.9`。GitHub 默认只保留一个等待中的 job，被替换的 job 可从其 Actions 运行重跑。 [GitHub 并发设置](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/control-workflow-concurrency)
5. 同一 tag 已有 Release 或草稿时，发布 job 会停止。正式 Release 与资产按不可变处理，同版修复应切更高版本。中断留下草稿时，维护者核对该草稿及资产后，再决定是否清理草稿并重跑发布 job。

## 资产与校验

- `aumn-agent-x86_64-unknown-linux-musl` 是最大 256 MiB 的原始 ELF 文件。
- `aumn-agent-x86_64-unknown-linux-musl.sha256` 是 GNU `sha256sum` 格式，单行包含 64 个小写十六进制字符、两个 ASCII 空格、二进制文件名和一个末尾换行。

在 Linux x86_64 上将两个文件放在同一目录，校验后赋予执行权限。

```bash
sha256sum --check --strict aumn-agent-x86_64-unknown-linux-musl.sha256
chmod +x aumn-agent-x86_64-unknown-linux-musl
./aumn-agent-x86_64-unknown-linux-musl --version
```

东京部署继续由维护者在 Mac 上运行 `./publish.sh`，通过 Rex 安装本机构建的二进制。部署与服务操作见 [东京部署约定](DESIGN.md#6-东京-tokyo-独立部署约定)。
