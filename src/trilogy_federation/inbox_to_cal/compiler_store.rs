//! SQLite Draft Proposal Cluster Ledger, Waiting-On Tracker Store, and Dismissal Tombstones
//! backing the Hub-to-Cal Autonomous Schedule Compiler.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};

use super::dedup_correlator::{
    ClusterLifecycleState, DraftProposalCluster, compute_bilingual_simhash,
};
use super::todo_tracker_compiler::WaitingOnTrackerDraft;

const COMPILER_STORE_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS trilogy_compiled_clusters (
    cluster_id          TEXT PRIMARY KEY,
    entity_flavor       TEXT NOT NULL,
    source              TEXT NOT NULL,
    conversation_id     TEXT,
    ics_uid             TEXT,
    title               TEXT NOT NULL,
    title_simhash       INTEGER NOT NULL,
    description         TEXT NOT NULL,
    location            TEXT,
    conference_url      TEXT,
    start_at_ms         INTEGER NOT NULL,
    end_at_ms           INTEGER NOT NULL,
    all_day             INTEGER NOT NULL DEFAULT 0,
    timezone            TEXT NOT NULL,
    priority            INTEGER NOT NULL DEFAULT 2,
    confidence          REAL NOT NULL DEFAULT 0.8,
    peer_confirmations  INTEGER NOT NULL DEFAULT 0,
    participants_json   TEXT NOT NULL,
    source_hub_ids_json TEXT NOT NULL,
    cal_entity_id       TEXT,
    cal_entity_version  INTEGER,
    agent_tracking_id   TEXT,
    state               TEXT NOT NULL DEFAULT 'draft_tentative',
    first_message_at_ms INTEGER NOT NULL,
    last_message_at_ms  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_trilogy_clusters_conv
    ON trilogy_compiled_clusters(source, conversation_id, last_message_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_trilogy_clusters_cal
    ON trilogy_compiled_clusters(cal_entity_id);

CREATE TABLE IF NOT EXISTS trilogy_hub_event_receipts (
    hub_event_id        INTEGER PRIMARY KEY,
    cluster_id          TEXT,
    action_taken        TEXT NOT NULL,
    trace_id            TEXT NOT NULL,
    processed_at_ms     INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS trilogy_dismissed_topics (
    topic_key           TEXT PRIMARY KEY,
    title_sample        TEXT NOT NULL,
    title_simhash       INTEGER NOT NULL,
    expires_at_ms       INTEGER NOT NULL,
    created_at_ms       INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS trilogy_waiting_trackers (
    item_id             TEXT PRIMARY KEY,
    counterparty        TEXT NOT NULL,
    title               TEXT NOT NULL,
    status              TEXT NOT NULL,
    source_hub_id       INTEGER NOT NULL,
    sla_followup_at_ms  INTEGER NOT NULL,
    payload_json        TEXT NOT NULL,
    updated_at_ms       INTEGER NOT NULL
);
";

/// Durable SQLite ledger storing correlated draft clusters, message idempotency receipts,
/// user dismissal tombstones, and waiting-on trackers.
#[derive(Clone)]
pub struct CompilerLedgerStore {
    conn: Arc<Mutex<Connection>>,
}

impl CompilerLedgerStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(path.as_ref())?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5_000)?;
        Self::from_connection(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    pub fn from_connection(conn: Connection) -> Result<Self> {
        conn.execute_batch(COMPILER_STORE_SCHEMA_SQL)
            .context("init trilogy_compiled_clusters schema")?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Check whether `hub_event_id` has already been compiled so replays are strictly idempotent.
    pub fn has_processed_hub_event(&self, hub_event_id: i64) -> Result<bool> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let exists: Option<i64> = guard
            .query_row(
                "SELECT hub_event_id FROM trilogy_hub_event_receipts WHERE hub_event_id = ?1",
                [hub_event_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    pub fn record_hub_event_receipt(
        &self,
        hub_event_id: i64,
        cluster_id: Option<&str>,
        action_taken: &str,
        trace_id: &str,
        now_ms: i64,
    ) -> Result<()> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner()).execute(
            "INSERT INTO trilogy_hub_event_receipts (hub_event_id, cluster_id, action_taken, trace_id, processed_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(hub_event_id) DO UPDATE SET
                cluster_id = excluded.cluster_id,
                action_taken = excluded.action_taken,
                trace_id = excluded.trace_id,
                processed_at_ms = excluded.processed_at_ms",
            params![hub_event_id, cluster_id, action_taken, trace_id, now_ms],
        )?;
        Ok(())
    }

    /// Insert or update a [`DraftProposalCluster`].
    pub fn upsert_cluster(&self, cluster: &DraftProposalCluster) -> Result<()> {
        let participants_json = serde_json::to_string(&cluster.participants)?;
        let hub_ids_json = serde_json::to_string(&cluster.source_hub_ids)?;
        let simhash_i64 = cluster.title_simhash as i64;

        self.conn.lock().unwrap_or_else(|e| e.into_inner()).execute(
            "INSERT INTO trilogy_compiled_clusters (
                cluster_id, entity_flavor, source, conversation_id, ics_uid,
                title, title_simhash, description, location, conference_url,
                start_at_ms, end_at_ms, all_day, timezone, priority, confidence,
                peer_confirmations, participants_json, source_hub_ids_json,
                cal_entity_id, cal_entity_version, agent_tracking_id, state,
                first_message_at_ms, last_message_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25)
             ON CONFLICT(cluster_id) DO UPDATE SET
                title = excluded.title,
                title_simhash = excluded.title_simhash,
                description = excluded.description,
                location = excluded.location,
                conference_url = excluded.conference_url,
                start_at_ms = excluded.start_at_ms,
                end_at_ms = excluded.end_at_ms,
                all_day = excluded.all_day,
                timezone = excluded.timezone,
                priority = excluded.priority,
                confidence = excluded.confidence,
                peer_confirmations = excluded.peer_confirmations,
                participants_json = excluded.participants_json,
                source_hub_ids_json = excluded.source_hub_ids_json,
                cal_entity_id = COALESCE(excluded.cal_entity_id, trilogy_compiled_clusters.cal_entity_id),
                cal_entity_version = COALESCE(excluded.cal_entity_version, trilogy_compiled_clusters.cal_entity_version),
                agent_tracking_id = COALESCE(excluded.agent_tracking_id, trilogy_compiled_clusters.agent_tracking_id),
                state = excluded.state,
                last_message_at_ms = excluded.last_message_at_ms",
            params![
                cluster.cluster_id,
                cluster.entity_flavor,
                cluster.source,
                cluster.conversation_id,
                cluster.ics_uid,
                cluster.title,
                simhash_i64,
                cluster.description,
                cluster.location,
                cluster.conference_url,
                cluster.start_at_ms,
                cluster.end_at_ms,
                i64::from(cluster.all_day),
                cluster.timezone,
                cluster.priority,
                cluster.confidence,
                i64::from(cluster.peer_confirmations),
                participants_json,
                hub_ids_json,
                cluster.cal_entity_id,
                cluster.cal_entity_version,
                cluster.agent_tracking_id,
                cluster.state.as_str(),
                cluster.first_message_at_ms,
                cluster.last_message_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn get_cluster(&self, cluster_id: &str) -> Result<Option<DraftProposalCluster>> {
        self.conn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .query_row(
                "SELECT * FROM trilogy_compiled_clusters WHERE cluster_id = ?1",
                [cluster_id],
                decode_cluster_row,
            )
            .optional()
            .context("query trilogy_compiled_clusters by id")
    }

    pub fn get_cluster_by_cal_id(&self, cal_entity_id: &str) -> Result<Option<DraftProposalCluster>> {
        self.conn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .query_row(
                "SELECT * FROM trilogy_compiled_clusters WHERE cal_entity_id = ?1 ORDER BY last_message_at_ms DESC LIMIT 1",
                [cal_entity_id],
                decode_cluster_row,
            )
            .optional()
            .context("query trilogy_compiled_clusters by cal_entity_id")
    }

    /// List recent active + tombstoned clusters within `since_ms` for correlation lookup.
    pub fn list_recent_clusters(&self, since_ms: i64, limit: usize) -> Result<Vec<DraftProposalCluster>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare_cached(
            "SELECT * FROM trilogy_compiled_clusters
             WHERE last_message_at_ms >= ?1
             ORDER BY last_message_at_ms DESC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![since_ms, limit.clamp(1, 500) as i64], decode_cluster_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Record a user dismissal tombstone on a cluster (or explicit topic title) so follow-up chatter
    /// does not re-propose the dismissed meeting.
    pub fn mark_cluster_dismissed(&self, cluster_id: &str, ttl_ms: i64, now_ms: i64) -> Result<()> {
        let Some(mut cluster) = self.get_cluster(cluster_id)? else {
            anyhow::bail!("cluster_id `{cluster_id}` not found");
        };
        cluster.state = ClusterLifecycleState::DismissedTombstone;
        self.upsert_cluster(&cluster)?;
        self.add_dismissed_topic_tombstone(&cluster.cluster_id, &cluster.title, ttl_ms, now_ms)
    }

    pub fn add_dismissed_topic_tombstone(
        &self,
        topic_key: &str,
        title_sample: &str,
        ttl_ms: i64,
        now_ms: i64,
    ) -> Result<()> {
        ensure!(!topic_key.trim().is_empty(), "topic_key cannot be empty");
        let simhash = compute_bilingual_simhash(title_sample) as i64;
        let expires = now_ms.saturating_add(ttl_ms.clamp(60_000, 30 * 86_400_000));
        self.conn.lock().unwrap_or_else(|e| e.into_inner()).execute(
            "INSERT INTO trilogy_dismissed_topics (topic_key, title_sample, title_simhash, expires_at_ms, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(topic_key) DO UPDATE SET
                title_sample = excluded.title_sample,
                title_simhash = excluded.title_simhash,
                expires_at_ms = excluded.expires_at_ms",
            params![topic_key, title_sample, simhash, expires, now_ms],
        )?;
        Ok(())
    }

    pub fn active_dismissed_simhashes(&self, now_ms: i64) -> Result<Vec<u64>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare_cached(
            "SELECT title_simhash FROM trilogy_dismissed_topics WHERE expires_at_ms > ?1",
        )?;
        let hashes = stmt
            .query_map([now_ms], |r| Ok(r.get::<_, i64>(0)? as u64))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(hashes)
    }

    /// Persist or update a compiled waiting-on tracker in SQLite for SLA watchdog & 3-way reconciliation.
    pub fn upsert_waiting_tracker(&self, draft: &WaitingOnTrackerDraft, now_ms: i64) -> Result<()> {
        let json_str = serde_json::to_string(draft)?;
        self.conn.lock().unwrap_or_else(|e| e.into_inner()).execute(
            "INSERT INTO trilogy_waiting_trackers (
                item_id, counterparty, title, status, source_hub_id, sla_followup_at_ms, payload_json, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(item_id) DO UPDATE SET
                status = excluded.status,
                sla_followup_at_ms = excluded.sla_followup_at_ms,
                payload_json = excluded.payload_json,
                updated_at_ms = excluded.updated_at_ms",
            params![
                draft.item_id,
                draft.counterparty,
                draft.title,
                draft.status,
                draft.source_hub_id,
                draft.sla_followup_at_ms,
                json_str,
                now_ms,
            ],
        )?;
        Ok(())
    }

    pub fn list_active_waiting_trackers(&self) -> Result<Vec<WaitingOnTrackerDraft>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare_cached(
            "SELECT payload_json FROM trilogy_waiting_trackers WHERE status = 'active' ORDER BY sla_followup_at_ms ASC",
        )?;
        let mut out = Vec::new();
        for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
            if let Ok(parsed) = serde_json::from_str::<WaitingOnTrackerDraft>(&row?) {
                out.push(parsed);
            }
        }
        Ok(out)
    }

    pub fn resolve_waiting_tracker(&self, item_id: &str, new_status: &str, now_ms: i64) -> Result<bool> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let raw: Option<String> = guard
            .query_row("SELECT payload_json FROM trilogy_waiting_trackers WHERE item_id = ?1", [item_id], |r| r.get(0))
            .optional()?;
        let Some(json_str) = raw else {
            return Ok(false);
        };
        let mut draft: WaitingOnTrackerDraft = serde_json::from_str(&json_str)?;
        draft.status = new_status.to_owned();
        let updated_json = serde_json::to_string(&draft)?;
        guard.execute(
            "UPDATE trilogy_waiting_trackers SET status = ?2, payload_json = ?3, updated_at_ms = ?4 WHERE item_id = ?1",
            params![item_id, new_status, updated_json, now_ms],
        )?;
        Ok(true)
    }
}

fn decode_cluster_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<DraftProposalCluster> {
    let part_raw: String = r.get("participants_json")?;
    let hub_raw: String = r.get("source_hub_ids_json")?;
    let state_raw: String = r.get("state")?;
    Ok(DraftProposalCluster {
        cluster_id: r.get("cluster_id")?,
        entity_flavor: r.get("entity_flavor")?,
        source: r.get("source")?,
        conversation_id: r.get("conversation_id")?,
        ics_uid: r.get("ics_uid")?,
        title: r.get("title")?,
        title_simhash: r.get::<_, i64>("title_simhash")? as u64,
        description: r.get("description")?,
        location: r.get("location")?,
        conference_url: r.get("conference_url")?,
        start_at_ms: r.get("start_at_ms")?,
        end_at_ms: r.get("end_at_ms")?,
        all_day: r.get::<_, i64>("all_day")? != 0,
        timezone: r.get("timezone")?,
        priority: r.get("priority")?,
        confidence: r.get("confidence")?,
        peer_confirmations: r.get::<_, i64>("peer_confirmations")?.max(0) as u32,
        participants: serde_json::from_str(&part_raw).unwrap_or_default(),
        source_hub_ids: serde_json::from_str(&hub_raw).unwrap_or_default(),
        cal_entity_id: r.get("cal_entity_id")?,
        cal_entity_version: r.get("cal_entity_version")?,
        agent_tracking_id: r.get("agent_tracking_id")?,
        state: ClusterLifecycleState::from_db(&state_raw),
        first_message_at_ms: r.get("first_message_at_ms")?,
        last_message_at_ms: r.get("last_message_at_ms")?,
    })
}
