-- The request precedes the Hub write. A missing event means the response was never recorded.
CREATE TABLE worker_proposals (
    operation_key TEXT PRIMARY KEY,
    task_id       TEXT NOT NULL REFERENCES subagent_tasks(task_id),
    request_json  TEXT NOT NULL,
    event_json    TEXT
);
CREATE INDEX idx_worker_proposals_task ON worker_proposals(task_id);
