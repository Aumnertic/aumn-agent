pub mod acp_coder;
pub mod agy_acp;
mod gemini_live;
pub mod providers;
pub mod spec;

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use rig_agent::AgentBuilder;
use rig_core::completion::{Message, OnUnsupported};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, mpsc};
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
use crate::store::{NewWakeupEvent, PRIORITY_WORKER_HANDOFF, Store, SubagentTaskRecord, now_ms};
use crate::tools::inspect::InspectedSubagentRun;
use crate::tools::{
    CalendarProposeTool, CalendarQueryTool, InboxContextTool, InboxSearchTool, MemoryReadTool,
    MemorySearchTool, ReadTool, WorkspacePolicy,
};

use self::acp_coder::AcpCoderRunner;
use self::agy_acp::{
    AsyncPauseHook, InteractiveCommand, InteractiveSessionSnapshot, InteractiveSubagentState,
    InteractiveTurnEntry,
};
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

struct InteractiveSessionHandle {
    snapshot: Arc<Mutex<InteractiveSessionSnapshot>>,
    notify: Arc<Notify>,
    cmd_tx: mpsc::Sender<InteractiveCommand>,
    pause_coord: Arc<InteractivePauseCoord>,
    closed_by_foreground: Arc<std::sync::atomic::AtomicBool>,
}

struct PauseCoordInner {
    active_waiters: usize,
    pause_seq: usize,
    unobserved_pause: Option<(usize, InteractiveSessionSnapshot)>,
}

type PauseEnqueueFn = Box<dyn Fn(usize, &InteractiveSessionSnapshot) + Send + Sync>;

struct InteractivePauseCoord {
    inner: Mutex<PauseCoordInner>,
    enqueue_fn: PauseEnqueueFn,
}

impl InteractivePauseCoord {
    fn new(enqueue_fn: impl Fn(usize, &InteractiveSessionSnapshot) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(PauseCoordInner {
                active_waiters: 0,
                pause_seq: 0,
                unobserved_pause: None,
            }),
            enqueue_fn: Box::new(enqueue_fn),
        })
    }

    fn acquire_waiter(self: &Arc<Self>) -> ForegroundWaiterGuard {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_waiters += 1;
        ForegroundWaiterGuard(Arc::clone(self))
    }

    fn clear_unobserved(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unobserved_pause = None;
    }

    fn record_pause(&self, snap: InteractiveSessionSnapshot) {
        let fire_now = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.pause_seq += 1;
            let seq = guard.pause_seq;
            if guard.active_waiters == 0 {
                Some((seq, snap))
            } else {
                guard.unobserved_pause = Some((seq, snap));
                None
            }
        };
        if let Some((seq, snap)) = fire_now {
            (self.enqueue_fn)(seq, &snap);
        }
    }
}

struct ForegroundWaiterGuard(Arc<InteractivePauseCoord>);

impl Drop for ForegroundWaiterGuard {
    fn drop(&mut self) {
        let pending = {
            let mut guard = self.0.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.active_waiters = guard.active_waiters.saturating_sub(1);
            if guard.active_waiters == 0 {
                guard.unobserved_pause.take()
            } else {
                None
            }
        };
        if let Some((seq, snap)) = pending {
            (self.0.enqueue_fn)(seq, &snap);
        }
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
    interactive_sessions: Mutex<HashMap<String, Arc<InteractiveSessionHandle>>>,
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
            interactive_sessions: Mutex::new(HashMap::new()),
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

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn dispatch_interactive_once(
        self: &Arc<Self>,
        task_id: &str,
        role: &str,
        title: &str,
        raw_spec: &str,
        tags: &[String],
        repo_path: Option<&str>,
        origin_chat_id: Option<String>,
        wait_ms: u64,
    ) -> Result<(String, InteractiveSessionSnapshot)> {
        ensure!(
            matches!(role, "assistant_worker" | "worker" | "acp_coder" | "coder"),
            "unsupported subagent role: {role}"
        );
        let task_id = task_id.to_owned();
        if let Some(existing) = self.interactive_snapshot(&task_id) {
            return Ok((task_id, existing));
        }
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
            let snap = self.interactive_snapshot(&task_id).unwrap_or_else(|| {
                let mut s = InteractiveSessionSnapshot::new("completed", None, None);
                s.state = InteractiveSubagentState::Completed;
                s
            });
            return Ok((task_id, snap));
        }

        let backend_label = match role {
            "acp_coder" | "coder" => match self.cfg.models.acp_coder.backend {
                AcpCoderBackend::Agy => "agy_acp",
                AcpCoderBackend::Codex => "codex_interactive",
            },
            _ => "assistant_worker_interactive",
        };
        let snapshot = Arc::new(Mutex::new(InteractiveSessionSnapshot::new(
            backend_label,
            None,
            None,
        )));
        let notify = Arc::new(Notify::new());
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let closed_by_foreground = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let store_for_pause = self.store.clone();
        let task_for_pause = task_id.clone();
        let title_for_pause = title.to_string();
        let origin_for_pause = origin_chat_id.clone();
        let pause_coord = InteractivePauseCoord::new(move |seq, snap| {
            let (channel, chat_id) = split_origin_target(origin_for_pause.as_deref());
            let summary = match snap.state {
                InteractiveSubagentState::WaitingPermission => {
                    let opts = snap
                        .pending_permission
                        .as_ref()
                        .map(|p| serde_json::to_string(&p.options).unwrap_or_default())
                        .unwrap_or_default();
                    format!(
                        "交互式子代理 `{task_for_pause}`（{title_for_pause}）正在请求操作授权，请通过 `manage_subagents(action=\"respond_permission\", task_id=\"{task_for_pause}\", ...)` 处理。可选选项：{opts}"
                    )
                }
                InteractiveSubagentState::WaitingInput => {
                    let reply = snap.latest_reply.as_deref().unwrap_or("");
                    format!(
                        "交互式子代理 `{task_for_pause}`（{title_for_pause}）已完成第 {} 轮并等待下一步指令：\n{reply}",
                        snap.turns_completed
                    )
                }
                _ => return,
            };
            let _ = store_for_pause.enqueue_wakeup_event(&NewWakeupEvent {
                event_id: format!("sub_pause:{task_for_pause}:{seq}"),
                source_kind: "timer_task".into(),
                priority: PRIORITY_WORKER_HANDOFF,
                channel,
                chat_id,
                coalesce_key: None,
                respect_quiet: false,
                payload_json: serde_json::json!({
                    "title": format!("交互子代理 · {title_for_pause}"),
                    "summary": summary,
                })
                .to_string(),
                debounce_ms: 0,
                max_coalesce_ms: 0,
                available_at_ms: None,
            });
        });
        let waiter_guard = pause_coord.acquire_waiter();

        let handle = Arc::new(InteractiveSessionHandle {
            snapshot: Arc::clone(&snapshot),
            notify: Arc::clone(&notify),
            cmd_tx,
            pause_coord: Arc::clone(&pause_coord),
            closed_by_foreground: Arc::clone(&closed_by_foreground),
        });
        let token = CancellationToken::new();
        {
            let mut active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
            active.insert(task_id.clone(), token.clone());
        }
        {
            let mut sessions = self
                .interactive_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            sessions.insert(task_id.clone(), Arc::clone(&handle));
        }

        let coord_for_hook = Arc::clone(&pause_coord);
        let on_pause: AsyncPauseHook = Arc::new(move |snap: InteractiveSessionSnapshot| {
            coord_for_hook.record_pause(snap);
        });

        let runtime = Arc::clone(self);
        let task_id_bg = task_id.clone();
        let role_bg = role.to_string();
        let title_bg = title.to_string();
        let repo_bg = repo_path.map(ToString::to_string);
        let snap_bg = Arc::clone(&snapshot);
        let notify_bg = Arc::clone(&notify);
        let closed_fg_bg = Arc::clone(&closed_by_foreground);

        tokio::spawn(async move {
            info!(task_id = %task_id_bg, role = %role_bg, title = %title_bg, "interactive subagent started");
            let result = match role_bg.as_str() {
                "acp_coder" | "coder" => {
                    runtime
                        .run_interactive_acp_coder(
                            &task_id_bg,
                            &enriched_spec,
                            repo_bg.as_deref(),
                            Arc::clone(&snap_bg),
                            Arc::clone(&notify_bg),
                            cmd_rx,
                            on_pause,
                            token.clone(),
                        )
                        .await
                }
                _ => {
                    runtime
                        .run_interactive_assistant_worker(
                            &task_id_bg,
                            &enriched_spec,
                            Arc::clone(&snap_bg),
                            Arc::clone(&notify_bg),
                            cmd_rx,
                            on_pause,
                            token.clone(),
                        )
                        .await
                }
            };

            let outcome = {
                runtime
                    .active_tokens
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&task_id_bg);
                runtime
                    .interactive_sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&task_id_bg);
                match result {
                    _ if token.is_cancelled() => {
                        let mut s = snap_bg.lock().unwrap_or_else(|e| e.into_inner());
                        s.state = InteractiveSubagentState::Cancelled;
                        s.pending_permission = None;
                        SubagentOutcome::Cancelled
                    }
                    Ok(summary) => {
                        let mut s = snap_bg.lock().unwrap_or_else(|e| e.into_inner());
                        s.state = InteractiveSubagentState::Completed;
                        s.pending_permission = None;
                        SubagentOutcome::Completed {
                            summary,
                            created_proposals: Vec::new(),
                        }
                    }
                    Err(err) => {
                        let error = format!("{err:#}");
                        let mut s = snap_bg.lock().unwrap_or_else(|e| e.into_inner());
                        s.state = InteractiveSubagentState::Failed;
                        s.pending_permission = None;
                        s.last_error = Some(error.clone());
                        SubagentOutcome::Failed { error }
                    }
                }
            };
            if closed_fg_bg.load(Ordering::SeqCst)
                && let SubagentOutcome::Completed { ref summary, .. } = outcome
            {
                let _ = runtime
                    .store
                    .complete_interactive_subagent_silently(&task_id_bg, summary);
                notify_bg.notify_waiters();
                return;
            }
            notify_bg.notify_waiters();

            let completion = StoredSubagentCompletion {
                task_id: task_id_bg,
                role: role_bg,
                title: title_bg,
                origin_chat_id,
                outcome,
            };
            let mut backoff = Duration::from_millis(100);
            loop {
                match runtime.store.finish_subagent_completion(&completion) {
                    Ok(_) => break,
                    Err(err) => {
                        warn!(task_id = %completion.task_id, %err, "could not commit interactive subagent completion");
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(30));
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
                error!(?err, "interactive subagent notification queued for outbox recovery");
            }
        });

        let snap = wait_for_interactive_settlement(&handle, wait_ms, 0).await;
        drop(waiter_guard);
        Ok((task_id, snap))
    }

    pub fn interactive_snapshot(&self, task_id: &str) -> Option<InteractiveSessionSnapshot> {
        let sessions = self
            .interactive_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        sessions
            .get(task_id)
            .map(|h| h.snapshot.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    pub async fn read_interactive_output(
        &self,
        task_id: &str,
        wait_ms: u64,
    ) -> Result<InteractiveSessionSnapshot> {
        let handle = {
            let sessions = self
                .interactive_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            sessions.get(task_id).cloned()
        };
        if let Some(handle) = handle {
            let prev_turns = handle
                .snapshot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .turns_completed;
            let _guard = handle.pause_coord.acquire_waiter();
            return Ok(wait_for_interactive_settlement(&handle, wait_ms, prev_turns).await);
        }
        let task = self
            .store
            .get_subagent_task(task_id)?
            .ok_or_else(|| anyhow!("subagent task `{task_id}` not found"))?;
        let mut snap = InteractiveSessionSnapshot::new(&task.role, None, None);
        snap.interactive = false;
        snap.state = match task.status.as_str() {
            "completed" => InteractiveSubagentState::Completed,
            "cancelled" => InteractiveSubagentState::Cancelled,
            "failed" => InteractiveSubagentState::Failed,
            _ => InteractiveSubagentState::RunningTurn,
        };
        snap.latest_reply = task.result_json;
        snap.last_error = task.error_msg;
        Ok(snap)
    }

    pub async fn send_interactive_input(
        &self,
        task_id: &str,
        input: &str,
        wait_ms: u64,
        op_key: Option<&str>,
    ) -> Result<InteractiveSessionSnapshot> {
        ensure!(!input.trim().is_empty(), "`input` must not be empty");
        if let Some(key) = op_key
            && let Some(cached) = self.store.tool_result::<InteractiveSessionSnapshot>(key)?
        {
            return Ok(cached);
        }
        let handle = {
            let sessions = self
                .interactive_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            sessions
                .get(task_id)
                .cloned()
                .ok_or_else(|| anyhow!("interactive subagent `{task_id}` is not active"))?
        };
        let _guard = handle.pause_coord.acquire_waiter();
        handle.pause_coord.clear_unobserved();
        let prev_turns = {
            let mut snap = handle.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            ensure!(
                snap.state == InteractiveSubagentState::WaitingInput,
                "interactive subagent `{task_id}` is currently in state `{:?}` (expected `waiting_input`)",
                snap.state
            );
            snap.state = InteractiveSubagentState::RunningTurn;
            snap.turns_completed
        };
        handle
            .cmd_tx
            .send(InteractiveCommand::SendInput {
                prompt: input.to_owned(),
            })
            .await
            .map_err(|_| anyhow!("interactive subagent `{task_id}` session channel closed"))?;
        let updated = wait_for_interactive_settlement(&handle, wait_ms, prev_turns).await;
        drop(_guard);
        if let Some(key) = op_key {
            self.store.upsert_tool_result(key, &updated)?;
        }
        Ok(updated)
    }

    pub async fn respond_interactive_permission(
        &self,
        task_id: &str,
        option_id: Option<String>,
        approve: Option<bool>,
        wait_ms: u64,
        op_key: Option<&str>,
    ) -> Result<InteractiveSessionSnapshot> {
        if let Some(key) = op_key
            && let Some(cached) = self.store.tool_result::<InteractiveSessionSnapshot>(key)?
        {
            return Ok(cached);
        }
        let handle = {
            let sessions = self
                .interactive_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            sessions
                .get(task_id)
                .cloned()
                .ok_or_else(|| anyhow!("interactive subagent `{task_id}` is not active"))?
        };
        let _guard = handle.pause_coord.acquire_waiter();
        let prev_turns = {
            let mut snap = handle.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            ensure!(
                snap.state == InteractiveSubagentState::WaitingPermission,
                "interactive subagent `{task_id}` is not waiting for permission (current state `{:?}`)",
                snap.state
            );
            if let Some(ref perm) = snap.pending_permission {
                if let Some(explicit) = option_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                    && !perm.options.is_empty()
                    && !perm.options.iter().any(|o| o.option_id == explicit)
                {
                    let valid: Vec<&str> =
                        perm.options.iter().map(|o| o.option_id.as_str()).collect();
                    bail!(
                        "unknown ACP permission `option_id` `{explicit}` for `{task_id}`; valid options: {valid:?}"
                    );
                }
                let is_approving = approve == Some(true)
                    || option_id
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|oid| {
                            perm.options
                                .iter()
                                .any(|o| o.option_id == oid && o.kind.starts_with("allow"))
                        });
                if is_approving {
                    self.ensure_permission_params_exclude_protected_paths(
                        &perm.params,
                        snap.workspace.as_deref(),
                    )?;
                }
            }
            snap.state = InteractiveSubagentState::RunningTurn;
            snap.pending_permission = None;
            snap.turns_completed
        };
        handle.pause_coord.clear_unobserved();
        handle
            .cmd_tx
            .send(InteractiveCommand::RespondPermission { option_id, approve })
            .await
            .map_err(|_| anyhow!("interactive subagent `{task_id}` session channel closed"))?;
        let updated = wait_for_interactive_settlement(&handle, wait_ms, prev_turns).await;
        drop(_guard);
        if let Some(key) = op_key {
            self.store.upsert_tool_result(key, &updated)?;
        }
        Ok(updated)
    }

    pub async fn close_interactive(
        &self,
        task_id: &str,
        wait_ms: u64,
        op_key: Option<&str>,
    ) -> Result<InteractiveSessionSnapshot> {
        if let Some(key) = op_key
            && let Some(cached) = self.store.tool_result::<InteractiveSessionSnapshot>(key)?
        {
            return Ok(cached);
        }
        let handle = {
            let sessions = self
                .interactive_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            sessions.get(task_id).cloned()
        };
        let Some(handle) = handle else {
            bail!("interactive subagent `{task_id}` is not active");
        };
        handle.closed_by_foreground.store(true, Ordering::SeqCst);
        let _guard = handle.pause_coord.acquire_waiter();
        handle.pause_coord.clear_unobserved();
        let _ = handle.cmd_tx.send(InteractiveCommand::Close).await;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms.clamp(500, 10_000));
        loop {
            let notified = handle.notify.notified();
            let done = {
                let snap = handle.snapshot.lock().unwrap_or_else(|e| e.into_inner());
                matches!(
                    snap.state,
                    InteractiveSubagentState::Completed
                        | InteractiveSubagentState::Failed
                        | InteractiveSubagentState::Cancelled
                )
            };
            if done || tokio::time::Instant::now() >= deadline {
                break;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                break;
            }
        }
        let final_snap = handle
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if final_snap.state == InteractiveSubagentState::Completed {
            let _ = self.store.complete_interactive_subagent_silently(
                task_id,
                final_snap.latest_reply.as_deref().unwrap_or_default(),
            );
        }
        if let Some(key) = op_key {
            self.store.upsert_tool_result(key, &final_snap)?;
        }
        Ok(final_snap)
    }

    pub fn cancel(&self, task_id: &str) -> Result<bool> {
        self.cancel_once(task_id, None)
    }

    pub(crate) fn cancel_once(&self, task_id: &str, key: Option<&str>) -> Result<bool> {
        let mut active = self.active_tokens.lock().unwrap_or_else(|e| e.into_inner());
        let cancelled =
            self.store
                .cancel_subagent_once(task_id, active.contains_key(task_id), key)?;
        if cancelled {
            if let Some(token) = active.remove(task_id) {
                token.cancel();
            }
            self.interactive_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(task_id);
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
        let agent = self
            .build_assistant_worker_agent(task_id, enriched_spec, &cancel)
            .await?;
        let max_turns = self.cfg.models.worker.max_tool_turns.max(2);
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

    async fn build_assistant_worker_agent(
        &self,
        task_id: &str,
        enriched_spec: &str,
        cancel: &CancellationToken,
    ) -> Result<rig_agent::Agent> {
        let model = self.models.worker_model()?;
        let mut preamble = self
            .cfg
            .read_prompt("worker_calendar.md", DEFAULT_WORKER_PROMPT);
        self.skills
            .append_catalog(&mut preamble, "assistant_worker");
        let max_turns = self.cfg.models.worker.max_tool_turns.max(2);
        let unlock_handle = Arc::new(std::sync::Mutex::new(None));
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
        Ok(agent)
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_interactive_assistant_worker(
        &self,
        task_id: &str,
        enriched_spec: &str,
        snapshot: Arc<Mutex<InteractiveSessionSnapshot>>,
        notify: Arc<Notify>,
        mut cmd_rx: mpsc::Receiver<InteractiveCommand>,
        on_pause: AsyncPauseHook,
        cancel: CancellationToken,
    ) -> Result<String> {
        let agent = self
            .build_assistant_worker_agent(task_id, enriched_spec, &cancel)
            .await?;
        let max_turns = self.cfg.models.worker.max_tool_turns.max(2);
        let mut history: Vec<Message> = Vec::new();
        let mut next_prompt = Some(enriched_spec.to_owned());
        let mut turn_number = 0usize;

        loop {
            if let Some(prompt_text) = next_prompt.take() {
                turn_number += 1;
                {
                    let mut snap = snapshot.lock().unwrap_or_else(|e| e.into_inner());
                    snap.state = InteractiveSubagentState::RunningTurn;
                    snap.current_turn_stream.clear();
                }
                notify.notify_waiters();

                let fut = agent
                    .prompt(&prompt_text)
                    .history(history.clone())
                    .max_turns(max_turns)
                    .run();
                let resp = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => bail!("worker cancelled"),
                    res = fut => res.context("interactive assistant_worker failed")?,
                };
                let reply = resp.output().trim().to_string();
                history.push(Message::user(&prompt_text));
                history.push(Message::assistant(&reply));

                let paused_snap = {
                    let mut snap = snapshot.lock().unwrap_or_else(|e| e.into_inner());
                    snap.turns_completed = turn_number;
                    snap.latest_reply = Some(reply.clone());
                    snap.transcript.push(InteractiveTurnEntry {
                        turn: turn_number,
                        prompt: prompt_text,
                        reply,
                    });
                    snap.state = InteractiveSubagentState::WaitingInput;
                    snap.clone()
                };
                notify.notify_waiters();
                on_pause(paused_snap);
            }

            tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("worker cancelled"),
                cmd_opt = tokio::time::timeout(Duration::from_secs(900), cmd_rx.recv()) => {
                    match cmd_opt {
                        Ok(Some(InteractiveCommand::SendInput { prompt })) => {
                            next_prompt = Some(prompt);
                        }
                        Ok(Some(InteractiveCommand::RespondPermission { .. })) => {}
                        Ok(Some(InteractiveCommand::Close)) | Ok(None) | Err(_) => break,
                    }
                }
            }
        }

        let summary = {
            let mut snap = snapshot.lock().unwrap_or_else(|e| e.into_inner());
            snap.state = InteractiveSubagentState::Completed;
            snap.latest_reply.clone().unwrap_or_default()
        };
        notify.notify_waiters();
        Ok(summary)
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

    #[allow(clippy::too_many_arguments)]
    async fn run_interactive_acp_coder(
        &self,
        task_id: &str,
        enriched_spec: &str,
        repo_path: Option<&str>,
        snapshot: Arc<Mutex<InteractiveSessionSnapshot>>,
        notify: Arc<Notify>,
        cmd_rx: mpsc::Receiver<InteractiveCommand>,
        on_pause: AsyncPauseHook,
        cancel: CancellationToken,
    ) -> Result<String> {
        if self.cfg.models.acp_coder.backend == AcpCoderBackend::Agy {
            return self
                .acp_coder
                .execute_interactive(
                    task_id,
                    enriched_spec,
                    repo_path,
                    None,
                    snapshot,
                    notify,
                    cmd_rx,
                    on_pause,
                    cancel,
                )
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
            .execute_interactive(
                task_id,
                enriched_spec,
                repo_path,
                Some(&isolated_home),
                snapshot,
                notify,
                cmd_rx,
                on_pause,
                cancel,
            )
            .await
    }
    fn ensure_permission_params_exclude_protected_paths(
        &self,
        params: &serde_json::Value,
        workspace: Option<&std::path::Path>,
    ) -> Result<()> {
        use crate::tools::workspace::canonicalize_best_effort;
        let mut protected = vec![
            canonicalize_best_effort(&crate::config::expand_tilde(&self.cfg.memory.repo_path)),
            canonicalize_best_effort(&crate::config::expand_tilde(&self.cfg.db_path)),
            canonicalize_best_effort(&crate::config::expand_tilde(
                &self.cfg.models.worker.codex_auth_path,
            )),
            canonicalize_best_effort(&crate::config::expand_tilde(std::path::Path::new(
                "~/.codex/auth.json",
            ))),
        ];
        for p in crate::config::home::private_config_files() {
            protected.push(canonicalize_best_effort(&p));
        }
        for p in self.workspace.protected_paths() {
            let canon = canonicalize_best_effort(p);
            if !protected.contains(&canon) {
                protected.push(canon);
            }
        }

        fn collect_strings<'a>(val: &'a serde_json::Value, out: &mut Vec<&'a str>) {
            match val {
                serde_json::Value::String(s) => out.push(s.as_str()),
                serde_json::Value::Array(arr) => {
                    for item in arr {
                        collect_strings(item, out);
                    }
                }
                serde_json::Value::Object(map) => {
                    for (k, v) in map {
                        if k == "optionId" || k == "kind" || k == "sessionId" {
                            continue;
                        }
                        collect_strings(v, out);
                    }
                }
                _ => {}
            }
        }

        let mut strings = Vec::new();
        collect_strings(params, &mut strings);
        for raw in strings {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            for prot in &protected {
                let prot_str = prot.to_string_lossy();
                if !prot_str.is_empty() && trimmed.contains(prot_str.as_ref()) {
                    bail!(
                        "cannot approve ACP permission referencing protected agent runtime path `{}`",
                        prot.display()
                    );
                }
            }
            // Also resolve workspace-relative paths (including plain relative names without `/`,
            // `~/`, or `..` that could be symlinks inside `workspace`) against `protected`.
            let looks_like_path = trimmed.starts_with('/')
                || trimmed.starts_with("~/")
                || trimmed.contains("..")
                || (workspace.is_some()
                    && trimmed.len() <= 1024
                    && !trimmed.contains('\n')
                    && !trimmed.contains('\0'));
            if looks_like_path {
                let candidate = crate::config::expand_tilde(std::path::Path::new(trimmed));
                let resolved = match (candidate.is_absolute(), workspace) {
                    (true, _) => canonicalize_best_effort(&candidate),
                    (false, Some(ws)) => canonicalize_best_effort(&ws.join(&candidate)),
                    (false, None) => canonicalize_best_effort(&candidate),
                };
                for prot in &protected {
                    if resolved == *prot || resolved.starts_with(prot) {
                        bail!(
                            "cannot approve ACP permission targeting protected agent runtime path `{}`",
                            prot.display()
                        );
                    }
                }
            }
        }
        Ok(())
    }
}

fn is_interactive_settled(snap: &InteractiveSessionSnapshot, prev_turns: usize) -> bool {
    match snap.state {
        InteractiveSubagentState::WaitingPermission
        | InteractiveSubagentState::Completed
        | InteractiveSubagentState::Failed
        | InteractiveSubagentState::Cancelled => true,
        InteractiveSubagentState::WaitingInput => snap.turns_completed > prev_turns,
        InteractiveSubagentState::RunningTurn => false,
    }
}

async fn wait_for_interactive_settlement(
    handle: &InteractiveSessionHandle,
    wait_ms: u64,
    prev_turns: usize,
) -> InteractiveSessionSnapshot {
    let wait_dur = Duration::from_millis(wait_ms.min(30_000));
    if !wait_dur.is_zero() {
        let deadline = tokio::time::Instant::now() + wait_dur;
        loop {
            let notified = handle.notify.notified();
            {
                let snap = handle.snapshot.lock().unwrap_or_else(|e| e.into_inner());
                if is_interactive_settled(&snap, prev_turns) {
                    handle.pause_coord.clear_unobserved();
                    return snap.clone();
                }
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                break;
            }
        }
    }
    let final_snap = handle
        .snapshot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if is_interactive_settled(&final_snap, prev_turns) {
        handle.pause_coord.clear_unobserved();
    }
    final_snap
}

fn split_origin_target(origin: Option<&str>) -> (Option<String>, Option<String>) {
    match origin.and_then(|s| s.split_once(':')) {
        Some((ch, cid)) if !ch.is_empty() && !cid.is_empty() => {
            (Some(ch.to_owned()), Some(cid.to_owned()))
        }
        _ => (None, origin.map(str::to_owned)),
    }
}
