-- v0.4 3-layer scheduling domain tables: persistent jobs, occurrence queue, and worker reports (0016_v04_schedule.sql)

CREATE TABLE IF NOT EXISTS scheduled_jobs (
  job_id             TEXT PRIMARY KEY,
  version            INTEGER NOT NULL DEFAULT 1,
  title              TEXT NOT NULL,
  body               TEXT NOT NULL,
  owner              TEXT NOT NULL DEFAULT 'user' CHECK (owner IN ('user', 'agent', 'config', 'system')),
  schedule_kind      TEXT NOT NULL CHECK (schedule_kind IN ('cron', 'daily', 'once')),
  schedule_expr      TEXT NOT NULL,
  timezone_ref       TEXT NOT NULL,
  timing_mode        TEXT NOT NULL DEFAULT 'natural' CHECK (timing_mode IN ('exact', 'natural', 'window', 'anytime')),
  window_mins        INTEGER NOT NULL DEFAULT 0,
  prep_lead_mins     INTEGER NOT NULL DEFAULT 5,
  missed_policy      TEXT NOT NULL DEFAULT 'catch_up_latest' CHECK (missed_policy IN ('skip', 'catch_up_latest', 'grace')),
  grace_mins         INTEGER NOT NULL DEFAULT 60,
  target_channel     TEXT,
  target_chat_id     TEXT,
  tracked_item_id    TEXT,
  enabled            INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  status             TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'paused', 'completed', 'cancelled')),
  status_reason      TEXT,
  timeout_secs       INTEGER NOT NULL DEFAULT 180,
  max_retries        INTEGER NOT NULL DEFAULT 3,
  next_planned_at_ms INTEGER,
  next_worker_at_ms  INTEGER,
  next_deliver_at_ms INTEGER,
  next_resolved_tz   TEXT,
  created_at_ms      INTEGER NOT NULL,
  updated_at_ms      INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_scheduled_jobs_due
  ON scheduled_jobs(status, enabled, next_worker_at_ms ASC)
  WHERE status = 'active' AND enabled = 1;

CREATE INDEX IF NOT EXISTS idx_scheduled_jobs_tracked_item
  ON scheduled_jobs(tracked_item_id)
  WHERE tracked_item_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS job_occurrences (
  occurrence_id         TEXT PRIMARY KEY,
  job_id                TEXT NOT NULL REFERENCES scheduled_jobs(job_id) ON DELETE CASCADE,
  job_version           INTEGER NOT NULL,
  resolved_timezone     TEXT NOT NULL,
  planned_at_ms         INTEGER NOT NULL,
  worker_dispatch_at_ms INTEGER NOT NULL,
  deliver_not_before_ms INTEGER NOT NULL,
  status                TEXT NOT NULL CHECK (status IN ('queued', 'running', 'report_ready', 'handed_off', 'superseded', 'cancelled', 'expired', 'failed')),
  superseded_by         TEXT,
  claim_token           TEXT,
  claim_until_ms        INTEGER NOT NULL DEFAULT 0,
  attempts              INTEGER NOT NULL DEFAULT 0,
  last_error            TEXT,
  created_at_ms         INTEGER NOT NULL,
  updated_at_ms         INTEGER NOT NULL,
  UNIQUE(job_id, planned_at_ms)
);

CREATE INDEX IF NOT EXISTS idx_job_occurrences_job_status
  ON job_occurrences(job_id, status, planned_at_ms DESC);

CREATE TABLE IF NOT EXISTS job_worker_reports (
  occurrence_id   TEXT PRIMARY KEY REFERENCES job_occurrences(occurrence_id) ON DELETE CASCADE,
  job_id          TEXT NOT NULL,
  job_version     INTEGER NOT NULL,
  report_markdown TEXT NOT NULL,
  delivery_status TEXT NOT NULL CHECK (delivery_status IN ('pending_selection', 'deferred', 'notified', 'skipped', 'aborted')),
  decision        TEXT CHECK (decision IS NULL OR decision IN ('notify', 'defer', 'skip')),
  decision_reason TEXT NOT NULL DEFAULT '',
  defer_until_ms  INTEGER,
  defer_condition TEXT,
  delivery_id     TEXT,
  created_at_ms   INTEGER NOT NULL,
  decided_at_ms   INTEGER,
  updated_at_ms   INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_job_worker_reports_pending
  ON job_worker_reports(delivery_status, defer_until_ms ASC);

CREATE INDEX IF NOT EXISTS idx_job_worker_reports_job
  ON job_worker_reports(job_id, created_at_ms DESC);

-- Migrate existing v0.3 scheduled_cron_tasks preserving skip-missed-minutes & exact timing semantics.
INSERT OR IGNORE INTO scheduled_jobs (
  job_id, version, title, body, owner, schedule_kind, schedule_expr, timezone_ref,
  timing_mode, window_mins, prep_lead_mins, missed_policy, grace_mins,
  target_channel, target_chat_id, tracked_item_id, enabled, status, status_reason,
  timeout_secs, max_retries, next_planned_at_ms, next_worker_at_ms, next_deliver_at_ms,
  next_resolved_tz, created_at_ms, updated_at_ms
)
SELECT
  task_id,
  1,
  title,
  prompt,
  'user',
  'cron',
  cron_expr,
  timezone,
  'exact',
  0,
  0,
  'skip',
  60,
  target_channel,
  target_chat_id,
  tracked_item_id,
  CASE WHEN status = 'active' THEN 1 ELSE 0 END,
  status,
  cancel_reason,
  180,
  3,
  NULL,
  NULL,
  NULL,
  timezone,
  created_at_ms,
  updated_at_ms
FROM scheduled_cron_tasks;
