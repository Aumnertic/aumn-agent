ALTER TABLE inbound_updates ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE inbound_updates ADD COLUMN retry_after_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE inbound_updates ADD COLUMN reschedule_json TEXT;
ALTER TABLE inbound_updates ADD COLUMN turn_json TEXT;

ALTER TABLE pending_reschedules ADD COLUMN event_version INTEGER;

CREATE TABLE inbound_tool_results (
  operation_key TEXT PRIMARY KEY,
  result_json TEXT NOT NULL
);

ALTER TABLE outbound_deliveries ADD COLUMN claim_token TEXT;
ALTER TABLE outbound_deliveries ADD COLUMN claim_until_ms INTEGER NOT NULL DEFAULT 0;

CREATE TABLE patrol_fast_tracked (
  consumer_id TEXT NOT NULL,
  event_id INTEGER NOT NULL,
  PRIMARY KEY (consumer_id, event_id)
);

CREATE TABLE patrol_time_failures (
  batch_key TEXT PRIMARY KEY,
  consumer_id TEXT NOT NULL,
  to_event_id INTEGER NOT NULL
);
