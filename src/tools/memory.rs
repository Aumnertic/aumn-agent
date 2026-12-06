use std::sync::Arc;

use anyhow::Context;
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::memory::indexer::{SearchHit, SearchScope};
use crate::memory::{MemoryReadResult, MemorySystem};

use super::AgentToolError;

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
