---
name: cloudflare-ops
description: Cloudflare Pages、Workers 与 DNS 命令行运维流程
allowed_roles: [main, assistant_worker, acp_coder]
---

# Cloudflare 运维与部署

当任务涉及 Cloudflare Pages、Workers、KV 或 DNS 记录查询与发布时，按以下步骤通过 `shell` 执行本地 CLI，避免手写原始 REST 请求：

1. **先做只读检查**：
   - 认证状态：`npx wrangler whoami` 或 `wrangler whoami`（注意不要打印或外泄 token）。
   - 查看项目或 Worker：`wrangler pages project list` / `wrangler deployments list`。
2. **变更前核对环境与目标**：
   - 在目标项目目录中核对 `wrangler.toml` / `wrangler.jsonc` 中的 `name` 与环境配置。
   - 若属于代码仓构建部署，先执行本地构建或类型检查，确认产物目录存在再部署。
3. **执行与回执**：
   - Pages 部署：`wrangler pages deploy <dist_dir> --project-name <project>`
   - Worker 部署：`wrangler deploy`
   - 生产环境 DNS、路由删除或破坏性改动前，先向用户明确目标域名、记录类型与变更内容后再执行；输出中自动剔除任何凭据字样。
