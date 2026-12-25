use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use rand::Rng;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::mailbox::BriefingKind;

mod approval;
mod history;
mod hooks;
pub mod proactivity;
pub mod schedule;
mod sessions;
mod telegram;
mod tracking;
mod wakeup;
mod worker;
pub(crate) use history::PreparedHistorySummary;
pub(crate) use hooks::{ServiceHookStatus, read_service_hook_statuses};
pub use hooks::{HookRecord, HookRunRecord, HookUpsert};
pub use proactivity::{
    NewProactivityReport, OUTBOX_PROACTIVITY_PREFIX, PROACTIVE_RESEARCH_EVENT_PREFIX,
    PROACTIVITY_DELIVERY_EVENT_PREFIX, ProactiveResearchState, ProactivityReportRecord,
    StagedTrackingResearchOutcome, clean_non_empty_opt, research_subject_key,
};
pub use schedule::{
    JOB_DELIVERY_EVENT_PREFIX, JOB_WORKER_EVENT_PREFIX, JobOccurrenceRecord,
    JobWorkerReportRecord, KV_USER_CURRENT_TIMEZONE, OUTBOX_SCHED_PREFIX, ScheduleJobPatch,
    ScheduledJobRecord, occurrence_id_for,
};
pub(crate) use sessions::SessionEnd;
pub use sessions::{ChatSessionState, UnlockedSkillTool};
pub(crate) use telegram::{ControlChange, KV_TG_OFFSET, STOPPED_CALENDAR_OUTBOX_PREFIX};
pub use tracking::{
    AppendTrackedUpdateOutcome, NewTrackedItem, NewTrackedItemUpdate, ScheduledCronTaskRecord,
    TrackedItemRecord, TrackedItemSubscription, TrackedItemUpdateRecord, TrackingResearchRun,
    ValidatedProposedTrackedUpdate, is_tracked_item_visible_to,
};
pub use wakeup::{
    NewWakeupEvent, PRIORITY_OUTBOX, PRIORITY_ROUTINE_HOOK, PRIORITY_TIMER_TASK,
    PRIORITY_URGENT_HOOK, PRIORITY_USER_CHAT, PRIORITY_WORKER_HANDOFF, WakeupEventRecord,
};
pub(crate) use worker::ChatTask;

const MIGRATION_0001: &str = include_str!("../migrations/0001_init.sql");
pub(crate) const MIGRATION_0002: &str = include_str!("../migrations/0002_memory_fts.sql");
const MIGRATION_0003: &str = include_str!("../migrations/0003_recovery.sql");
const MIGRATION_0004: &str = include_str!("../migrations/0004_legacy_v3_repair.sql");
const MIGRATION_0005: &str = include_str!("../migrations/0005_delivery_recovery.sql");
const MIGRATION_0006: &str = include_str!("../migrations/0006_chat_delivery.sql");
const MIGRATION_0007: &str = include_str!("../migrations/0007_worker_proposals.sql");
const MIGRATION_0008: &str = include_str!("../migrations/0008_telegram_pairing.sql");
const MIGRATION_0009: &str = include_str!("../migrations/0009_v03_muse_kernel.sql");
const MIGRATION_0010: &str = include_str!("../migrations/0010_v03_bugfixes.sql");
const MIGRATION_0011: &str = include_str!("../migrations/0011_chat_history_compactions.sql");
const MIGRATION_0016: &str = include_str!("../migrations/0016_v04_schedule.sql");
const MIGRATION_0017: &str = include_str!("../migrations/0017_v04_proactive_research.sql");
const SCHEMA_VERSION: i64 = 19;

#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
    path: Option<Arc<PathBuf>>,
    inbound_progress: Arc<tokio::sync::Notify>,
    telegram_stop: Arc<tokio::sync::Notify>,
    wakeup_notify: Arc<tokio::sync::Notify>,
    cal_mirror: Arc<Mutex<Option<crate::cal_client::CalClient>>>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentTaskRecord {
    pub task_id: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    pub title: String,
    pub spec_prompt: String,
    pub status: String,
    pub origin_chat_id: Option<String>,
    pub result_json: Option<String>,
    pub error_msg: Option<String>,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchRule {
    pub id: i64,
    pub source: Option<String>,
    pub conversation_id: Option<String>,
    pub keyword_regex: Option<String>,
    pub note: String,
    pub expires_at_ms: Option<i64>,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatrolRunRecord {
    pub id: String,
    pub trigger_kind: String,
    pub from_event_id: i64,
    pub to_event_id: i64,
    pub events_count: usize,
    pub backend: String,
    pub has_findings: bool,
    pub main_woken: bool,
    pub notification_delivered: bool,
    pub duration_ms: i64,
    pub report_json: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelCard {
    pub card_id: String,
    pub channel: String,
    pub chat_id: String,
    pub message_id: String,
    pub card_kind: String,
    pub target_id: String,
    pub target_version: i64,
    pub payload_json: String,
    pub status: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredChatMessage {
    pub id: String,
    pub session_key: String,
    pub role: String,
    pub content_json: String,
    pub reasoning: Option<String>,
    pub tool_calls_json: Option<String>,
    pub created_at_ms: i64,
}

const KV_ARCHIVE_CHAT: &str = "memory.last_chat_rowid";
const KV_ARCHIVE_DIGEST: &str = "memory.last_digest_id";
const KV_ARCHIVE_PATROL: &str = "memory.last_patrol_rowid";
const KV_ARCHIVE_NIGHT: &str = "memory.last_nightly_date";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ArchiveProgress {
    pub chat_rowid: i64,
    pub digest_id: i64,
    pub patrol_rowid: i64,
    pub nightly_date: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ArchiveEvidence {
    #[serde(skip)]
    pub rowid: i64,
    pub id: String,
    pub role: String,
    pub text: String,
    pub created_at_ms: i64,
}

pub(crate) struct CompletedChatTurn {
    pub input: String,
    pub reply: String,
    pub messages: Vec<String>,
    pub attachments: Vec<serde_json::Value>,
}

pub(crate) struct ArchiveRunRecord<'a> {
    pub id: &'a str,
    pub trigger_kind: &'a str,
    pub from_chat_rowid: i64,
    pub progress: &'a ArchiveProgress,
    pub files_touched: &'a [String],
    pub git_commit_sha: Option<&'a str>,
    pub rejected_ops: usize,
    pub journal_repo: &'a str,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DigestItem {
    pub id: i64,
    pub inbox_event_id: i64,
    pub conversation_title: Option<String>,
    pub summary: String,
    pub importance: i64,
    pub flushed_at_ms: Option<i64>,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DismissedClue {
    pub id: i64,
    pub source: String,
    pub conversation_id: Option<String>,
    pub pattern_summary: String,
    pub sample_title: Option<String>,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboundUpdateRecord {
    pub channel: String,
    pub update_id: i64,
    pub kind: String,
    pub chat_id: String,
    pub user_id: String,
    pub callback_id: Option<String>,
    pub payload_text: String,
    pub status: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone)]
pub(crate) enum OutboxClaimOutcome {
    Claimed(OutboundDeliveryRecord),
    AlreadySent,
    Missing,
    Leased { until_ms: i64 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundDeliveryRecord {
    pub delivery_id: String,
    pub kind: String,
    pub payload_json: String,
    pub status: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BriefingReceipt {
    pub kind: BriefingKind,
    pub date: jiff::civil::Date,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct PendingReschedule {
    pub request_id: String,
    pub event_id: String,
    #[serde(default)]
    pub event_version: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PendingPatrolBatchRecord {
    pub batch_key: String,
    pub consumer_id: String,
    pub run_id: String,
    pub delivery_id: String,
    pub trigger_kind: String,
    pub from_event_id: i64,
    pub to_event_id: i64,
    pub ack_event_id: i64,
    pub events_count: usize,
    pub advance_cursor: bool,
    pub enqueue_mailbox: bool,
    pub duration_ms: i64,
    pub backend: String,
    pub event_ids_json: String,
    pub report_json: String,
    pub materialized_json: String,
    pub outbox_committed: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl OutboundDeliveryRecord {
    pub(crate) fn pending(delivery_id: String, kind: &str, payload_json: String) -> Self {
        let now = now_ms();
        Self {
            delivery_id,
            kind: kind.into(),
            payload_json,
            status: "pending".into(),
            created_at_ms: now,
            updated_at_ms: now,
        }
    }
}

fn read_delivery(row: &rusqlite::Row<'_>) -> rusqlite::Result<OutboundDeliveryRecord> {
    Ok(OutboundDeliveryRecord {
        delivery_id: row.get(0)?,
        kind: row.get(1)?,
        payload_json: row.get(2)?,
        status: row.get(3)?,
        created_at_ms: row.get(4)?,
        updated_at_ms: row.get(5)?,
    })
}

fn insert_delivery(
    conn: &Connection,
    delivery: &OutboundDeliveryRecord,
    ignore_duplicate: bool,
) -> Result<bool> {
    let values = "INSERT INTO outbound_deliveries (
        delivery_id, kind, payload_json, status, created_at_ms, updated_at_ms
    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
    let sql = if ignore_duplicate {
        format!("{values} ON CONFLICT(delivery_id) DO NOTHING")
    } else {
        values.to_owned()
    };
    Ok(conn.execute(
        &sql,
        params![
            delivery.delivery_id,
            delivery.kind,
            delivery.payload_json,
            delivery.status,
            delivery.created_at_ms,
            delivery.updated_at_ms
        ],
    )? != 0)
}

pub fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn chat_message_text(raw_json: String) -> String {
    serde_json::from_str::<serde_json::Value>(&raw_json)
        .ok()
        .and_then(|value| value["text"].as_str().map(str::to_owned))
        .unwrap_or(raw_json)
}

fn model_chat_message_text(raw_json: String) -> String {
    let Ok(content) = serde_json::from_str::<serde_json::Value>(&raw_json) else {
        return raw_json;
    };
    let mut text = content["text"].as_str().map_or(raw_json, str::to_owned);
    if let Some(files) = content.get("attachments") {
        text.push_str("\n附件信息\n");
        text.push_str(&crate::mailbox::wrap_untrusted_background_data(
            &files.to_string(),
        ));
    }
    text
}

pub fn generate_short_card_id() -> String {
    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut rng = rand::rng();
    (0..10)
        .map(|_| {
            let idx = rng.random_range(0..ALPHABET.len());
            ALPHABET[idx] as char
        })
        .collect()
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create db dir {}", parent.display()))?;
        }
        // SQLite derives `-wal` and `-shm` sidecar modes from the main database file's mode;
        // enforce `0o600` across ALL file-backed database paths (including multi-instance homes).
        #[cfg(unix)]
        if path != Path::new(":memory:") && !path.as_os_str().is_empty() {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            anyhow::ensure!(
                !std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()),
                "refusing to open symlinked database path {}",
                path.display()
            );
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)
                .with_context(|| format!("failed to create private db file {}", path.display()))?;
            if let Ok(meta) = file.metadata()
                && (meta.permissions().mode() & 0o077) != 0
            {
                let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open agent.db at {}", path.display()))?;
        let mut store = Self::init_conn(conn)?;
        store.path = Some(Arc::new(std::path::absolute(path)?));
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init_conn(conn)
    }

    fn init_conn(mut conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = OFF;
             PRAGMA busy_timeout = 5000;",
        )?;
        conn.execute_batch(MIGRATION_0001)?;
        conn.execute_batch(MIGRATION_0002)?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version < SCHEMA_VERSION {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
            if version < 4 {
                Self::migrate_to_v4(&tx)?;
            }
            if version < 5 {
                tx.execute_batch(MIGRATION_0005)?;
            }
            if version < 6 {
                tx.execute_batch(MIGRATION_0006)?;
            }
            if version < 7 {
                tx.execute_batch(MIGRATION_0007)?;
            }
            if version < 8 {
                tx.execute_batch(MIGRATION_0008)?;
            }
            if version < 9 {
                tx.execute_batch(MIGRATION_0009)?;
            }
            if version < 10 {
                tx.execute_batch(MIGRATION_0010)?;
            }
            if version < 11 {
                tx.execute_batch(MIGRATION_0011)?;
            }
            if version < 12 {
                tx.execute_batch(include_str!(
                    "../migrations/0012_telegram_attachments_and_review.sql"
                ))?;
            }
            if version < 13 {
                Self::refresh_migrated_builtin_hooks(&tx)?;
            }
            if version < 14 {
                tx.execute_batch(include_str!(
                    "../migrations/0014_telegram_chat_controls.sql"
                ))?;
            }
            if version < 15 {
                Self::migrate_to_v15(&tx)?;
            }
            if version < 16 {
                tx.execute_batch(MIGRATION_0016)?;
            }
            if version < 17 {
                tx.execute_batch(MIGRATION_0017)?;
            }
            if version < 18 {
                tx.execute_batch(include_str!(
                    "../migrations/0018_tracking_research_updates.sql"
                ))?;
            }
            if version < 19 {
                tx.execute_batch(include_str!("../migrations/0019_subagent_backend.sql"))?;
            }
            if version < SCHEMA_VERSION {
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            tx.commit()?;
        }
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path: None,
            inbound_progress: Arc::new(tokio::sync::Notify::new()),
            telegram_stop: Arc::new(tokio::sync::Notify::new()),
            wakeup_notify: Arc::new(tokio::sync::Notify::new()),
            cal_mirror: Arc::new(Mutex::new(None)),
        })
    }

    pub fn attach_cal_client(&self, cal: crate::cal_client::CalClient) {
        if let Ok(mut guard) = self.cal_mirror.lock() {
            *guard = Some(cal);
        }
    }

    pub fn cal_client(&self) -> Option<crate::cal_client::CalClient> {
        self.cal_mirror.lock().ok().and_then(|g| g.clone())
    }

    fn migrate_to_v15(tx: &rusqlite::Transaction<'_>) -> Result<()> {
        let existing_cols = {
            let mut stmt = tx.prepare("PRAGMA table_info(inbound_updates)")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if !existing_cols.iter().any(|c| c == "inbound_lane") {
            tx.execute_batch(
                "ALTER TABLE inbound_updates ADD COLUMN inbound_lane TEXT NOT NULL DEFAULT 'agent'
                   CHECK (inbound_lane IN ('callback', 'direct', 'barrier', 'agent'));",
            )?;
        }
        if !existing_cols.iter().any(|c| c == "callback_receipt") {
            tx.execute_batch("ALTER TABLE inbound_updates ADD COLUMN callback_receipt TEXT;")?;
        }
        tx.execute_batch(include_str!("../migrations/0015_cron_and_tracking.sql"))?;
        Ok(())
    }

    fn migrate_to_v4(tx: &rusqlite::Transaction<'_>) -> Result<()> {
        fn table_columns(conn: &Connection, table: &str) -> Result<Vec<(String, bool)>> {
            let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, i64>(3)? != 0))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        }

        fn table_sql(conn: &Connection, table: &str) -> Result<Option<String>> {
            Ok(conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .optional()?)
        }

        // 1. Repair legacy `patrol_runs` (missing `notification_delivered` or `manual_replay` CHECK).
        let patrol_cols = table_columns(tx, "patrol_runs")?;
        let has_notif_delivered = patrol_cols
            .iter()
            .any(|(name, _)| name == "notification_delivered");
        let patrol_sql_ok =
            table_sql(tx, "patrol_runs")?.is_some_and(|sql| sql.contains("manual_replay"));
        if !patrol_cols.is_empty() {
            if !patrol_sql_ok {
                let notif_expr = if has_notif_delivered {
                    "COALESCE(notification_delivered, 0)"
                } else {
                    "0"
                };
                tx.execute_batch(&format!(
                    "CREATE TABLE patrol_runs_v4 (
                       id                     TEXT PRIMARY KEY,
                       trigger_kind           TEXT NOT NULL CHECK (trigger_kind IN ('heartbeat', 'break_glass', 'manual_replay')),
                       from_event_id          INTEGER NOT NULL,
                       to_event_id            INTEGER NOT NULL,
                       events_count           INTEGER NOT NULL,
                       backend                TEXT NOT NULL,
                       has_findings           INTEGER NOT NULL DEFAULT 0,
                       main_woken             INTEGER NOT NULL DEFAULT 0,
                       notification_delivered INTEGER NOT NULL DEFAULT 0,
                       duration_ms            INTEGER NOT NULL DEFAULT 0,
                       report_json            TEXT NOT NULL DEFAULT '{{}}',
                       created_at_ms          INTEGER NOT NULL
                     );
                     INSERT INTO patrol_runs_v4 (
                       rowid, id, trigger_kind, from_event_id, to_event_id, events_count,
                       backend, has_findings, main_woken, notification_delivered,
                       duration_ms, report_json, created_at_ms
                     )
                     SELECT rowid, id,
                            CASE WHEN trigger_kind IN ('heartbeat', 'break_glass', 'manual_replay')
                                 THEN trigger_kind ELSE 'heartbeat' END,
                            from_event_id, to_event_id, events_count, backend,
                            has_findings, main_woken, {notif_expr},
                            duration_ms, report_json, created_at_ms
                     FROM patrol_runs;
                     DROP TABLE patrol_runs;
                     ALTER TABLE patrol_runs_v4 RENAME TO patrol_runs;
                     CREATE INDEX IF NOT EXISTS idx_patrol_runs_created ON patrol_runs(created_at_ms DESC);"
                ))?;
            } else if !has_notif_delivered {
                tx.execute_batch(
                    "ALTER TABLE patrol_runs ADD COLUMN notification_delivered INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
        }

        // 2. Repair legacy `reminder_dispatches` (missing `status`/`claimed_at_ms` or NOT NULL `dispatched_at_ms`).
        //    Migrate all legacy single-phase reminder records to `status = 'sent'`.
        let rem_cols = table_columns(tx, "reminder_dispatches")?;
        if !rem_cols.is_empty() {
            let has_status = rem_cols.iter().any(|(name, _)| name == "status");
            let has_claimed = rem_cols.iter().any(|(name, _)| name == "claimed_at_ms");
            let has_dispatched = rem_cols.iter().any(|(name, _)| name == "dispatched_at_ms");
            let dispatched_notnull = rem_cols
                .iter()
                .find(|(name, _)| name == "dispatched_at_ms")
                .is_some_and(|(_, nn)| *nn);
            let rem_sql_ok = table_sql(tx, "reminder_dispatches")?
                .is_some_and(|sql| sql.contains("'pending'") && sql.contains("'sent'"));

            if !has_status || !has_claimed || dispatched_notnull || !rem_sql_ok {
                let status_expr = if has_status {
                    "CASE WHEN status = 'pending' AND (dispatched_at_ms IS NULL) THEN 'pending' ELSE 'sent' END"
                } else {
                    "'sent'"
                };
                let claimed_expr = match (has_claimed, has_dispatched) {
                    (true, true) => "COALESCE(claimed_at_ms, dispatched_at_ms, trigger_at_ms, 0)",
                    (true, false) => "COALESCE(claimed_at_ms, trigger_at_ms, 0)",
                    (false, true) => "COALESCE(dispatched_at_ms, trigger_at_ms, 0)",
                    (false, false) => "COALESCE(trigger_at_ms, 0)",
                };
                let dispatched_expr = if has_dispatched {
                    "dispatched_at_ms"
                } else {
                    "trigger_at_ms"
                };
                tx.execute_batch(&format!(
                    "CREATE TABLE reminder_dispatches_v4 (
                       event_id         TEXT NOT NULL,
                       event_version    INTEGER NOT NULL,
                       trigger_at_ms    INTEGER NOT NULL,
                       status           TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'sent')),
                       claimed_at_ms    INTEGER NOT NULL,
                       dispatched_at_ms INTEGER,
                       PRIMARY KEY (event_id, event_version, trigger_at_ms)
                     );
                     INSERT INTO reminder_dispatches_v4 (
                       event_id, event_version, trigger_at_ms, status, claimed_at_ms, dispatched_at_ms
                     )
                     SELECT event_id, event_version, trigger_at_ms,
                            {status_expr}, {claimed_expr}, {dispatched_expr}
                     FROM reminder_dispatches;
                     DROP TABLE reminder_dispatches;
                     ALTER TABLE reminder_dispatches_v4 RENAME TO reminder_dispatches;"
                ))?;
            }
        }

        // 3. Repair legacy `chat_messages` (old CHECK constraint rejected `background_summary`),
        //    preserving `rowid` so archive cursors (`memory.last_chat_rowid`) stay aligned.
        let chat_cols = table_columns(tx, "chat_messages")?;
        if !chat_cols.is_empty()
            && !table_sql(tx, "chat_messages")?
                .is_some_and(|sql| sql.contains("background_summary"))
        {
            let reasoning_expr = if chat_cols.iter().any(|(name, _)| name == "reasoning") {
                "reasoning"
            } else {
                "NULL"
            };
            let tools_expr = if chat_cols.iter().any(|(name, _)| name == "tool_calls_json") {
                "tool_calls_json"
            } else {
                "NULL"
            };
            tx.execute_batch(&format!(
                "CREATE TABLE chat_messages_v4 (
                   id              TEXT PRIMARY KEY,
                   session_key     TEXT NOT NULL,
                   role            TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'tool', 'background_summary')),
                   content_json    TEXT NOT NULL,
                   reasoning       TEXT,
                   tool_calls_json TEXT,
                   created_at_ms   INTEGER NOT NULL
                 );
                 INSERT INTO chat_messages_v4 (
                   rowid, id, session_key, role, content_json, reasoning, tool_calls_json, created_at_ms
                 )
                 SELECT rowid, id, session_key,
                        CASE WHEN role IN ('user', 'assistant', 'tool', 'background_summary')
                             THEN role ELSE 'background_summary' END,
                        content_json, {reasoning_expr}, {tools_expr}, created_at_ms
                 FROM chat_messages;
                 DROP TABLE chat_messages;
                 ALTER TABLE chat_messages_v4 RENAME TO chat_messages;
                 CREATE INDEX IF NOT EXISTS idx_chat_messages_session ON chat_messages(session_key, created_at_ms ASC);"
            ))?;
        }

        // 4. Repair `inbound_updates` (`claimed_at_ms` column for per-update execution claiming).
        let inbound_cols = table_columns(tx, "inbound_updates")?;
        if !inbound_cols.is_empty() && !inbound_cols.iter().any(|(name, _)| name == "claimed_at_ms")
        {
            tx.execute_batch("ALTER TABLE inbound_updates ADD COLUMN claimed_at_ms INTEGER;")?;
        }
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_inbound_updates_pending
               ON inbound_updates(channel, status, update_id ASC);",
        )?;

        // 5. Repair `outbound_deliveries` if an early schema lacked `'chat_reply'` in `kind` CHECK.
        let outbox_cols = table_columns(tx, "outbound_deliveries")?;
        if !outbox_cols.is_empty()
            && !table_sql(tx, "outbound_deliveries")?.is_some_and(|sql| sql.contains("chat_reply"))
        {
            tx.execute_batch(
                "CREATE TABLE outbound_deliveries_v4 (
                   delivery_id    TEXT PRIMARY KEY,
                   kind           TEXT NOT NULL CHECK (kind IN ('patrol_escalation', 'subagent_completed', 'chat_reply')),
                   payload_json   TEXT NOT NULL,
                   status         TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'sent')),
                   created_at_ms  INTEGER NOT NULL,
                   updated_at_ms  INTEGER NOT NULL
                 );
                 INSERT INTO outbound_deliveries_v4 (
                   rowid, delivery_id, kind, payload_json, status, created_at_ms, updated_at_ms
                 )
                 SELECT rowid, delivery_id, kind, payload_json, status, created_at_ms, updated_at_ms
                 FROM outbound_deliveries;
                 DROP TABLE outbound_deliveries;
                 ALTER TABLE outbound_deliveries_v4 RENAME TO outbound_deliveries;
                 CREATE INDEX IF NOT EXISTS idx_outbound_deliveries_pending
                   ON outbound_deliveries(status, created_at_ms ASC);",
            )?;
        }

        // 6. Apply v3 recovery tables/data cleanup (now safe because `chat_messages` accepts `background_summary`)
        //    and v4 durable patrol batch journal.
        tx.execute_batch(MIGRATION_0003)?;
        tx.execute_batch(MIGRATION_0004)?;
        Ok(())
    }

    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn isolated_connection(&self) -> Result<Self> {
        match self.path.as_ref() {
            Some(path) => {
                let conn = Connection::open(path.as_path()).with_context(|| {
                    format!("failed to open isolated agent.db connection at {}", path.display())
                })?;
                conn.execute_batch(
                    "PRAGMA journal_mode = WAL;
                     PRAGMA synchronous = NORMAL;
                     PRAGMA foreign_keys = ON;
                     PRAGMA busy_timeout = 5000;",
                )?;
                Ok(Self {
                    conn: Arc::new(Mutex::new(conn)),
                    path: Some(Arc::clone(path)),
                    inbound_progress: Arc::clone(&self.inbound_progress),
                    telegram_stop: Arc::clone(&self.telegram_stop),
                    wakeup_notify: Arc::clone(&self.wakeup_notify),
                    cal_mirror: Arc::clone(&self.cal_mirror),
                })
            }
            None => Ok(self.clone()),
        }
    }

    /// Runs a WAL checkpoint and database integrity audit via [`crate::reliability::SqliteWalSupervisor`].
    pub fn check_wal_health(
        &self,
        depth: crate::reliability::IntegrityScanDepth,
        checkpoint: bool,
    ) -> Result<crate::reliability::SqliteHealthReport> {
        let conn = self.lock();
        crate::reliability::SqliteWalSupervisor::default()
            .run_maintenance_audit(&conn, depth, checkpoint, false)
    }

    // ---- Subagent Tasks ----

    pub fn insert_subagent_task(&self, task: &SubagentTaskRecord) -> Result<()> {
        anyhow::ensure!(
            self.insert_subagent_task_once(task)?,
            "subagent task already exists: {}",
            task.task_id
        );
        Ok(())
    }

    pub(crate) fn insert_subagent_task_once(&self, task: &SubagentTaskRecord) -> Result<bool> {
        let conn = self.lock();
        let inserted = conn.execute(
            "INSERT INTO subagent_tasks (
                task_id, role, title, spec_prompt, status, origin_chat_id,
                result_json, error_msg, started_at_ms, finished_at_ms, backend
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) ON CONFLICT(task_id) DO NOTHING",
            params![
                task.task_id,
                task.role,
                task.title,
                task.spec_prompt,
                task.status,
                task.origin_chat_id,
                task.result_json,
                task.error_msg,
                task.started_at_ms,
                task.finished_at_ms,
                task.backend,
            ],
        )?;
        Ok(inserted != 0)
    }

    pub fn finish_subagent_task(
        &self,
        task_id: &str,
        status: &str,
        result_json: Option<&str>,
        error_msg: Option<&str>,
    ) -> Result<bool> {
        let conn = self.lock();
        let rows = conn.execute(
            "UPDATE subagent_tasks
             SET status = ?2, result_json = ?3, error_msg = ?4, finished_at_ms = ?5
             WHERE task_id = ?1 AND status = 'running'",
            params![task_id, status, result_json, error_msg, now_ms()],
        )?;
        Ok(rows > 0)
    }

    pub fn get_subagent_task(&self, task_id: &str) -> Result<Option<SubagentTaskRecord>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT task_id, role, title, spec_prompt, status, origin_chat_id,
                    result_json, error_msg, started_at_ms, finished_at_ms, backend
             FROM subagent_tasks WHERE task_id = ?1",
            params![task_id],
            |row| {
                Ok(SubagentTaskRecord {
                    task_id: row.get(0)?,
                    role: row.get(1)?,
                    title: row.get(2)?,
                    spec_prompt: row.get(3)?,
                    status: row.get(4)?,
                    origin_chat_id: row.get(5)?,
                    result_json: row.get(6)?,
                    error_msg: row.get(7)?,
                    started_at_ms: row.get(8)?,
                    finished_at_ms: row.get(9)?,
                    backend: row.get(10)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_subagent_tasks(
        &self,
        only_running: bool,
        limit: usize,
    ) -> Result<Vec<SubagentTaskRecord>> {
        let conn = self.lock();
        let sql = if only_running {
            "SELECT task_id, role, title, spec_prompt, status, origin_chat_id,
                    result_json, error_msg, started_at_ms, finished_at_ms, backend
             FROM subagent_tasks
             WHERE status = 'running'
             ORDER BY started_at_ms DESC LIMIT ?1"
        } else {
            "SELECT task_id, role, title, spec_prompt, status, origin_chat_id,
                    result_json, error_msg, started_at_ms, finished_at_ms, backend
             FROM subagent_tasks
             ORDER BY started_at_ms DESC LIMIT ?1"
        };
        let mut stmt = conn.prepare(sql)?;
        let iter = stmt.query_map(params![limit as i64], |row| {
            Ok(SubagentTaskRecord {
                task_id: row.get(0)?,
                role: row.get(1)?,
                title: row.get(2)?,
                spec_prompt: row.get(3)?,
                status: row.get(4)?,
                origin_chat_id: row.get(5)?,
                result_json: row.get(6)?,
                error_msg: row.get(7)?,
                started_at_ms: row.get(8)?,
                finished_at_ms: row.get(9)?,
                backend: row.get(10)?,
            })
        })?;
        iter.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    // ---- Watch Rules ----

    pub fn add_watch_rule(
        &self,
        source: Option<&str>,
        conversation_id: Option<&str>,
        keyword_regex: Option<&str>,
        note: &str,
        expires_at_ms: Option<i64>,
    ) -> Result<WatchRule> {
        self.add_watch_rule_once(
            None,
            source,
            conversation_id,
            keyword_regex,
            note,
            expires_at_ms,
        )
    }

    pub(crate) fn add_watch_rule_once(
        &self,
        key: Option<&str>,
        source: Option<&str>,
        conversation_id: Option<&str>,
        keyword_regex: Option<&str>,
        note: &str,
        expires_at_ms: Option<i64>,
    ) -> Result<WatchRule> {
        self.local_tool_write(key, |tx| {
            let now = now_ms();
            tx.execute(
                "INSERT INTO watch_rules (source, conversation_id, keyword_regex, note, expires_at_ms, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![source, conversation_id, keyword_regex, note, expires_at_ms, now],
            )?;
            Ok(WatchRule {
                id: tx.last_insert_rowid(),
                source: source.map(ToString::to_string),
                conversation_id: conversation_id.map(ToString::to_string),
                keyword_regex: keyword_regex.map(ToString::to_string),
                note: note.to_string(),
                expires_at_ms,
                created_at_ms: now,
            })
        })
    }

    pub fn remove_watch_rule(&self, rule_id: i64) -> Result<bool> {
        self.remove_watch_rule_once(None, rule_id)
    }

    pub(crate) fn remove_watch_rule_once(&self, key: Option<&str>, rule_id: i64) -> Result<bool> {
        self.local_tool_write(key, |tx| {
            Ok(tx.execute("DELETE FROM watch_rules WHERE id=?1", [rule_id])? != 0)
        })
    }

    fn local_tool_write<T: Serialize + serde::de::DeserializeOwned>(
        &self,
        key: Option<&str>,
        action: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.local_tool_write_reviewed(key, None, action)
    }

    fn local_tool_write_reviewed<T: Serialize + serde::de::DeserializeOwned>(
        &self,
        key: Option<&str>,
        permit: Option<&crate::tools::approval::Permit>,
        action: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(key) = key
            && let Some(json) = tx
                .query_row(
                    "SELECT result_json FROM inbound_tool_results WHERE operation_key=?1",
                    [key],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
        {
            return Ok(serde_json::from_str(&json)?);
        }
        let result = action(&tx)?;
        if let Some(key) = key {
            tx.execute(
                "INSERT INTO inbound_tool_results(operation_key,result_json) VALUES (?1,?2)",
                params![key, serde_json::to_string(&result)?],
            )?;
        }
        if let Some(permit) = permit {
            permit.record_hook(&tx, &serde_json::json!({"hook":result}))?;
        }
        tx.commit()?;
        Ok(result)
    }

    pub fn list_active_watch_rules(&self, at_ms: i64) -> Result<Vec<WatchRule>> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM watch_rules WHERE expires_at_ms IS NOT NULL AND expires_at_ms <= ?1",
            params![at_ms],
        )?;
        let mut stmt = conn.prepare(
            "SELECT id, source, conversation_id, keyword_regex, note, expires_at_ms, created_at_ms
             FROM watch_rules
             WHERE expires_at_ms IS NULL OR expires_at_ms > ?1
             ORDER BY id ASC",
        )?;
        let iter = stmt.query_map(params![at_ms], |row| {
            Ok(WatchRule {
                id: row.get(0)?,
                source: row.get(1)?,
                conversation_id: row.get(2)?,
                keyword_regex: row.get(3)?,
                note: row.get(4)?,
                expires_at_ms: row.get(5)?,
                created_at_ms: row.get(6)?,
            })
        })?;
        iter.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    // ---- Patrol Runs & Atomic Outbox Commit ----

    pub fn record_patrol_run_and_outbox(
        &self,
        run: &PatrolRunRecord,
        outbox: Option<&OutboundDeliveryRecord>,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::insert_patrol_run_and_outbox_in_tx(&tx, run, outbox)?;
        tx.commit()?;
        Ok(())
    }

    fn insert_patrol_run_and_outbox_in_tx(
        tx: &Connection,
        run: &PatrolRunRecord,
        outbox: Option<&OutboundDeliveryRecord>,
    ) -> Result<()> {
        tx.execute(
            "INSERT OR IGNORE INTO patrol_runs (
                id, trigger_kind, from_event_id, to_event_id, events_count,
                backend, has_findings, main_woken, notification_delivered,
                duration_ms, report_json, created_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                run.id,
                run.trigger_kind,
                run.from_event_id,
                run.to_event_id,
                run.events_count as i64,
                run.backend,
                i64::from(run.has_findings),
                i64::from(run.main_woken),
                i64::from(run.notification_delivered),
                run.duration_ms,
                run.report_json,
                run.created_at_ms,
            ],
        )?;
        if let Some(ob) = outbox {
            insert_delivery(tx, ob, true)?;
        }
        Ok(())
    }

    fn read_pending_patrol_batch(
        row: &rusqlite::Row<'_>,
    ) -> rusqlite::Result<PendingPatrolBatchRecord> {
        Ok(PendingPatrolBatchRecord {
            batch_key: row.get(0)?,
            consumer_id: row.get(1)?,
            run_id: row.get(2)?,
            delivery_id: row.get(3)?,
            trigger_kind: row.get(4)?,
            from_event_id: row.get(5)?,
            to_event_id: row.get(6)?,
            ack_event_id: row.get(7)?,
            events_count: row.get::<_, i64>(8)? as usize,
            advance_cursor: row.get::<_, i64>(9)? != 0,
            enqueue_mailbox: row.get::<_, i64>(10)? != 0,
            duration_ms: row.get(11)?,
            backend: row.get(12)?,
            event_ids_json: row.get(13)?,
            report_json: row.get(14)?,
            materialized_json: row.get(15)?,
            outbox_committed: row.get::<_, i64>(16)? != 0,
            created_at_ms: row.get(17)?,
            updated_at_ms: row.get(18)?,
        })
    }

    pub(crate) fn save_pending_patrol_batch(
        &self,
        rec: &PendingPatrolBatchRecord,
    ) -> Result<PendingPatrolBatchRecord> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO pending_patrol_batches (
                batch_key, consumer_id, run_id, delivery_id, trigger_kind,
                from_event_id, to_event_id, ack_event_id, events_count,
                advance_cursor, enqueue_mailbox, duration_ms, backend,
                event_ids_json, report_json, materialized_json, outbox_committed,
                created_at_ms, updated_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
            ON CONFLICT(batch_key) DO NOTHING",
            params![
                rec.batch_key,
                rec.consumer_id,
                rec.run_id,
                rec.delivery_id,
                rec.trigger_kind,
                rec.from_event_id,
                rec.to_event_id,
                rec.ack_event_id,
                rec.events_count as i64,
                i64::from(rec.advance_cursor),
                i64::from(rec.enqueue_mailbox),
                rec.duration_ms,
                rec.backend,
                rec.event_ids_json,
                rec.report_json,
                rec.materialized_json,
                i64::from(rec.outbox_committed),
                rec.created_at_ms,
                rec.updated_at_ms,
            ],
        )?;
        tx.execute(
            "DELETE FROM patrol_time_failures WHERE batch_key=?1",
            [&rec.batch_key],
        )?;
        let stored = tx.query_row(
            "SELECT batch_key, consumer_id, run_id, delivery_id, trigger_kind,
                    from_event_id, to_event_id, ack_event_id, events_count,
                    advance_cursor, enqueue_mailbox, duration_ms, backend,
                    event_ids_json, report_json, materialized_json, outbox_committed,
                    created_at_ms, updated_at_ms
             FROM pending_patrol_batches WHERE batch_key = ?1",
            [&rec.batch_key],
            Self::read_pending_patrol_batch,
        )?;
        tx.commit()?;
        Ok(stored)
    }

    pub(crate) fn get_pending_patrol_batch(
        &self,
        batch_key: &str,
    ) -> Result<Option<PendingPatrolBatchRecord>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT batch_key, consumer_id, run_id, delivery_id, trigger_kind,
                    from_event_id, to_event_id, ack_event_id, events_count,
                    advance_cursor, enqueue_mailbox, duration_ms, backend,
                    event_ids_json, report_json, materialized_json, outbox_committed,
                    created_at_ms, updated_at_ms
             FROM pending_patrol_batches WHERE batch_key = ?1",
            [batch_key],
            Self::read_pending_patrol_batch,
        )
        .optional()
        .map_err(Into::into)
    }

    pub(crate) fn list_pending_patrol_batches(
        &self,
        consumer_id: &str,
    ) -> Result<Vec<PendingPatrolBatchRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT batch_key, consumer_id, run_id, delivery_id, trigger_kind,
                    from_event_id, to_event_id, ack_event_id, events_count,
                    advance_cursor, enqueue_mailbox, duration_ms, backend,
                    event_ids_json, report_json, materialized_json, outbox_committed,
                    created_at_ms, updated_at_ms
             FROM pending_patrol_batches
             WHERE consumer_id = ?1
             ORDER BY created_at_ms ASC, rowid ASC",
        )?;
        let iter = stmt.query_map([consumer_id], Self::read_pending_patrol_batch)?;
        iter.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub(crate) fn clear_pending_patrol_batches(&self, consumer_id: &str) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM patrol_time_failures WHERE consumer_id=?1",
            [consumer_id],
        )?;
        tx.execute(
            "DELETE FROM pending_patrol_batches WHERE consumer_id = ?1",
            [consumer_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn record_first_patrol_validation_failure(
        &self,
        key: &str,
        consumer: &str,
        to: i64,
    ) -> Result<bool> {
        // The v5 table originally counted invalid timestamps. It stores one
        // retry marker per batch for any locally rejected proposal field.
        Ok(self.lock().execute(
            "INSERT OR IGNORE INTO patrol_time_failures (batch_key, consumer_id, to_event_id) VALUES (?1, ?2, ?3)",
            params![key, consumer, to],
        )? == 1)
    }

    pub(crate) fn fast_tracked_ids(
        &self,
        consumer: &str,
    ) -> Result<std::collections::BTreeSet<i64>> {
        let conn = self.lock();
        let mut stmt =
            conn.prepare("SELECT event_id FROM patrol_fast_tracked WHERE consumer_id=?1")?;
        Ok(stmt
            .query_map([consumer], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn record_fast_tracked_ids(&self, consumer: &str, ids: &[i64]) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for id in ids {
            tx.execute(
                "INSERT OR IGNORE INTO patrol_fast_tracked VALUES (?1, ?2)",
                params![consumer, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn forget_fast_tracked_ids(&self, consumer: &str, through: i64) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM patrol_time_failures WHERE consumer_id=?1 AND to_event_id<=?2",
            params![consumer, through],
        )?;
        tx.execute(
            "DELETE FROM patrol_fast_tracked WHERE consumer_id=?1 AND event_id<=?2",
            params![consumer, through],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn repair_patrol_verdict(
        &self,
        key: &str,
        report: &str,
        materialized: &str,
    ) -> Result<()> {
        self.lock().execute("UPDATE pending_patrol_batches SET report_json=?2, materialized_json=?3, updated_at_ms=?4
            WHERE batch_key=?1 AND outbox_committed=0", params![key, report, materialized, now_ms()])?;
        Ok(())
    }

    pub(crate) fn update_pending_patrol_materialized(
        &self,
        batch_key: &str,
        materialized_json: &str,
    ) -> Result<()> {
        self.lock().execute(
            "UPDATE pending_patrol_batches
             SET materialized_json = ?2, updated_at_ms = ?3
             WHERE batch_key = ?1",
            params![batch_key, materialized_json, now_ms()],
        )?;
        Ok(())
    }

    pub(crate) fn commit_patrol_batch_outbox(
        &self,
        batch_key: &str,
        run: &PatrolRunRecord,
        outbox: Option<&OutboundDeliveryRecord>,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::insert_patrol_run_and_outbox_in_tx(&tx, run, outbox)?;
        tx.execute(
            "UPDATE pending_patrol_batches
             SET outbox_committed = 1, updated_at_ms = ?2
             WHERE batch_key = ?1",
            params![batch_key, now_ms()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn delete_pending_patrol_batch(&self, batch_key: &str) -> Result<()> {
        self.lock().execute(
            "DELETE FROM pending_patrol_batches WHERE batch_key = ?1",
            [batch_key],
        )?;
        Ok(())
    }

    pub fn mark_patrol_notification_delivered(&self, run_id: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE patrol_runs SET main_woken = 1, notification_delivered = 1 WHERE id = ?1",
            params![run_id],
        )?;
        Ok(())
    }

    pub fn list_patrol_runs(&self, limit: usize) -> Result<Vec<PatrolRunRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, trigger_kind, from_event_id, to_event_id, events_count,
                    backend, has_findings, main_woken, notification_delivered,
                    duration_ms, report_json, created_at_ms
             FROM patrol_runs ORDER BY created_at_ms DESC LIMIT ?1",
        )?;
        let iter = stmt.query_map(params![limit as i64], |row| {
            Ok(PatrolRunRecord {
                id: row.get(0)?,
                trigger_kind: row.get(1)?,
                from_event_id: row.get(2)?,
                to_event_id: row.get(3)?,
                events_count: row.get::<_, i64>(4)? as usize,
                backend: row.get(5)?,
                has_findings: row.get::<_, i64>(6)? != 0,
                main_woken: row.get::<_, i64>(7)? != 0,
                notification_delivered: row.get::<_, i64>(8)? != 0,
                duration_ms: row.get(9)?,
                report_json: row.get(10)?,
                created_at_ms: row.get(11)?,
            })
        })?;
        iter.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    // ---- Outbound Deliveries (Crash-Safe Outbox) ----

    pub fn insert_outbound_delivery(&self, record: &OutboundDeliveryRecord) -> Result<()> {
        insert_delivery(&self.lock(), record, false)?;
        Ok(())
    }

    pub(crate) fn enqueue_inbound_notice(
        &self,
        channel: &str,
        id: i64,
        delivery: &OutboundDeliveryRecord,
    ) -> Result<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pending: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM inbound_updates
             WHERE channel=?1 AND update_id=?2 AND status='pending')",
            params![channel, id],
            |row| row.get(0),
        )?;
        let inserted = pending && insert_delivery(&tx, delivery, true)?;
        tx.commit()?;
        Ok(inserted)
    }

    pub(crate) fn complete_chat_turn(
        &self,
        session: &str,
        turn: &CompletedChatTurn,
        channel: &str,
        id: Option<i64>,
        outbox: Option<&OutboundDeliveryRecord>,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(id) = id {
            anyhow::ensure!(
                !Self::unfinished_calendar_request(&tx, channel, id)?,
                "calendar operation still awaits reconciliation"
            );
            let changed = tx.execute(
                "UPDATE inbound_updates SET status='done', claimed_at_ms=NULL, turn_json=NULL, updated_at_ms=?3
                 WHERE channel=?1 AND update_id=?2 AND status='pending'", params![channel, id, now_ms()]
            )?;
            if changed == 0 {
                return Ok(());
            }
            tx.execute(
                "DELETE FROM inbound_tool_results WHERE operation_key GLOB ?1",
                [format!("inbound:{channel}:{id}:*")],
            )?;
        }
        let user = Self::insert_chat_message(&tx, session, "user", &turn.input, None, None)?;
        if let Some(id) = id {
            // Retain the authored text independently of the stamped prompt.
            tx.execute("UPDATE chat_messages SET content_json=json_set(content_json,'$.author_text',
                (SELECT payload_text FROM inbound_updates WHERE channel=?2 AND update_id=?3)) WHERE id=?1",
                params![user.id,channel,id])?;
        }
        if !turn.attachments.is_empty() {
            tx.execute(
                "UPDATE chat_messages SET content_json=json_set(content_json, '$.attachments', json(?2)) WHERE id=?1",
                params![user.id, serde_json::to_string(&turn.attachments)?],
            )?;
        }
        Self::insert_chat_message(&tx, session, "assistant", &turn.reply, None, None)?;
        if let Some(delivery) = outbox {
            insert_delivery(&tx, delivery, false)?;
        }
        tx.commit()?;
        if id.is_some() {
            self.inbound_progress.notify_one();
            self.wakeup_notify.notify_waiters();
        }
        Ok(())
    }

    pub(crate) fn outbox_text_parts_sent(&self, id: &str) -> Result<usize> {
        Ok(self.lock().query_row(
            "SELECT text_parts_sent FROM outbound_deliveries WHERE delivery_id=?1",
            [id],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn mark_outbox_text_part(&self, id: &str, index: usize) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE outbound_deliveries SET text_parts_sent=?2+1, updated_at_ms=?3
             WHERE delivery_id=?1 AND status='pending' AND text_parts_sent=?2",
            params![id, index, now_ms()],
        )?;
        anyhow::ensure!(changed == 1, "outbox text progress changed for {id}");
        Ok(())
    }

    pub fn commit_inbound_to_reply_outbox(
        &self,
        channel: &str,
        inbound_update_id: Option<i64>,
        outbox: &OutboundDeliveryRecord,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(uid) = inbound_update_id {
            tx.execute(
                "UPDATE inbound_updates SET status = 'done', claimed_at_ms = NULL, updated_at_ms = ?3
                 WHERE channel = ?1 AND update_id = ?2",
                params![channel, uid, now_ms()],
            )?;
        }
        insert_delivery(&tx, outbox, false)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn get_outbound_delivery(&self, id: &str) -> Result<Option<OutboundDeliveryRecord>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT delivery_id, kind, payload_json, status, created_at_ms, updated_at_ms
             FROM outbound_deliveries WHERE delivery_id = ?1",
                [id],
                read_delivery,
            )
            .optional()?)
    }

    pub(crate) fn outbox_high_water(&self) -> Result<i64> {
        Ok(self.lock().query_row(
            "SELECT COALESCE(MAX(rowid), 0) FROM outbound_deliveries",
            [],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn pending_outbox_page(
        &self,
        after: i64,
        through: i64,
    ) -> Result<Vec<(i64, String)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT rowid, delivery_id FROM outbound_deliveries
             WHERE rowid > ?1 AND rowid <= ?2 AND status = 'pending' AND claim_until_ms <= ?3
             ORDER BY rowid LIMIT 64",
        )?;
        let rows = stmt.query_map(params![after, through, now_ms()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn mark_outbound_delivery_sent(&self, delivery_id: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE outbound_deliveries SET status = 'sent', updated_at_ms = ?2 WHERE delivery_id = ?1",
            params![delivery_id, now_ms()],
        )?;
        Ok(())
    }

    pub(crate) fn claim_outbox(
        &self,
        id: &str,
        token: &str,
        lease_ms: i64,
    ) -> Result<OutboxClaimOutcome> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();
        let existing: Option<(String, i64)> = tx
            .query_row(
                "SELECT status, claim_until_ms FROM outbound_deliveries WHERE delivery_id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match existing {
            None => {
                tx.commit()?;
                Ok(OutboxClaimOutcome::Missing)
            }
            Some((status, _)) if status == "sent" => {
                tx.commit()?;
                Ok(OutboxClaimOutcome::AlreadySent)
            }
            Some((_, until_ms)) if until_ms > now => {
                tx.commit()?;
                Ok(OutboxClaimOutcome::Leased { until_ms })
            }
            Some(_) => {
                let record = tx.query_row(
                    "UPDATE outbound_deliveries SET claim_token=?2, claim_until_ms=?3
                     WHERE delivery_id=?1 AND status='pending'
                     RETURNING delivery_id, kind, payload_json, status, created_at_ms, updated_at_ms",
                    params![id, token, now + lease_ms],
                    read_delivery,
                )?;
                tx.commit()?;
                Ok(OutboxClaimOutcome::Claimed(record))
            }
        }
    }

    pub fn is_outbox_pending(&self, id: &str) -> Result<bool> {
        Ok(self
            .get_outbound_delivery(id)?
            .is_some_and(|row| row.status == "pending"))
    }

    pub(crate) fn renew_outbox_claim(&self, id: &str, token: &str, lease_ms: i64) -> Result<bool> {
        Ok(self.lock().execute(
            "UPDATE outbound_deliveries SET claim_until_ms=?3 WHERE delivery_id=?1 AND claim_token=?2",
            params![id, token, now_ms() + lease_ms],
        )? == 1)
    }

    pub(crate) fn release_outbox_claim(&self, id: &str, token: &str) -> Result<()> {
        self.lock().execute(
            "UPDATE outbound_deliveries SET claim_token=NULL, claim_until_ms=0 WHERE delivery_id=?1 AND claim_token=?2",
            params![id, token],
        )?;
        Ok(())
    }

    pub fn is_outbox_sent(&self, id: &str) -> Result<bool> {
        Ok(self
            .get_outbound_delivery(id)?
            .is_some_and(|row| row.status == "sent"))
    }

    pub(crate) fn rendered_outbox_report(&self, id: &str) -> Result<Option<(String, bool)>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT json_extract(payload_json, '$.rendered_report'),
                    COALESCE(json_extract(payload_json, '$.report_text_sent'), 0)
             FROM outbound_deliveries WHERE delivery_id = ?1",
                [id],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get(1)?)),
            )
            .optional()?
            .and_then(|(text, sent)| text.map(|text| (text, sent))))
    }

    pub(crate) fn cache_outbox_report(
        &self,
        delivery_id: &str,
        session_key: &str,
        text: &str,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let written = tx.execute(
            "UPDATE outbound_deliveries SET payload_json = json_set(payload_json, '$.rendered_report', ?2)
             WHERE delivery_id = ?1 AND status = 'pending' AND json_extract(payload_json, '$.rendered_report') IS NULL",
            params![delivery_id, text],
        )?;
        if written != 0 && !text.is_empty() {
            Self::insert_chat_message(&tx, session_key, "background_summary", text, None, None)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn mark_outbox_report_text_sent(&self, id: &str) -> Result<()> {
        self.lock().execute(
            "UPDATE outbound_deliveries SET payload_json = json_set(payload_json, '$.report_text_sent', 1)
             WHERE delivery_id = ?1 AND status = 'pending'",
            [id],
        )?;
        Ok(())
    }

    pub fn list_pending_outbound_deliveries(&self) -> Result<Vec<OutboundDeliveryRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT delivery_id, kind, payload_json, status, created_at_ms, updated_at_ms
             FROM outbound_deliveries
             WHERE status = 'pending'
             ORDER BY created_at_ms ASC",
        )?;
        let iter = stmt.query_map([], read_delivery)?;
        iter.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub(crate) fn queue_briefing(
        &self,
        delivery: &OutboundDeliveryRecord,
        digest: &[DigestItem],
        chat_id: Option<&str>,
        reports: &[proactivity::BriefingReport],
    ) -> Result<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = insert_delivery(&tx, delivery, true)?;
        if inserted {
            Self::fold_briefing_reports(&tx, chat_id, reports)?;
            for item in digest {
                tx.execute(
                    "INSERT INTO pending_briefing_digest
                        (digest_id, delivery_id, conversation_title, summary, importance)
                     SELECT id, ?2, conversation_title, summary, importance FROM digest_buffer
                     WHERE id = ?1 AND conversation_title IS ?3 AND summary = ?4
                        AND importance = ?5 AND flushed_at_ms IS NULL",
                    params![
                        item.id,
                        delivery.delivery_id,
                        item.conversation_title,
                        item.summary,
                        item.importance
                    ],
                )?;
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    pub(crate) fn finish_briefing_delivery(
        &self,
        id: &str,
        receipt: &BriefingReceipt,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();
        let sent = tx.execute(
            "UPDATE outbound_deliveries SET status = 'sent', updated_at_ms = ?2
             WHERE delivery_id = ?1 AND status = 'pending'",
            params![id, now],
        )?;
        if sent != 0 {
            tx.execute(
                "UPDATE digest_buffer AS d SET flushed_at_ms = ?2 WHERE flushed_at_ms IS NULL
                 AND EXISTS (SELECT 1 FROM pending_briefing_digest AS p
                    WHERE p.delivery_id = ?1 AND p.digest_id = d.id AND p.summary = d.summary
                      AND p.conversation_title IS d.conversation_title AND p.importance = d.importance)",
                params![id, now],
            )?;
            tx.execute(
                "DELETE FROM pending_briefing_digest WHERE delivery_id = ?1",
                [id],
            )?;
            tx.execute(
                "INSERT INTO runtime_kv (key, value_json, updated_at_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json, updated_at_ms=excluded.updated_at_ms
                 WHERE excluded.value_json > runtime_kv.value_json",
                params![receipt.kind.last_delivered_key(), receipt.date.to_string(), now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn queue_reschedule_prompt(
        &self,
        channel: &str,
        chat_id: &str,
        user_id: &str,
        event_id: &str,
        event_version: i64,
        delivery: &OutboundDeliveryRecord,
    ) -> Result<()> {
        self.queue_reschedule_prompt_for_update(
            channel,
            chat_id,
            user_id,
            event_id,
            event_version,
            delivery,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn queue_reschedule_prompt_for_update(
        &self,
        channel: &str,
        chat_id: &str,
        user_id: &str,
        event_id: &str,
        event_version: i64,
        delivery: &OutboundDeliveryRecord,
        inbound_update_id: Option<i64>,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();
        if let Some(rs_uid) = inbound_update_id {
            // Freeze the earlier reschedule binding (or 'null') on any pending dialogue
            // turns queued BEFORE this reschedule button/quick-reply in update order.
            tx.execute(
                "UPDATE inbound_updates AS i
                 SET reschedule_json = COALESCE(
                     (SELECT json_object('request_id', p.request_id, 'event_id', p.event_id, 'event_version', p.event_version)
                      FROM pending_reschedules p
                      WHERE p.channel = i.channel
                        AND p.chat_id = i.chat_id
                        AND p.user_id = i.user_id
                        AND p.expires_at_ms > ?5),
                     'null'
                 )
                 WHERE i.channel = ?1
                   AND i.chat_id = ?2
                   AND i.user_id = ?3
                   AND i.status = 'pending'
                   AND i.inbound_lane IN ('agent', 'direct')
                   AND i.update_id < ?4
                   AND i.reschedule_json IS NULL",
                params![channel, chat_id, user_id, rs_uid, now],
            )?;
        }
        insert_delivery(&tx, delivery, false)?;
        tx.execute(
            "INSERT INTO pending_reschedules (channel, chat_id, user_id, request_id, event_id, expires_at_ms, event_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (channel, chat_id, user_id) DO UPDATE SET request_id=excluded.request_id,
                event_id=excluded.event_id, expires_at_ms=excluded.expires_at_ms, event_version=excluded.event_version",
            params![channel, chat_id, user_id, delivery.delivery_id, event_id, now + 30 * 60_000, event_version],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn pending_reschedule(
        &self,
        channel: &str,
        chat_id: &str,
        user_id: &str,
    ) -> Result<Option<PendingReschedule>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT request_id, event_id, event_version FROM pending_reschedules
             WHERE channel = ?1 AND chat_id = ?2 AND user_id = ?3 AND expires_at_ms > ?4",
                params![channel, chat_id, user_id, now_ms()],
                |row| {
                    Ok(PendingReschedule {
                        request_id: row.get(0)?,
                        event_id: row.get(1)?,
                        event_version: row.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    /// Freeze the card context (including no card) in dispatch order, before a
    /// subsequent button can replace it. Retries use the original binding.
    pub(crate) fn bind_inbound_reschedule(
        &self,
        channel: &str,
        update_id: i64,
    ) -> Result<Option<PendingReschedule>> {
        let saved: String = self.lock().query_row(
            "UPDATE inbound_updates AS i SET reschedule_json = COALESCE(reschedule_json,
                (SELECT json_object('request_id', p.request_id, 'event_id', p.event_id, 'event_version', p.event_version)
                 FROM pending_reschedules p WHERE p.channel=i.channel AND p.chat_id=i.chat_id
                 AND p.user_id=i.user_id AND p.expires_at_ms > ?3), 'null')
             WHERE channel=?1 AND update_id=?2 RETURNING reschedule_json",
            params![channel, update_id, now_ms()],
            |row| row.get(0),
        )?;
        Ok(serde_json::from_str(&saved)?)
    }

    pub(crate) fn finish_pending_reschedule(&self, pending: &PendingReschedule) -> Result<()> {
        self.lock().execute(
            "DELETE FROM pending_reschedules WHERE request_id = ?1",
            [&pending.request_id],
        )?;
        Ok(())
    }

    pub(crate) fn is_current_reschedule_prompt(&self, delivery_id: &str) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS (SELECT 1 FROM pending_reschedules WHERE request_id = ?1 AND expires_at_ms > ?2)",
            params![delivery_id, now_ms()], |row| row.get(0),
        )?)
    }

    // ---- Inbound Updates (Crash-Safe Telegram Queue) ----

    pub fn enqueue_inbound_update(&self, rec: &InboundUpdateRecord) -> Result<bool> {
        Self::insert_inbound_update(&self.lock(), rec)
    }

    fn has_degraded_quick_reply_in(
        conn: &Connection,
        channel: &str,
        chat_id: &str,
        text: &str,
        update_id: Option<i64>,
    ) -> bool {
        if channel == "telegram" {
            return false;
        }
        if let Some(uid) = update_id {
            let key = format!("inbound:{channel}:{uid}:quick_reply");
            if conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM inbound_tool_results WHERE operation_key = ?1)",
                    [&key],
                    |r| r.get::<_, bool>(0),
                )
                .unwrap_or(false)
            {
                return true;
            }
        }
        let Some(cmd) = crate::channels::parse_quick_reply_command(text) else {
            return false;
        };
        let Ok(mut stmt) = conn.prepare(
            "SELECT card_id, payload_json
             FROM channel_cards
             WHERE channel = ?1 AND chat_id = ?2 AND message_id != ''
               AND status IN ('open', 'confirmed', 'dismissed')
             ORDER BY updated_at_ms DESC, rowid DESC
             LIMIT 10",
        ) else {
            return false;
        };
        let Ok(rows) = stmt.query_map(params![channel, chat_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) else {
            return false;
        };
        let mut active: Vec<(String, Vec<serde_json::Value>)> = Vec::new();
        for (card_id, payload_json) in rows.flatten() {
            let Ok(meta) = serde_json::from_str::<serde_json::Value>(&payload_json) else {
                continue;
            };
            let Some(options) = meta.get("quick_replies").and_then(|v| v.as_array()) else {
                continue;
            };
            if !options.is_empty() {
                active.push((card_id, options.clone()));
            }
        }
        if active.is_empty() {
            return false;
        }
        if let Some(tag) = cmd.tag {
            let tag_lower = tag.to_ascii_lowercase();
            active
                .iter()
                .filter(|(card_id, _)| card_id.to_ascii_lowercase().ends_with(&tag_lower))
                .any(|(_, options)| {
                    options
                        .iter()
                        .any(|opt| opt["num"].as_u64() == Some(cmd.num as u64))
                })
        } else if active.len() > 1 {
            true
        } else {
            active[0]
                .1
                .iter()
                .any(|opt| opt["num"].as_u64() == Some(cmd.num as u64))
        }
    }

    pub(crate) fn is_direct_inbound_chat_event(
        &self,
        channel: &str,
        chat_id: &str,
        text: &str,
        inbound_update_id: Option<i64>,
    ) -> bool {
        let has_media = channel == "telegram"
            && inbound_update_id
                .and_then(|id| self.has_telegram_files(id).ok())
                .unwrap_or(false);
        if crate::channels::controls::is_direct_user_command(text, has_media) {
            return true;
        }
        let conn = self.lock();
        if let Some(uid) = inbound_update_id
            && conn
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM inbound_updates
                        WHERE channel = ?1 AND update_id = ?2
                          AND status = 'pending' AND inbound_lane = 'direct'
                    )",
                    params![channel, uid],
                    |r| r.get::<_, bool>(0),
                )
                .unwrap_or(false)
        {
            return true;
        }
        !has_media
            && Self::has_degraded_quick_reply_in(&conn, channel, chat_id, text, inbound_update_id)
    }

    fn insert_inbound_update(conn: &Connection, rec: &InboundUpdateRecord) -> Result<bool> {
        let private_pair = rec.channel == "telegram" && rec.kind == "private_pair";
        let private_command = rec.channel == "telegram" && rec.kind == "private_command";
        let mut lane = crate::channels::controls::classify_inbound_lane(
            &rec.kind,
            &rec.payload_text,
            false,
        );
        if lane == "agent"
            && rec.kind == "message"
            && Self::has_degraded_quick_reply_in(
                conn,
                &rec.channel,
                &rec.chat_id,
                &rec.payload_text,
                Some(rec.update_id),
            )
        {
            lane = "direct";
        }
        let kind = if private_pair || private_command {
            "message"
        } else {
            &rec.kind
        };
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO inbound_updates (
                channel, update_id, kind, chat_id, user_id, callback_id,
                payload_text, status, claimed_at_ms, created_at_ms, updated_at_ms,
                telegram_private_pair, telegram_private_command, inbound_lane
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9, ?10, ?11, ?12, ?13)",
            params![
                rec.channel,
                rec.update_id,
                kind,
                rec.chat_id,
                rec.user_id,
                rec.callback_id,
                rec.payload_text,
                rec.status,
                rec.created_at_ms,
                rec.updated_at_ms,
                private_pair,
                private_command,
                lane,
            ],
        )?;
        Ok(inserted > 0)
    }

    pub fn reset_inbound_update_claims(&self, channel: &str) -> Result<()> {
        self.lock().execute(
            "UPDATE inbound_updates
             SET claimed_at_ms = NULL
             WHERE channel = ?1 AND status = 'pending'",
            [channel],
        )?;
        Ok(())
    }

    pub fn claim_unclaimed_inbound_updates(
        &self,
        channel: &str,
    ) -> Result<Vec<InboundUpdateRecord>> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pending = {
            let mut stmt = tx.prepare(
                "SELECT channel, update_id, CASE WHEN telegram_private_pair THEN 'private_pair' ELSE kind END,
                        chat_id, user_id, callback_id,
                        payload_text, status, created_at_ms, updated_at_ms, inbound_lane
                 FROM inbound_updates AS i
                 WHERE channel = ?1 AND status = 'pending' AND claimed_at_ms IS NULL AND retry_after_ms <= ?2
                   AND NOT EXISTS (
                       SELECT 1 FROM inbound_updates AS prior
                       WHERE prior.channel = i.channel
                         AND prior.chat_id = i.chat_id
                         AND prior.status = 'pending'
                         AND prior.update_id < i.update_id
                         AND CASE i.inbound_lane
                               WHEN 'callback' THEN
                                 (prior.inbound_lane = 'callback'
                                  AND prior.claimed_at_ms IS NULL
                                  AND prior.retry_after_ms <= ?2)
                                 OR (i.payload_text LIKE 'c:%:rs'
                                     AND prior.inbound_lane = 'callback'
                                     AND prior.payload_text LIKE 'c:%:rs')
                               WHEN 'direct' THEN
                                 prior.inbound_lane = 'barrier'
                                 OR (prior.inbound_lane = 'direct' AND prior.claimed_at_ms IS NULL)
                               ELSE 1
                             END
                   )
                 ORDER BY update_id ASC",
            )?;
            let rows = stmt.query_map(params![channel, now_ms()], |row| {
                Ok((
                    InboundUpdateRecord {
                        channel: row.get(0)?,
                        update_id: row.get(1)?,
                        kind: row.get(2)?,
                        chat_id: row.get(3)?,
                        user_id: row.get(4)?,
                        callback_id: row.get(5)?,
                        payload_text: row.get(6)?,
                        status: row.get(7)?,
                        created_at_ms: row.get(8)?,
                        updated_at_ms: row.get(9)?,
                    },
                    row.get::<_, String>(10)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if !pending.is_empty() {
            let now = now_ms();
            // Claim at most one non-callback update per `(chat_id, inbound_lane)` per transaction;
            // `recover_pending_inbound` loops immediately so queued batches dispatch in strict
            // `update_id ASC` order while callbacks and direct commands bypass in-flight or queued
            // agent turns.
            let mut claimed_chat_lanes = std::collections::HashSet::new();
            let mut filtered = Vec::with_capacity(pending.len());
            for (rec, lane) in pending {
                if lane == "callback"
                    || claimed_chat_lanes.insert((rec.chat_id.clone(), lane))
                {
                    tx.execute(
                        "UPDATE inbound_updates
                         SET claimed_at_ms = ?3, updated_at_ms = ?3
                         WHERE channel = ?1 AND update_id = ?2 AND status = 'pending'",
                        params![channel, rec.update_id, now],
                    )?;
                    filtered.push(rec);
                }
            }
            tx.commit()?;
            return Ok(filtered);
        }
        tx.commit()?;
        Ok(Vec::new())
    }

    pub fn claim_unclaimed_inbound_messages(
        &self,
        channel: &str,
    ) -> Result<Vec<InboundUpdateRecord>> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();
        let pending = {
            let mut stmt = tx.prepare(
                "SELECT channel, update_id, kind, chat_id, user_id, callback_id,
                        payload_text, status, created_at_ms, updated_at_ms, inbound_lane
                 FROM inbound_updates AS i
                 WHERE channel = ?1
                   AND kind = 'message'
                   AND telegram_private_pair = 0
                   AND status = 'pending'
                   AND claimed_at_ms IS NULL
                   AND retry_after_ms <= ?2
                   AND NOT EXISTS (
                       SELECT 1 FROM inbound_updates AS prior
                       WHERE prior.channel = i.channel
                         AND prior.chat_id = i.chat_id
                         AND prior.status = 'pending'
                         AND prior.update_id < i.update_id
                         AND CASE i.inbound_lane
                               WHEN 'direct' THEN
                                 prior.inbound_lane = 'barrier'
                                 OR (prior.inbound_lane = 'direct' AND prior.claimed_at_ms IS NULL)
                               ELSE 1
                             END
                   )
                 ORDER BY update_id ASC",
            )?;
            let rows = stmt.query_map(params![channel, now], |row| {
                Ok((
                    InboundUpdateRecord {
                        channel: row.get(0)?,
                        update_id: row.get(1)?,
                        kind: row.get(2)?,
                        chat_id: row.get(3)?,
                        user_id: row.get(4)?,
                        callback_id: row.get(5)?,
                        payload_text: row.get(6)?,
                        status: row.get(7)?,
                        created_at_ms: row.get(8)?,
                        updated_at_ms: row.get(9)?,
                    },
                    row.get::<_, String>(10)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut claimed_chat_lanes = std::collections::HashSet::new();
        let mut filtered = Vec::with_capacity(pending.len());
        for (rec, lane) in pending {
            if claimed_chat_lanes.insert((rec.chat_id.clone(), lane)) {
                tx.execute(
                    "UPDATE inbound_updates
                     SET claimed_at_ms = ?3, updated_at_ms = ?3
                     WHERE channel = ?1 AND update_id = ?2 AND status = 'pending'",
                    params![channel, rec.update_id, now],
                )?;
                filtered.push(rec);
            }
        }
        tx.commit()?;
        Ok(filtered)
    }

    pub fn try_claim_inbound_update(&self, channel: &str, update_id: i64) -> Result<bool> {
        let now = now_ms();
        let rows = self.lock().execute(
            "UPDATE inbound_updates AS i
             SET claimed_at_ms = ?3, updated_at_ms = ?3
             WHERE channel = ?1 AND update_id = ?2 AND status = 'pending' AND claimed_at_ms IS NULL AND retry_after_ms <= ?3
               AND NOT EXISTS (
                 SELECT 1 FROM inbound_updates AS prior
                 WHERE prior.channel = i.channel
                   AND prior.chat_id = i.chat_id
                   AND prior.status = 'pending'
                   AND prior.update_id < i.update_id
                   AND CASE i.inbound_lane
                         WHEN 'callback' THEN
                           (prior.inbound_lane = 'callback'
                            AND prior.claimed_at_ms IS NULL
                            AND prior.retry_after_ms <= ?3)
                           OR (i.payload_text LIKE 'c:%:rs'
                               AND prior.inbound_lane = 'callback'
                               AND prior.payload_text LIKE 'c:%:rs')
                         WHEN 'direct' THEN
                           prior.inbound_lane = 'barrier'
                           OR (prior.inbound_lane = 'direct' AND prior.claimed_at_ms IS NULL)
                         ELSE 1
                       END
               )",
            params![channel, update_id, now],
        )?;
        Ok(rows > 0)
    }

    pub fn release_inbound_update_claim(&self, channel: &str, update_id: i64) -> Result<()> {
        self.lock().execute(
            "UPDATE inbound_updates
             SET claimed_at_ms = NULL, updated_at_ms = ?3
             WHERE channel = ?1 AND update_id = ?2 AND status = 'pending'",
            params![channel, update_id, now_ms()],
        )?;
        Ok(())
    }

    pub(crate) fn reclassify_inbound_update_to_agent(
        &self,
        channel: &str,
        update_id: i64,
    ) -> Result<()> {
        self.lock().execute(
            "UPDATE inbound_updates
             SET inbound_lane = 'agent', updated_at_ms = ?3
             WHERE channel = ?1 AND update_id = ?2 AND status = 'pending'",
            params![channel, update_id, now_ms()],
        )?;
        Ok(())
    }

    pub(crate) fn notify_inbound_progress(&self) {
        self.inbound_progress.notify_one();
    }

    pub(crate) async fn inbound_advanced(&self) {
        self.inbound_progress.notified().await;
    }

    pub(crate) fn is_next_chat_update(&self, channel: &str, chat: &str, id: i64) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS(
                SELECT 1 FROM inbound_updates AS i
                WHERE i.channel=?1 AND i.chat_id=?2 AND i.update_id=?3 AND i.status='pending'
                  AND NOT EXISTS (
                    SELECT 1 FROM inbound_updates AS prior
                    WHERE prior.channel = i.channel
                      AND prior.chat_id = i.chat_id
                      AND prior.status = 'pending'
                      AND prior.update_id < i.update_id
                      AND CASE i.inbound_lane
                            WHEN 'direct' THEN prior.inbound_lane IN ('direct', 'barrier')
                            ELSE 1
                          END
                  )
             )",
            params![channel, chat, id],
            |row| row.get(0),
        )?)
    }

    pub fn inbound_update_status(&self, channel: &str, update_id: i64) -> Result<Option<String>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT status FROM inbound_updates WHERE channel = ?1 AND update_id = ?2",
                params![channel, update_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn inbound_callback_receipt(
        &self,
        channel: &str,
        update_id: i64,
    ) -> Result<Option<String>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT callback_receipt FROM inbound_updates WHERE channel = ?1 AND update_id = ?2 AND status = 'done'",
                params![channel, update_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    pub fn complete_inbound_callback(
        &self,
        channel: &str,
        update_id: i64,
        receipt: &str,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE inbound_updates
             SET status = 'done', claimed_at_ms = NULL, callback_receipt = ?3, updated_at_ms = ?4
             WHERE channel = ?1 AND update_id = ?2",
            params![channel, update_id, receipt, now_ms()],
        )?;
        conn.execute(
            "DELETE FROM inbound_tool_results WHERE operation_key GLOB ?1",
            [format!("inbound:{channel}:{update_id}:*")],
        )?;
        drop(conn);
        self.inbound_progress.notify_one();
        Ok(())
    }

    pub(crate) fn fail_inbound_attempt(
        &self,
        channel: &str,
        id: i64,
        max_attempts: i64,
    ) -> Result<()> {
        let terminal = self.lock().query_row(
            "UPDATE inbound_updates SET attempts=attempts+1, claimed_at_ms=NULL, updated_at_ms=?3,
             retry_after_ms=?3 + (2000 << MIN(attempts, 7)),
             status=CASE WHEN attempts+1 >= ?4 THEN 'failed' ELSE 'pending' END
             WHERE channel=?1 AND update_id=?2 AND status='pending' RETURNING status='failed'",
            params![channel, id, now_ms(), max_attempts],
            |row| row.get::<_, bool>(0),
        ).optional()?;
        if terminal == Some(true) {
            self.inbound_progress.notify_one();
        }
        Ok(())
    }

    pub(crate) fn inbound_checkpoint(&self, channel: &str, id: i64) -> Result<Option<String>> {
        Ok(self.lock().query_row(
            "SELECT turn_json FROM inbound_updates WHERE channel=?1 AND update_id=?2",
            params![channel, id],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn inbound_has_tool_progress(&self, channel: &str, id: i64) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT COALESCE(json_array_length(turn_json,'$.observations'),0)>0
            OR COALESCE(json_extract(turn_json,'$.next_tool'),0)>0
            OR COALESCE(json_extract(turn_json,'$.completed_turns'),0)>0
            FROM inbound_updates WHERE channel=?1 AND update_id=?2",
            params![channel, id],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn save_inbound_checkpoint(&self, channel: &str, id: i64, json: &str) -> Result<()> {
        anyhow::ensure!(self.lock().execute(
            "UPDATE inbound_updates SET turn_json=?3 WHERE channel=?1 AND update_id=?2 AND status='pending'",
            params![channel, id, json],
        )? == 1, "inbound update is no longer pending");
        Ok(())
    }

    fn unfinished_calendar_request(conn: &Connection, channel: &str, id: i64) -> Result<bool> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM inbound_tool_results AS req
                 WHERE req.operation_key GLOB ?1 AND NOT EXISTS (
                    SELECT 1 FROM inbound_tool_results AS receipt
                    WHERE receipt.operation_key IN (
                        substr(req.operation_key,1,length(req.operation_key)-8),
                        substr(req.operation_key,1,length(req.operation_key)-8) || ':rejected',
                        substr(req.operation_key,1,length(req.operation_key)-8) || ':stop_unconfirmed'
                    )
                 ))",
            [format!("inbound:{channel}:{id}:calendar:*:request")],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn has_unfinished_calendar_request(&self, channel: &str, id: i64) -> Result<bool> {
        Self::unfinished_calendar_request(&self.lock(), channel, id)
    }

    /// Includes finished requests so a resumed model can match a v5 operation
    /// under its original external_id even if it spells the same timestamp differently.
    pub(crate) fn calendar_requests<T: serde::de::DeserializeOwned>(
        &self,
        scope: &str,
    ) -> Result<Vec<(String, T)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT operation_key, result_json FROM inbound_tool_results
             WHERE operation_key GLOB ?1 ORDER BY rowid",
        )?;
        let rows = stmt.query_map([format!("{scope}:calendar:*:request")], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.map(|row| {
            let (key, json) = row?;
            let key = key
                .strip_suffix(":request")
                .expect("filtered request suffix");
            Ok((key.to_owned(), serde_json::from_str(&json)?))
        })
        .collect()
    }

    pub(crate) fn tool_result<T: serde::de::DeserializeOwned>(
        &self,
        key: &str,
    ) -> Result<Option<T>> {
        let raw: Option<String> = self
            .lock()
            .query_row(
                "SELECT result_json FROM inbound_tool_results WHERE operation_key=?1",
                [key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw.as_deref().map(serde_json::from_str).transpose()?)
    }

    pub(crate) fn save_tool_result(&self, key: &str, value: &impl Serialize) -> Result<()> {
        self.lock().execute(
            "INSERT INTO inbound_tool_results(operation_key,result_json) VALUES (?1,?2) ON CONFLICT(operation_key) DO NOTHING",
            params![key, serde_json::to_string(value)?],
        )?;
        Ok(())
    }

    pub(crate) fn upsert_tool_result(&self, key: &str, value: &impl Serialize) -> Result<()> {
        self.lock().execute(
            "INSERT INTO inbound_tool_results(operation_key,result_json) VALUES (?1,?2)
             ON CONFLICT(operation_key) DO UPDATE SET result_json=excluded.result_json",
            params![key, serde_json::to_string(value)?],
        )?;
        Ok(())
    }

    pub(crate) fn clear_started_tool_result(&self, key: &str) -> Result<()> {
        self.lock().execute(
            "DELETE FROM inbound_tool_results
             WHERE operation_key=?1 AND json_extract(result_json,'$.state')='started'",
            [key],
        )?;
        Ok(())
    }

    pub(crate) fn prepare_inbound_calendar_write(
        &self,
        channel: &str,
        update_id: i64,
        key: &str,
        value: &impl Serialize,
    ) -> Result<()> {
        anyhow::ensure!(
            self.lock().execute(
                "INSERT INTO inbound_tool_results(operation_key,result_json)
                 SELECT ?3,?4 WHERE EXISTS(
                    SELECT 1 FROM inbound_updates WHERE channel=?1 AND update_id=?2 AND status='pending'
                 )",
                params![channel, update_id, key, serde_json::to_string(value)?],
            )? == 1,
            "inbound update is no longer pending"
        );
        Ok(())
    }

    pub fn is_inbound_update_pending(&self, channel: &str, update_id: i64) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS (
                SELECT 1 FROM inbound_updates
                WHERE channel = ?1 AND update_id = ?2 AND status = 'pending'
            )",
            params![channel, update_id],
            |row| row.get(0),
        )?)
    }

    pub fn is_inbound_update_pending_and_claimed(
        &self,
        channel: &str,
        update_id: i64,
    ) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS (
                SELECT 1 FROM inbound_updates
                WHERE channel = ?1
                  AND update_id = ?2
                  AND status = 'pending'
                  AND claimed_at_ms IS NOT NULL
            )",
            params![channel, update_id],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn inbound_resume_state(
        &self,
        channel: &str,
        update_id: i64,
    ) -> Result<(bool, Option<i64>)> {
        let conn = self.lock();
        let row: Option<(bool, i64)> = conn
            .query_row(
                "SELECT turn_json IS NOT NULL, created_at_ms
                 FROM inbound_updates
                 WHERE channel = ?1 AND update_id = ?2",
                params![channel, update_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((has_turn, created_at_ms)) = row else {
            return Ok((false, None));
        };
        if has_turn {
            return Ok((true, Some(created_at_ms)));
        }
        let has_tools: bool = conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM inbound_tool_results WHERE operation_key GLOB ?1
             )",
            [format!("inbound:{channel}:{update_id}:*")],
            |row| row.get(0),
        )?;
        Ok((has_tools, Some(created_at_ms)))
    }

    pub fn mark_inbound_update_status(
        &self,
        channel: &str,
        update_id: i64,
        status: &str,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE inbound_updates
             SET status = ?3, claimed_at_ms = NULL, updated_at_ms = ?4
             WHERE channel = ?1 AND update_id = ?2",
            params![channel, update_id, status, now_ms()],
        )?;
        if status != "pending" {
            conn.execute(
                "DELETE FROM inbound_tool_results WHERE operation_key GLOB ?1",
                [format!("inbound:{channel}:{update_id}:*")],
            )?;
        }
        drop(conn);
        if status != "pending" {
            self.inbound_progress.notify_one();
        }
        Ok(())
    }

    pub fn list_pending_inbound_updates(&self, channel: &str) -> Result<Vec<InboundUpdateRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT channel, update_id, CASE WHEN telegram_private_pair THEN 'private_pair' ELSE kind END,
                    chat_id, user_id, callback_id,
                    payload_text, status, created_at_ms, updated_at_ms
             FROM inbound_updates
             WHERE channel = ?1 AND status = 'pending'
             ORDER BY update_id ASC",
        )?;
        let iter = stmt.query_map(params![channel], |row| {
            Ok(InboundUpdateRecord {
                channel: row.get(0)?,
                update_id: row.get(1)?,
                kind: row.get(2)?,
                chat_id: row.get(3)?,
                user_id: row.get(4)?,
                callback_id: row.get(5)?,
                payload_text: row.get(6)?,
                status: row.get(7)?,
                created_at_ms: row.get(8)?,
                updated_at_ms: row.get(9)?,
            })
        })?;
        iter.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    // ---- Channel Cards ----

    pub fn insert_channel_card(&self, card: &ChannelCard) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO channel_cards (
                card_id, channel, chat_id, message_id, card_kind,
                target_id, target_version, payload_json, status, created_at_ms, updated_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                card.card_id,
                card.channel,
                card.chat_id,
                card.message_id,
                card.card_kind,
                card.target_id,
                card.target_version,
                card.payload_json,
                card.status,
                card.created_at_ms,
                card.updated_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn find_existing_sent_card(
        &self,
        channel: &str,
        chat_id: &str,
        card_kind: &str,
        target_id: &str,
    ) -> Result<Option<ChannelCard>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT card_id, channel, chat_id, message_id, card_kind,
                    target_id, target_version, payload_json, status, created_at_ms, updated_at_ms
             FROM channel_cards
             WHERE channel = ?1 AND chat_id = ?2 AND card_kind = ?3 AND target_id = ?4
               AND message_id != ''
             ORDER BY created_at_ms DESC LIMIT 1",
            params![channel, chat_id, card_kind, target_id],
            |row| {
                Ok(ChannelCard {
                    card_id: row.get(0)?,
                    channel: row.get(1)?,
                    chat_id: row.get(2)?,
                    message_id: row.get(3)?,
                    card_kind: row.get(4)?,
                    target_id: row.get(5)?,
                    target_version: row.get(6)?,
                    payload_json: row.get(7)?,
                    status: row.get(8)?,
                    created_at_ms: row.get(9)?,
                    updated_at_ms: row.get(10)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub(crate) fn sent_undo_card(
        &self,
        channel: &str,
        chat: &str,
        kind: &str,
        event: &str,
        version: i64,
    ) -> Result<Option<String>> {
        Ok(self.lock().query_row(
            "SELECT card_id FROM channel_cards WHERE channel=?1 AND chat_id=?2 AND card_kind=?3 AND target_id=?4
             AND COALESCE(json_extract(payload_json, '$.issued_version'), target_version)=?5 AND message_id != '' LIMIT 1",
            params![channel, chat, kind, event, version], |row| row.get(0),
        ).optional()?)
    }

    pub fn find_existing_sent_conflict_card(
        &self,
        channel: &str,
        chat_id: &str,
        target_id: &str,
        dedup_key: &str,
    ) -> Result<Option<ChannelCard>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT card_id, channel, chat_id, message_id, card_kind,
                    target_id, target_version, payload_json, status, created_at_ms, updated_at_ms
             FROM channel_cards
             WHERE channel = ?1 AND chat_id = ?2 AND card_kind = 'conflict_update'
               AND target_id = ?3 AND message_id != ''
               AND CASE WHEN json_valid(payload_json)
                        THEN json_extract(payload_json, '$.dedup_key') = ?4
                        ELSE 0 END
             ORDER BY created_at_ms DESC LIMIT 1",
            params![channel, chat_id, target_id, dedup_key],
            |row| {
                Ok(ChannelCard {
                    card_id: row.get(0)?,
                    channel: row.get(1)?,
                    chat_id: row.get(2)?,
                    message_id: row.get(3)?,
                    card_kind: row.get(4)?,
                    target_id: row.get(5)?,
                    target_version: row.get(6)?,
                    payload_json: row.get(7)?,
                    status: row.get(8)?,
                    created_at_ms: row.get(9)?,
                    updated_at_ms: row.get(10)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn update_card_message_id(&self, card_id: &str, message_id: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE channel_cards SET message_id = ?2, updated_at_ms = ?3 WHERE card_id = ?1",
            params![card_id, message_id, now_ms()],
        )?;
        Ok(())
    }

    pub fn get_channel_card(&self, card_id: &str) -> Result<Option<ChannelCard>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT card_id, channel, chat_id, message_id, card_kind,
                    target_id, target_version, payload_json, status, created_at_ms, updated_at_ms
             FROM channel_cards WHERE card_id = ?1",
            params![card_id],
            |row| {
                Ok(ChannelCard {
                    card_id: row.get(0)?,
                    channel: row.get(1)?,
                    chat_id: row.get(2)?,
                    message_id: row.get(3)?,
                    card_kind: row.get(4)?,
                    target_id: row.get(5)?,
                    target_version: row.get(6)?,
                    payload_json: row.get(7)?,
                    status: row.get(8)?,
                    created_at_ms: row.get(9)?,
                    updated_at_ms: row.get(10)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_recent_channel_cards_for_chat(
        &self,
        channel: &str,
        chat_id: &str,
        limit: usize,
    ) -> Result<Vec<ChannelCard>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT card_id, channel, chat_id, message_id, card_kind,
                    target_id, target_version, payload_json, status, created_at_ms, updated_at_ms
             FROM channel_cards
             WHERE channel = ?1 AND chat_id = ?2 AND message_id != ''
               AND status IN ('open', 'confirmed', 'dismissed')
             ORDER BY updated_at_ms DESC, rowid DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![channel, chat_id, limit as i64], |row| {
            Ok(ChannelCard {
                card_id: row.get(0)?,
                channel: row.get(1)?,
                chat_id: row.get(2)?,
                message_id: row.get(3)?,
                card_kind: row.get(4)?,
                target_id: row.get(5)?,
                target_version: row.get(6)?,
                payload_json: row.get(7)?,
                status: row.get(8)?,
                created_at_ms: row.get(9)?,
                updated_at_ms: row.get(10)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn update_channel_card_status(
        &self,
        card_id: &str,
        status: &str,
        new_version: Option<i64>,
    ) -> Result<()> {
        let conn = self.lock();
        if let Some(ver) = new_version {
            conn.execute(
                "UPDATE channel_cards
                 SET status = ?2, target_version = ?3, updated_at_ms = ?4
                 WHERE card_id = ?1",
                params![card_id, status, ver, now_ms()],
            )?;
        } else {
            conn.execute(
                "UPDATE channel_cards SET status = ?2, updated_at_ms = ?3 WHERE card_id = ?1",
                params![card_id, status, now_ms()],
            )?;
        }
        Ok(())
    }

    pub fn update_channel_card_state(
        &self,
        card_id: &str,
        status: &str,
        new_version: Option<i64>,
        payload_json: &str,
    ) -> Result<()> {
        let conn = self.lock();
        if let Some(ver) = new_version {
            conn.execute(
                "UPDATE channel_cards
                 SET status = ?2, target_version = ?3, payload_json = ?4, updated_at_ms = ?5
                 WHERE card_id = ?1",
                params![card_id, status, ver, payload_json, now_ms()],
            )?;
        } else {
            conn.execute(
                "UPDATE channel_cards
                 SET status = ?2, payload_json = ?3, updated_at_ms = ?4
                 WHERE card_id = ?1",
                params![card_id, status, payload_json, now_ms()],
            )?;
        }
        Ok(())
    }

    pub(crate) fn dismiss_calendar_card(
        &self,
        card_id: &str,
        version: i64,
        payload_json: &str,
        source: &str,
        title: &str,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();
        let updated = tx.execute(
            "UPDATE channel_cards
             SET status='dismissed', target_version=?2, payload_json=?3, updated_at_ms=?4
             WHERE card_id=?1 AND status='open'",
            params![card_id, version, payload_json, now],
        )?;
        anyhow::ensure!(updated == 1, "calendar card is no longer open");
        tx.execute(
            "INSERT INTO dismissed_clues (source, pattern_summary, sample_title, created_at_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                source,
                format!("用户忽略了同类日程线索：{title}"),
                title,
                now
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    // ---- Chat Messages ----

    pub fn append_chat_message(
        &self,
        session_key: &str,
        role: &str,
        text_content: &str,
        reasoning: Option<&str>,
        tool_calls_json: Option<&str>,
    ) -> Result<StoredChatMessage> {
        Self::insert_chat_message(
            &self.lock(),
            session_key,
            role,
            text_content,
            reasoning,
            tool_calls_json,
        )
    }

    fn insert_chat_message(
        conn: &Connection,
        session_key: &str,
        role: &str,
        text_content: &str,
        reasoning: Option<&str>,
        tool_calls_json: Option<&str>,
    ) -> Result<StoredChatMessage> {
        let msg = StoredChatMessage {
            id: Uuid::now_v7().to_string(),
            session_key: session_key.to_string(),
            role: role.to_string(),
            content_json: serde_json::to_string(&serde_json::json!({ "text": text_content }))?,
            reasoning: reasoning.map(ToString::to_string),
            tool_calls_json: tool_calls_json.map(ToString::to_string),
            created_at_ms: now_ms(),
        };
        conn.execute(
            "INSERT INTO chat_messages (
                id, session_key, role, content_json, reasoning, tool_calls_json, created_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                msg.id,
                msg.session_key,
                msg.role,
                msg.content_json,
                msg.reasoning,
                msg.tool_calls_json,
                msg.created_at_ms,
            ],
        )?;
        Ok(msg)
    }

    /// Loads recent turns for `session_key` in chronological order.
    /// - Never stores or replays untrusted background reports as `role = 'user'`;
    /// - `background_summary` entries are replayed as `assistant` turns (merging adjacent
    ///   `assistant` turns so strict alternating providers like Gemini never reject history).
    pub fn load_recent_chat_turns(
        &self,
        session_key: &str,
        limit: usize,
    ) -> Result<Vec<(String, String)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT role, content_json FROM (
                SELECT role, content_json, created_at_ms, rowid
                FROM chat_messages
                WHERE session_key = ?1 AND role IN ('user', 'assistant', 'background_summary')
                ORDER BY created_at_ms DESC, rowid DESC
                LIMIT ?2
             ) ORDER BY created_at_ms ASC, rowid ASC",
        )?;
        let rows = stmt.query_map(params![session_key, limit as i64], |row| {
            let role: String = row.get(0)?;
            let raw_json: String = row.get(1)?;
            let text = model_chat_message_text(raw_json);
            let normalized_role = if role == "user" {
                "user".to_string()
            } else {
                "assistant".to_string()
            };
            Ok((normalized_role, text))
        })?;

        let mut merged: Vec<(String, String)> = Vec::new();
        for item in rows {
            let (role, text) = item?;
            if let Some((last_role, last_text)) = merged.last_mut()
                && *last_role == role
            {
                last_text.push_str("\n\n");
                last_text.push_str(&text);
                continue;
            }
            merged.push((role, text));
        }
        Ok(merged)
    }

    pub fn raw_session_roles(&self, session_key: &str) -> Result<Vec<String>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT role FROM chat_messages WHERE session_key = ?1 ORDER BY created_at_ms ASC, rowid ASC",
        )?;
        let rows = stmt.query_map(params![session_key], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub(crate) fn archive_progress(&self) -> Result<ArchiveProgress> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached("SELECT value_json FROM runtime_kv WHERE key = ?1")?;
        let mut get = |key| {
            stmt.query_row([key], |row| row.get::<_, String>(0))
                .optional()
        };
        Ok(ArchiveProgress {
            chat_rowid: get(KV_ARCHIVE_CHAT)?
                .and_then(|v| v.parse().ok())
                .unwrap_or_default(),
            digest_id: get(KV_ARCHIVE_DIGEST)?
                .and_then(|v| v.parse().ok())
                .unwrap_or_default(),
            patrol_rowid: get(KV_ARCHIVE_PATROL)?
                .and_then(|v| v.parse().ok())
                .unwrap_or_default(),
            nightly_date: get(KV_ARCHIVE_NIGHT)?,
        })
    }

    pub(crate) fn unarchived_chat_is_idle(
        &self,
        after_rowid: i64,
        at_ms: i64,
        idle_ms: i64,
    ) -> Result<bool> {
        let conn = self.lock();
        let idle = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM chat_messages m
                            WHERE rowid > ?1 AND role IN ('user', 'assistant')
                              AND NOT EXISTS (SELECT 1 FROM chat_session_closures c
                                  WHERE c.session_key=m.session_key AND c.disposition='cleared'))
                    AND COALESCE((SELECT created_at_ms FROM chat_messages m
                                  WHERE NOT EXISTS (SELECT 1 FROM chat_session_closures c
                                      WHERE c.session_key=m.session_key AND c.disposition='cleared')
                                  ORDER BY rowid DESC LIMIT 1) <= ?2, 0)",
            params![after_rowid, at_ms.saturating_sub(idle_ms)],
            |row| row.get(0),
        )?;
        Ok(idle)
    }

    pub(crate) fn archive_chat(&self, after_rowid: i64) -> Result<Vec<ArchiveEvidence>> {
        self.archive_evidence(
            "SELECT rowid, id, role, substr(CASE WHEN json_valid(content_json)
                    THEN COALESCE(CASE WHEN role='user' THEN json_extract(content_json, '$.author_text') END,
                                  json_extract(content_json, '$.text'), content_json)
                    ELSE content_json END, 1, 3000), created_at_ms
             FROM chat_messages m WHERE rowid > ?1 AND role IN ('user', 'assistant')
               AND NOT EXISTS (SELECT 1 FROM chat_session_closures c
                   WHERE c.session_key=m.session_key AND c.disposition='cleared')
             ORDER BY rowid LIMIT 160",
            [after_rowid],
        )
    }

    pub(crate) fn archive_digest(&self, after_id: i64) -> Result<Vec<ArchiveEvidence>> {
        self.archive_evidence(
            "SELECT id, 'digest:' || id, 'digest_buffer', substr(summary, 1, 2000), created_at_ms
             FROM digest_buffer WHERE id > ?1 ORDER BY id LIMIT 48",
            [after_id],
        )
    }

    pub(crate) fn archive_patrol(&self, after_rowid: i64) -> Result<Vec<ArchiveEvidence>> {
        self.archive_evidence(
            "SELECT rowid, 'patrol:' || id, 'patrol_runs', substr(report_json, 1, 3000), created_at_ms
             FROM patrol_runs WHERE rowid > ?1 AND has_findings = 1 AND trigger_kind != 'manual_replay'
             ORDER BY rowid LIMIT 48",
            [after_rowid],
        )
    }

    pub(crate) fn archive_reviewed_today(
        &self,
        since_ms: i64,
        through_ms: i64,
    ) -> Result<Vec<ArchiveEvidence>> {
        let mut chat = self.archive_evidence(
            "SELECT rowid, id, role, substr(CASE WHEN json_valid(content_json)
                    THEN COALESCE(json_extract(content_json, '$.author_text'),
                                  json_extract(content_json, '$.text'), content_json)
                    ELSE content_json END, 1, 3000), created_at_ms
             FROM chat_messages m WHERE role = 'user' AND created_at_ms BETWEEN ?1 AND ?2
               AND NOT EXISTS (SELECT 1 FROM chat_session_closures c
                   WHERE c.session_key=m.session_key AND c.disposition='cleared')
             ORDER BY rowid DESC LIMIT 80",
            [since_ms, through_ms],
        )?;
        chat.reverse();
        chat.extend(self.archive_evidence(
            "SELECT rowid, 'card:' || card_id, 'confirmed_card', substr(payload_json, 1, 2000), updated_at_ms
             FROM channel_cards WHERE updated_at_ms BETWEEN ?1 AND ?2
             AND status = 'confirmed'
             ORDER BY updated_at_ms DESC LIMIT 32",
            [since_ms, through_ms],
        )?);
        Ok(chat)
    }

    fn archive_evidence(
        &self,
        sql: &str,
        parameters: impl rusqlite::Params,
    ) -> Result<Vec<ArchiveEvidence>> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(sql)?;
        let rows = stmt.query_map(parameters, |row| {
            Ok(ArchiveEvidence {
                rowid: row.get(0)?,
                id: row.get(1)?,
                role: row.get(2)?,
                text: row.get(3)?,
                created_at_ms: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn record_archive_run(&self, run: &ArchiveRunRecord<'_>) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let removed = tx.execute(
            "DELETE FROM pending_memory_archives WHERE repo_path = ?1 AND run_id = ?2",
            params![run.journal_repo, run.id],
        )?;
        anyhow::ensure!(
            removed == 1,
            "archive journal changed before acknowledgement"
        );
        let now = now_ms();
        tx.execute(
            "INSERT INTO memory_archive_runs (run_id, trigger_kind, from_chat_rowid, to_chat_rowid,
                 files_touched, git_commit_sha, rejected_ops, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                run.id,
                run.trigger_kind,
                run.from_chat_rowid,
                run.progress.chat_rowid,
                serde_json::to_string(run.files_touched)?,
                run.git_commit_sha,
                run.rejected_ops,
                now
            ],
        )?;
        let mut keys = vec![
            (KV_ARCHIVE_CHAT, run.progress.chat_rowid.to_string()),
            (KV_ARCHIVE_DIGEST, run.progress.digest_id.to_string()),
            (KV_ARCHIVE_PATROL, run.progress.patrol_rowid.to_string()),
        ];
        if let Some(date) = &run.progress.nightly_date {
            keys.push((KV_ARCHIVE_NIGHT, date.clone()));
        }
        for (key, value) in keys {
            tx.execute(
                "INSERT INTO runtime_kv (key, value_json, updated_at_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at_ms = excluded.updated_at_ms",
                params![key, value, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn read_pending_archive(&self, repo_path: &str) -> Result<Option<String>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT batch_json FROM pending_memory_archives WHERE repo_path = ?1",
                [repo_path],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(crate) fn archive_clear_revision(&self) -> Result<i64> {
        Ok(self.lock().query_row(
            "SELECT COALESCE(MAX(rowid), 0) FROM chat_session_closures WHERE disposition='cleared'",
            [],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn journal_archive(
        &self,
        repo_path: &str,
        run_id: &str,
        batch: &str,
        clear_revision: i64,
    ) -> Result<bool> {
        // Check in the same write as the journal, including when the archivist
        // runs in a separate process. Journaled work can already have reached disk.
        Ok(self.lock().execute(
            "INSERT INTO pending_memory_archives (repo_path, run_id, batch_json)
             SELECT ?1, ?2, ?3 WHERE ?4 = (SELECT COALESCE(MAX(rowid), 0)
                 FROM chat_session_closures WHERE disposition='cleared')",
            params![repo_path, run_id, batch, clear_revision],
        )? == 1)
    }

    // ---- Digest Buffer ----

    pub fn upsert_digest_item(
        &self,
        inbox_event_id: i64,
        conversation_title: Option<&str>,
        summary: &str,
        importance: i64,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO digest_buffer (inbox_event_id, conversation_title, summary, importance, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(inbox_event_id) DO UPDATE SET
               conversation_title = excluded.conversation_title,
               summary = excluded.summary,
               importance = excluded.importance",
            params![inbox_event_id, conversation_title, summary, importance, now_ms()],
        )?;
        Ok(())
    }

    pub fn fetch_unflushed_digest(&self, limit: usize) -> Result<Vec<DigestItem>> {
        self.fetch_digest(limit, false)
    }

    pub(crate) fn fetch_available_digest(&self, limit: usize) -> Result<Vec<DigestItem>> {
        self.fetch_digest(limit, true)
    }

    fn fetch_digest(&self, limit: usize, exclude_reserved: bool) -> Result<Vec<DigestItem>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, inbox_event_id, conversation_title, summary, importance, flushed_at_ms, created_at_ms
             FROM digest_buffer
             WHERE flushed_at_ms IS NULL
               AND (NOT ?2 OR id NOT IN (SELECT digest_id FROM pending_briefing_digest))
             ORDER BY importance DESC, created_at_ms ASC
             LIMIT ?1",
        )?;
        let iter = stmt.query_map(params![limit as i64, exclude_reserved], |row| {
            Ok(DigestItem {
                id: row.get(0)?,
                inbox_event_id: row.get(1)?,
                conversation_title: row.get(2)?,
                summary: row.get(3)?,
                importance: row.get(4)?,
                flushed_at_ms: row.get(5)?,
                created_at_ms: row.get(6)?,
            })
        })?;
        iter.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    // ---- Dismissed Clues ----

    pub fn add_dismissed_clue(
        &self,
        source: &str,
        conversation_id: Option<&str>,
        pattern_summary: &str,
        sample_title: Option<&str>,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO dismissed_clues (source, conversation_id, pattern_summary, sample_title, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![source, conversation_id, pattern_summary, sample_title, now_ms()],
        )?;
        Ok(())
    }

    pub fn list_recent_dismissed_clues(&self, limit: usize) -> Result<Vec<DismissedClue>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, source, conversation_id, pattern_summary, sample_title, created_at_ms
             FROM dismissed_clues
             ORDER BY created_at_ms DESC LIMIT ?1",
        )?;
        let iter = stmt.query_map(params![limit as i64], |row| {
            Ok(DismissedClue {
                id: row.get(0)?,
                source: row.get(1)?,
                conversation_id: row.get(2)?,
                pattern_summary: row.get(3)?,
                sample_title: row.get(4)?,
                created_at_ms: row.get(5)?,
            })
        })?;
        iter.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    // ---- Two-Phase Crash-Safe Reminder Dispatches ----

    /// Claims a due reminder for delivery:
    /// - Inserts `status = 'pending'` if never seen;
    /// - Returns `false` if already `'sent'`, or if currently `'pending'` within `stale_after_ms`;
    /// - Re-claims `'pending'` rows older than `stale_after_ms` so failed/interrupted sends retry cleanly!
    pub fn try_claim_reminder(
        &self,
        event_id: &str,
        event_version: i64,
        trigger_at_ms: i64,
        now: i64,
        stale_after_ms: i64,
    ) -> Result<bool> {
        let conn = self.lock();
        let existing: Option<(String, i64)> = conn
            .query_row(
                "SELECT status, claimed_at_ms FROM reminder_dispatches
                 WHERE event_id = ?1 AND event_version = ?2 AND trigger_at_ms = ?3",
                params![event_id, event_version, trigger_at_ms],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        match existing {
            None => {
                conn.execute(
                    "INSERT INTO reminder_dispatches (
                        event_id, event_version, trigger_at_ms, status, claimed_at_ms, dispatched_at_ms
                    ) VALUES (?1, ?2, ?3, 'pending', ?4, NULL)",
                    params![event_id, event_version, trigger_at_ms, now],
                )?;
                Ok(true)
            }
            Some((status, _)) if status == "sent" => Ok(false),
            Some((_, claimed_at)) if stale_after_ms <= 0 || now - claimed_at >= stale_after_ms => {
                conn.execute(
                    "UPDATE reminder_dispatches
                     SET claimed_at_ms = ?4
                     WHERE event_id = ?1 AND event_version = ?2 AND trigger_at_ms = ?3 AND status = 'pending'",
                    params![event_id, event_version, trigger_at_ms, now],
                )?;
                Ok(true)
            }
            Some(_) => Ok(false),
        }
    }

    pub fn is_reminder_sent(
        &self,
        event_id: &str,
        event_version: i64,
        trigger_at_ms: i64,
    ) -> Result<bool> {
        let conn = self.lock();
        let status: Option<String> = conn
            .query_row(
                "SELECT status FROM reminder_dispatches
                 WHERE event_id = ?1 AND event_version = ?2 AND trigger_at_ms = ?3",
                params![event_id, event_version, trigger_at_ms],
                |row| row.get(0),
            )
            .optional()?;
        Ok(status.as_deref() == Some("sent"))
    }

    pub(crate) fn has_stale_reminder_claim(&self, cutoff: i64) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM reminder_dispatches WHERE status='pending' AND claimed_at_ms <= ?1)",
            [cutoff],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn reclaim_reminder(
        &self,
        event_id: &str,
        version: i64,
        trigger: i64,
        now: i64,
        cutoff: i64,
    ) -> Result<bool> {
        Ok(self.lock().execute(
            "UPDATE reminder_dispatches SET claimed_at_ms=?4
             WHERE event_id=?1 AND event_version=?2 AND trigger_at_ms=?3
               AND status='pending' AND claimed_at_ms <= ?5",
            params![event_id, version, trigger, now, cutoff],
        )? == 1)
    }

    pub fn mark_reminder_sent(
        &self,
        event_id: &str,
        event_version: i64,
        trigger_at_ms: i64,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE reminder_dispatches
             SET status = 'sent', dispatched_at_ms = ?4
             WHERE event_id = ?1 AND event_version = ?2 AND trigger_at_ms = ?3",
            params![event_id, event_version, trigger_at_ms, now_ms()],
        )?;
        Ok(())
    }

    // ---- Runtime KV ----

    pub fn get_kv(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT value_json FROM runtime_kv WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn set_kv(&self, key: &str, value_json: &str) -> Result<()> {
        Self::set_kv_in(&self.lock(), key, value_json)
    }

    pub fn delete_kv(&self, key: &str) -> Result<()> {
        self.lock()
            .execute("DELETE FROM runtime_kv WHERE key = ?1", params![key])?;
        Ok(())
    }

    pub fn list_kv_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let conn = self.lock();
        let prefix_len = prefix.chars().count() as i64;
        let mut stmt = conn.prepare(
            "SELECT key, value_json FROM runtime_kv WHERE SUBSTR(key, 1, ?1) = ?2 ORDER BY key ASC",
        )?;
        let rows = stmt
            .query_map(params![prefix_len, prefix], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn set_kv_in(conn: &Connection, key: &str, value_json: &str) -> Result<()> {
        conn.execute(
            "INSERT INTO runtime_kv (key, value_json, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
               value_json = excluded.value_json,
               updated_at_ms = excluded.updated_at_ms",
            params![key, value_json, now_ms()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v19_keeps_historical_coder_tasks_without_guessing_the_backend() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("agent.db");
        let store = Store::open(&path)?;
        store.lock().execute_batch(
            "ALTER TABLE subagent_tasks DROP COLUMN backend;
             INSERT INTO subagent_tasks
                 (task_id, role, title, spec_prompt, status, started_at_ms, result_json)
                 VALUES ('old', 'acp_coder', 'history', '', 'completed', 1, 'original');
             PRAGMA user_version = 18;",
        )?;
        drop(store);

        let migrated = Store::open(&path)?;
        let task = migrated.get_subagent_task("old")?.unwrap();
        assert_eq!(task.backend, None);
        assert_eq!(task.result_json.as_deref(), Some("original"));
        assert_eq!(migrated.list_subagent_tasks(false, 1)?[0].backend, None);
        Ok(())
    }

    #[test]
    fn memory_archive_reads_only_authored_text_from_attachment_turns() -> Result<()> {
        let store = Store::open_in_memory()?;
        for (id, author) in [("captioned", "本人说明"), ("captionless", "")] {
            store.lock().execute(
                "INSERT INTO chat_messages(id, session_key, role, content_json, created_at_ms)
                 VALUES (?1, 'telegram:1', 'user', ?2, 500)",
                params![
                    id,
                    serde_json::json!({"text":"attachment metadata", "author_text": author})
                        .to_string()
                ],
            )?;
        }
        for evidence in [
            store.archive_chat(0)?,
            store.archive_reviewed_today(0, 1000)?,
        ] {
            assert_eq!(evidence.len(), 2);
            assert_eq!(
                evidence
                    .iter()
                    .find(|row| row.id == "captioned")
                    .unwrap()
                    .text,
                "本人说明"
            );
            assert!(
                evidence
                    .iter()
                    .find(|row| row.id == "captionless")
                    .unwrap()
                    .text
                    .is_empty()
            );
        }
        Ok(())
    }

    #[test]
    fn v13_rechecks_hook_bodies_that_v12_trusted_by_name() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("agent.db");
        let store = Store::open(&path)?;
        let bundle = crate::hooks::builtin_script("hub-digest").unwrap();
        for (name, script) in [("hub-digest", bundle), ("cal-reminders", "printf fixture")] {
            store.upsert_hook_once(
                None,
                &HookUpsert {
                    name: name.into(),
                    script: script.into(),
                    poll_interval_secs: 60,
                    priority: "routine".into(),
                    worker_profile: "readonly".into(),
                    ..Default::default()
                },
            )?;
        }
        store.set_hook_enabled_once(None, "hub-digest", false)?;
        store.lock().execute_batch(
            "UPDATE hooks SET builtin=1;
             ALTER TABLE inbound_updates DROP COLUMN telegram_private_command;
             ALTER TABLE subagent_tasks DROP COLUMN backend;
             DROP TABLE chat_session_closures;
             PRAGMA user_version = 12;",
        )?;
        drop(store);
        let migrated = Store::open(&path)?;
        let known = migrated.get_hook("hub-digest")?.unwrap();
        assert!(known.trusted_builtin());
        assert!(!known.enabled);
        let custom = migrated.get_hook("cal-reminders")?.unwrap();
        assert!(!custom.builtin);
        assert_eq!(custom.script, "printf fixture");
        Ok(())
    }

    #[test]
    fn migration_disqualifies_legacy_reschedule_prompts_from_archive_evidence() -> Result<()> {
        let directory = tempfile::TempDir::new()?;
        let path = directory.path().join("agent.db");
        let original = "[2026-12-06 08:00 Sun Asia/Shanghai]\n我想修改日程「群聊标题」(event_id=fixture) 的时间。请先问我想改到什么时候；等我回复具体时间后，调用 `calendar_quick_act` 的 `reschedule` 操作更新它。";
        {
            let legacy = Connection::open(&path)?;
            legacy.execute_batch(MIGRATION_0001)?;
            for (id, text) in [
                ("generated", original),
                ("human", "我想修改日程「周会」的时间"),
            ] {
                legacy.execute(
                    "INSERT INTO chat_messages (id, session_key, role, content_json, created_at_ms)
                     VALUES (?1, 'telegram:1', 'user', ?2, 1)",
                    params![id, serde_json::json!({"text": text}).to_string()],
                )?;
            }
        }
        let store = Store::open(&path)?;
        assert_eq!(
            store.raw_session_roles("telegram:1")?,
            ["background_summary", "user"]
        );
        let evidence = store.archive_chat(0)?;
        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence[0].id, "human");
        let archived_original: String = store.lock().query_row(
            "SELECT json_extract(content_json, '$.legacy_card_prompt') FROM chat_messages WHERE id = 'generated'",
            [], |row| row.get(0),
        )?;
        assert_eq!(archived_original, original);
        assert!(
            !store
                .load_recent_chat_turns("telegram:1", 10)?
                .iter()
                .any(|(_, text)| text.contains("群聊标题"))
        );
        Ok(())
    }

    #[test]
    fn v4_migration_repairs_legacy_dec5_schema_already_marked_v3() -> Result<()> {
        let directory = tempfile::TempDir::new()?;
        let path = directory.path().join("legacy_dec5_v3.db");
        {
            let legacy = Connection::open(&path)?;
            legacy.execute_batch(
                "CREATE TABLE patrol_runs (
                   id            TEXT PRIMARY KEY,
                   trigger_kind  TEXT NOT NULL CHECK (trigger_kind IN ('heartbeat', 'break_glass')),
                   from_event_id INTEGER NOT NULL,
                   to_event_id   INTEGER NOT NULL,
                   events_count  INTEGER NOT NULL,
                   backend       TEXT NOT NULL,
                   has_findings  INTEGER NOT NULL DEFAULT 0,
                   main_woken    INTEGER NOT NULL DEFAULT 0,
                   duration_ms   INTEGER NOT NULL DEFAULT 0,
                   report_json   TEXT NOT NULL DEFAULT '{}',
                   created_at_ms INTEGER NOT NULL
                 );
                 INSERT INTO patrol_runs (
                   id, trigger_kind, from_event_id, to_event_id, events_count,
                   backend, has_findings, main_woken, duration_ms, report_json, created_at_ms
                 ) VALUES ('old_run_1', 'heartbeat', 1, 3, 3, 'codex_oauth:gpt-5.4', 1, 1, 420, '{}', 1764900000000);

                 CREATE TABLE reminder_dispatches (
                   event_id         TEXT NOT NULL,
                   event_version    INTEGER NOT NULL,
                   trigger_at_ms    INTEGER NOT NULL,
                   dispatched_at_ms INTEGER NOT NULL,
                   PRIMARY KEY (event_id, event_version, trigger_at_ms)
                 );
                 INSERT INTO reminder_dispatches (event_id, event_version, trigger_at_ms, dispatched_at_ms)
                 VALUES ('ev_old_1', 1, 1764900900000, 1764900901000);

                 CREATE TABLE chat_messages (
                   id              TEXT PRIMARY KEY,
                   session_key     TEXT NOT NULL,
                   role            TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'tool')),
                   content_json    TEXT NOT NULL,
                   reasoning       TEXT,
                   tool_calls_json TEXT,
                   created_at_ms   INTEGER NOT NULL
                 );
                 INSERT INTO chat_messages (rowid, id, session_key, role, content_json, created_at_ms)
                 VALUES (7, 'm_old', 'telegram:1', 'user', '{\"text\":\"旧对话\"}', 1764900000000);

                 PRAGMA user_version = 3;",
            )?;
        }

        let store = Store::open(&path)?;
        let version: i64 = store
            .lock()
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        assert_eq!(version, SCHEMA_VERSION);

        // 1. `stats` (`list_patrol_runs`) reads `notification_delivered` and allows `manual_replay`.
        let runs = store.list_patrol_runs(10)?;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, "old_run_1");
        assert!(!runs[0].notification_delivered);

        // 2. Old single-phase reminder row is migrated to `status = 'sent'` (never re-fired),
        //    and new reminders can be claimed with `dispatched_at_ms = NULL`.
        assert!(store.is_reminder_sent("ev_old_1", 1, 1764900900000)?);
        assert!(!store.try_claim_reminder("ev_old_1", 1, 1764900900000, 1764999999000, 0)?);
        assert!(store.try_claim_reminder("ev_new_2", 1, 1765000000000, 1765000000000, 45_000)?);
        assert!(!store.is_reminder_sent("ev_new_2", 1, 1765000000000)?);
        store.mark_reminder_sent("ev_new_2", 1, 1765000000000)?;
        assert!(store.is_reminder_sent("ev_new_2", 1, 1765000000000)?);

        // 3. `chat_messages` preserves existing `rowid`s AND accepts `background_summary`.
        let preserved_rowid: i64 = store.lock().query_row(
            "SELECT rowid FROM chat_messages WHERE id = 'm_old'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(preserved_rowid, 7);
        store.append_chat_message(
            "telegram:1",
            "background_summary",
            "巡检摘要写入成功",
            None,
            None,
        )?;
        assert_eq!(
            store.raw_session_roles("telegram:1")?,
            ["user", "background_summary"]
        );
        Ok(())
    }
}
