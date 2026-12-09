-- Dynamic MainAgent cron tasks, Muse-style cross-session tracked items, and 4-lane inbound classification (0015_cron_and_tracking.sql)

UPDATE inbound_updates
SET inbound_lane = (
  SELECT CASE
    WHEN inbound_updates.kind = 'callback' OR inbound_updates.telegram_private_pair = 1 THEN 'callback'
    WHEN EXISTS (
      SELECT 1 FROM telegram_attachments AS a
      WHERE inbound_updates.channel = 'telegram' AND a.owner_id = inbound_updates.update_id
    ) THEN 'agent'
    WHEN base IN ('/new', '/clear', '/compact') AND args = '' THEN 'barrier'
    WHEN base IN ('/new', '/clear', '/compact', '/status', '/model', '/tasks', '/dnd', '/mute', '/today', '/todo', '/help')
      OR tok IN ('/pair', '/stop', '/thinking', '/skills')
    THEN 'direct'
    ELSE 'agent'
  END
  FROM (
    SELECT
      tok,
      CASE WHEN INSTR(tok, '@') = 0 THEN tok ELSE SUBSTR(tok, 1, INSTR(tok, '@') - 1) END AS base,
      args
    FROM (
      SELECT
        CASE WHEN INSTR(norm, ' ') = 0 THEN norm ELSE SUBSTR(norm, 1, INSTR(norm, ' ') - 1) END AS tok,
        CASE WHEN INSTR(norm, ' ') = 0 THEN '' ELSE TRIM(SUBSTR(norm, INSTR(norm, ' ') + 1), ' ') END AS args
      FROM (
        SELECT REPLACE(REPLACE(REPLACE(inbound_updates.payload_text, char(9), ' '), char(10), ' '), char(13), ' ') AS norm
      )
    )
  )
);

CREATE INDEX IF NOT EXISTS idx_inbound_lane_pending
  ON inbound_updates(channel, chat_id, status, inbound_lane, update_id)
  WHERE status = 'pending';

CREATE TABLE IF NOT EXISTS scheduled_cron_tasks (
  task_id          TEXT PRIMARY KEY,
  title            TEXT NOT NULL,
  cron_expr        TEXT NOT NULL,
  timezone         TEXT NOT NULL,
  prompt           TEXT NOT NULL,
  target_channel   TEXT,
  target_chat_id   TEXT,
  tracked_item_id  TEXT,
  status           TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'cancelled')),
  cancel_reason    TEXT,
  created_at_ms    INTEGER NOT NULL,
  updated_at_ms    INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_scheduled_cron_status
  ON scheduled_cron_tasks(status, created_at_ms ASC);

CREATE INDEX IF NOT EXISTS idx_scheduled_cron_tracked_item
  ON scheduled_cron_tasks(tracked_item_id)
  WHERE tracked_item_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS tracked_items (
  item_id          TEXT PRIMARY KEY,
  title            TEXT NOT NULL,
  background       TEXT NOT NULL DEFAULT '',
  status           TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'completed')),
  status_reason    TEXT,
  current_state    TEXT NOT NULL DEFAULT '',
  cal_event_id     TEXT,
  cal_todo_id      TEXT,
  refs_json        TEXT NOT NULL DEFAULT '[]',
  origin_channel   TEXT,
  origin_chat_id   TEXT,
  created_at_ms    INTEGER NOT NULL,
  updated_at_ms    INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_tracked_items_status
  ON tracked_items(status, updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS tracked_item_updates (
  update_id        TEXT PRIMARY KEY,
  item_id          TEXT NOT NULL REFERENCES tracked_items(item_id) ON DELETE CASCADE,
  seq              INTEGER NOT NULL,
  title            TEXT NOT NULL,
  current_state    TEXT NOT NULL,
  description      TEXT NOT NULL DEFAULT '',
  effective_at_ms  INTEGER NOT NULL,
  created_at_ms    INTEGER NOT NULL,
  source_kind      TEXT,
  source_event_id  TEXT,
  source_ref       TEXT,
  notified         INTEGER NOT NULL DEFAULT 0 CHECK (notified IN (0, 1))
);

CREATE INDEX IF NOT EXISTS idx_tracked_item_updates_timeline
  ON tracked_item_updates(item_id, effective_at_ms DESC, seq DESC);

CREATE UNIQUE INDEX IF NOT EXISTS idx_tracked_item_updates_dedup
  ON tracked_item_updates(item_id, source_kind, source_event_id)
  WHERE source_kind IS NOT NULL AND source_event_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS tracked_item_subscriptions (
  sub_id              TEXT PRIMARY KEY,
  item_id             TEXT NOT NULL REFERENCES tracked_items(item_id) ON DELETE CASCADE,
  kind                TEXT NOT NULL CHECK (kind IN ('shared_hook', 'dedicated_hook', 'cron')),
  target_name         TEXT NOT NULL,
  source_filter       TEXT,
  conversation_filter TEXT,
  keywords_json       TEXT NOT NULL DEFAULT '[]',
  active              INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0, 1)),
  created_at_ms       INTEGER NOT NULL,
  updated_at_ms       INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_tracked_item_subs_item
  ON tracked_item_subscriptions(item_id, active);

CREATE INDEX IF NOT EXISTS idx_tracked_item_subs_target
  ON tracked_item_subscriptions(kind, target_name, active);

CREATE TABLE IF NOT EXISTS tracking_research_runs (
  run_id           TEXT PRIMARY KEY,
  item_id          TEXT NOT NULL,
  trigger_kind     TEXT NOT NULL,
  appended_updates INTEGER NOT NULL DEFAULT 0,
  decision         TEXT NOT NULL CHECK (decision IN ('notify', 'skip', 'inactive_abort')),
  reason           TEXT NOT NULL DEFAULT '',
  summary          TEXT NOT NULL DEFAULT '',
  delivery_id      TEXT,
  delivered        INTEGER NOT NULL DEFAULT 0 CHECK (delivered IN (0, 1)),
  created_at_ms    INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_tracking_research_item
  ON tracking_research_runs(item_id, created_at_ms DESC);
