use std::time::Duration;

use anyhow::{anyhow, bail, ensure};
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::TavilyConfig;

use super::AgentToolError;

const MAX_SNIPPET_CHARS: usize = 1_600;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct TavilySearchArgs {
    /// Search query for real-time news, external documentation, or factual verification.
    pub query: String,
    /// `"basic"` (fast default) or `"advanced"` (deeper extraction).
    #[serde(default)]
    pub search_depth: Option<String>,
    /// `"general"` (default) or `"news"`.
    #[serde(default)]
    pub topic: Option<String>,
    /// Number of results to return (1..=10).
    #[serde(default)]
    pub max_results: Option<usize>,
    /// Optional recency window in days (used primarily with `topic = "news"`).
    #[serde(default)]
    pub days: Option<u32>,
    /// Optional list of domains to restrict search results to.
    #[serde(default)]
    pub include_domains: Vec<String>,
    /// Optional list of domains to exclude.
    #[serde(default)]
    pub exclude_domains: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct TavilyResponse {
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    results: Vec<TavilyResultItem>,
}

#[derive(Debug, Deserialize)]
struct TavilyResultItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    score: Option<f64>,
    #[serde(default)]
    published_date: Option<String>,
}

#[derive(Clone)]
pub struct TavilySearchTool {
    pub cfg: TavilyConfig,
    http: reqwest::Client,
}

impl TavilySearchTool {
    pub fn new(cfg: TavilyConfig) -> Self {
        let timeout = Duration::from_secs(cfg.timeout_secs.clamp(2, 120));
        let mut builder = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none());
        if reqwest::Url::parse(&cfg.api_base_url)
            .ok()
            .is_some_and(|u| matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")))
        {
            builder = builder.no_proxy();
        }
        let http = builder.build().unwrap_or_default();
        Self { cfg, http }
    }
}

fn sanitize_tavily_error(err: reqwest::Error, api_key: &str) -> anyhow::Error {
    let mut msg = err.without_url().to_string();
    if !api_key.is_empty() {
        msg = msg.replace(api_key, "<REDACTED_TAVILY_KEY>");
    }
    anyhow!("Tavily search transport error: {msg}")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}…", &s[..idx]),
        None => s.to_owned(),
    }
}

impl Tool for TavilySearchTool {
    const NAME: &'static str = "web_search";
    type Args = TavilySearchArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Search the live web via Tavily for up-to-date facts, announcements, technical docs, and external sources."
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
        self.execute(args).await.map_err(AgentToolError::from)
    }
}

impl TavilySearchTool {
    async fn execute(&self, args: TavilySearchArgs) -> anyhow::Result<Value> {
        ensure!(self.cfg.enabled, "Tavily web_search is disabled in configuration");
        let query = args.query.trim();
        ensure!(!query.is_empty(), "`query` must not be empty");
        let api_key = self
            .cfg
            .resolved_api_key()
            .ok_or_else(|| anyhow!("missing Tavily API key: set TAVILY_API_KEY in secrets.env"))?;

        let depth = match args.search_depth.as_deref().map(str::trim) {
            Some("advanced") => "advanced",
            _ => "basic",
        };
        let topic = match args.topic.as_deref().map(str::trim) {
            Some("news") => "news",
            _ => "general",
        };
        let max_results = args
            .max_results
            .unwrap_or(self.cfg.max_results)
            .clamp(1, 10);

        let mut payload = json!({
            "query": query,
            "search_depth": depth,
            "topic": topic,
            "max_results": max_results,
            "include_answer": true,
        });
        if let Some(days) = args.days {
            payload["days"] = json!(days.max(1));
        }
        if !args.include_domains.is_empty() {
            payload["include_domains"] = json!(args.include_domains);
        }
        if !args.exclude_domains.is_empty() {
            payload["exclude_domains"] = json!(args.exclude_domains);
        }

        let endpoint = format!("{}/search", self.cfg.api_base_url.trim_end_matches('/'));
        let mut resp = self
            .http
            .post(&endpoint)
            .bearer_auth(&api_key)
            .json(&payload)
            .send()
            .await
            .map_err(|e| sanitize_tavily_error(e, &api_key))?;

        let status = resp.status();
        let mut body = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| sanitize_tavily_error(e, &api_key))?
        {
            if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                bail!("Tavily response exceeded {} KiB limit", MAX_RESPONSE_BYTES / 1024);
            }
            body.extend_from_slice(&chunk);
        }

        if !status.is_success() {
            bail!("Tavily search failed with HTTP {}", status.as_u16());
        }

        let parsed: TavilyResponse = serde_json::from_slice(&body)
            .map_err(|_| anyhow!("Tavily returned malformed JSON response"))?;

        let results: Vec<Value> = parsed
            .results
            .into_iter()
            .take(max_results)
            .map(|item| {
                json!({
                    "title": item.title,
                    "url": item.url,
                    "content": truncate_chars(item.content.trim(), MAX_SNIPPET_CHARS),
                    "score": item.score,
                    "published_date": item.published_date,
                })
            })
            .collect();

        Ok(json!({
            "query": query,
            "answer": parsed.answer.map(|a| truncate_chars(a.trim(), MAX_SNIPPET_CHARS)),
            "count": results.len(),
            "results": results,
        }))
    }
}
