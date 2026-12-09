pub mod acp_coder;
mod agy_acp;
mod gemini_live;
pub mod providers;
pub mod spec;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use rig_agent::AgentBuilder;
use rig_core::completion::OnUnsupported;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::cal_client::CalClient;
use crate::config::{AcpCoderBackend, AgentConfig};
use crate::inbox_client::InboxClient;
use crate::mailbox::{MailboxSender, MainEvent, SubagentOutcome};
use crate::mcp::McpManager;
use crate::memory::MemorySystem;
use crate::skills::{LoadSkillTool, SkillRegistry};
use crate::store::{Store, SubagentTaskRecord, now_ms};
use crate::tools::inspect::InspectedSubagentRun;
use crate::tools::{
    CalendarProposeTool, CalendarQueryTool, InboxContextTool, InboxSearchTool, MemoryReadTool,
    MemorySearchTool, ReadTool, WorkspacePolicy,
};

use self::acp_coder::AcpCoderRunner;
use self::providers::ModelRegistry;
use self::spec::SpecEnricher;

const DEFAULT_WORKER_PROMPT: &str = include_str!("../../config/prompts/worker_calendar.md");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredSubagentCompletion {
    pub task_id: String,
    pub role: String,
    pub title: String,
    pub origin_chat_id: Option<String>,
    pub outcome: SubagentOutcome,
}

impl StoredSubagentCompletion {
    pub(crate) fn delivery_id(&self) -> String {
        format!("outbox_sub_{}", self.task_id)
    }
}

pub struct SubagentRuntime {
    cfg: AgentConfig,
    store: Store,
    inbox: InboxClient,
    cal: CalClient,
    models: ModelRegistry,
    skills: Arc<SkillRegistry>,
    mcp: McpManager,
    memory: Arc<MemorySystem>,
    workspace: Arc<WorkspacePolicy>,
    enricher: SpecEnricher,
    acp_coder: AcpCoderRunner,
    mailbox_tx: MailboxSender,
    active_tokens: Mutex<HashMap<String, CancellationToken>>,
}

impl SubagentRuntime {
    pub fn new(
        cfg: AgentConfig,
        store: Store,
        inbox: InboxClient,
        cal: CalClient,
        models: ModelRegistry,
        mailbox_tx: MailboxSender,
    ) -> Arc<Self> {
        let skills = Arc::new(SkillRegistry::scan(&cfg.skills));
        let enricher = SpecEnricher::new(cfg.style_guide_path.clone(), cfg.timezone.clone())
            .with_skills(Arc::clone(&skills));
        let acp_coder = AcpCoderRunner::with_protected_paths(
            cfg.models.acp_coder.clone(),
            cfg.memory.repo_path.clone(),
            cfg.models.worker.codex_auth_path.clone(),
            cfg.db_path.clone(),
        );
        let mcp = McpManager::new(&cfg.mcp, models.clone());
        let memory = Arc::new(MemorySystem::new(cfg.memory.clone(), store.clone()));
        let workspace = Arc::new(WorkspacePolicy::background(&cfg));
        Arc::new(Self {
            cfg,
            store,
            inbox,
            cal,
            models,
            skills,
            mcp,
            memory,
            workspace,
            enricher,
            acp_coder,
            mailbox_tx,
            active_tokens: Mutex::new(HashMap::new()),
        })
    }

    pub fn skills(&self) -> &Arc<SkillRegistry> {
        &self.skills
    }

    pub(crate) fn mcp(&self) -> &McpManager {
        &self.mcp
    }

    pub fn memory(&self) -> &Arc<MemorySystem> {
        &self.memory
    }

    pub fn dispatch(
        self: &Arc<Self>,
        role: &str,
        title: &str,
        raw_spec: &str,
        tags: &[String],
        repo_path: Option<&str>,
        origin_chat_id: Option<String>,
    ) -> Result<String> {
        let task_id = format!("sub_{}", Uuid::now_v7().simple());
        self.dispatch_once(
            &task_id,
            role,
            title,
            raw_spec,
            tags,
            repo_path,
            origin_chat_id,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn dispatch_once(
        self: &Arc<Self>,
        task_id: &str,
        role: &str,
        title: &str,
        raw_spec: &str,
        tags: &[String],
        repo_path: Option<&str>,
        origin_chat_id: Option<String>,
    ) -> Result<String> {
        ensure!(
            matches!(role, "assistant_worker" | "worker" | "acp_coder" | "coder"),
            "unsupported subagent role: {role}"
        );
        let task_id = task_id.to_owned();
        let enriched_spec = self.enricher.enrich(role, title, raw_spec, tags);

        let record = SubagentTaskRecord {
            task_id: task_id.clone(),
            role: role.to_string(),
            title: title.to_string(),
            spec_prompt: enriched_spec.clone(),
            status: "running".to_string(),
            origin_chat_id: origin_chat_id.clone(),
            result_json: None,
            error_msg: None,
            started_at_ms: now_ms(),
            finished_at_ms: None,
        };
        if !self.store.insert_subagent_task_once(&record)? {
            return Ok(task_id);
        }

        let token = CancellationToken::new();
        {
            let mut active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
            active.insert(task_id.clone(), token.clone());
        }

        let runtime = Arc::clone(self);
        let task_id_bg = task_id.clone();
        let role_bg = role.to_string();
        let title_bg = title.to_string();
        let repo_bg = repo_path.map(ToString::to_string);

        tokio::spawn(async move {
            info!(task_id = %task_id_bg, role = %role_bg, title = %title_bg, "subagent started");

            let result = match role_bg.as_str() {
                "acp_coder" | "coder" => {
                    runtime
                        .run_acp_coder(
                            &task_id_bg,
                            &enriched_spec,
                            repo_bg.as_deref(),
                            token.clone(),
                        )
                        .await
                }
                _ => {
                    runtime
                        .run_assistant_worker(&task_id_bg, &enriched_spec, token.clone())
                        .await
                }
            };
            let outcome = {
                let mut active = runtime
                    .active_tokens
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                active.remove(&task_id_bg);
                match result {
                    _ if token.is_cancelled() => SubagentOutcome::Cancelled,
                    Ok(summary) => SubagentOutcome::Completed {
                        summary,
                        created_proposals: Vec::new(),
                    },
                    Err(err) => SubagentOutcome::Failed {
                        error: format!("{err:#}"),
                    },
                }
            };
            let completion = StoredSubagentCompletion {
                task_id: task_id_bg,
                role: role_bg,
                title: title_bg,
                origin_chat_id,
                outcome,
            };
            // Keep the actual outcome available across transient SQLite failures. The
            // mailbox is only a wakeup after the state and notification commit together.
            let mut backoff = std::time::Duration::from_millis(100);
            loop {
                match runtime.store.finish_subagent_completion(&completion) {
                    Ok(_) => break,
                    Err(err) => {
                        warn!(task_id = %completion.task_id, %err, "could not commit subagent completion");
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(std::time::Duration::from_secs(30));
                    }
                }
            }
            let delivery_id = Some(completion.delivery_id());
            if let Err(err) = runtime
                .mailbox_tx
                .send(MainEvent::SubagentCompleted {
                    delivery_id,
                    task_id: completion.task_id,
                    role: completion.role,
                    title: completion.title,
                    origin_chat_id: completion.origin_chat_id,
                    outcome: completion.outcome,
                })
                .await
            {
                error!(?err, "subagent notification queued for outbox recovery");
            }
        });

        Ok(task_id)
    }

    pub fn cancel(&self, task_id: &str) -> Result<bool> {
        self.cancel_once(task_id, None)
    }

    pub(crate) fn cancel_once(&self, task_id: &str, key: Option<&str>) -> Result<bool> {
        let mut active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
        let cancelled =
            self.store
                .cancel_subagent_once(task_id, active.contains_key(task_id), key)?;
        if cancelled && let Some(token) = active.remove(task_id) {
            token.cancel();
        }
        Ok(cancelled)
    }

    pub fn list_tasks(&self, only_running: bool, limit: usize) -> Result<Vec<SubagentTaskRecord>> {
        self.store.list_subagent_tasks(only_running, limit)
    }

    pub fn inspect_task(&self, task_id: &str) -> Result<InspectedSubagentRun> {
        let task = self
            .store
            .get_subagent_task(task_id)?
            .context("subagent task not found")?;
        let duration_ms = task
            .finished_at_ms
            .unwrap_or_else(now_ms)
            .saturating_sub(task.started_at_ms)
            .max(0);
        Ok(InspectedSubagentRun { task, duration_ms })
    }

    async fn run_assistant_worker(
        &self,
        task_id: &str,
        enriched_spec: &str,
        cancel: CancellationToken,
    ) -> Result<String> {
        let model = self.models.worker_model()?;
        let mut preamble = self
            .cfg
            .read_prompt("worker_calendar.md", DEFAULT_WORKER_PROMPT);
        self.skills
            .append_catalog(&mut preamble, "assistant_worker");
        let max_turns = self.cfg.models.worker.max_tool_turns.max(2);
        let unlock_handle = Arc::new(std::sync::Mutex::new(None));
        struct ClearWorkerUnlockSlot(
            Arc<std::sync::Mutex<Option<rig_agent::tool::server::ToolServerHandle>>>,
        );
        impl Drop for ClearWorkerUnlockSlot {
            fn drop(&mut self) {
                *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
        }
        let mcp_sink = crate::mcp::McpNamespaceUnlockSink::ephemeral(Arc::clone(&unlock_handle));
        let mcp_tools = tokio::select! {
            biased;
            _ = cancel.cancelled() => anyhow::bail!("worker cancelled"),
            tools = self.mcp.dynamic_tools_for_session("assistant_worker", enriched_spec, &[], Some(mcp_sink)) => tools,
        };

        let agent = AgentBuilder::new(model)
            .name(format!("worker-{task_id}"))
            .preamble(preamble)
            .on_unsupported(OnUnsupported::Ignore)
            .default_max_turns(max_turns)
            .tool(InboxSearchTool {
                inbox: self.inbox.clone(),
            })
            .tool(InboxContextTool {
                inbox: self.inbox.clone(),
            })
            .tool(CalendarQueryTool {
                cal: self.cal.clone(),
                timezone: self.cfg.timezone.clone(),
            })
            .tool(CalendarProposeTool {
                cal: self.cal.clone(),
                timezone: self.cfg.timezone.clone(),
                store: self.store.clone(),
                task_id: task_id.to_owned(),
            })
            .tool(ReadTool {
                policy: Arc::clone(&self.workspace),
            })
            .tool(LoadSkillTool {
                registry: Arc::clone(&self.skills),
                caller_role: "assistant_worker",
                unlock_sink: None,
            })
            .tool(MemorySearchTool {
                memory: Arc::clone(&self.memory),
            })
            .tool(MemoryReadTool {
                memory: Arc::clone(&self.memory),
            })
            .dynamic_tools(mcp_tools)
            .build();
        *unlock_handle.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(agent.tool_server_handle().clone());
        let _clear_worker_unlock = ClearWorkerUnlockSlot(unlock_handle);

        let fut = agent.prompt(enriched_spec).max_turns(max_turns).run();

        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                anyhow::bail!("worker cancelled");
            }
            res = fut => res.context("assistant_worker Rig execution failed")?,
        };

        Ok(resp.output().trim().to_string())
    }

    async fn run_acp_coder(
        &self,
        task_id: &str,
        enriched_spec: &str,
        repo_path: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<String> {
        if self.cfg.models.acp_coder.backend == AcpCoderBackend::Agy {
            return self
                .acp_coder
                .execute(task_id, enriched_spec, repo_path, None, cancel)
                .await;
        }
        let temporary_home = tempfile::Builder::new().prefix("aumn-acp-").tempdir()?;
        self.acp_coder
            .check_auxiliary_directory(temporary_home.path())?;
        let isolated_home = self
            .models
            .codex_auth()
            .prepare_ephemeral_codex_home(temporary_home.path())
            .await?;
        self.acp_coder
            .execute(
                task_id,
                enriched_spec,
                repo_path,
                Some(&isolated_home),
                cancel,
            )
            .await
    }
}
