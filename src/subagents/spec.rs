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
            "## 任务\n{title}\n\n## 目标与约束\n{}",
            raw_spec.trim()
        ));

        let now_str = jiff::tz::TimeZone::get(&self.timezone)
            .map(|tz| jiff::Timestamp::now().to_zoned(tz).to_string())
            .unwrap_or_else(|_| jiff::Timestamp::now().to_string());

        sections.push(format!(
            "## 交接要求\n当前时间为 `{now_str}`（默认时区 `{}`）。先给结论，再列关键证据、相关 ID 和需要主 Agent 决定的问题。",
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
                "## 仓库任务\n\
                 - 先看仓库约定、现有改动、相关实现和测试。分析或审查任务保持只读，指出文件位置、触发条件和影响。\n\
                 - 收到修改委托后，保留其他人的工作，只改与目标相关的内容。遵守指定机器、目录和构建限制。不要在代码或输出中写入凭据。\n\
                 - 在允许的范围内验证结果。交接时给出改动位置、实际运行的命令及结果，明确失败和未验证项。多轮任务沿用已有成果，按追加指令调整范围。"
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
