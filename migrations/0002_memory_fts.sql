CREATE TABLE IF NOT EXISTS memory_files (
  rel_path       TEXT PRIMARY KEY,
  mtime_ms       INTEGER NOT NULL,
  mtime_ns       INTEGER NOT NULL,
  content_sha256 TEXT NOT NULL,
  doc_date       TEXT,
  indexed_at_ms  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS memory_chunks (
  chunk_id       INTEGER PRIMARY KEY AUTOINCREMENT,
  rel_path       TEXT NOT NULL,
  heading_path   TEXT NOT NULL,
  start_line     INTEGER NOT NULL,
  end_line       INTEGER NOT NULL,
  raw_markdown   TEXT NOT NULL,
  mtime_ms       INTEGER NOT NULL,
  doc_date       TEXT
);

CREATE INDEX IF NOT EXISTS idx_memory_chunks_path ON memory_chunks(rel_path);

CREATE VIRTUAL TABLE IF NOT EXISTS memory_chunks_fts USING fts5(
  chunk_id UNINDEXED,
  rel_path_tok,
  heading_tok,
  body_tok,
  tokenize = 'unicode61'
);

CREATE TABLE IF NOT EXISTS memory_archive_runs (
  run_id           TEXT PRIMARY KEY,
  trigger_kind     TEXT NOT NULL,
  from_chat_rowid  INTEGER NOT NULL,
  to_chat_rowid    INTEGER NOT NULL,
  files_touched    TEXT NOT NULL DEFAULT '[]',
  git_commit_sha   TEXT,
  rejected_ops     INTEGER NOT NULL DEFAULT 0,
  created_at_ms    INTEGER NOT NULL
);
