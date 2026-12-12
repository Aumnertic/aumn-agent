use anyhow::Context;
use rig_agent::AgentBuilder;
use rig_core::completion::OnUnsupported;
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::subagents::providers::ModelRegistry;

use super::AgentToolError;

const ADVISOR_PREAMBLE: &str = "\
你是 aumn-agent 主脑背后的强推理技术顾问（Advisor）。\n\
主对话 Agent 会在遇到复杂系统架构权衡、疑难排错或深度逻辑推演时向你咨询，随后消化你的结论并以自身语气回复用户。\n\
要求：\n\
1. 直击本质：给出清晰的因果链条、关键边界条件、方案取舍对比与推荐结论；\n\
2. 严禁寒暄套话与空洞免责声明；\n\
3. 若现有上下文缺少决定性证据，明确指出需补充验证哪几项观测点。";

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct AskAdvisorArgs {
    /// Core architecture, debugging, or deep-reasoning question to consult the advisor model about.
    pub question: String,
    /// Relevant code facts, constraints, error logs, or trade-offs gathered so far.
    #[serde(default)]
    pub context: Option<String>,
    /// Optional focus area (e.g. `"architecture"`, `"root_cause"`, `"tradeoffs"`, `"verification"`).
    #[serde(default)]
    pub focus: Option<String>,
}

#[derive(Clone)]
pub struct AskAdvisorTool {
    pub models: ModelRegistry,
}

impl Tool for AskAdvisorTool {
    const NAME: &'static str = "ask_advisor";
    type Args = AskAdvisorArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Consult a dedicated high-reasoning advisor model (e.g. GPT Astra) on complex architecture trade-offs, \
         tricky root-cause debugging, or deep multi-step deductions. Digest its technical conclusion and reply \
         to the user in your own natural voice."
            .to_string()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        let question = args.question.trim();
        if question.is_empty() {
            return Err(AgentToolError("`question` must not be empty".into()));
        }
        let (route, model, reasoning) = self.models.advisor_model()?;
        let mut builder = AgentBuilder::new(model)
            .name("aumn-advisor")
            .preamble(ADVISOR_PREAMBLE)
            .temperature(route.temperature)
            .on_unsupported(OnUnsupported::Ignore)
            .default_max_turns(1);
        if let Some(reasoning) = reasoning {
            builder = builder.reasoning(reasoning);
        }
        let agent = builder.build();

        let mut prompt = String::new();
        if let Some(focus) = args.focus.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            prompt.push_str(&format!("【推演侧重】{focus}\n\n"));
        }
        if let Some(ctx) = args.context.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            prompt.push_str(&format!("【已知事实与上下文】\n{ctx}\n\n"));
        }
        prompt.push_str(&format!("【咨询问题】\n{question}"));

        let response = agent
            .prompt(prompt)
            .max_turns(1)
            .run()
            .await
            .context("advisor model consultation failed")?;

        Ok(json!({
            "advisor_provider": route.provider,
            "advisor_model": route.model,
            "advice": response.output().trim(),
        }))
    }
}
