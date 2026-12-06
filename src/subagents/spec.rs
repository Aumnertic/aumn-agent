use std::path::PathBuf;
use std::sync::Arc;

use crate::skills::SkillRegistry;

/// Automatically enriches subagent `spec` prompts with aesthetic and engineering guardrails
/// (such as `AUMNERTIC_STYLE.md`) whenever the task involves UI, frontend, or code changes.
#[derive(Clone, Debug)]
pub struct SpecEnricher {
    style_guide_path: Option<PathBuf>,
    timezone: String,
    skills: Arc<SkillRegistry>,
}

impl SpecEnricher {
    pub fn new(style_guide_path: Option<PathBuf>, timezone: impl Into<String>) -> Self {
        Self {
            style_guide_path,
            timezone: timezone.into(),
            skills: Arc::default(),
        }
    }

    pub fn with_skills(mut self, skills: Arc<SkillRegistry>) -> Self {
        self.skills = skills;
        self
    }

    pub fn enrich(&self, role: &str, title: &str, raw_spec: &str, tags: &[String]) -> String {
        let mut sections = Vec::new();
        sections.push(format!(
            "## 任务标题\n{title}\n\n## 核心规格说明书（由主脑编译）\n{}",
            raw_spec.trim()
        ));

        let now_str = jiff::tz::TimeZone::get(&self.timezone)
            .map(|tz| jiff::Timestamp::now().to_zoned(tz).to_string())
            .unwrap_or_else(|_| jiff::Timestamp::now().to_string());

        sections.push(format!(
            "## 全局执行基线\n- 当前系统时间：`{now_str}`（默认时区 `{}`）\n- 输出结论请紧凑列出关键事实、ID 与验证结果，无需客套寒暄。",
            self.timezone
        ));

        if self.needs_style_guardrails(role, title, raw_spec, tags) {
            let mut style_block = String::from(
                "## 视觉与前端工程护栏（强制遵守）\n\
                 - 严禁生成廉价的 AI 蓝紫渐变、大面积荧光高饱和卡片墙或千篇一律的三栏 SaaS 模板。\n\
                 - 优先复用目标仓库已有的设计 Token、字体层级与组件结构；保持充足留白、温润纸面底色与清晰墨色对比。\n\
                 - 同时兼顾桌面宽屏与移动端窄屏阅读顺序，尊重 `prefers-reduced-motion`。",
            );
            if let Some(path) = &self.style_guide_path
                && let Ok(guide) = std::fs::read_to_string(path)
                && !guide.trim().is_empty()
            {
                style_block.push_str("\n\n### 附：Aumnertic 美术与排版基准\n");
                style_block.push_str(guide.trim());
            }
            sections.push(style_block);
        }

        if matches!(role, "acp_coder" | "coder") {
            sections.push(
                "## 仓库编码沙箱守则\n\
                 - 先阅读相关模块与现有测试再动手修改，保持最小侵入性改动。\n\
                 - 改完后务必在沙箱内运行对应的构建/单测/类型检查命令，确认通过后再汇总变更文件与验证结果。\n\
                 - 绝不在代码中硬编码任何密钥、Token 或内网敏感地址。"
                    .to_string(),
            );
            if let Some(index) = self.skills.coder_skill_index() {
                sections.push(index);
            }
        }

        sections.join("\n\n")
    }

    pub fn needs_style_guardrails(
        &self,
        role: &str,
        title: &str,
        spec: &str,
        tags: &[String],
    ) -> bool {
        let tag_hit = tags.iter().any(|t| {
            matches!(
                t.trim().to_ascii_lowercase().as_str(),
                "ui" | "ux" | "frontend" | "css" | "web" | "style" | "blog" | "design" | "page"
            )
        });
        if tag_hit {
            return true;
        }
        let haystack = format!("{role} {title} {spec}").to_ascii_lowercase();
        const KEYWORDS: &[&str] = &[
            "frontend", "css", "tailwind", "html", "react", "vue", "svelte", "页面", "样式",
            "前端", "配色", "排版", "组件", "按钮", "看板", "博客", "首页", "视觉", "ui",
        ];
        KEYWORDS.iter().any(|kw| haystack.contains(kw))
    }
}
