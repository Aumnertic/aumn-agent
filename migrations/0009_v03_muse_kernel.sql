-- aumn-agent v0.3 Muse event-driven kernel, Bash hooks, and 4h session rotation (0009_v03_muse_kernel.sql)

CREATE TABLE IF NOT EXISTS wakeup_events (
  event_id         TEXT PRIMARY KEY,
  source_kind      TEXT NOT NULL CHECK (source_kind IN (
                     'user_chat', 'hook_wake', 'worker_handoff', 'timer_task', 'outbox_delivery'
                   )),
  priority         INTEGER NOT NULL DEFAULT 50,
  channel          TEXT,
  chat_id          TEXT,
  coalesce_key     TEXT,
  respect_quiet    INTEGER NOT NULL DEFAULT 0 CHECK (respect_quiet IN (0, 1)),
  payload_json     TEXT NOT NULL,
  status           TEXT NOT NULL DEFAULT 'pending'
                     CHECK (status IN ('pending', 'processing', 'done', 'coalesced', 'failed')),
  claim_token      TEXT,
  claim_until_ms   INTEGER NOT NULL DEFAULT 0,
  attempts         INTEGER NOT NULL DEFAULT 0,
  available_at_ms  INTEGER NOT NULL,
  last_error       TEXT,
  created_at_ms    INTEGER NOT NULL,
  updated_at_ms    INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_wakeup_due
  ON wakeup_events(status, priority DESC, available_at_ms ASC, created_at_ms ASC)
  WHERE status = 'pending';

CREATE INDEX IF NOT EXISTS idx_wakeup_coalesce
  ON wakeup_events(coalesce_key, status)
  WHERE status = 'pending' AND coalesce_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS hooks (
  name                     TEXT PRIMARY KEY,
  description              TEXT NOT NULL DEFAULT '',
  script                   TEXT NOT NULL,
  poll_interval_secs       INTEGER NOT NULL CHECK (poll_interval_secs >= 1),
  wake_prompt              TEXT NOT NULL,
  priority                 TEXT NOT NULL DEFAULT 'routine' CHECK (priority IN ('urgent', 'routine')),
  debounce_ms              INTEGER NOT NULL DEFAULT 0,
  worker_profile           TEXT NOT NULL DEFAULT 'readonly' CHECK (worker_profile IN ('readonly', 'propose')),
  expires_at_ms            INTEGER,
  enabled                  INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  consecutive_failures     INTEGER NOT NULL DEFAULT 0,
  max_consecutive_failures INTEGER NOT NULL DEFAULT 3,
  circuit_state            TEXT NOT NULL DEFAULT 'closed' CHECK (circuit_state IN ('closed', 'open')),
  last_run_at_ms           INTEGER,
  last_outcome             TEXT,
  last_error               TEXT,
  created_at_ms            INTEGER NOT NULL,
  updated_at_ms            INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS hook_runs (
  run_id         TEXT PRIMARY KEY,
  hook_name      TEXT NOT NULL,
  outcome        TEXT NOT NULL CHECK (outcome IN ('wake', 'silent', 'fault')),
  summary        TEXT NOT NULL DEFAULT '',
  payload_json   TEXT NOT NULL DEFAULT '{}',
  stdout_tail    TEXT NOT NULL DEFAULT '',
  stderr_tail    TEXT NOT NULL DEFAULT '',
  error_msg      TEXT,
  worker_outcome TEXT,
  duration_ms    INTEGER NOT NULL DEFAULT 0,
  created_at_ms  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_hook_runs_hook
  ON hook_runs(hook_name, created_at_ms DESC);

CREATE TABLE IF NOT EXISTS chat_sessions (
  logical_key         TEXT PRIMARY KEY,
  active_session_key  TEXT NOT NULL,
  generation          INTEGER NOT NULL DEFAULT 0,
  unlocked_tools_json TEXT NOT NULL DEFAULT '[]',
  carryover_summary   TEXT,
  last_active_at_ms   INTEGER NOT NULL,
  rotated_at_ms       INTEGER,
  updated_at_ms       INTEGER NOT NULL
);
