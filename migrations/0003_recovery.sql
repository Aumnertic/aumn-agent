CREATE TABLE IF NOT EXISTS pending_reschedules (
  channel        TEXT NOT NULL,
  chat_id        TEXT NOT NULL,
  user_id        TEXT NOT NULL,
  request_id     TEXT NOT NULL,
  event_id       TEXT NOT NULL,
  expires_at_ms  INTEGER NOT NULL,
  PRIMARY KEY (channel, chat_id, user_id)
);

CREATE TABLE IF NOT EXISTS pending_briefing_digest (
  digest_id           INTEGER PRIMARY KEY REFERENCES digest_buffer(id),
  delivery_id         TEXT NOT NULL REFERENCES outbound_deliveries(delivery_id),
  conversation_title  TEXT,
  summary             TEXT NOT NULL,
  importance          INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_briefing_digest_delivery ON pending_briefing_digest(delivery_id);

CREATE TABLE IF NOT EXISTS pending_memory_archives (
  repo_path     TEXT PRIMARY KEY,
  run_id        TEXT NOT NULL UNIQUE,
  batch_json    TEXT NOT NULL
);

-- Earlier versions used this exact application-generated text for the
-- reschedule button. It cannot serve as evidence of something the user said.
UPDATE chat_messages
SET role = 'background_summary',
    content_json = json_set(content_json,
        '$.legacy_card_prompt', json_extract(content_json, '$.text'),
        '$.text', '之前点过日程卡片上的改期按钮。')
WHERE role = 'user'
  AND CASE WHEN json_valid(content_json) THEN
    instr(json_extract(content_json, '$.text'), char(10) || '我想修改日程「') > 0
    AND instr(json_extract(content_json, '$.text'), '」(event_id=') > 0
    AND json_extract(content_json, '$.text') LIKE
        '%) 的时间。请先问我想改到什么时候；等我回复具体时间后，调用 `calendar_quick_act` 的 `reschedule` 操作更新它。'
  ELSE 0 END;
