//! Durable SQLite Change-Feed Cursor Store, Out-of-Order Sliding-Window Watermark Tracker,
//! and Fencing-Token Consumer Lease Persistence for `aumn-hub` & `aumn-cal`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::trace::TrilogyServiceId;

const CURSOR_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS trilogy_stream_cursors (
    stream_key          TEXT PRIMARY KEY,
    peer_service        TEXT NOT NULL,
    consumer_id         TEXT NOT NULL,
    committed_cursor    INTEGER NOT NULL DEFAULT 0,
    remote_acked_cursor INTEGER NOT NULL DEFAULT 0,
    last_event_token    TEXT,
    fencing_epoch       INTEGER NOT NULL DEFAULT 1,
    lease_owner         TEXT,
    lease_expires_at_ms INTEGER NOT NULL DEFAULT 0,
    events_observed     INTEGER NOT NULL DEFAULT 0,
    updated_at_ms       INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS trilogy_cursor_checkpoints (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    stream_key          TEXT NOT NULL,
    cursor_value        INTEGER NOT NULL,
    reason              TEXT NOT NULL,
    trace_id            TEXT,
    recorded_at_ms      INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_trilogy_cursor_ckpt_stream
    ON trilogy_cursor_checkpoints(stream_key, recorded_at_ms DESC);
";

pub const STREAM_HUB_INBOX: &str = "aumn-hub:inbox";
pub const STREAM_CAL_SYNC: &str = "aumn-cal:sync";
pub const STREAM_CAL_REMINDERS: &str = "aumn-cal:reminders";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedStreamCursor {
    pub stream_key: String,
    pub peer_service: TrilogyServiceId,
    pub consumer_id: String,
    pub committed_cursor: i64,
    pub remote_acked_cursor: i64,
    pub last_event_token: Option<String>,
    pub fencing_epoch: i64,
    pub lease_owner: Option<String>,
    pub lease_expires_at_ms: i64,
    pub events_observed: u64,
    pub updated_at_ms: i64,
}

impl PersistedStreamCursor {
    pub const fn pending_remote_ack_lag(&self) -> i64 {
        self.committed_cursor.saturating_sub(self.remote_acked_cursor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorCheckpointEntry {
    pub id: i64,
    pub stream_key: String,
    pub cursor_value: i64,
    pub reason: String,
    pub trace_id: Option<String>,
    pub recorded_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorFencingLease {
    pub stream_key: String,
    pub owner_id: String,
    pub fencing_epoch: i64,
    pub expires_at_ms: i64,
}

/// Out-of-order sliding-window watermark tracker advancing only across contiguous completed IDs.
#[derive(Debug, Clone)]
pub struct SlidingWatermarkWindow {
    committed_watermark: i64,
    in_flight_expected: BTreeSet<i64>,
    completed_out_of_order: BTreeSet<i64>,
    max_window_size: usize,
}

impl SlidingWatermarkWindow {
    pub fn new(initial_watermark: i64, max_window_size: usize) -> Self {
        Self {
            committed_watermark: initial_watermark.max(0),
            in_flight_expected: BTreeSet::new(),
            completed_out_of_order: BTreeSet::new(),
            max_window_size: max_window_size.clamp(16, 65_536),
        }
    }

    pub const fn committed_watermark(&self) -> i64 { self.committed_watermark }
    pub fn in_flight_count(&self) -> usize { self.in_flight_expected.len() }

    pub fn register_fetched_ids(&mut self, ids: &[i64]) -> Result<()> {
        for &id in ids {
            if id <= self.committed_watermark || self.completed_out_of_order.contains(&id) {
                continue;
            }
            ensure!(self.in_flight_expected.len() < self.max_window_size, "sliding watermark window saturated");
            self.in_flight_expected.insert(id);
        }
        Ok(())
    }

    pub fn mark_completed(&mut self, event_id: i64) -> Option<i64> {
        if event_id <= self.committed_watermark {
            return None;
        }
        self.in_flight_expected.remove(&event_id);
        self.completed_out_of_order.insert(event_id);
        let before = self.committed_watermark;
        let lowest_in_flight = self.in_flight_expected.first().copied();
        while let Some(&done_id) = self.completed_out_of_order.first() {
            if lowest_in_flight.is_some_and(|blocker| done_id > blocker) {
                break;
            }
            self.completed_out_of_order.pop_first();
            self.committed_watermark = self.committed_watermark.max(done_id);
        }
        (self.committed_watermark > before).then_some(self.committed_watermark)
    }

    pub fn reset_to(&mut self, cursor: i64) {
        self.committed_watermark = cursor.max(0);
        self.in_flight_expected.clear();
        self.completed_out_of_order.clear();
    }
}

#[derive(Clone)]
pub struct FederationCursorStore {
    conn: Arc<Mutex<Connection>>,
    windows: Arc<Mutex<BTreeMap<String, SlidingWatermarkWindow>>>,
}

impl FederationCursorStore {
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
        conn.execute_batch(CURSOR_SCHEMA_SQL).context("init trilogy_stream_cursors schema")?;
        Ok(Self { conn: Arc::new(Mutex::new(conn)), windows: Arc::new(Mutex::new(BTreeMap::new())) })
    }

    pub fn ensure_stream(
        &self,
        stream_key: &str,
        peer: TrilogyServiceId,
        consumer_id: &str,
        initial_cursor: i64,
        now_ms: i64,
    ) -> Result<PersistedStreamCursor> {
        ensure!(!stream_key.trim().is_empty() && !consumer_id.trim().is_empty(), "stream_key/consumer_id required");
        let init = initial_cursor.max(0);
        self.conn.lock().unwrap_or_else(|e| e.into_inner()).execute(
            "INSERT INTO trilogy_stream_cursors (
                stream_key, peer_service, consumer_id, committed_cursor,
                remote_acked_cursor, fencing_epoch, lease_expires_at_ms, events_observed, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?4, 1, 0, 0, ?5) ON CONFLICT(stream_key) DO NOTHING",
            params![stream_key, peer.as_str(), consumer_id, init, now_ms],
        )?;
        let cur = self.get_cursor(stream_key)?.context("cursor missing after ensure_stream")?;
        self.windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(stream_key.to_owned())
            .or_insert_with(|| SlidingWatermarkWindow::new(cur.committed_cursor, 4096));
        Ok(cur)
    }

    pub fn get_cursor(&self, stream_key: &str) -> Result<Option<PersistedStreamCursor>> {
        self.conn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .query_row(
                "SELECT stream_key, peer_service, consumer_id, committed_cursor, remote_acked_cursor,
                        last_event_token, fencing_epoch, lease_owner, lease_expires_at_ms,
                        events_observed, updated_at_ms
                 FROM trilogy_stream_cursors WHERE stream_key = ?1",
                [stream_key],
                decode_cursor_row,
            )
            .optional()
            .context("query trilogy_stream_cursors")
    }

    pub fn list_cursors(&self) -> Result<Vec<PersistedStreamCursor>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare_cached(
            "SELECT stream_key, peer_service, consumer_id, committed_cursor, remote_acked_cursor,
                    last_event_token, fencing_epoch, lease_owner, lease_expires_at_ms,
                    events_observed, updated_at_ms
             FROM trilogy_stream_cursors ORDER BY stream_key ASC",
        )?;
        let rows = stmt.query_map([], decode_cursor_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn acquire_lease(&self, stream_key: &str, owner_id: &str, ttl_ms: i64, now_ms: i64) -> Result<CursorFencingLease> {
        ensure!(!owner_id.trim().is_empty(), "lease owner_id required");
        let expires_at = now_ms.saturating_add(ttl_ms.clamp(1_000, 600_000));
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = guard.transaction()?;
        let row: Option<(Option<String>, i64, i64)> = tx
            .query_row(
                "SELECT lease_owner, lease_expires_at_ms, fencing_epoch FROM trilogy_stream_cursors WHERE stream_key = ?1",
                [stream_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((cur_owner, cur_exp, cur_epoch)) = row else {
            bail!("stream `{stream_key}` is not initialized");
        };
        let next_epoch = match cur_owner.as_deref() {
            Some(owner) if owner == owner_id => cur_epoch,
            Some(other) if cur_exp > now_ms => bail!("stream `{stream_key}` lease held by `{other}` until {cur_exp}"),
            _ => cur_epoch.saturating_add(1),
        };
        tx.execute(
            "UPDATE trilogy_stream_cursors SET lease_owner=?2, lease_expires_at_ms=?3, fencing_epoch=?4, updated_at_ms=?5 WHERE stream_key=?1",
            params![stream_key, owner_id, expires_at, next_epoch, now_ms],
        )?;
        tx.commit()?;
        Ok(CursorFencingLease { stream_key: stream_key.to_owned(), owner_id: owner_id.to_owned(), fencing_epoch: next_epoch, expires_at_ms: expires_at })
    }

    pub fn register_in_flight_batch(&self, stream_key: &str, ids: &[i64]) -> Result<()> {
        self.windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(stream_key)
            .with_context(|| format!("window missing for `{stream_key}`"))?
            .register_fetched_ids(ids)
    }

    pub fn complete_event_in_window(
        &self,
        stream_key: &str,
        event_id: i64,
        fencing_epoch: Option<i64>,
        now_ms: i64,
    ) -> Result<Option<i64>> {
        let advanced = self
            .windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(stream_key)
            .with_context(|| format!("window missing for `{stream_key}`"))?
            .mark_completed(event_id);
        if let Some(new_cur) = advanced {
            self.advance_monotonic(stream_key, new_cur, Some(&event_id.to_string()), 1, fencing_epoch, now_ms)?;
        }
        Ok(advanced)
    }

    pub fn advance_monotonic(
        &self,
        stream_key: &str,
        new_cursor: i64,
        event_token: Option<&str>,
        events_delta: u64,
        fencing_epoch: Option<i64>,
        now_ms: i64,
    ) -> Result<PersistedStreamCursor> {
        ensure!(new_cursor >= 0, "cursor must be non-negative");
        {
            let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            let tx = guard.transaction()?;
            let (cur_val, cur_epoch): (i64, i64) = tx
                .query_row(
                    "SELECT committed_cursor, fencing_epoch FROM trilogy_stream_cursors WHERE stream_key = ?1",
                    [stream_key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .with_context(|| format!("unknown stream_key `{stream_key}`"))?;
            if let Some(exp) = fencing_epoch {
                ensure!(exp == cur_epoch, "stale fencing epoch {exp} != {cur_epoch}");
            }
            tx.execute(
                "UPDATE trilogy_stream_cursors
                 SET committed_cursor = ?2, last_event_token = COALESCE(?3, last_event_token),
                     events_observed = events_observed + ?4, updated_at_ms = ?5
                 WHERE stream_key = ?1",
                params![stream_key, cur_val.max(new_cursor), event_token, events_delta as i64, now_ms],
            )?;
            tx.commit()?;
        }
        if let Some(win) = self.windows.lock().unwrap_or_else(|e| e.into_inner()).get_mut(stream_key)
            && new_cursor > win.committed_watermark()
            && win.in_flight_count() == 0
        {
            win.reset_to(new_cursor);
        }
        self.get_cursor(stream_key)?.context("cursor vanished after advance_monotonic")
    }

    pub fn record_remote_ack(&self, stream_key: &str, acked_cursor: i64, now_ms: i64) -> Result<()> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner()).execute(
            "UPDATE trilogy_stream_cursors SET remote_acked_cursor = MAX(remote_acked_cursor, ?2), updated_at_ms = ?3 WHERE stream_key = ?1",
            params![stream_key, acked_cursor.max(0), now_ms],
        )?;
        Ok(())
    }

    pub fn force_rewind_or_heal(
        &self,
        stream_key: &str,
        target_cursor: i64,
        reason: &str,
        trace_id: Option<&str>,
        now_ms: i64,
    ) -> Result<PersistedStreamCursor> {
        let clamped = target_cursor.max(0);
        {
            let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            let tx = guard.transaction()?;
            let updated = tx.execute(
                "UPDATE trilogy_stream_cursors
                 SET committed_cursor = ?2, remote_acked_cursor = MIN(remote_acked_cursor, ?2),
                     last_event_token = ?3, fencing_epoch = fencing_epoch + 1, updated_at_ms = ?4
                 WHERE stream_key = ?1",
                params![stream_key, clamped, clamped.to_string(), now_ms],
            )?;
            ensure!(updated == 1, "unknown stream_key `{stream_key}`");
            tx.execute(
                "INSERT INTO trilogy_cursor_checkpoints (stream_key, cursor_value, reason, trace_id, recorded_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![stream_key, clamped, reason, trace_id, now_ms],
            )?;
            tx.commit()?;
        }
        if let Some(win) = self.windows.lock().unwrap_or_else(|e| e.into_inner()).get_mut(stream_key) {
            win.reset_to(clamped);
        }
        self.get_cursor(stream_key)?.context("cursor missing after force_rewind_or_heal")
    }

    pub fn reconcile_with_remote_hub_cursor(
        &self,
        stream_key: &str,
        remote_last_acked: i64,
        remote_latest_id: i64,
        trace_id: Option<&str>,
        now_ms: i64,
    ) -> Result<PersistedStreamCursor> {
        let current = self.get_cursor(stream_key)?.with_context(|| format!("stream `{stream_key}` not initialized"))?;
        if remote_latest_id > 0 && current.committed_cursor > remote_latest_id {
            return self.force_rewind_or_heal(
                stream_key,
                remote_latest_id,
                "healed local cursor ahead of remote latest_event_id",
                trace_id,
                now_ms,
            );
        }
        if current.committed_cursor == 0 && remote_last_acked > 0 {
            self.advance_monotonic(stream_key, remote_last_acked, Some(&remote_last_acked.to_string()), 0, None, now_ms)?;
            self.record_remote_ack(stream_key, remote_last_acked, now_ms)?;
            return self.get_cursor(stream_key)?.context("missing cursor after remote adopt");
        }
        Ok(current)
    }

    pub fn list_checkpoints(&self, stream_key: &str, limit: usize) -> Result<Vec<CursorCheckpointEntry>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare_cached(
            "SELECT id, stream_key, cursor_value, reason, trace_id, recorded_at_ms
             FROM trilogy_cursor_checkpoints WHERE stream_key = ?1
             ORDER BY recorded_at_ms DESC, id DESC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![stream_key, limit.clamp(1, 200) as i64], |r| {
                Ok(CursorCheckpointEntry {
                    id: r.get(0)?,
                    stream_key: r.get(1)?,
                    cursor_value: r.get(2)?,
                    reason: r.get(3)?,
                    trace_id: r.get(4)?,
                    recorded_at_ms: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

fn decode_cursor_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PersistedStreamCursor> {
    let peer_raw: String = r.get(1)?;
    Ok(PersistedStreamCursor {
        stream_key: r.get(0)?,
        peer_service: peer_raw.parse().unwrap_or(TrilogyServiceId::AumnHub),
        consumer_id: r.get(2)?,
        committed_cursor: r.get(3)?,
        remote_acked_cursor: r.get(4)?,
        last_event_token: r.get(5)?,
        fencing_epoch: r.get(6)?,
        lease_owner: r.get(7)?,
        lease_expires_at_ms: r.get(8)?,
        events_observed: r.get::<_, i64>(9)?.max(0) as u64,
        updated_at_ms: r.get(10)?,
    })
}
