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
CREATE TABLE IF NOT EXISTS subtitles(
    owner TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    stream_index INTEGER NOT NULL,
    path TEXT NOT NULL,
    stream TEXT NOT NULL,
    PRIMARY KEY(owner,stream_index)
);
CREATE VIEW IF NOT EXISTS track_languages AS
    SELECT items.id AS owner, value->>'Type' AS kind, value->>'Language' AS language
        FROM items, json_each(items.streams)
    UNION ALL
    SELECT owner, 'Subtitle', stream->>'Language' FROM subtitles;
CREATE TABLE IF NOT EXISTS progress(
    user_id TEXT NOT NULL,
    item_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    position INTEGER NOT NULL DEFAULT 0,
    played BOOLEAN NOT NULL DEFAULT 0,
    favorite BOOLEAN NOT NULL DEFAULT 0,
    play_count INTEGER NOT NULL DEFAULT 0,
    last_played TEXT,
    rating REAL,
    PRIMARY KEY(user_id, item_id)
);
CREATE INDEX IF NOT EXISTS by_resume ON progress(user_id, last_played DESC) WHERE position > 0;

CREATE TABLE IF NOT EXISTS entries(
    rowid INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL COLLATE NOCASE,
    search_name TEXT NOT NULL,
    joined_name TEXT,
    sort_name TEXT GENERATED ALWAYS AS (CASE
        WHEN search_name GLOB 'the *' THEN substr(search_name,5)
        WHEN search_name GLOB 'an *' THEN substr(search_name,4)
        WHEN search_name GLOB 'a *' THEN substr(search_name,3)
        ELSE search_name END) VIRTUAL,
    kind TEXT NOT NULL CHECK(kind IN ('Movie','Audio','Series','Season','Episode')),
    parent_id TEXT NOT NULL,
    series_id TEXT,
    season_number INTEGER,
    episode_number INTEGER
);
CREATE INDEX IF NOT EXISTS entry_name ON entries(sort_name,name,id);
CREATE INDEX IF NOT EXISTS entry_parent ON entries(parent_id,sort_name,name,id);
CREATE INDEX IF NOT EXISTS entry_series ON entries(series_id,kind,season_number,episode_number);
CREATE VIRTUAL TABLE IF NOT EXISTS titles USING fts5(search_name,joined_name,content='entries',content_rowid='rowid',tokenize='trigram case_sensitive 1');
CREATE TRIGGER IF NOT EXISTS title_insert AFTER INSERT ON entries BEGIN
    INSERT INTO titles(rowid,search_name,joined_name) VALUES(new.rowid,new.search_name,new.joined_name);
END;
CREATE TRIGGER IF NOT EXISTS title_delete AFTER DELETE ON entries BEGIN
    INSERT INTO titles(titles,rowid,search_name,joined_name) VALUES('delete',old.rowid,old.search_name,old.joined_name);
END;
CREATE TABLE IF NOT EXISTS artwork(
    owner TEXT NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
    image_type TEXT NOT NULL,
    path TEXT NOT NULL,
    tag TEXT NOT NULL,
    size INTEGER NOT NULL,
    PRIMARY KEY(owner,image_type)
);
