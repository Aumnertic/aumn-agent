-- aumn-agent SQLite initialization schema (0001_init.sql)

CREATE TABLE IF NOT EXISTS subagent_tasks (
  task_id        TEXT PRIMARY KEY,
  role           TEXT NOT NULL,
  title          TEXT NOT NULL,
  spec_prompt    TEXT NOT NULL,
  status         TEXT NOT NULL CHECK (status IN ('running', 'completed', 'failed', 'cancelled')),
  origin_chat_id TEXT,
  result_json    TEXT,
  error_msg      TEXT,
  started_at_ms  INTEGER NOT NULL,
  finished_at_ms INTEGER
);

CREATE INDEX IF NOT EXISTS idx_subagent_tasks_status
  ON subagent_tasks(status, started_at_ms DESC);

CREATE TABLE IF NOT EXISTS watch_rules (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  source          TEXT,
  conversation_id TEXT,
  keyword_regex   TEXT,
  note            TEXT NOT NULL,
  expires_at_ms   INTEGER,
  created_at_ms   INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_watch_rules_expires
  ON watch_rules(expires_at_ms);

CREATE TABLE IF NOT EXISTS patrol_runs (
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
  report_json            TEXT NOT NULL DEFAULT '{}',
  created_at_ms          INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_patrol_runs_created
  ON patrol_runs(created_at_ms DESC);

CREATE TABLE IF NOT EXISTS channel_cards (
  card_id        TEXT PRIMARY KEY,                    -- 10-char short ID so TG callback_data <= 16B
  channel        TEXT NOT NULL,
  chat_id        TEXT NOT NULL,
  message_id     TEXT NOT NULL,
  card_kind      TEXT NOT NULL,
  target_id      TEXT NOT NULL,
  target_version INTEGER NOT NULL,
  payload_json   TEXT NOT NULL DEFAULT '{}',
  status         TEXT NOT NULL DEFAULT 'open',
  created_at_ms  INTEGER NOT NULL,
  updated_at_ms  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_channel_cards_target
  ON channel_cards(target_id, status);

CREATE TABLE IF NOT EXISTS chat_messages (
  id              TEXT PRIMARY KEY,
  session_key     TEXT NOT NULL,
  role            TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'tool', 'background_summary')),
  content_json    TEXT NOT NULL,
  reasoning       TEXT,
  tool_calls_json TEXT,
  created_at_ms   INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_chat_messages_session
  ON chat_messages(session_key, created_at_ms ASC);

CREATE TABLE IF NOT EXISTS digest_buffer (
  id                 INTEGER PRIMARY KEY AUTOINCREMENT,
  inbox_event_id     INTEGER NOT NULL UNIQUE,
  conversation_title TEXT,
  summary            TEXT NOT NULL,
  importance         INTEGER NOT NULL DEFAULT 1,
  flushed_at_ms      INTEGER,
  created_at_ms      INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_digest_buffer_unflushed
  ON digest_buffer(flushed_at_ms, importance DESC, created_at_ms ASC);

CREATE TABLE IF NOT EXISTS dismissed_clues (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  source          TEXT NOT NULL,
  conversation_id TEXT,
  pattern_summary TEXT NOT NULL,
  sample_title    TEXT,
  created_at_ms   INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_dismissed_clues_source
  ON dismissed_clues(source, conversation_id, created_at_ms DESC);

CREATE TABLE IF NOT EXISTS reminder_dispatches (
  event_id         TEXT NOT NULL,
  event_version    INTEGER NOT NULL,
  trigger_at_ms    INTEGER NOT NULL,
  status           TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'sent')),
  claimed_at_ms    INTEGER NOT NULL,
  dispatched_at_ms INTEGER,
  PRIMARY KEY (event_id, event_version, trigger_at_ms)
);

CREATE TABLE IF NOT EXISTS inbound_updates (
  channel        TEXT NOT NULL,
  update_id      INTEGER NOT NULL,
  kind           TEXT NOT NULL CHECK (kind IN ('message', 'callback')),
  chat_id        TEXT NOT NULL,
  user_id        TEXT NOT NULL,
  callback_id    TEXT,
  payload_text   TEXT NOT NULL,
  status         TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'done', 'failed')),
  claimed_at_ms  INTEGER,
  created_at_ms  INTEGER NOT NULL,
  updated_at_ms  INTEGER NOT NULL,
  PRIMARY KEY (channel, update_id)
);

CREATE INDEX IF NOT EXISTS idx_inbound_updates_pending
  ON inbound_updates(channel, status, update_id ASC);

CREATE TABLE IF NOT EXISTS outbound_deliveries (
  delivery_id    TEXT PRIMARY KEY,
  kind           TEXT NOT NULL CHECK (kind IN ('patrol_escalation', 'subagent_completed', 'chat_reply')),
  payload_json   TEXT NOT NULL,
  status         TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'sent')),
  created_at_ms  INTEGER NOT NULL,
  updated_at_ms  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_outbound_deliveries_pending
  ON outbound_deliveries(status, created_at_ms ASC);

CREATE TABLE IF NOT EXISTS runtime_kv (
  key           TEXT PRIMARY KEY,
  value_json    TEXT NOT NULL,
  updated_at_ms INTEGER NOT NULL
);
