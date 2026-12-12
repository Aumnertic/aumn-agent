-- v0.4 Runtime Proactive Research state & unified 2-stage Proactivity Reports (0017_v04_proactive_research.sql)

CREATE TABLE IF NOT EXISTS proactive_research_state (
  subject_key             TEXT PRIMARY KEY,
  subject_kind            TEXT NOT NULL CHECK (subject_kind IN ('tracked_item', 'cal_goal', 'ambient')),
  subject_id              TEXT NOT NULL,
  consecutive_no_progress INTEGER NOT NULL DEFAULT 0,
  cooldown_until_ms       INTEGER NOT NULL DEFAULT 0,
  last_checked_at_ms      INTEGER,
  last_progress_at_ms     INTEGER,
  last_clue_marker        TEXT,
  daily_date              TEXT NOT NULL DEFAULT '',
  daily_run_count         INTEGER NOT NULL DEFAULT 0,
  updated_at_ms           INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_proactive_research_due
  ON proactive_research_state(cooldown_until_ms ASC, updated_at_ms ASC);

CREATE TABLE IF NOT EXISTS proactivity_reports (
  report_id          TEXT PRIMARY KEY,
  source_kind        TEXT NOT NULL,
  trigger_kind       TEXT NOT NULL,
  tracked_item_id    TEXT,
  goal_id            TEXT,
  title              TEXT NOT NULL,
  report_markdown    TEXT NOT NULL,
  artifacts_json     TEXT NOT NULL DEFAULT '[]',
  proposals_json     TEXT NOT NULL DEFAULT '[]',
  appended_updates   INTEGER NOT NULL DEFAULT 0,
  urgent             INTEGER NOT NULL DEFAULT 0 CHECK (urgent IN (0, 1)),
  target_channel     TEXT,
  target_chat_id     TEXT,
  delivery_status    TEXT NOT NULL CHECK (delivery_status IN ('pending_selection', 'deferred', 'notified', 'skipped', 'aborted')),
  decision           TEXT CHECK (decision IS NULL OR decision IN ('notify', 'defer', 'skip')),
  decision_reason    TEXT NOT NULL DEFAULT '',
  defer_until_ms     INTEGER,
  defer_condition    TEXT,
  delivery_id        TEXT,
  created_at_ms      INTEGER NOT NULL,
  decided_at_ms      INTEGER,
  updated_at_ms      INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_proactivity_reports_pending
  ON proactivity_reports(delivery_status, defer_until_ms ASC);

CREATE INDEX IF NOT EXISTS idx_proactivity_reports_item
  ON proactivity_reports(tracked_item_id, created_at_ms DESC)
  WHERE tracked_item_id IS NOT NULL;

-- Auto-enroll existing active tracked_items into background proactive research scheduling.
INSERT OR IGNORE INTO proactive_research_state (
  subject_key, subject_kind, subject_id, consecutive_no_progress,
  cooldown_until_ms, last_checked_at_ms, last_progress_at_ms,
  last_clue_marker, daily_date, daily_run_count, updated_at_ms
)
SELECT
  'item:' || item_id,
  'tracked_item',
  item_id,
  0,
  0,
  NULL,
  updated_at_ms,
  NULL,
  '',
  0,
  updated_at_ms
FROM tracked_items
WHERE status = 'active';
