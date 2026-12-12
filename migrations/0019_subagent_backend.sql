-- Historical tasks have no reliable record of the backend used at dispatch.
ALTER TABLE subagent_tasks ADD COLUMN backend TEXT
    CHECK (backend IS NULL OR backend IN ('codex', 'agy'));
