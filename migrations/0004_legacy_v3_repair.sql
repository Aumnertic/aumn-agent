-- v4 schema repair & durable patrol batch journal (0004_legacy_v3_repair.sql)
-- Table rebuilds for legacy Dec 5 databases (even those already stamped user_version = 3)
-- are executed dynamically in Store::migrate_to_v4 before running this batch.

CREATE TABLE IF NOT EXISTS pending_patrol_batches (
  batch_key         TEXT PRIMARY KEY,
  consumer_id       TEXT NOT NULL,
  run_id            TEXT NOT NULL,
  delivery_id       TEXT NOT NULL,
  trigger_kind      TEXT NOT NULL,
  from_event_id     INTEGER NOT NULL,
  to_event_id       INTEGER NOT NULL,
  ack_event_id      INTEGER NOT NULL,
  events_count      INTEGER NOT NULL,
  advance_cursor    INTEGER NOT NULL,
  enqueue_mailbox   INTEGER NOT NULL,
  duration_ms       INTEGER NOT NULL,
  backend           TEXT NOT NULL,
  event_ids_json    TEXT NOT NULL DEFAULT '[]',
  report_json       TEXT NOT NULL,
  materialized_json TEXT NOT NULL DEFAULT '{}',
  outbox_committed  INTEGER NOT NULL DEFAULT 0,
  created_at_ms     INTEGER NOT NULL,
  updated_at_ms     INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_pending_patrol_batches_consumer
  ON pending_patrol_batches(consumer_id, created_at_ms ASC);
