-- Server-confirmed Idea board mirror scoped by (server_url, room_id) so historical local
-- rows in `group_ideas` stay intact and room/account switches never leak cards across rooms.
CREATE TABLE relay_room_idea_state (
    server_url TEXT NOT NULL,
    room_id TEXT NOT NULL,
    last_idea_seq INTEGER NOT NULL DEFAULT 0 CHECK(last_idea_seq >= 0),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    PRIMARY KEY (server_url, room_id)
);

CREATE TABLE relay_room_ideas (
    server_url TEXT NOT NULL,
    room_id TEXT NOT NULL,
    id TEXT NOT NULL,
    title TEXT NOT NULL,
    summary TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'inbox' CHECK(status IN ('inbox', 'discussing', 'scheduled', 'archived')),
    author_label TEXT NOT NULL DEFAULT '',
    linked_outline_slug TEXT,
    last_seq INTEGER NOT NULL DEFAULT 0 CHECK(last_seq >= 0),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    deleted INTEGER NOT NULL DEFAULT 0 CHECK(deleted IN (0, 1)),
    PRIMARY KEY (server_url, room_id, id)
);
CREATE INDEX idx_relay_room_ideas_room_seq
    ON relay_room_ideas(server_url, room_id, deleted, last_seq DESC, id ASC);

-- Tracks local assistant agentcrew-idea block publications confirmed by the Relay server
-- so restarts cannot duplicate events or resurrect deleted cards via title re-matching.
CREATE TABLE relay_idea_publish_log (
    server_url TEXT NOT NULL,
    room_id TEXT NOT NULL,
    client_event_id TEXT NOT NULL,
    event_seq INTEGER NOT NULL DEFAULT 0,
    published_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    PRIMARY KEY (server_url, room_id, client_event_id)
);

PRAGMA user_version = 41;
