use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::card_ast::{CardAccentColor, KeyValueItem, UniversalCard};
use super::envelope::{OutboundAction, OutboundTarget};
use super::error::{OmniError, OmniResult, PlatformId};
use super::sqlite_schema::OmniPersistenceStore;

const HANDOFF_NAMESPACE: &str = "omni_handoff_sessions";

/// Audit record of a cross-channel conversation migration ("Slack -> Telegram -> Feishu").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffBreadcrumb {
    pub epoch: u64,
    pub from_platform: PlatformId,
    pub from_container_id: String,
    pub to_platform: PlatformId,
    pub to_container_id: String,
    pub reason: String,
    pub transitioned_at_ms: i64,
}

/// Unified cross-channel task session allowing a single principal to start an agent task on one
/// platform (e.g. desktop Slack), approve/steer it on mobile (e.g. Telegram), and receive results
/// on any linked surface without losing context or fencing integrity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossChannelTaskSession {
    pub omni_session_id: String,
    pub principal_id: String,
    pub title: String,
    pub origin_target: OutboundTarget,
    pub active_target: OutboundTarget,
    pub active_goal_summary: String,
    pub recent_decisions: Vec<String>,
    pub touched_artifacts: Vec<String>,
    pub breadcrumbs: Vec<HandoffBreadcrumb>,
    pub handoff_epoch: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Outbound messages synthesized during a cross-channel session handoff.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionHandoffPlan {
    pub session: CrossChannelTaskSession,
    pub origin_breadcrumb_action: OutboundAction,
    pub destination_hydration_action: OutboundAction,
}

/// Manages unified `CrossChannelTaskSession` lifecycles, endpoint routing maps, and atomic handoffs.
pub struct SessionHandoffManager {
    store: Arc<OmniPersistenceStore>,
    /// Fast lookup from `(PlatformId, container_id, optional_thread_root)` -> `omni_session_id`.
    endpoint_index: Mutex<HashMap<(PlatformId, String, Option<String>), String>>,
    /// Maps `principal_id` -> most recently active `omni_session_id` for quick mobile `/resume` handoffs.
    latest_by_principal: Mutex<HashMap<String, String>>,
}

impl SessionHandoffManager {
    pub fn new(store: Arc<OmniPersistenceStore>) -> OmniResult<Self> {
        let mgr = Self {
            store,
            endpoint_index: Mutex::new(HashMap::new()),
            latest_by_principal: Mutex::new(HashMap::new()),
        };
        mgr.reload_from_store()?;
        Ok(mgr)
    }

    fn reload_from_store(&self) -> OmniResult<()> {
        let sessions: Vec<CrossChannelTaskSession> =
            self.store.list_json_docs(HANDOFF_NAMESPACE)?;
        let mut ep_guard = self.endpoint_index.lock().unwrap_or_else(|e| e.into_inner());
        let mut prin_guard = self
            .latest_by_principal
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        for sess in sessions {
            ep_guard.insert(
                Self::target_key(&sess.active_target),
                sess.omni_session_id.clone(),
            );
            ep_guard.insert(
                Self::target_key(&sess.origin_target),
                sess.omni_session_id.clone(),
            );
            prin_guard.insert(sess.principal_id.clone(), sess.omni_session_id.clone());
        }
        Ok(())
    }

    /// Resolve the active `CrossChannelTaskSession` bound to `target`, or start a new one.
    pub fn resolve_or_start_session(
        &self,
        principal_id: &str,
        target: &OutboundTarget,
        initial_title: &str,
        now_ms: i64,
    ) -> OmniResult<CrossChannelTaskSession> {
        let key = Self::target_key(target);
        if let Some(existing_id) = self
            .endpoint_index
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
            && let Some(sess) = self.get_session(&existing_id)?
        {
            return Ok(sess);
        }

        let omni_session_id = format!("osess_{}", Uuid::new_v4().simple());
        let title = if initial_title.trim().is_empty() {
            format!("Task on {}", target.platform)
        } else {
            initial_title.trim().chars().take(96).collect()
        };

        let sess = CrossChannelTaskSession {
            omni_session_id: omni_session_id.clone(),
            principal_id: principal_id.to_string(),
            title: title.clone(),
            origin_target: target.clone(),
            active_target: target.clone(),
            active_goal_summary: title,
            recent_decisions: Vec::new(),
            touched_artifacts: Vec::new(),
            breadcrumbs: Vec::new(),
            handoff_epoch: 1,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };
        self.save_session(&sess, now_ms)?;
        Ok(sess)
    }

    pub fn get_session(&self, omni_session_id: &str) -> OmniResult<Option<CrossChannelTaskSession>> {
        self.store.get_json_doc(HANDOFF_NAMESPACE, omni_session_id)
    }

    pub fn latest_session_for_principal(
        &self,
        principal_id: &str,
    ) -> OmniResult<Option<CrossChannelTaskSession>> {
        let sid_opt = self
            .latest_by_principal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(principal_id)
            .cloned();
        match sid_opt {
            Some(sid) => self.get_session(&sid),
            None => Ok(None),
        }
    }

    /// Update structured task progress metadata before or during cross-channel execution.
    pub fn record_session_checkpoint(
        &self,
        omni_session_id: &str,
        goal_summary: Option<String>,
        decision_note: Option<String>,
        artifact_path: Option<String>,
        now_ms: i64,
    ) -> OmniResult<CrossChannelTaskSession> {
        let mut sess = self.get_session(omni_session_id)?.ok_or_else(|| {
            OmniError::SessionState {
                key: omni_session_id.to_string(),
                reason: "omni_session_id not found".into(),
            }
        })?;
        if let Some(goal) = goal_summary
            && !goal.trim().is_empty()
        {
            sess.active_goal_summary = goal;
        }
        if let Some(dec) = decision_note
            && !dec.trim().is_empty()
        {
            sess.recent_decisions.push(dec);
            if sess.recent_decisions.len() > 8 {
                sess.recent_decisions.remove(0);
            }
        }
        if let Some(art) = artifact_path
            && !art.trim().is_empty()
            && !sess.touched_artifacts.contains(&art)
        {
            sess.touched_artifacts.push(art);
        }
        sess.updated_at_ms = now_ms;
        self.save_session(&sess, now_ms)?;
        Ok(sess)
    }

    /// Atomically migrate `omni_session_id` to `destination_target` (owned by `caller_principal_id`),
    /// incrementing `handoff_epoch` and producing origin breadcrumb + destination hydration actions.
    pub fn handoff_session(
        &self,
        caller_principal_id: &str,
        omni_session_id: &str,
        destination_target: OutboundTarget,
        reason: impl Into<String>,
        now_ms: i64,
    ) -> OmniResult<SessionHandoffPlan> {
        let mut sess = self.get_session(omni_session_id)?.ok_or_else(|| {
            OmniError::SessionState {
                key: omni_session_id.to_string(),
                reason: "cannot hand off unknown omni_session_id".into(),
            }
        })?;

        if sess.principal_id != caller_principal_id {
            return Err(OmniError::SessionState {
                key: omni_session_id.to_string(),
                reason: "caller principal does not own target session".into(),
            });
        }

        let prev_target = sess.active_target.clone();
        let reason_str = reason.into();
        sess.handoff_epoch = sess.handoff_epoch.saturating_add(1);
        sess.breadcrumbs.push(HandoffBreadcrumb {
            epoch: sess.handoff_epoch,
            from_platform: prev_target.platform,
            from_container_id: prev_target.container_id.clone(),
            to_platform: destination_target.platform,
            to_container_id: destination_target.container_id.clone(),
            reason: reason_str.clone(),
            transitioned_at_ms: now_ms,
        });
        sess.active_target = destination_target.clone();
        sess.updated_at_ms = now_ms;
        self.save_session(&sess, now_ms)?;

        let origin_breadcrumb_action = OutboundAction::SendText {
            target: prev_target.clone(),
            text: format!(
                "↪ Session `{}` handed off to **{}** (epoch #{}): {}",
                sess.omni_session_id, destination_target.platform, sess.handoff_epoch, reason_str
            ),
            disable_link_preview: true,
            silent_notification: true,
        };

        let hydration_card = Self::build_hydration_card(&sess, &prev_target, &reason_str);
        let destination_hydration_action = OutboundAction::SendCard {
            target: destination_target,
            card: hydration_card,
        };

        Ok(SessionHandoffPlan {
            session: sess,
            origin_breadcrumb_action,
            destination_hydration_action,
        })
    }

    fn build_hydration_card(
        sess: &CrossChannelTaskSession,
        prev_target: &OutboundTarget,
        reason: &str,
    ) -> UniversalCard {
        let mut builder = UniversalCard::builder(format!("handoff:{}:{}", sess.omni_session_id, sess.handoff_epoch))
            .header_with_badge(
                format!("Session Resumed: {}", sess.title),
                Some(format!(
                    "Transferred from {} → {} (Epoch #{})",
                    prev_target.platform, sess.active_target.platform, sess.handoff_epoch
                )),
                CardAccentColor::Teal,
                "SESSION HANDOFF",
                CardAccentColor::Teal,
            )
            .key_values(
                vec![
                    KeyValueItem::new("Session ID", format!("`{}`", sess.omni_session_id)),
                    KeyValueItem::new("Origin", format!("`{}`", sess.origin_target.platform)),
                    KeyValueItem::new("Reason", reason),
                ],
                true,
            )
            .callout(
                CardAccentColor::InfoBlue,
                Some("Active Goal".into()),
                sess.active_goal_summary.clone(),
            );

        if !sess.recent_decisions.is_empty() {
            let bullets = sess
                .recent_decisions
                .iter()
                .map(|d| format!("• {d}"))
                .collect::<Vec<_>>()
                .join("\n");
            builder = builder.markdown(format!("**Recent Context**\n{bullets}"));
        }
        if !sess.touched_artifacts.is_empty() {
            builder = builder.muted_text(format!(
                "Artifacts: {}",
                sess.touched_artifacts.join(", ")
            ));
        }
        builder.build()
    }

    fn save_session(&self, sess: &CrossChannelTaskSession, now_ms: i64) -> OmniResult<()> {
        self.store
            .put_json_doc(HANDOFF_NAMESPACE, &sess.omni_session_id, sess, now_ms)?;
        self.endpoint_index
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                Self::target_key(&sess.active_target),
                sess.omni_session_id.clone(),
            );
        self.latest_by_principal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(sess.principal_id.clone(), sess.omni_session_id.clone());
        Ok(())
    }

    fn target_key(target: &OutboundTarget) -> (PlatformId, String, Option<String>) {
        (
            target.platform,
            target.container_id.clone(),
            target.thread.root_thread_id.clone(),
        )
    }
}
