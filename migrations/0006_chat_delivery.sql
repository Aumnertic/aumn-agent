CREATE INDEX idx_inbound_chat_pending
  ON inbound_updates(channel, chat_id, update_id) WHERE status = 'pending';

ALTER TABLE outbound_deliveries ADD COLUMN text_parts_sent INTEGER NOT NULL DEFAULT 0;
