ALTER TABLE inbound_updates ADD COLUMN telegram_private_command INTEGER NOT NULL DEFAULT 0;

CREATE TABLE chat_session_closures (
    session_key TEXT PRIMARY KEY,
    disposition TEXT NOT NULL CHECK (disposition IN ('archived', 'cleared')),
    closed_at_ms INTEGER NOT NULL
);
