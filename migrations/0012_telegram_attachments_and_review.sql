ALTER TABLE inbound_updates ADD COLUMN main_mode TEXT CHECK(main_mode IN ('workspace-write','full-access'));
-- Queued work from an older binary has no authenticated foreground policy snapshot.
UPDATE inbound_updates SET main_mode='workspace-write' WHERE status='pending';

CREATE TABLE telegram_attachments (
    update_id INTEGER PRIMARY KEY,
    owner_id INTEGER NOT NULL,
    chat_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    group_id TEXT,
    file_json TEXT NOT NULL,
    local_path TEXT,
    sha256 TEXT
);
CREATE INDEX idx_telegram_attachment_group ON telegram_attachments(chat_id,user_id,group_id);
CREATE INDEX idx_telegram_attachment_owner ON telegram_attachments(owner_id,update_id);

-- An older daemon may have started a command without getting its result.
INSERT OR IGNORE INTO inbound_tool_results(operation_key,result_json)
SELECT substr(k.key,length('shell_started:')+1) || ':review',
       '{"fingerprint":"legacy","state":"started"}'
FROM runtime_kv k JOIN inbound_updates i
ON k.key GLOB 'shell_started:inbound:' || i.channel || ':' || i.update_id || ':*'
WHERE i.status='pending';
DELETE FROM runtime_kv WHERE key GLOB 'shell_started:inbound:*';

CREATE TRIGGER finish_command_reviews AFTER UPDATE OF status ON inbound_updates
WHEN NEW.status <> 'pending'
BEGIN
    DELETE FROM inbound_tool_results
    WHERE operation_key GLOB 'inbound:' || NEW.channel || ':' || NEW.update_id || ':*:review';
END;
