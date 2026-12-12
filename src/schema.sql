CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS items(
    id TEXT PRIMARY KEY,
    path TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL COLLATE NOCASE,
    kind TEXT NOT NULL CHECK (kind IN ('Movie','Audio')),
    container TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    duration_ticks INTEGER,
    streams TEXT NOT NULL,
    added INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE INDEX IF NOT EXISTS by_name ON items(name, id);
CREATE INDEX IF NOT EXISTS by_kind ON items(kind, name, id);
CREATE INDEX IF NOT EXISTS by_added ON items(added DESC, id);
CREATE TABLE IF NOT EXISTS progress(
    user_id TEXT NOT NULL,
    item_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    position INTEGER NOT NULL DEFAULT 0,
    played BOOLEAN NOT NULL DEFAULT 0,
    favorite BOOLEAN NOT NULL DEFAULT 0,
    play_count INTEGER NOT NULL DEFAULT 0,
    last_played TEXT,
    PRIMARY KEY(user_id, item_id)
);
CREATE INDEX IF NOT EXISTS by_resume ON progress(user_id, last_played DESC) WHERE position > 0;
