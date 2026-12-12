-- A staged update may be delivered much later than newer updates on the same
-- item. Old reports only recorded a count, so their membership is unknown.
CREATE TABLE IF NOT EXISTS tracking_research_updates (
  run_id    TEXT NOT NULL,
  update_id TEXT NOT NULL REFERENCES tracked_item_updates(update_id) ON DELETE CASCADE,
  PRIMARY KEY (run_id, update_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_tracking_coalesced_clues ON wakeup_events(coalesce_key)
  WHERE status = 'coalesced';
