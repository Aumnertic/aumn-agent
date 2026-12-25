use regex::Regex;
use serde::{Deserialize, Serialize};

use super::RiskSeverity;

/// Provider and credential family recognized by `StructuredTokenScanner`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SecretTokenProvider {
    AwsAccessKeyId,
    AwsTempSessionKeyId,
    GcpApiKey,
    GitHubClassicPat,
    GitHubFineGrainedPat,
    GitHubOAuthOrAppToken,
    SlackBotOrUserToken,
    SlackIncomingWebhook,
    TelegramBotToken,
    OpenAiApiKey,
    AnthropicApiKey,
    StripeLiveKey,
    HuggingFaceToken,
    NpmAccessToken,
    SendGridApiKey,
    DatabaseConnectionUri,
    BearerHeaderCredential,
}

impl SecretTokenProvider {
    pub fn default_authorized_hosts(self) -> &'static [&'static str] {
        match self {
            Self::AwsAccessKeyId | Self::AwsTempSessionKeyId => &["*.amazonaws.com"],
            Self::GcpApiKey => &["*.googleapis.com"],
            Self::GitHubClassicPat | Self::GitHubFineGrainedPat | Self::GitHubOAuthOrAppToken => {
                &["api.github.com", "uploads.github.com", "github.com"]
            }
            Self::SlackBotOrUserToken | Self::SlackIncomingWebhook => {
                &["slack.com", "hooks.slack.com", "*.slack.com"]
            }
            Self::TelegramBotToken => &["api.telegram.org"],
            Self::OpenAiApiKey => &["api.openai.com"],
            Self::AnthropicApiKey => &["api.anthropic.com"],
            Self::StripeLiveKey => &["api.stripe.com"],
            Self::HuggingFaceToken => &["huggingface.co", "*.huggingface.co"],
            Self::NpmAccessToken => &["registry.npmjs.org"],
            Self::SendGridApiKey => &["api.sendgrid.com"],
            Self::DatabaseConnectionUri | Self::BearerHeaderCredential => &[],
        }
    }
}

/// Structured API token or connection-string secret span detected in text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SecretTokenHit {
    pub provider: SecretTokenProvider,
    pub severity: RiskSeverity,
    pub start: usize,
    pub end: usize,
    pub secret_value: String,
    pub rule_id: &'static str,
}

struct TokenRule {
    rule_id: &'static str,
    provider: SecretTokenProvider,
    severity: RiskSeverity,
    regex: Regex,
    capture_group: usize,
}

/// Multi-provider API token, bot credential, webhook, and DB password recognizer.
pub struct StructuredTokenScanner {
    rules: Vec<TokenRule>,
}

impl Default for StructuredTokenScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl StructuredTokenScanner {
    pub fn new() -> Self {
        let specs: &[(&'static str, SecretTokenProvider, RiskSeverity, &str, usize)] = &[
            (
                "TOK-AWS-001",
                SecretTokenProvider::AwsAccessKeyId,
                RiskSeverity::Critical,
                r"\b((?:AKIA|ABIA|ACCA|AGPA|AIDA|AIPA|ANPA|ANVA|APKA|AROA|ASCA)[A-Z2-7]{16})\b",
                1,
            ),
            (
                "TOK-AWS-002",
                SecretTokenProvider::AwsTempSessionKeyId,
                RiskSeverity::High,
                r"\b(ASIA[A-Z2-7]{16})\b",
                1,
            ),
            (
                "TOK-GCP-001",
                SecretTokenProvider::GcpApiKey,
                RiskSeverity::High,
                r"\b(AIza[0-9A-Za-z_-]{35})\b",
                1,
            ),
            (
                "TOK-GH-001",
                SecretTokenProvider::GitHubClassicPat,
                RiskSeverity::Critical,
                r"\b(ghp_[A-Za-z0-9]{36,40})\b",
                1,
            ),
            (
                "TOK-GH-002",
                SecretTokenProvider::GitHubFineGrainedPat,
                RiskSeverity::Critical,
                r"\b(github_pat_[A-Za-z0-9]{22}_[A-Za-z0-9]{59})\b",
                1,
            ),
            (
                "TOK-GH-003",
                SecretTokenProvider::GitHubOAuthOrAppToken,
                RiskSeverity::Critical,
                r"\b(gh[ousr]_[A-Za-z0-9]{36,40})\b",
                1,
            ),
            (
                "TOK-SLK-001",
                SecretTokenProvider::SlackBotOrUserToken,
                RiskSeverity::Critical,
                r"\b(xox[baprs]-[0-9]{8,14}-[0-9]{8,14}-[A-Za-z0-9]{18,36})\b",
                1,
            ),
            (
                "TOK-SLK-002",
                SecretTokenProvider::SlackIncomingWebhook,
                RiskSeverity::High,
                r"(https://hooks\.slack\.com/services/T[A-Z0-9]{8,12}/B[A-Z0-9]{8,12}/[A-Za-z0-9]{20,30})",
                1,
            ),
            (
                "TOK-TG-001",
                SecretTokenProvider::TelegramBotToken,
                RiskSeverity::Critical,
                r"\b([0-9]{8,11}:AA[A-Za-z0-9_-]{33})\b",
                1,
            ),
            (
                "TOK-OAI-001",
                SecretTokenProvider::OpenAiApiKey,
                RiskSeverity::Critical,
                r"\b(sk-(?:proj|svcacct|admin)-[A-Za-z0-9_-]{24,180}|sk-[A-Za-z0-9]{20}T3BlbkFJ[A-Za-z0-9]{20})\b",
                1,
            ),
            (
                "TOK-ANT-001",
                SecretTokenProvider::AnthropicApiKey,
                RiskSeverity::Critical,
                r"\b(sk-ant-(?:api03|admin01)-[A-Za-z0-9_-]{32,140})\b",
                1,
            ),
            (
                "TOK-STR-001",
                SecretTokenProvider::StripeLiveKey,
                RiskSeverity::Critical,
                r"\b([sr]k_live_[0-9a-zA-Z]{24,99})\b",
                1,
            ),
            (
                "TOK-HF-001",
                SecretTokenProvider::HuggingFaceToken,
                RiskSeverity::High,
                r"\b(hf_[A-Za-z0-9]{34,42})\b",
                1,
            ),
            (
                "TOK-NPM-001",
                SecretTokenProvider::NpmAccessToken,
                RiskSeverity::Critical,
                r"\b(npm_[A-Za-z0-9]{36})\b",
                1,
            ),
            (
                "TOK-SG-001",
                SecretTokenProvider::SendGridApiKey,
                RiskSeverity::Critical,
                r"\b(SG\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43})\b",
                1,
            ),
            (
                "TOK-DB-001",
                SecretTokenProvider::DatabaseConnectionUri,
                RiskSeverity::Critical,
                r"(?:postgres(?:ql)?|mysql|mariadb|mongodb(?:\+srv)?|redis|rediss|amqp|amqps)://[^:\s/@]+:([^@\s/]{4,128})@[A-Za-z0-9.-]+",
                1,
            ),
        ];

        let rules = specs
            .iter()
            .map(|(rule_id, provider, severity, pat, group)| TokenRule {
                rule_id,
                provider: *provider,
                severity: *severity,
                regex: Regex::new(pat).expect("static token detector regex must compile"),
                capture_group: *group,
            })
            .collect();

        Self { rules }
    }

    pub fn scan(&self, text: &str) -> Vec<SecretTokenHit> {
        let mut hits = Vec::new();
        for rule in &self.rules {
            for caps in rule.regex.captures_iter(text) {
                let Some(m) = caps.get(rule.capture_group) else {
                    continue;
                };
                let val = m.as_str();
                if is_documentation_example_fixture(val) {
                    continue;
                }
                hits.push(SecretTokenHit {
                    provider: rule.provider,
                    severity: rule.severity,
                    start: m.start(),
                    end: m.end(),
                    secret_value: val.to_string(),
                    rule_id: rule.rule_id,
                });
            }
        }
        hits
    }
}

fn is_documentation_example_fixture(secret: &str) -> bool {
    let upper = secret.to_ascii_uppercase();
    upper.contains("EXAMPLE")
        || upper.contains("YOUR_API_KEY")
        || upper.contains("XXXX")
        || upper.contains("000000000000")
        || upper.starts_with("<VAULT_TOKEN:")
}
