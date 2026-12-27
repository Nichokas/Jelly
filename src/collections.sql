CREATE TABLE IF NOT EXISTS collections(
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL COLLATE NOCASE,
    is_locked BOOLEAN NOT NULL DEFAULT 0,
    created INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE INDEX IF NOT EXISTS collections_by_name ON collections(name);
CREATE TABLE IF NOT EXISTS collection_items(
    collection_id TEXT NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
    entry_id TEXT NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
    PRIMARY KEY(collection_id, entry_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS collections_by_entry ON collection_items(entry_id, collection_id);
