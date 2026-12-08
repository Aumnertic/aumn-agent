CREATE TABLE chat_history_compactions (
    session_key TEXT PRIMARY KEY,
    through_rowid INTEGER NOT NULL,
    summary TEXT NOT NULL
);

-- SQLite appends rowid to this index, supporting the session cursor in either order.
CREATE INDEX idx_chat_messages_session_rowid ON chat_messages(session_key);
