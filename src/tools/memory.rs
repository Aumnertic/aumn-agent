use std::sync::Arc;

use anyhow::{Context, bail};
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::memory::indexer::{SearchHit, SearchScope};
use crate::memory::{MemoryReadResult, MemorySystem};

use super::AgentToolError;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MemoryArgs {
    /// Operation: "search" or "read".
    pub op: String,
    #[serde(default)]
    pub query: Option<String>,
    /// Scope for search: all, daily, people, projects or core.
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    /// Relative Markdown path inside the memory repo for "read".
    #[serde(default)]
    pub rel_path: Option<String>,
    #[serde(default)]
    pub start_line: Option<usize>,
    #[serde(default)]
    pub end_line: Option<usize>,
}

#[derive(Clone)]
pub struct MemoryTool {
    pub memory: Arc<MemorySystem>,
}

impl Tool for MemoryTool {
    const NAME: &'static str = "memory";
    type Args = MemoryArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Read-only long-term Markdown memory tool. Operations: search (query/scope/limit) and read (rel_path/start_line/end_line)."
            .into()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        let memory = Arc::clone(&self.memory);
        Ok(tokio::task::spawn_blocking(move || match args.op.as_str() {
            "search" => {
                let query = args.query.as_deref().context("query is required for search")?;
                let scope = SearchScope::parse(args.scope.as_deref().unwrap_or("all"))?;
                let hits = memory.indexer.search(query, scope, args.limit)?;
                Ok::<_, anyhow::Error>(serde_json::to_value(hits)?)
            }
            "read" => {
                let rel_path = args
                    .rel_path
                    .as_deref()
                    .context("rel_path is required for read")?;
                let slice = memory
                    .repo
                    .read_lines(rel_path, args.start_line, args.end_line)?;
                Ok(serde_json::to_value(slice)?)
            }
            other => bail!("unsupported memory op `{other}`"),
        })
        .await
        .context("memory tool failed")??)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MemorySearchArgs {
    pub query: String,
    /// Scope: all, daily, people, projects or core.
    pub scope: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Clone)]
pub struct MemorySearchTool {
    pub memory: Arc<MemorySystem>,
}

impl Tool for MemorySearchTool {
    const NAME: &'static str = "memory_search";
    type Args = MemorySearchArgs;
    type Output = Vec<SearchHit>;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Search the local Markdown memory for relevant snippets. Group clues marked 待核实 require confirmation.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        let memory = Arc::clone(&self.memory);
        Ok(tokio::task::spawn_blocking(move || {
            let scope = SearchScope::parse(args.scope.as_deref().unwrap_or("all"))?;
            memory.indexer.search(&args.query, scope, args.limit)
        })
        .await
        .context("memory search task failed")??)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MemoryReadArgs {
    pub rel_path: String,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
}

#[derive(Clone)]
pub struct MemoryReadTool {
    pub memory: Arc<MemorySystem>,
}

impl Tool for MemoryReadTool {
    const NAME: &'static str = "memory_read";
    type Args = MemoryReadArgs;
    type Output = MemoryReadResult;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Read up to 200 lines of a Markdown file from the local memory repository.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        let memory = Arc::clone(&self.memory);
        Ok(tokio::task::spawn_blocking(move || {
            memory
                .repo
                .read_lines(&args.rel_path, args.start_line, args.end_line)
        })
        .await
        .context("memory reader task failed")??)
    }
}
