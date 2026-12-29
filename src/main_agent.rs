mod chat_commands;
mod cron;
mod history;
mod models;
mod schedule;
mod turn;

use std::collections::{HashMap, VecDeque, hash_map::Entry};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use futures::{StreamExt, stream::FuturesUnordered};
use rig_agent::AgentBuilder;
use rig_agent::completion::PromptError;
use rig_core::completion::{OnUnsupported, Reasoning};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::{error, warn};

use crate::cal_client::CalClient;
use crate::channels::controls::{
    handle_control_command, is_local_command, private_command, resolve_session_reasoning,
    split_command,
};
use crate::channels::{CardRouter, Channel, ChannelRegistry};
use crate::config::AgentConfig;
use crate::hooks::{HookRunner, WorkerHandoffPayload};
use crate::inbox_client::{InboxClient, http_status};
use crate::mailbox::{
    MailboxSender, MainEvent, MainMailbox, PatrolEscalationPayload, SubagentOutcome,
    wrap_untrusted_background_data,
};
use crate::skills::{LoadSkillTool, SkillUnlockSink};
use crate::store::{
    BriefingReceipt, CompletedChatTurn, NewWakeupEvent, OUTBOX_SCHED_PREFIX,
    OutboundDeliveryRecord, OutboxClaimOutcome, PendingReschedule,
    STOPPED_CALENDAR_OUTBOX_PREFIX, Store, now_ms,
};
use crate::subagents::providers::ModelRegistry;
use crate::subagents::{StoredSubagentCompletion, SubagentRuntime};
use crate::tools::{
    AskAdvisorTool, BrowserTool, CalTool, CalendarQuickActTool, DispatchSubagentTool, EditTool,
    InboxTool, ManageHooksTool, ManageSubagentsTool, MemoryTool, PtyManager, PtyTool, ReadTool,
    ScheduleTool, ShellTool, TavilySearchTool, TrackingTool, WorkspacePolicy, WriteTool,
    format_ms_in_tz,
};

use self::models::{ModelsUnavailable, PrimaryAvailability, TurnModels};

#[derive(Debug, thiserror::Error)]
#[error("outbox delivery `{delivery_id}` is leased until {until_ms}")]
pub(crate) struct OutboxLeaseBusyError {
    pub delivery_id: String,
    pub until_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredPatrolEscalation {
    pub run_id: String,
    pub trigger_kind: String,
    pub payload: PatrolEscalationPayload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectChatOutcome {
    Handled,
    RerouteToAgentLane,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredChatReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) channel: Option<String>,
    pub chat_id: Option<String>,
    pub text: String,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        alias = "telegram_messages"
    )]
    pub(crate) messages: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tracked_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) briefing: Option<BriefingReceipt>,
    #[serde(default)]
    pub(crate) reschedule_prompt: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stopped_calendar_update: Option<i64>,
}

impl StoredChatReply {
    pub(crate) fn into_outbox(self, id: String) -> Result<OutboundDeliveryRecord> {
        Ok(OutboundDeliveryRecord::pending(
            id,
            "chat_reply",
            serde_json::to_string(&self)?,
        ))
    }
}

// Keep dependent commands and replies ordered within a chat while allowing
// non-Agent local commands (`DirectControl`), reminder lookups, and background
// notifications to execute without waiting behind an in-flight Agent turn.
#[derive(Clone, Eq, Hash, PartialEq)]
enum MailboxLane {
    Chat(String, String),
    DirectControl(String, String),
    Reminders,
    Notifications,
    StoppedCalendar,
}

impl MailboxLane {
    fn for_event(store: &Store, event: &MainEvent) -> Self {
        match event {
            MainEvent::UserChat {
                channel,
                chat_id,
                text,
                inbound_update_id,
                ..
            } => {
                if store.is_direct_inbound_chat_event(channel, chat_id, text, *inbound_update_id) {
                    Self::DirectControl(channel.clone(), chat_id.clone())
                } else {
                    Self::Chat(channel.clone(), chat_id.clone())
                }
            }
            MainEvent::ReminderDue { .. } | MainEvent::CalReminderDue { .. } => Self::Reminders,
            MainEvent::OutboxReady { delivery_id }
                if delivery_id.starts_with(STOPPED_CALENDAR_OUTBOX_PREFIX) =>
            {
                Self::StoppedCalendar
            }
            _ => Self::Notifications,
        }
    }
}

pub struct MainAgent {
    cfg: AgentConfig,
    store: Store,
    inbox: InboxClient,
    cal: CalClient,
    models: ModelRegistry,
    primary_availability: PrimaryAvailability,
    alias_availability: HashMap<String, PrimaryAvailability>,
    subagents: Arc<SubagentRuntime>,
    channels: ChannelRegistry,
    card_router: Arc<CardRouter>,
    hook_runner: Arc<HookRunner>,
    pty_manager: Arc<PtyManager>,
    reminder_delivery_lock: tokio::sync::Mutex<()>,
}

fn default_hook_state_dir(cfg: &AgentConfig) -> PathBuf {
    let data = crate::config::home::agent_home().join("data");
    let default_hooks = data.join("hooks");
    let default_db = data.join("agent.db");
    if cfg.hooks.state_dir != default_hooks || cfg.db_path == default_db {
        return cfg.hooks.state_dir.clone();
    }
    if let Some(parent) = cfg
        .db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty() && *p != Path::new("."))
    {
        return parent.join("hooks");
    }
    std::env::temp_dir().join(format!("aumn-hooks-{}", uuid::Uuid::now_v7().simple()))
}

impl MainAgent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: AgentConfig,
        store: Store,
        inbox: InboxClient,
        cal: CalClient,
        models: ModelRegistry,
        subagents: Arc<SubagentRuntime>,
        channel: Arc<dyn Channel>,
        card_router: Arc<CardRouter>,
    ) -> Self {
        Self::with_channels(
            cfg,
            store,
            inbox,
            cal,
            models,
            subagents,
            ChannelRegistry::new(channel),
            card_router,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_channels(
        cfg: AgentConfig,
        store: Store,
        inbox: InboxClient,
        cal: CalClient,
        models: ModelRegistry,
        subagents: Arc<SubagentRuntime>,
        channels: ChannelRegistry,
        card_router: Arc<CardRouter>,
    ) -> Self {
        let workspace = Arc::new(WorkspacePolicy::background(&cfg));
        let mut hook_cfg = cfg.clone();
        hook_cfg.hooks.state_dir = default_hook_state_dir(&cfg);
        let hook_runner = HookRunner::new(
            hook_cfg,
            store.clone(),
            inbox.clone(),
            cal.clone(),
            models.clone(),
            Arc::clone(subagents.skills()),
            Arc::clone(subagents.memory()),
            Arc::clone(&workspace),
        )
        .expect("initialize fallback HookRunner");
        let alias_availability = models
            .foreground_aliases()
            .map(|alias| (alias.to_string(), PrimaryAvailability::default()))
            .collect();
        let pty_manager = Arc::new(PtyManager::new(
            cfg.workspace.max_pty_sessions,
            Duration::from_secs(cfg.workspace.pty_idle_timeout_secs),
        ));
        Self {
            cfg,
            store,
            inbox,
            cal,
            models,
            primary_availability: PrimaryAvailability::default(),
            alias_availability,
            subagents,
            channels,
            card_router,
            hook_runner,
            pty_manager,
            reminder_delivery_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn with_hook_runner(mut self, hook_runner: Arc<HookRunner>) -> Self {
        self.hook_runner = hook_runner;
        self
    }

    pub(crate) fn models_ref(&self) -> &ModelRegistry {
        &self.models
    }

    pub(crate) fn inbox_ref(&self) -> &InboxClient {
        &self.inbox
    }

    pub(crate) fn cal_ref(&self) -> &CalClient {
        &self.cal
    }

    pub(crate) fn memory_ref(&self) -> &Arc<crate::memory::MemorySystem> {
        self.subagents.memory()
    }

    pub(crate) fn mcp_ref(&self) -> &crate::mcp::McpManager {
        self.subagents.mcp()
    }

    pub(crate) fn resolve_default_proactive_destination(&self) -> (Option<String>, Option<String>) {
        if !self.channels.any_enabled() {
            return (None, None);
        }
        let primary = self.channels.primary();
        if !primary.is_enabled() {
            return (None, None);
        }
        (
            Some(primary.name().to_string()),
            primary.default_chat_id(),
        )
    }

    pub(crate) fn channels_ref(&self) -> &ChannelRegistry {
        &self.channels
    }

    /// Queue a bounded snapshot for the running mailbox consumer.
    pub async fn recover_pending_outbox(&self, mailbox_tx: &MailboxSender) -> Result<usize> {
        if !self.channels.any_enabled() {
            return Ok(0);
        }
        let through = self.store.outbox_high_water()?;
        let mut after = 0;
        let mut count = 0;
        loop {
            let page = self.store.pending_outbox_page(after, through)?;
            if page.is_empty() {
                return Ok(count);
            }
            for (rowid, delivery_id) in page {
                mailbox_tx
                    .send(MainEvent::OutboxReady { delivery_id })
                    .await?;
                after = rowid;
                count += 1;
            }
        }
    }

    pub fn spawn_outbox_recovery(
        self: &Arc<Self>,
        mailbox_tx: MailboxSender,
        shutdown: CancellationToken,
    ) {
        let main = Arc::clone(self);
        tokio::spawn(async move {
            // Kick off an immediate recovery check on startup before the first 10s tick.
            if main.channels.any_enabled()
                && let Err(err) = main.recover_pending_outbox(&mailbox_tx).await
            {
                warn!(%err, "could not queue pending outbound deliveries on startup");
            }
            let mut tick = tokio::time::interval(Duration::from_secs(10));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return,
                    _ = tick.tick() => {}
                }
                if !main.channels.any_enabled() {
                    continue;
                }
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return,
                    result = main.recover_pending_outbox(&mailbox_tx) => {
                        if let Err(err) = result {
                            warn!(%err, "could not queue pending outbound deliveries");
                        }
                    }
                }
            }
        });
    }

    pub async fn run_serial_loop(
        &self,
        mut mailbox: MainMailbox,
        shutdown: CancellationToken,
    ) -> Result<()> {
        let mut waiting: HashMap<MailboxLane, VecDeque<MainEvent>> = HashMap::new();
        let mut running = FuturesUnordered::new();
        let capacity = mailbox.capacity().max(2);
        let mut outstanding = 0usize;
        let mut open = true;
        while open || outstanding > 0 {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                Some(done) = running.next(), if !running.is_empty() => {
                    let (lane, rerouted): (MailboxLane, Option<(MailboxLane, MainEvent)>) = done;
                    if let Some((chat_lane, rerouted_event)) = rerouted {
                        match waiting.entry(chat_lane.clone()) {
                            Entry::Occupied(mut entry) => entry.get_mut().push_back(rerouted_event),
                            Entry::Vacant(entry) => {
                                entry.insert(VecDeque::new());
                                running.push(self.handle_in_lane(chat_lane, rerouted_event));
                            }
                        }
                    } else {
                        outstanding -= 1;
                    }
                    if let Some(event) = waiting.get_mut(&lane).and_then(VecDeque::pop_front) {
                        running.push(self.handle_in_lane(lane, event));
                    } else {
                        waiting.remove(&lane);
                    }
                }
                event = mailbox.recv(), if open && outstanding < capacity => {
                    let Some(event) = event else { open = false; continue; };
                    outstanding += 1;
                    let lane = MailboxLane::for_event(&self.store, &event);
                    match waiting.entry(lane.clone()) {
                        Entry::Occupied(mut entry) => entry.get_mut().push_back(event),
                        Entry::Vacant(entry) => {
                            entry.insert(VecDeque::new());
                            running.push(self.handle_in_lane(lane, event));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn handle_in_lane(
        &self,
        lane: MailboxLane,
        event: MainEvent,
    ) -> (MailboxLane, Option<(MailboxLane, MainEvent)>) {
        if let MailboxLane::DirectControl(_, _) = &lane
            && let MainEvent::UserChat {
                channel,
                chat_id,
                user_id,
                text,
                inbound_update_id,
            } = event
        {
            let outcome = self
                .handle_direct_user_chat(
                    channel.clone(),
                    chat_id.clone(),
                    user_id.clone(),
                    text.clone(),
                    inbound_update_id,
                )
                .await;
            let rerouted = match outcome {
                Ok(DirectChatOutcome::Handled) => None,
                Ok(DirectChatOutcome::RerouteToAgentLane) => Some((
                    MailboxLane::Chat(channel.clone(), chat_id.clone()),
                    MainEvent::UserChat {
                        channel,
                        chat_id,
                        user_id,
                        text,
                        inbound_update_id,
                    },
                )),
                Err(err) => {
                    error!(?err, "MainAgent failed handling direct control event");
                    self.backoff_pending_inbound_on_error(&channel, inbound_update_id);
                    None
                }
            };
            self.store.notify_inbound_progress();
            return (lane, rerouted);
        }

        let err_inbound = match &event {
            MainEvent::UserChat {
                channel,
                inbound_update_id,
                ..
            } => Some((channel.clone(), *inbound_update_id)),
            _ => None,
        };
        if let Err(err) = self.handle_event(event).await {
            error!(?err, "MainAgent failed handling mailbox event");
            if let Some((ref ch, uid)) = err_inbound {
                self.backoff_pending_inbound_on_error(ch, uid);
            }
        }
        if err_inbound.is_some() {
            self.store.notify_inbound_progress();
        }
        (lane, None)
    }

    fn backoff_pending_inbound_on_error(&self, channel: &str, inbound_update_id: Option<i64>) {
        if let Some(uid) = inbound_update_id
            && self
                .store
                .is_inbound_update_pending_and_claimed(channel, uid)
                .unwrap_or(false)
        {
            let _ = self.store.fail_inbound_attempt(channel, uid, 6);
        }
    }

    pub(crate) async fn handle_direct_user_chat(
        &self,
        channel: String,
        chat_id: String,
        user_id: String,
        text: String,
        inbound_update_id: Option<i64>,
    ) -> Result<DirectChatOutcome> {
        if let Some(uid) = inbound_update_id {
            if self.store.inbound_update_status(&channel, uid)?.as_deref() == Some("done") {
                let outbox_id = format!("outbox_reply_{channel}_{uid}");
                if self.store.is_outbox_pending(&outbox_id)? {
                    self.deliver_outbox(&outbox_id).await?;
                }
                return Ok(DirectChatOutcome::Handled);
            }
            if !self.store.is_next_chat_update(&channel, &chat_id, uid)? {
                self.store.release_inbound_update_claim(&channel, uid)?;
                return Ok(DirectChatOutcome::Handled);
            }
        }
        let ch = self.channels.resolve(Some(&channel));
        if !ch.is_user_authorized(&user_id)? {
            warn!(
                channel = %channel,
                user_id = %user_id,
                chat_id = %chat_id,
                "dropping direct UserChat from unauthorized or revoked user"
            );
            if let Some(uid) = inbound_update_id {
                self.store
                    .mark_inbound_update_status(&channel, uid, "failed")?;
            }
            return Ok(DirectChatOutcome::Handled);
        }
        let has_media = channel == "telegram"
            && inbound_update_id
                .map(|id| self.store.has_telegram_files(id))
                .transpose()?
                .unwrap_or(false);
        let (name, args) = split_command(&text);
        let control = if let Some(spec) = private_command(name) {
            let verified = match inbound_update_id {
                Some(id) if channel == "telegram" && ch.name() == "telegram" => self
                    .store
                    .is_private_telegram_command(id, &chat_id, &user_id, &text)?,
                _ => false,
            };
            if !verified {
                if let Some(id) = inbound_update_id {
                    self.store
                        .mark_inbound_update_status(&channel, id, "failed")?;
                }
                return Ok(DirectChatOutcome::Handled);
            }
            Some(
                self.handle_telegram_command(&chat_id, spec, args, inbound_update_id)
                    .await,
            )
        } else if !has_media && is_local_command(name) {
            Some(handle_control_command(
                &self.store,
                &self.models,
                self.subagents.skills(),
                &channel,
                &chat_id,
                &text,
                inbound_update_id,
            ))
        } else {
            None
        };
        if let Some(result) = control {
            let did = match result {
                Ok(did) => did,
                Err(err) => {
                    if let Some(id) = inbound_update_id {
                        self.store.fail_inbound_attempt(&channel, id, 6)?;
                    }
                    return Err(err);
                }
            };
            self.deliver_outbox(&did).await?;
            return Ok(DirectChatOutcome::Handled);
        }
        if !has_media
            && !ch.capabilities().native_buttons
            && let Some(matched) = self
                .card_router
                .try_match_quick_reply(
                    ch.as_ref(),
                    &chat_id,
                    &user_id,
                    &text,
                    None,
                    inbound_update_id,
                )
                .await?
        {
            if let Some(did) = matched.reschedule_delivery_id {
                self.deliver_outbox(&did).await?;
            } else if !matched.card_message_sent && !matched.toast.is_empty() {
                let _ = ch.send_text(&chat_id, &matched.toast).await?;
            }
            if let Some(uid) = inbound_update_id {
                self.store
                    .mark_inbound_update_status(&channel, uid, "done")?;
            }
            return Ok(DirectChatOutcome::Handled);
        }
        if let Some(uid) = inbound_update_id {
            self.store
                .reclassify_inbound_update_to_agent(&channel, uid)?;
            if !self.store.is_next_chat_update(&channel, &chat_id, uid)? {
                self.store.release_inbound_update_claim(&channel, uid)?;
                return Ok(DirectChatOutcome::Handled);
            }
        }
        Ok(DirectChatOutcome::RerouteToAgentLane)
    }

    pub async fn handle_event(&self, event: MainEvent) -> Result<()> {
        if matches!(
            event,
            MainEvent::CalReminderDue { .. } | MainEvent::ReminderDue { .. }
        ) && self.cfg.hooks.enabled
            && self
                .store
                .get_hook("cal-reminders")?
                .is_some_and(|hook| !hook.enabled)
        {
            return Ok(());
        }
        match event {
            MainEvent::UserChat {
                channel,
                chat_id,
                user_id,
                text,
                inbound_update_id,
            } => {
                if let Some(uid) = inbound_update_id {
                    if self.store.inbound_update_status(&channel, uid)?.as_deref() == Some("done") {
                        let outbox_id = format!("outbox_reply_{channel}_{uid}");
                        if self.store.is_outbox_pending(&outbox_id)? {
                            return self.deliver_outbox(&outbox_id).await;
                        }
                        return Ok(());
                    }
                    if !self.store.is_next_chat_update(&channel, &chat_id, uid)? {
                        self.store.release_inbound_update_claim(&channel, uid)?;
                        return Ok(());
                    }
                }
                let ch = self.channels.resolve(Some(&channel));
                if !ch.is_user_authorized(&user_id)? {
                    warn!(
                        channel = %channel,
                        user_id = %user_id,
                        chat_id = %chat_id,
                        "dropping UserChat from unauthorized or revoked user"
                    );
                    if let Some(uid) = inbound_update_id {
                        self.store
                            .mark_inbound_update_status(&channel, uid, "failed")?;
                    }
                    return Ok(());
                }
                let has_media = channel == "telegram"
                    && inbound_update_id
                        .map(|id| self.store.has_telegram_files(id))
                        .transpose()?
                        .unwrap_or(false);
                let (name, args) = split_command(&text);
                let control = if let Some(spec) = private_command(name) {
                    let verified = match inbound_update_id {
                        Some(id) if channel == "telegram" && ch.name() == "telegram" => self
                            .store
                            .is_private_telegram_command(id, &chat_id, &user_id, &text)?,
                        _ => false,
                    };
                    if !verified {
                        if let Some(id) = inbound_update_id {
                            self.store
                                .mark_inbound_update_status(&channel, id, "failed")?;
                        }
                        return Ok(());
                    }
                    Some(
                        self.handle_telegram_command(&chat_id, spec, args, inbound_update_id)
                            .await,
                    )
                } else if !has_media && is_local_command(name) {
                    Some(handle_control_command(
                        &self.store,
                        &self.models,
                        self.subagents.skills(),
                        &channel,
                        &chat_id,
                        &text,
                        inbound_update_id,
                    ))
                } else {
                    None
                };
                if let Some(result) = control {
                    let did = match result {
                        Ok(did) => did,
                        Err(err) => {
                            if let Some(id) = inbound_update_id {
                                self.store.fail_inbound_attempt(&channel, id, 6)?;
                            }
                            return Err(err);
                        }
                    };
                    return self.deliver_outbox(&did).await;
                }
                if !has_media
                    && !ch.capabilities().native_buttons
                    && let Some(matched) = self
                        .card_router
                        .try_match_quick_reply(
                            ch.as_ref(),
                            &chat_id,
                            &user_id,
                            &text,
                            None,
                            inbound_update_id,
                        )
                        .await?
                {
                    if let Some(did) = matched.reschedule_delivery_id {
                        self.deliver_outbox(&did).await?;
                    } else if !matched.card_message_sent && !matched.toast.is_empty() {
                        let _ = ch.send_text(&chat_id, &matched.toast).await?;
                    }
                    if let Some(uid) = inbound_update_id {
                        self.store
                            .mark_inbound_update_status(&channel, uid, "done")?;
                    }
                    return Ok(());
                }
                let (was_resuming, inbound_created_at) = match inbound_update_id {
                    Some(uid) => self.store.inbound_resume_state(&channel, uid)?,
                    None => (false, None),
                };
                let session_key = format!("{channel}:{chat_id}");
                let ch_clone = Arc::clone(&ch);
                let chat_turn = async {
                    let pending = match inbound_update_id {
                        Some(uid) => self.store.bind_inbound_reschedule(&channel, uid)?,
                        None => self
                            .store
                            .pending_reschedule(&channel, &chat_id, &user_id)?,
                    };
                    let (active_session_key, turn) = self
                        .converse_user_turn_inner(
                            &channel,
                            &ch_clone,
                            &session_key,
                            Some(chat_id.clone()),
                            &text,
                            pending,
                            inbound_update_id.map(|id| (channel.as_str(), id)),
                        )
                        .await?;
                    let outbox = if turn.messages.is_empty() {
                        None
                    } else {
                        let id = inbound_update_id.map_or_else(
                            || format!("outbox_reply_{}", uuid::Uuid::now_v7().simple()),
                            |id| {
                                if channel == "telegram" {
                                    format!("outbox_reply_telegram_{id}")
                                } else {
                                    format!("outbox_reply_{channel}_{id}")
                                }
                            },
                        );
                        let (single_text, multi_messages) = if turn.messages.len() == 1 {
                            (turn.messages[0].clone(), Vec::new())
                        } else {
                            (String::new(), turn.messages.clone())
                        };
                        Some(
                            StoredChatReply {
                                channel: Some(channel.clone()),
                                chat_id: Some(chat_id.clone()),
                                text: single_text,
                                messages: multi_messages,
                                tracked_item_id: None,
                                briefing: None,
                                reschedule_prompt: false,
                                stopped_calendar_update: None,
                            }
                            .into_outbox(id)?,
                        )
                    };
                    self.store.complete_chat_turn(
                        &active_session_key,
                        &turn,
                        &channel,
                        inbound_update_id,
                        outbox.as_ref(),
                    )?;
                    let activity_ms = if was_resuming {
                        inbound_created_at.unwrap_or_else(now_ms)
                    } else {
                        now_ms()
                    };
                    self.store.touch_session_activity(
                        &session_key,
                        &active_session_key,
                        activity_ms,
                    )?;
                    Ok(outbox)
                };
                let turn_outcome: Result<Option<OutboundDeliveryRecord>> =
                    if inbound_update_id.is_some() || ch.capabilities().typing_indicator {
                        let stopped = async {
                            match inbound_update_id {
                                Some(id) => self.store.wait_for_inbound_stop(&channel, id).await,
                                None => std::future::pending().await,
                            }
                        };
                        let typing = async {
                            if ch.capabilities().typing_indicator {
                                match ch.keep_typing(&chat_id).await {}
                            } else {
                                std::future::pending::<()>().await
                            }
                        };
                        tokio::select! {
                            biased;
                            stop = stopped => { stop?; return Ok(()); }
                            () = typing => unreachable!("typing future never resolves"),
                            outcome = chat_turn => outcome,
                        }
                    } else {
                        chat_turn.await
                    };

                let outbox = match turn_outcome {
                    Ok(ob) => ob,
                    Err(err) => {
                        if let Some(uid) = inbound_update_id {
                            let approval_outage =
                                err.is::<crate::tools::approval::ReviewUnavailable>();
                            if approval_outage || err.is::<ModelsUnavailable>() {
                                self.store.fail_inbound_attempt(&channel, uid, i64::MAX)?;
                                let notice = StoredChatReply {
                                    channel: Some(channel.clone()),
                                    chat_id: Some(chat_id.clone()),
                                    text: if approval_outage {
                                        "命令审批暂不可用，待执行的操作已保留，恢复后会继续处理。"
                                    } else {
                                        "模型暂时不可用，这条消息已保留，恢复后会继续处理。"
                                    }
                                    .into(),
                                    messages: Vec::new(),
                                    tracked_item_id: None,
                                    briefing: None,
                                    reschedule_prompt: false,
                                    stopped_calendar_update: None,
                                }
                                .into_outbox(format!(
                                    "outbox_{}_unavailable_{channel}_{uid}",
                                    if approval_outage { "approval" } else { "model" }
                                ))?;
                                if self.store.enqueue_inbound_notice(&channel, uid, &notice)? {
                                    self.deliver_outbox(&notice.delivery_id).await?;
                                }
                                return Err(err);
                            }
                            let permanent = err
                                .downcast_ref::<PromptError>()
                                .and_then(PromptError::provider_response_status)
                                .is_some_and(|s| {
                                    s.is_client_error()
                                        && !matches!(s.as_u16(), 408 | 409 | 425 | 429)
                                });
                            let max_turns_hit = match err.downcast_ref::<PromptError>() {
                                Some(PromptError::MaxTurns { max_turns, .. }) => Some(*max_turns),
                                _ => None,
                            };
                            let exhausted = matches!(
                                err.downcast_ref::<PromptError>(),
                                Some(
                                    PromptError::MaxTurns { .. }
                                        | PromptError::OutputSchemaMismatch { .. }
                                        | PromptError::Cancelled { .. }
                                )
                            );
                            // Permit one continuation of a completed tool batch after a 4xx.
                            let attempts =
                                if self.store.has_unfinished_calendar_request(&channel, uid)? {
                                    i64::MAX
                                } else if exhausted {
                                    1
                                } else if !permanent {
                                    6
                                } else if self.store.inbound_has_tool_progress(&channel, uid)? {
                                    2
                                } else {
                                    1
                                };
                            let max_turns_delivery = if let Some(max_turns) = max_turns_hit
                                && attempts == 1
                            {
                                let notice = StoredChatReply {
                                    channel: Some(channel.clone()),
                                    chat_id: Some(chat_id.clone()),
                                    text: format!(
                                        "这条消息在达到最大工具调用轮数（{max_turns} 轮）后中止，未能完成回复。如有需要请重试或拆成更具体的指令。"
                                    ),
                                    messages: Vec::new(),
                                    tracked_item_id: None,
                                    briefing: None,
                                    reschedule_prompt: false,
                                    stopped_calendar_update: None,
                                }
                                .into_outbox(format!("outbox_max_turns_{channel}_{uid}"))?;
                                if self.store.enqueue_inbound_notice(&channel, uid, &notice)? {
                                    Some(notice.delivery_id)
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            self.store.fail_inbound_attempt(&channel, uid, attempts)?;
                            if let Some(delivery_id) = max_turns_delivery {
                                let _ = self.deliver_outbox(&delivery_id).await;
                            }
                        }
                        return Err(err);
                    }
                };
                if let Some(outbox) = outbox {
                    self.deliver_outbox(&outbox.delivery_id).await?;
                }
            }
            MainEvent::SubagentCompleted {
                delivery_id,
                task_id,
                role,
                title,
                origin_chat_id,
                outcome,
            } => {
                if let Some(id) = delivery_id {
                    self.deliver_outbox(&id).await?;
                } else {
                    self.notify_subagent(
                        None,
                        StoredSubagentCompletion {
                            task_id,
                            role,
                            title,
                            origin_chat_id,
                            outcome,
                        },
                    )
                    .await?;
                }
            }
            MainEvent::PatrolEscalation {
                delivery_id,
                run_id,
                trigger_kind,
                payload,
            } => {
                if let Some(id) = delivery_id {
                    self.deliver_outbox(&id).await?;
                } else {
                    self.notify_patrol(
                        None,
                        StoredPatrolEscalation {
                            run_id,
                            trigger_kind,
                            payload,
                        },
                    )
                    .await?;
                }
            }
            MainEvent::OutboxReady { delivery_id } => self.deliver_outbox(&delivery_id).await?,
            MainEvent::CalReminderDue { reminder } => {
                let _rem_guard = self.reminder_delivery_lock.lock().await;
                let primary = self.channels.primary();
                let Some(chat_id) = primary.default_chat_id().filter(|_| primary.is_enabled())
                else {
                    return Ok(());
                };
                let claim_key = if reminder.key.is_empty() {
                    reminder.id.as_str()
                } else {
                    reminder.key.as_str()
                };
                let trigger = reminder.trigger_at_ms;
                if self
                    .store
                    .is_reminder_sent(claim_key, reminder.version, trigger)?
                {
                    return Ok(());
                }
                let Some(current) = self
                    .cal
                    .due_reminders(0, false)
                    .await?
                    .into_iter()
                    .find(|item| item.key == reminder.key && item.version == reminder.version)
                else {
                    return Ok(());
                };
                let start = format_ms_in_tz(current.start_at_ms, &self.cfg.timezone);
                let location = current
                    .location
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|place| format!(" · 📍{place}"))
                    .unwrap_or_default();
                let message = if current.kind == "todo" {
                    format!("⏰ 待办到期：{}\n🕒 {start}", current.title)
                } else {
                    let remaining = ((current.start_at_ms - now_ms() + 59_999) / 60_000).max(0);
                    format!(
                        "⏰ {remaining} 分钟后开始：{}\n🕒 {start}{location}",
                        current.title
                    )
                };
                primary.send_proactive_text(&chat_id, &message).await?;
                self.store
                    .mark_reminder_sent(claim_key, reminder.version, trigger)?;
            }
            MainEvent::ReminderDue {
                event,
                trigger_at_ms,
                lead_minutes: _,
            } => {
                let _rem_guard = self.reminder_delivery_lock.lock().await;
                let primary = self.channels.primary();
                anyhow::ensure!(
                    primary.is_enabled(),
                    "outbound channel `{}` is disabled",
                    primary.name()
                );
                let claim_key = if event.rrule.is_some() {
                    format!("{}:{}", event.id, event.start_at_ms)
                } else {
                    event.id.clone()
                };
                // Re-verify delivery status right before sending so a reminder claimed twice
                // during >45s mailbox congestion is NEVER sent a second time!
                if self
                    .store
                    .is_reminder_sent(&claim_key, event.version, trigger_at_ms)?
                {
                    return Ok(());
                }
                if let Some(chat_id) = primary.default_chat_id() {
                    // The range endpoint expands recurrence. A by-ID lookup can
                    // return the series master for every occurrence.
                    let occurrences = self
                        .cal
                        .list_events(
                            event.start_at_ms.saturating_sub(1),
                            event.start_at_ms.saturating_add(1),
                            Some(&["confirmed"]),
                        )
                        .await?;
                    let Some(current) = occurrences.into_iter().find(|current| {
                        current.id == event.id
                            && current.version == event.version
                            && current.start_at_ms == event.start_at_ms
                            && current.status == "confirmed"
                    }) else {
                        return Ok(());
                    };
                    let now = now_ms();
                    if now < trigger_at_ms || now > current.start_at_ms + 5 * 60_000 {
                        return Ok(());
                    }
                    let event = current;
                    let lead_minutes = ((event.start_at_ms - now + 59_999) / 60_000).max(0);
                    let start_str = format_ms_in_tz(event.start_at_ms, &self.cfg.timezone);
                    let loc_part = event
                        .location
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(|l| format!(" · 📍{l}"))
                        .unwrap_or_default();
                    let msg = format!(
                        "⏰ {lead_minutes} 分钟后开始：{}\n🕒 {start_str}{loc_part}",
                        event.title
                    );
                    primary.send_proactive_text(&chat_id, &msg).await?;
                    // CRASH SAFETY (`P1-5`): Mark reminder `'sent'` ONLY after channel delivery succeeded!
                    self.store
                        .mark_reminder_sent(&claim_key, event.version, trigger_at_ms)?;
                }
            }
        }
        Ok(())
    }

    async fn deliver_outbox(&self, id: &str) -> Result<()> {
        match self.deliver_outbox_strict(id).await {
            Ok(()) => Ok(()),
            Err(err) => {
                if let Some(busy) = err.downcast_ref::<OutboxLeaseBusyError>() {
                    let _ = self
                        .store
                        .enqueue_wakeup_event(&NewWakeupEvent::outbox_delivery(
                            &busy.delivery_id,
                            Some(busy.until_ms.saturating_add(50)),
                        ));
                    return Ok(());
                }
                Err(err)
            }
        }
    }

    pub(crate) async fn deliver_outbox_strict(&self, id: &str) -> Result<()> {
        anyhow::ensure!(self.channels.any_enabled(), "no outbound channel enabled");
        const LEASE_MS: i64 = 90_000;
        let token = uuid::Uuid::new_v4().to_string();
        let record = match self.store.claim_outbox(id, &token, LEASE_MS)? {
            OutboxClaimOutcome::Claimed(rec) => rec,
            OutboxClaimOutcome::AlreadySent | OutboxClaimOutcome::Missing => return Ok(()),
            OutboxClaimOutcome::Leased { until_ms } => {
                return Err(OutboxLeaseBusyError {
                    delivery_id: id.to_owned(),
                    until_ms,
                }
                .into());
            }
        };
        let send = self.send_claimed_outbox(id, record);
        tokio::pin!(send);
        let result = loop {
            tokio::select! {
                result = &mut send => break result,
                _ = tokio::time::sleep(Duration::from_secs(30)) => {
                    anyhow::ensure!(self.store.renew_outbox_claim(id, &token, LEASE_MS)?, "outbox claim lost");
                }
            }
        };
        self.store.release_outbox_claim(id, &token)?;
        result
    }

    async fn send_claimed_outbox(&self, id: &str, record: OutboundDeliveryRecord) -> Result<()> {
        match record.kind.as_str() {
            "patrol_escalation" => {
                self.notify_patrol(Some(id), serde_json::from_str(&record.payload_json)?)
                    .await?
            }
            "subagent_completed" => {
                self.notify_subagent(Some(id), serde_json::from_str(&record.payload_json)?)
                    .await?
            }
            "chat_reply" => {
                let reply: StoredChatReply = serde_json::from_str(&record.payload_json)?;
                if reply.reschedule_prompt && !self.store.is_current_reschedule_prompt(id)? {
                    self.store.mark_outbound_delivery_sent(id)?;
                    return Ok(());
                }
                if !reply.messages.is_empty() {
                    anyhow::ensure!(
                        reply.chat_id.as_ref().is_some_and(|cid| !cid.is_empty()),
                        "multi-message turn delivery requires the original chat"
                    );
                }
                let ch = self
                    .channels
                    .for_delivery(reply.channel.as_deref())
                    .with_context(|| match reply.channel.as_deref() {
                        Some("telegram") => "Telegram is unavailable".to_owned(),
                        other => format!(
                            "outbound channel `{}` is unavailable",
                            other.unwrap_or_default()
                        ),
                    })?;
                anyhow::ensure!(
                    ch.is_enabled(),
                    "outbound channel `{}` is disabled",
                    ch.name()
                );
                let Some(chat_id) = reply.chat_id.or_else(|| ch.default_chat_id()) else {
                    anyhow::bail!("no destination configured for pending text delivery");
                };
                if let Some(update_id) = reply.stopped_calendar_update {
                    let ch_name = reply.channel.as_deref().unwrap_or(ch.name());
                    let reschedule = self.store.bind_inbound_reschedule(ch_name, update_id)?;
                    let unconfirmed = self
                        .calendar_tool_for_channel(
                            Arc::clone(&ch),
                            Some(chat_id.clone()),
                            reschedule,
                            Some((ch_name, update_id)),
                        )
                        .reconcile_stopped(record.created_at_ms + 60_000)
                        .await?;
                    if unconfirmed {
                        ch.send_outbox_text(
                            &chat_id,
                            "停止前发起的日程操作未能确认结果。请查看日历里的当前状态。",
                            id,
                        )
                        .await?;
                    }
                    return self.store.mark_outbound_delivery_sent(id);
                }
                if let Some(receipt) = &reply.briefing {
                    ch.send_proactive_outbox_text(&chat_id, &reply.text, id)
                        .await?;
                    self.store.finish_briefing_delivery(id, receipt)?;
                } else {
                    if id.starts_with(OUTBOX_SCHED_PREFIX)
                        || id.starts_with(crate::store::proactivity::OUTBOX_PROACTIVITY_PREFIX)
                    {
                        if let Some(item_id) = reply.tracked_item_id.as_deref()
                            && !self.store.is_tracked_item_active(item_id)?
                        {
                            self.store.mark_outbound_delivery_sent(id)?;
                            return Ok(());
                        }
                        if reply.messages.is_empty() {
                            ch.send_proactive_outbox_text(&chat_id, &reply.text, id)
                                .await?;
                        } else {
                            let mut texts = reply.messages;
                            if !reply.text.is_empty() {
                                texts.push(reply.text);
                            }
                            ch.send_proactive_outbox_texts(&self.store, &chat_id, &texts, id)
                                .await?;
                        }
                        self.store.mark_tracking_research_delivered(id)?;
                    } else if id.starts_with(cron::OUTBOX_PREFIX) {
                        if let Some(item_id) = reply.tracked_item_id.as_deref()
                            && !self.store.is_tracked_item_active(item_id)?
                        {
                            self.store.mark_outbound_delivery_sent(id)?;
                            return Ok(());
                        }
                        ch.send_proactive_outbox_text(&chat_id, &reply.text, id)
                            .await?;
                    } else if id.starts_with(crate::tracking::OUTBOX_TRACKING_PREFIX)
                        || reply.tracked_item_id.is_some()
                    {
                        let assoc_item = match reply.tracked_item_id.clone() {
                            Some(item_id) => Some(item_id),
                            None => self.store.tracked_item_id_for_delivery(id)?,
                        };
                        if let Some(item_id) = assoc_item.as_deref()
                            && !self.store.is_tracked_item_active(item_id)?
                        {
                            self.store.mark_outbound_delivery_sent(id)?;
                            return Ok(());
                        }
                        ch.send_proactive_outbox_text(&chat_id, &reply.text, id)
                            .await?;
                        self.store.mark_tracking_research_delivered(id)?;
                    } else if reply.messages.is_empty() {
                        ch.send_outbox_text(&chat_id, &reply.text, id).await?;
                    } else {
                        let mut texts = reply.messages;
                        if !reply.text.is_empty() {
                            texts.push(reply.text);
                        }
                        ch.send_outbox_texts(&self.store, &chat_id, &texts, id)
                            .await?;
                    }
                    self.store.mark_outbound_delivery_sent(id)?;
                }
            }
            other => anyhow::bail!("unsupported outbound delivery kind: {other}"),
        }
        Ok(())
    }

    async fn notify_subagent(
        &self,
        delivery_id: Option<&str>,
        completion: StoredSubagentCompletion,
    ) -> Result<()> {
        let StoredSubagentCompletion {
            task_id,
            role,
            title,
            origin_chat_id,
            outcome,
        } = completion;
        let prepared = self.store.worker_proposals(&task_id)?;
        if matches!(outcome, SubagentOutcome::Cancelled) && prepared.is_empty() {
            if let Some(id) = delivery_id {
                self.store.mark_outbound_delivery_sent(id)?;
            }
            return Ok(());
        }
        let (ch, target_chat) = match origin_chat_id.as_deref().and_then(|s| s.split_once(':')) {
            Some((prefix, raw_chat)) if self.channels.get(prefix).is_some() => (
                self.channels.resolve(Some(prefix)),
                Some(raw_chat.to_string()),
            ),
            _ => (self.channels.primary().clone(), origin_chat_id),
        };
        anyhow::ensure!(
            ch.is_enabled(),
            "outbound channel `{}` is disabled",
            ch.name()
        );
        let Some(chat_id) = target_chat.or_else(|| ch.default_chat_id()) else {
            warn!(
                task_id,
                "no chat_id configured to deliver SubagentCompleted"
            );
            return Ok(());
        };
        for proposal in prepared {
            if let Some(event) = proposal.for_delivery(&self.store, &self.cal).await?
                && event.status == "tentative"
            {
                self.card_router
                    .send_tentative_proposal_card(ch.as_ref(), &chat_id, &event)
                    .await?;
            }
        }
        let (untrusted_payload, instruction, proposals) = match outcome {
            SubagentOutcome::Completed {
                summary,
                created_proposals,
            } => (
                format!("task_id: {task_id}\nrole: {role}\ntitle: {title}\nresult:\n{summary}"),
                "告诉 aumn 委托完成到哪一步、实际结果和待确认点。待确认日程另发卡片。",
                created_proposals,
            ),
            SubagentOutcome::Failed { error } => (
                format!("task_id: {task_id}\nrole: {role}\ntitle: {title}\nerror: {error}"),
                "告诉 aumn 任务卡在哪里、还差什么，以及最有帮助的下一步。",
                Vec::new(),
            ),
            SubagentOutcome::Cancelled => {
                if let Some(id) = delivery_id {
                    self.store.mark_outbound_delivery_sent(id)?;
                }
                return Ok(());
            }
        };

        self.deliver_background_text_on_channel(
            ch.as_ref(),
            delivery_id,
            &chat_id,
            &untrusted_payload,
            instruction,
            false,
        )
        .await?;

        for proposal in &proposals {
            self.card_router
                .send_tentative_proposal_card(ch.as_ref(), &chat_id, proposal)
                .await?;
        }

        if let Some(did) = delivery_id {
            self.store.mark_outbound_delivery_sent(did)?;
        }
        Ok(())
    }

    pub async fn deliver_worker_handoff(
        &self,
        channel: Option<&str>,
        chat_id: Option<&str>,
        payload: WorkerHandoffPayload,
    ) -> Result<()> {
        self.deliver_worker_handoff_with_urgency(channel, chat_id, payload, false)
            .await
    }

    pub(crate) async fn deliver_worker_handoff_with_urgency(
        &self,
        channel: Option<&str>,
        chat_id: Option<&str>,
        payload: WorkerHandoffPayload,
        urgent: bool,
    ) -> Result<()> {
        if !payload.is_circuit_breaker_alert
            && let Ok(Some(hook)) = self.store.get_hook(&payload.hook_name)
            && !hook.enabled
        {
            return Ok(());
        }
        if !payload.is_circuit_breaker_alert && !urgent {
            let report_id = if payload.run_id.trim().is_empty() {
                format!("hook_handoff_{}", uuid::Uuid::now_v7().simple())
            } else {
                format!("hook_handoff_{}", payload.run_id.trim())
            };
            let proposals_json =
                serde_json::to_string(&payload.created_proposals).unwrap_or_else(|_| "[]".into());
            self.store.submit_proactivity_report(
                &crate::store::NewProactivityReport {
                    report_id: report_id.clone(),
                    source_kind: "hook_handoff".into(),
                    trigger_kind: format!("hook:{}", payload.hook_name),
                    tracked_item_id: None,
                    goal_id: None,
                    title: format!("Hook `{}` 核查线索", payload.hook_name),
                    report_markdown: payload.summary.clone(),
                    artifacts_json: "[]".into(),
                    proposals_json,
                    appended_updates: 0,
                    urgent: false,
                    target_channel: channel.map(str::to_owned),
                    target_chat_id: chat_id.map(str::to_owned),
                },
                false,
                now_ms(),
            )?;
            self.deliver_proactivity_report(&report_id).await?;
            if !payload.run_id.is_empty() {
                let _ = self
                    .store
                    .update_hook_run_worker_outcome(&payload.run_id, "handed_off");
            }
            return Ok(());
        }
        let ch = self.channels.resolve(channel);
        anyhow::ensure!(
            ch.is_enabled(),
            "outbound channel `{}` is disabled",
            ch.name()
        );
        let Some(target_chat) = chat_id.map(str::to_owned).or_else(|| ch.default_chat_id()) else {
            warn!(
                hook = %payload.hook_name,
                run_id = %payload.run_id,
                "no chat_id configured to deliver WorkerHandoff"
            );
            return Ok(());
        };
        if payload.is_circuit_breaker_alert {
            let msg = format!(
                "⚠️ 监控脚本 `{}` 连续失败已触发熔断：\n{}",
                payload.hook_name, payload.summary
            );
            ch.send_text(&target_chat, &msg).await?;
            return Ok(());
        }
        #[derive(Serialize, Deserialize, Default)]
        struct HandoffProgress {
            text: String,
            text_sent: bool,
            #[serde(default)]
            cards_sent: Vec<String>,
            done: bool,
        }
        let progress_key = (!payload.run_id.is_empty())
            .then(|| format!("worker_handoff_progress:{}", payload.run_id));
        let mut progress = match progress_key
            .as_deref()
            .and_then(|k| self.store.get_kv(k).ok().flatten())
            .and_then(|raw| serde_json::from_str::<HandoffProgress>(&raw).ok())
        {
            Some(p) if p.done => return Ok(()),
            Some(p) => p,
            None => {
                let logical_key = format!("{}:{target_chat}", ch.name());
                let session_key = self.store.current_active_session_key(&logical_key)?;
                let untrusted = format!(
                    "hook: {}\nrun_id: {}\nsummary:\n{}",
                    payload.hook_name, payload.run_id, payload.summary
                );
                let text = self
                    .render_background_report(
                        &session_key,
                        &untrusted,
                        "转告已核实的变化和影响，待确认的日程提案另发卡片。",
                    )
                    .await?;
                let p = HandoffProgress {
                    text,
                    text_sent: false,
                    cards_sent: Vec::new(),
                    done: false,
                };
                if let Some(ref k) = progress_key {
                    self.store.set_kv(k, &serde_json::to_string(&p)?)?;
                }
                p
            }
        };
        if !progress.text_sent {
            if !progress.text.is_empty() {
                if urgent {
                    ch.send_text(&target_chat, &progress.text).await?;
                } else {
                    ch.send_proactive_text(&target_chat, &progress.text).await?;
                }
            }
            progress.text_sent = true;
            if let Some(ref k) = progress_key {
                self.store.set_kv(k, &serde_json::to_string(&progress)?)?;
            }
        }
        for proposal in &payload.created_proposals {
            if proposal.status == "tentative" && !progress.cards_sent.contains(&proposal.id) {
                self.card_router
                    .send_tentative_proposal_card(ch.as_ref(), &target_chat, proposal)
                    .await?;
                progress.cards_sent.push(proposal.id.clone());
                if let Some(ref k) = progress_key {
                    self.store.set_kv(k, &serde_json::to_string(&progress)?)?;
                }
            }
        }
        progress.done = true;
        if let Some(ref k) = progress_key {
            self.store.set_kv(k, &serde_json::to_string(&progress)?)?;
        }
        if !payload.run_id.is_empty() {
            let _ = self
                .store
                .update_hook_run_worker_outcome(&payload.run_id, "handed_off");
        }
        Ok(())
    }

    async fn notify_patrol(
        &self,
        delivery_id: Option<&str>,
        report: StoredPatrolEscalation,
    ) -> Result<()> {
        let ch = self.channels.primary();
        anyhow::ensure!(
            ch.is_enabled(),
            "outbound channel `{}` is disabled",
            ch.name()
        );
        let StoredPatrolEscalation {
            run_id,
            trigger_kind,
            payload,
        } = report;
        let Some(chat_id) = ch.default_chat_id() else {
            warn!(
                run_id,
                "no default_chat_id configured to deliver PatrolEscalation"
            );
            return Ok(());
        };
        let payload_json = serde_json::to_string_pretty(&payload)?;
        let untrusted_data = format!("trigger: {trigger_kind}\nfindings:\n{payload_json}");

        self.deliver_background_text_on_channel(
            ch.as_ref(),
            delivery_id,
            &chat_id,
            &untrusted_data,
            "先说急事和时限。日程提案或变更只交代来源和要点，确认卡另发。",
            !payload.urgent_alerts.is_empty(),
        )
        .await?;

        let mut delivery_error = None;
        for tentative in &payload.created_tentative_events {
            if let Err(err) = self
                .card_router
                .send_tentative_proposal_card(ch.as_ref(), &chat_id, tentative)
                .await
            {
                delivery_error.get_or_insert(err);
            }
        }

        for (idx, conflict) in payload.conflicts_or_updates.iter().enumerate() {
            let dedup_key = format!("{run_id}:conflict:{idx}");
            if let Err(err) = self
                .card_router
                .send_conflict_update_card_with_notification(
                    ch.as_ref(),
                    &chat_id,
                    &dedup_key,
                    conflict,
                    true,
                )
                .await
            {
                if http_status(&err).is_some_and(|s| matches!(s.as_u16(), 404 | 410)) {
                    warn!(event_id = %conflict.existing_event_id, "conflict target was removed before delivery");
                } else {
                    delivery_error.get_or_insert(err);
                }
            }
        }
        if let Some(err) = delivery_error {
            return Err(err);
        }

        self.store.mark_patrol_notification_delivered(&run_id)?;
        if let Some(did) = delivery_id {
            self.store.mark_outbound_delivery_sent(did)?;
        }
        Ok(())
    }

    async fn deliver_background_text_on_channel(
        &self,
        ch: &dyn Channel,
        delivery_id: Option<&str>,
        chat_id: &str,
        untrusted: &str,
        instruction: &str,
        urgent: bool,
    ) -> Result<()> {
        let logical_key = format!("{}:{chat_id}", ch.name());
        let session_key = self.store.current_active_session_key(&logical_key)?;
        let Some(id) = delivery_id else {
            let text = self
                .render_background_report(&session_key, untrusted, instruction)
                .await?;
            if !text.is_empty() {
                if urgent {
                    ch.send_text(chat_id, &text).await?;
                } else {
                    ch.send_proactive_text(chat_id, &text).await?;
                }
            }
            return Ok(());
        };
        let (text, sent) = match self.store.rendered_outbox_report(id)? {
            Some(progress) => progress,
            None => {
                let text = self.summarize_background(untrusted, instruction).await?;
                self.store.cache_outbox_report(id, &session_key, &text)?;
                (text, false)
            }
        };
        if !sent && !text.is_empty() {
            if urgent {
                ch.send_outbox_text(chat_id, &text, id).await?;
            } else {
                ch.send_proactive_outbox_text(chat_id, &text, id).await?;
            }
            self.store.mark_outbox_report_text_sent(id)?;
        }
        Ok(())
    }

    /// Authenticated human turn with the foreground tools and persisted user/assistant messages.
    pub async fn converse_user_turn(
        &self,
        session_key: &str,
        origin_chat_id: Option<String>,
        user_input: &str,
    ) -> Result<String> {
        let (ch_name, ch) = match session_key.split_once(':') {
            Some((prefix, _)) if self.channels.get(prefix).is_some() => {
                let c = self.channels.resolve(Some(prefix));
                (prefix.to_string(), c)
            }
            _ => {
                let c = Arc::clone(self.channels.primary());
                (c.name().to_string(), c)
            }
        };
        let (active_key, turn) = self
            .converse_user_turn_inner(
                &ch_name,
                &ch,
                session_key,
                origin_chat_id,
                user_input,
                None,
                None,
            )
            .await?;
        self.store
            .complete_chat_turn(&active_key, &turn, "", None, None)?;
        self.store
            .touch_session_activity(session_key, &active_key, now_ms())?;
        Ok(turn.reply)
    }

    fn turn_models(&self, alias: Option<&str>) -> Result<TurnModels<'_>> {
        let availability = alias
            .and_then(|name| self.alias_availability.get(name))
            .unwrap_or(&self.primary_availability);
        TurnModels::new(&self.models, availability, alias)
    }

    #[allow(clippy::too_many_arguments)]
    async fn converse_user_turn_inner(
        &self,
        channel_name: &str,
        channel_impl: &Arc<dyn Channel>,
        session_key: &str,
        origin_chat_id: Option<String>,
        user_input: &str,
        pending_reschedule: Option<PendingReschedule>,
        inbound: Option<(&str, i64)>,
    ) -> Result<(String, CompletedChatTurn)> {
        let _turn = self.subagents.memory().begin_user_turn();
        let idle_ms = i64::try_from(
            self.cfg
                .models
                .main
                .session_idle_rotation_secs
                .saturating_mul(1000),
        )
        .unwrap_or(i64::MAX);
        let (resuming, inbound_created_at) = match inbound {
            Some((ch, uid)) => self.store.inbound_resume_state(ch, uid)?,
            None => (false, None),
        };
        let effective_idle_ms = if resuming { 0 } else { idle_ms };
        let session_now = if resuming {
            inbound_created_at.unwrap_or_else(now_ms)
        } else {
            now_ms()
        };
        let session =
            self.store
                .resolve_or_rotate_session(session_key, session_now, effective_idle_ms)?;
        let active_key = session.active_session_key.clone();

        let chat_ref = origin_chat_id.as_deref().unwrap_or_else(|| {
            session_key
                .split_once(':')
                .map_or(session_key, |(_, id)| id)
        });
        let alias = if channel_name == "telegram" {
            self.store.telegram_model_override(chat_ref)?
        } else {
            None
        };
        let alias = alias.as_deref().filter(|name| {
            if self.models.foreground_alias(name).is_none() {
                return false;
            }
            let has_working_fallback = self
                .models
                .main_fallback_model()
                .is_some_and(|res| res.is_ok());
            if !has_working_fallback
                && self.models.foreground_model(Some(name)).is_err()
                && self.models.main_model().is_ok()
            {
                warn!(
                    alias = %name,
                    "persisted model alias is unavailable and no working main_fallback is configured; falling back to models.main"
                );
                return false;
            }
            true
        });
        let mut models = self.turn_models(alias)?;
        let checkpoint = match inbound {
            Some((channel, id)) => self.store.inbound_checkpoint(channel, id)?,
            None => None,
        };
        let mode = turn::restored_mode(checkpoint.as_deref(), self.cfg.workspace.main_mode)?;
        let mode = match inbound {
            Some((channel, id)) => self.store.bind_main_mode(channel, id, mode)?,
            None => mode,
        };
        let workspace =
            Arc::new(WorkspacePolicy::foreground(&self.cfg, mode).with_store(self.store.clone()));
        let attachments = match inbound {
            Some((_, id)) => channel_impl.attachments(id, &workspace).await?,
            None => Vec::new(),
        };
        let review = crate::tools::approval::ReviewTurn::new(
            self.models.clone(),
            &self.store,
            inbound,
            Arc::clone(&workspace),
            user_input,
            &active_key,
        )?;
        let rig_history = if checkpoint.is_some() {
            Vec::new()
        } else {
            history::load_for_turn(
                &self.store,
                &active_key,
                self.cfg.models.main.max_history_messages,
                models.summary_model(),
            )
            .await?
        };
        let model = models.builder_model();
        let reasoning = resolve_session_reasoning(
            &self.store,
            channel_name,
            chat_ref,
            model,
            self.models.foreground_reasoning(alias),
        )?;
        // Keep `preamble` (and registered tool schemas) 100% static across turns so provider
        // prefix KV-caching hits across `preamble + tools + prior history`!
        let mut preamble = self
            .cfg
            .role_prompt("assistant.md")
            .replace("calendar_quick_act", "cal");
        let unavailable = [
            (!self.cfg.hub.enabled).then_some("inbox"),
            (!self.cfg.cal.enabled).then_some("cal"),
            (!self.cfg.models.acp_coder.enabled).then_some("acp_coder"),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        if !unavailable.is_empty() {
            preamble.push_str(&format!(
                "\n\n本实例已关闭 {}。以实际提供的工具为准，不要尝试通过其他途径调用已关闭的服务。",
                unavailable.join("、")
            ));
        }
        if let Some(context) = self.subagents.memory().main_context() {
            preamble.push_str("\n\n");
            preamble.push_str(&context);
        }
        self.subagents
            .skills()
            .append_catalog(&mut preamble, "main");
        let stamped_user_input = stamp_user_turn(&self.cfg.timezone, user_input);

        let max_turns = self.cfg.models.main.max_tool_turns.max(2);
        let unlock_handle = Arc::new(Mutex::new(None));
        struct ClearUnlockSlot(Arc<Mutex<Option<rig_agent::tool::server::ToolServerHandle>>>);
        impl Drop for ClearUnlockSlot {
            fn drop(&mut self) {
                *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
        }
        let mut restored_skill_tools = Vec::new();
        let mut unlocked_mcp_namespaces = Vec::new();
        for item in &session.unlocked_tools {
            if item.skill_name == crate::mcp::MCP_NAMESPACE_SENTINEL {
                unlocked_mcp_namespaces
                    .push(crate::mcp::normalize_mcp_namespace_unlock_key(&item.tool_name).into());
                continue;
            }
            match self.subagents.skills().build_dynamic_tool_for_role(
                &item.skill_name,
                &item.tool_name,
                "main",
            ) {
                Ok(tool) => restored_skill_tools.push(tool),
                Err(err) => warn!(
                    skill = %item.skill_name,
                    tool = %item.tool_name,
                    %err,
                    "could not restore unlocked skill tool"
                ),
            }
        }
        let mcp_tools = self
            .subagents
            .mcp()
            .dynamic_tools_for_session(
                "main",
                user_input,
                &unlocked_mcp_namespaces,
                Some(crate::mcp::McpNamespaceUnlockSink::for_session(
                    self.store.clone(),
                    session_key.to_string(),
                    active_key.clone(),
                    &unlocked_mcp_namespaces,
                    Arc::clone(&unlock_handle),
                )),
            )
            .await;

        let mut builder = AgentBuilder::new(model.clone())
            .name("aumn-main-assistant")
            .preamble(preamble)
            .temperature(self.models.foreground_route(alias).temperature)
            .on_unsupported(OnUnsupported::Ignore)
            .default_max_turns(max_turns);
        if let Some(carryover) = &session.carryover_summary {
            builder = builder.context(carryover.clone());
        }
        if self.cfg.tracking.enabled {
            let scoped_channel = origin_chat_id.as_ref().map(|_| channel_name);
            let relevant_tracked = self
                .store
                .relevant_tracked_items_for_turn(
                    user_input,
                    scoped_channel,
                    origin_chat_id.as_deref(),
                    self.cfg.tracking.context_max_items,
                )
                .unwrap_or_default();
            if let Some(tracked_ctx) =
                crate::tracking::render_tracked_items_context(&relevant_tracked, &self.cfg.timezone)
            {
                builder = builder.context(tracked_ctx);
            }
        }
        if let Some(request) = &pending_reschedule {
            builder = builder.context(format!(
                "应用状态。用户刚从日程卡片选择了改期，目标 ID 为 {}。仅当本轮用户亲自给出明确的新时间时，使用此 ID 执行改期。否则按本轮用户实际要求回复。",
                serde_json::to_string(&request.event_id)?
            ));
        }

        let calendar = self.calendar_tool_for_channel(
            Arc::clone(channel_impl),
            origin_chat_id.clone(),
            pending_reschedule,
            inbound,
        );
        let subagent_origin = origin_chat_id.as_ref().map(|cid| {
            if cid.contains(':') {
                cid.clone()
            } else {
                format!("{channel_name}:{cid}")
            }
        });

        let origin_channel_opt = origin_chat_id.as_ref().map(|_| channel_name.to_string());
        let mut builder = Self::with_reasoning(builder, reasoning)
            // Keep resident tools in a stable order for prefix KV-caching.
            .tool(ShellTool {
                policy: Arc::clone(&workspace),
                store: Some(self.store.clone()),
            });
        if self.cfg.workspace.pty_enabled {
            builder = builder.tool(PtyTool {
                manager: Arc::clone(&self.pty_manager),
                policy: Arc::clone(&workspace),
                store: Some(self.store.clone()),
                session_scope: session_key.to_string(),
            });
        }
        builder = builder
            .tool(ReadTool {
                policy: Arc::clone(&workspace),
            })
            .tool(WriteTool {
                policy: Arc::clone(&workspace),
                store: Some(self.store.clone()),
            })
            .tool(EditTool {
                policy: Arc::clone(&workspace),
                store: Some(self.store.clone()),
            });
        if self.cfg.cal.enabled {
            builder = builder.tool(CalTool(calendar.clone()));
        }
        if self.cfg.hub.enabled {
            builder = builder.tool(InboxTool {
                inbox: self.inbox.clone(),
                consumer_id: self.cfg.hub.consumer_id.clone(),
            });
        }
        builder = builder
            .tool(MemoryTool {
                memory: Arc::clone(self.subagents.memory()),
            })
            .tool(LoadSkillTool {
                registry: Arc::clone(self.subagents.skills()),
                caller_role: "main",
                unlock_sink: Some(SkillUnlockSink {
                    store: self.store.clone(),
                    logical_session_key: session_key.to_string(),
                    active_session_key: active_key.clone(),
                    handle: Arc::clone(&unlock_handle),
                }),
            })
            .tool(DispatchSubagentTool {
                runtime: Arc::clone(&self.subagents),
                origin_chat_id: subagent_origin,
            })
            .tool(ManageSubagentsTool {
                runtime: Arc::clone(&self.subagents),
            })
            .tool(ManageHooksTool {
                store: self.store.clone(),
                runner: Arc::clone(&self.hook_runner),
                origin_channel: origin_channel_opt.clone(),
                origin_chat_id: origin_chat_id.clone(),
            });
        if self.cfg.scheduler.enabled && self.cfg.scheduler.cron_tool {
            let workspace_root =
                crate::tools::schedule::resolve_schedule_projection_root(&self.cfg, Some(&workspace));
            builder = builder.tool(ScheduleTool {
                store: self.store.clone(),
                default_timezone: self.cfg.timezone.clone(),
                static_tasks: self.cfg.scheduler.cron_tasks.clone(),
                origin_channel: origin_channel_opt.clone(),
                origin_chat_id: origin_chat_id.clone(),
                workspace_root,
            });
        }
        if self.cfg.tracking.enabled {
            builder = builder.tool(TrackingTool {
                store: self.store.clone(),
                timezone: self.cfg.timezone.clone(),
                origin_channel: origin_channel_opt,
                origin_chat_id,
                scheduler_enabled: self.cfg.scheduler.enabled,
                static_cron_tasks: self.cfg.scheduler.cron_tasks.clone(),
                hooks_enabled: self.cfg.hooks.enabled,
                patrol_enabled: self.cfg.hub.enabled && self.cfg.patrol.enabled,
                hooks_seed_builtins: self.cfg.hooks.seed_builtins,
                default_bind_tracking: self.cfg.research.default_bind_tracking,
            });
        }
        if self.cfg.browser.enabled {
            builder = builder.tool(BrowserTool {
                cfg: self.cfg.browser.clone(),
                policy: Arc::clone(&workspace),
            });
        }
        if self.models.is_advisor_available() {
            builder = builder.tool(AskAdvisorTool {
                models: self.models.clone(),
            });
        }
        if self.cfg.tavily.is_configured() {
            builder = builder.tool(TavilySearchTool::new(self.cfg.tavily.clone()));
        }
        let agent = builder
            .dynamic_tools(mcp_tools)
            .dynamic_tools(restored_skill_tools)
            .build();
        *unlock_handle.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(agent.tool_server_handle().clone());
        let _clear_unlock = ClearUnlockSlot(Arc::clone(&unlock_handle));

        if inbound.is_some() {
            calendar.reconcile_pending().await?;
        }
        let result = turn::UserTurn {
            store: &self.store,
            inbound,
            review,
            checkpoint,
            attachments,
        }
        .run(
            &agent,
            &mut models,
            &calendar,
            stamped_user_input,
            rig_history,
            |using_fallback| {
                if let Some(("telegram", id)) = inbound
                    && channel_impl.name() == "telegram"
                    && channel_impl.is_enabled()
                    && let Err(err) = self.queue_telegram_model_switch(id, using_fallback, alias)
                {
                    warn!(%err, "could not queue Telegram model switch notification");
                }
            },
        )
        .await;
        let receipts = if inbound.is_some() {
            calendar.reconcile_pending().await?
        } else {
            Vec::new()
        };
        let mut turn = result.context("MainAgent user turn failed")?;
        if !receipts.is_empty() {
            let receipt_block = receipts.join("\n");
            if !turn.reply.is_empty() {
                turn.reply.push_str("\n\n");
            }
            turn.reply.push_str(&receipt_block);
            if let Some(last) = turn.messages.last_mut() {
                if !last.is_empty() {
                    last.push_str("\n\n");
                }
                last.push_str(&receipt_block);
            } else {
                turn.messages.push(receipt_block);
            }
        }
        Ok((active_key, turn))
    }

    fn queue_telegram_model_switch(
        &self,
        update_id: i64,
        using_fallback: bool,
        alias: Option<&str>,
    ) -> Result<()> {
        let route = if using_fallback {
            self.cfg
                .models
                .main_fallback
                .as_ref()
                .context("fallback route was not configured")?
        } else {
            self.models.foreground_route(alias)
        };
        if let Some(delivery_id) = self.store.queue_telegram_model_switch(
            update_id,
            using_fallback,
            &route.provider,
            &route.model,
        )? {
            self.store
                .enqueue_wakeup_event(&NewWakeupEvent::outbox_delivery(&delivery_id, None))?;
        }
        Ok(())
    }

    fn calendar_tool_for_channel(
        &self,
        channel: Arc<dyn Channel>,
        chat_id: Option<String>,
        pending_reschedule: Option<PendingReschedule>,
        inbound: Option<(&str, i64)>,
    ) -> CalendarQuickActTool {
        CalendarQuickActTool {
            cal: self.cal.clone(),
            timezone: self.cfg.timezone.clone(),
            card_router: Arc::clone(&self.card_router),
            channel,
            origin_chat_id: chat_id,
            write_lock: Arc::new(tokio::sync::Mutex::new(())),
            inbound: inbound.map(|(channel, id)| (self.store.clone(), channel.to_owned(), id)),
            pending_reschedule: pending_reschedule.map(|request| (self.store.clone(), request)),
        }
    }

    /// Untrusted background report renderer (`P1-1`):
    /// - Zero tools registered (`.max_turns(1)`) — physically incapable of mutating calendars,
    ///   cancelling tasks, modifying watch rules, or spawning `acp_coder`!
    /// - Persists ONLY the sanitized output as `role = 'background_summary'`, never spoofing `role = 'user'`.
    pub async fn render_background_report(
        &self,
        session_key: &str,
        untrusted_payload: &str,
        task_instruction: &str,
    ) -> Result<String> {
        let reply = self
            .summarize_background(untrusted_payload, task_instruction)
            .await?;
        if !reply.is_empty() {
            self.store.append_chat_message(
                session_key,
                "background_summary",
                &reply,
                None,
                None,
            )?;
        }
        Ok(reply)
    }

    async fn summarize_background(
        &self,
        untrusted_payload: &str,
        task_instruction: &str,
    ) -> Result<String> {
        let data = wrap_untrusted_background_data(untrusted_payload);
        let prompt = format!("{data}\n\n{task_instruction}");

        let primary_err = match self
            .background_agent_builder("aumn-main-report-filter", "background_report.md")
        {
            Ok(builder) => match builder
                .default_max_turns(1)
                .build()
                .prompt(prompt.clone())
                .max_turns(1)
                .run()
                .await
            {
                Ok(resp) => return Ok(resp.output().trim().to_string()),
                Err(err) => anyhow::Error::from(err),
            },
            Err(err) => err,
        };

        if let Some(Ok(builder)) =
            self.background_fallback_agent_builder("aumn-main-report-filter", "background_report.md")
        {
            warn!(
                err = %format!("{primary_err:#}"),
                "background report rendering failed on main model; trying main_fallback"
            );
            match builder
                .default_max_turns(1)
                .build()
                .prompt(prompt)
                .max_turns(1)
                .run()
                .await
            {
                Ok(resp) => return Ok(resp.output().trim().to_string()),
                Err(fb_err) => {
                    warn!(
                        err = %format!("{fb_err:#}"),
                        "background report rendering failed on main_fallback"
                    );
                }
            }
        }

        Err(primary_err).context("MainAgent background report rendering failed")
    }

    fn background_agent_builder(&self, name: &str, template: &'static str) -> Result<AgentBuilder> {
        let mut preamble = self.cfg.role_prompt(template);
        self.memory_ref().append_delivery_context(&mut preamble);
        let builder = AgentBuilder::new(self.models.main_model()?)
            .name(name)
            .preamble(preamble)
            .temperature(self.cfg.models.main.temperature)
            .on_unsupported(OnUnsupported::Ignore);
        Ok(Self::with_reasoning(builder, self.models.main_reasoning()))
    }

    fn background_fallback_agent_builder(
        &self,
        name: &str,
        template: &'static str,
    ) -> Option<Result<AgentBuilder>> {
        let model = match self.models.main_fallback_model()? {
            Ok(model) => model,
            Err(err) => return Some(Err(err)),
        };
        let mut preamble = self.cfg.role_prompt(template);
        self.memory_ref().append_delivery_context(&mut preamble);
        let (temp, reasoning) = self
            .models
            .main_fallback_generation()
            .unwrap_or((self.cfg.models.main.temperature, None));
        let builder = AgentBuilder::new(model)
            .name(name)
            .preamble(preamble)
            .temperature(temp)
            .on_unsupported(OnUnsupported::Ignore);
        Some(Ok(Self::with_reasoning(builder, reasoning)))
    }

    fn with_reasoning(builder: AgentBuilder, reasoning: Option<Reasoning>) -> AgentBuilder {
        match reasoning {
            Some(reasoning) => builder.reasoning(reasoning),
            None => builder,
        }
    }
}

/// Prepends an immutable local timestamp tag to a user turn rather than mutating the system
/// preamble, keeping `preamble + tools + prior history` 100% prefix-cacheable across turns.
fn stamp_user_turn(tz_name: &str, user_input: &str) -> String {
    let tz = jiff::tz::TimeZone::get(tz_name).unwrap_or(jiff::tz::TimeZone::UTC);
    let z = jiff::Timestamp::now().to_zoned(tz);
    let weekday = match z.weekday() {
        jiff::civil::Weekday::Monday => "Mon",
        jiff::civil::Weekday::Tuesday => "Tue",
        jiff::civil::Weekday::Wednesday => "Wed",
        jiff::civil::Weekday::Thursday => "Thu",
        jiff::civil::Weekday::Friday => "Fri",
        jiff::civil::Weekday::Saturday => "Sat",
        jiff::civil::Weekday::Sunday => "Sun",
    };
    format!(
        "[{:04}-{:02}-{:02} {:02}:{:02} {weekday} {tz_name}]\n{user_input}",
        z.year(),
        z.month() as u8,
        z.day(),
        z.hour(),
        z.minute()
    )
}
