CREATE TABLE IF NOT EXISTS playlists(
    id TEXT PRIMARY KEY,
    owner_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL COLLATE NOCASE,
    media_type TEXT NOT NULL,
    is_public BOOLEAN NOT NULL,
    created INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE INDEX IF NOT EXISTS playlists_by_owner ON playlists(owner_id);
CREATE TABLE IF NOT EXISTS playlist_users(
    playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    can_edit BOOLEAN NOT NULL,
    PRIMARY KEY(playlist_id, user_id)
);
CREATE INDEX IF NOT EXISTS playlists_by_user ON playlist_users(user_id);
CREATE TABLE IF NOT EXISTS playlist_entries(
    playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
    ordinal INTEGER NOT NULL,
    entry_id TEXT NOT NULL UNIQUE,
    item_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    PRIMARY KEY(playlist_id, ordinal)
);
CREATE INDEX IF NOT EXISTS playlists_by_item ON playlist_entries(item_id);
