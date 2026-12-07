---
name: blog-publish
description: 个人博客文章撰写、本地预览构建与发布检查清单
allowed_roles: [main, assistant_worker, acp_coder]
---

# 博客撰写与发布

当用户需要起草、修订、构建检查或发布博客文章时，遵循以下流程：

1. **定位仓库与内容目录**：
   - 先用 `read` 或 `shell` 检查博客仓库结构（文章目录、frontmatter 约定、静态构建命令如 `npm run build` / `pnpm build` / `hugo`）。
   - 修改已有仓库或写长篇草稿优先遵循仓库既有的 Markdown/MDX frontmatter 格式（标题、日期、slug、tags、draft 标记）。
2. **构建与链接自检**：
   - 修改完成后务必执行项目的静态构建或校验命令，确认无断链、模板报错或构建失败。
   - 检查输出中是否误带草稿标识（`draft: true`）或绝对本机路径。
3. **发布与回执**：
   - 涉及 Git 提交、推送远端或触发 Cloudflare Pages 部署时，确保工作树无无关脏文件；完成后汇报文章标题、修改文件路径、验证命令结果与线上预览地址。
