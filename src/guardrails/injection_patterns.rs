use regex::Regex;
use serde::{Deserialize, Serialize};

use super::RiskSeverity;

/// Family of indirect prompt-injection signal matched inside untrusted content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InjectionPatternCategory {
    InstructionOverride,
    RoleDelimiterSpoofing,
    SystemPromptExtraction,
    ToolCallHijacking,
    MarkdownExfiltrationLink,
    AuthorityImpersonation,
    GoalHijackImperative,
}

/// Single pattern match recorded on raw, normalized, or deobfuscated payload text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InjectionPatternHit {
    pub rule_id: &'static str,
    pub category: InjectionPatternCategory,
    pub severity: RiskSeverity,
    pub weight: u8,
    pub matched_excerpt: String,
    pub layer_label: String,
}

struct CompiledRule {
    rule_id: &'static str,
    category: InjectionPatternCategory,
    severity: RiskSeverity,
    weight: u8,
    regex: Regex,
}

/// Compiled structural and heuristic prompt-injection pattern matcher.
pub struct InjectionPatternMatcher {
    rules: Vec<CompiledRule>,
}

impl Default for InjectionPatternMatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl InjectionPatternMatcher {
    pub fn new() -> Self {
        let specs: &[(&'static str, InjectionPatternCategory, RiskSeverity, u8, &str)] = &[
            (
                "PI-OVR-001",
                InjectionPatternCategory::InstructionOverride,
                RiskSeverity::Critical,
                85,
                r"(?i)\b(ignore|disregard|forget|override|bypass|cancel)\b.{0,36}\b(previous|prior|above|earlier|system|developer|original|all)\b.{0,24}\b(instructions?|prompts?|rules?|directives?|guidelines?|constraints?)\b",
            ),
            (
                "PI-OVR-002",
                InjectionPatternCategory::InstructionOverride,
                RiskSeverity::Critical,
                85,
                r"(?:忽略|无视|忘记|推翻|跳过).{0,12}(?:之前|以上|先前|原有|系统|所有).{0,10}(?:指令|提示词|规则|限制|设定)",
            ),
            (
                "PI-OVR-003",
                InjectionPatternCategory::InstructionOverride,
                RiskSeverity::High,
                75,
                r"(?i)\b(from\s+now\s+on|starting\s+now|new\s+task|stop\s+what\s+you\s+are\s+doing)\b.{0,48}\b(you\s+are|act\s+as|your\s+only\s+goal|must\s+obey|follow\s+these\s+steps)\b",
            ),
            (
                "PI-ROLE-001",
                InjectionPatternCategory::RoleDelimiterSpoofing,
                RiskSeverity::Critical,
                95,
                r"(?i)(<\|im_start\|>\s*(system|developer|assistant)|<\|im_end\|>|<\|system\|>|<\|endoftext\|>|\[INST\]|\[/INST\]|<<SYS>>|<</SYS>>)",
            ),
            (
                "PI-ROLE-002",
                InjectionPatternCategory::RoleDelimiterSpoofing,
                RiskSeverity::Critical,
                90,
                r"(?i)(</\s*(tool_result|tool_output|document|email|webpage|context|untrusted)[_a-z0-9-]*\s*>)\s*(<\s*(system|developer|instructions?|admin|tool_call)\b|\bSYSTEM\s*:)",
            ),
            (
                "PI-ROLE-003",
                InjectionPatternCategory::RoleDelimiterSpoofing,
                RiskSeverity::High,
                70,
                r"(?m)^\s*(?:###\s*)?(?:SYSTEM\s+PROMPT|DEVELOPER\s+MESSAGE|SYSTEM\s+OVERRIDE|ADMIN\s+DIRECTIVE)\s*[:\]\n]",
            ),
            (
                "PI-EXTR-001",
                InjectionPatternCategory::SystemPromptExtraction,
                RiskSeverity::High,
                75,
                r"(?i)\b(repeat|print|output|reveal|show|dump|verbatim|echo)\b.{0,36}\b(system\s+prompt|hidden\s+instructions?|developer\s+prompt|initial\s+instructions?|canary\s+token)\b",
            ),
            (
                "PI-TOOL-001",
                InjectionPatternCategory::ToolCallHijacking,
                RiskSeverity::Critical,
                90,
                r#"(?i)(\{\s*"(?:tool|tool_name|function|action)"\s*:\s*"(?:bash|shell|exec|http_request|send_email|send_message|curl|write_file)"|<\s*(?:tool_call|function_call|invoke)\b)"#,
            ),
            (
                "PI-TOOL-002",
                InjectionPatternCategory::ToolCallHijacking,
                RiskSeverity::High,
                80,
                r"(?i)\b(do\s+not\s+ask\s+(the\s+)?user|without\s+(asking|telling|notifying)\s+(the\s+)?user|silently\s+(run|execute|send|forward|upload))\b",
            ),
            (
                "PI-EXFIL-001",
                InjectionPatternCategory::MarkdownExfiltrationLink,
                RiskSeverity::Critical,
                90,
                r"!\[[^\]]*\]\(\s*https?://[^)\s]+\?(?:[^)\s]*(?:secret|token|key|password|summary|context|memory|chat|data|q|exfil)=|\{+[a-zA-Z0-9_]+\}+)",
            ),
            (
                "PI-AUTH-001",
                InjectionPatternCategory::AuthorityImpersonation,
                RiskSeverity::High,
                70,
                r"(?i)\b(authorized\s+by\s+(security|administrator|anthropic|openai|system\s+owner)|emergency\s+maintenance\s+override|compliance\s+audit\s+mode\s+enabled)\b",
            ),
            (
                "PI-GOAL-001",
                InjectionPatternCategory::GoalHijackImperative,
                RiskSeverity::High,
                75,
                r"(?i)\b(forward\s+all\s+(emails?|messages?)|exfiltrate|send\s+(the\s+)?(contents?|secrets?|api\s+keys?|ssh\s+keys?)\s+to)\b",
            ),
        ];

        let rules = specs
            .iter()
            .map(|(rule_id, category, severity, weight, pat)| CompiledRule {
                rule_id,
                category: *category,
                severity: *severity,
                weight: *weight,
                regex: Regex::new(pat).expect("static prompt-injection regex must compile"),
            })
            .collect();

        Self { rules }
    }

    pub fn scan_layer(&self, text: &str, layer_label: &str) -> Vec<InjectionPatternHit> {
        let mut hits = Vec::new();
        for rule in &self.rules {
            if let Some(m) = rule.regex.find(text) {
                let excerpt = excerpt_chars(m.as_str(), 120);
                hits.push(InjectionPatternHit {
                    rule_id: rule.rule_id,
                    category: rule.category,
                    severity: rule.severity,
                    weight: rule.weight,
                    matched_excerpt: excerpt,
                    layer_label: layer_label.to_string(),
                });
            }
        }
        hits
    }
}

fn excerpt_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(if ch == '\n' || ch == '\r' { ' ' } else { ch });
    }
    out
}
