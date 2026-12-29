CREATE TABLE group_remote_dispatches (
    id TEXT PRIMARY KEY,
    conversation_id TEXT NOT NULL,
    task_id TEXT,
    message_id TEXT NOT NULL,
    source_agent TEXT NOT NULL,
    target_address TEXT NOT NULL,
    mode TEXT NOT NULL,
    instruction TEXT NOT NULL,
    return_to_sender INTEGER NOT NULL DEFAULT 0,
    generation INTEGER NOT NULL DEFAULT 0,
    parent_input_id INTEGER,
    after_input_id INTEGER NOT NULL DEFAULT 0,
    server_url TEXT NOT NULL,
    room_id TEXT NOT NULL,
    from_handle TEXT NOT NULL,
    envelope_id TEXT,
    status TEXT NOT NULL DEFAULT 'queued',
    result TEXT,
    continued INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    UNIQUE(conversation_id, message_id, target_address)
);
CREATE INDEX group_remote_dispatches_open ON group_remote_dispatches(status, continued);
CREATE INDEX group_remote_dispatches_task ON group_remote_dispatches(task_id, message_id);
PRAGMA user_version = 40;
