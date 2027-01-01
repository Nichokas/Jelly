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
    added INTEGER NOT NULL DEFAULT (unixepoch()),
    has_embedded_subtitles INTEGER NOT NULL DEFAULT 0,
    video_streams INTEGER NOT NULL DEFAULT 0,
    -- The first video stream, which clients play.
    video_width INTEGER,
    video_height INTEGER,
    -- What the file holds, whatever its extension says: the names of its format.
    format TEXT NOT NULL DEFAULT '',
    video_tags TEXT,
    subtitle_mode INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS by_name ON items(name, id);
CREATE INDEX IF NOT EXISTS by_kind ON items(kind, name, id);
CREATE INDEX IF NOT EXISTS by_added ON items(added DESC, id);
CREATE INDEX IF NOT EXISTS items_latest ON items(added DESC, mtime_ns DESC, id);
-- The content hash of each NFO file, valid while the file keeps this stamp.
CREATE TABLE IF NOT EXISTS nfo_revisions(
    path TEXT PRIMARY KEY,
    stamp TEXT NOT NULL,
    revision TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS video_versions(
    alternate TEXT PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    main TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    -- Set by a scan that saw both files as one title. Clear for versions people merged.
    found INTEGER NOT NULL DEFAULT 0,
    CHECK(main <> alternate)
);
CREATE INDEX IF NOT EXISTS video_versions_main ON video_versions(main);
-- Keyframe times of a video as little-endian doubles, valid while the file keeps the size
-- and modification time (from fstat, in nanoseconds) it was probed with.
CREATE TABLE IF NOT EXISTS keyframes(
    item_id TEXT PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    times BLOB NOT NULL
);
-- Integrated loudness (EBU R128, in LUFS) the Audio Normalization task measured, valid while
-- the file keeps the size and modification time it was measured at.
CREATE TABLE IF NOT EXISTS loudness(
    item_id TEXT PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    lufs REAL NOT NULL
);
-- An album's loudness as one programme, valid while `tracks` matches the identity, size and
-- modification time of its current tracks.
CREATE TABLE IF NOT EXISTS album_loudness(
    album_id TEXT PRIMARY KEY,
    tracks TEXT NOT NULL,
    lufs REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS lyrics(
    owner TEXT PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    content TEXT NOT NULL
);
-- The lyrics file beside a song.
CREATE TABLE IF NOT EXISTS lyric_files(
    owner TEXT PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    path TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS music_tracks(
    item_id TEXT PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    title TEXT,
    artist TEXT,
    album_artist TEXT,
    album TEXT,
    genre TEXT,
    track INTEGER,
    disc INTEGER,
    year INTEGER,
    artist_id TEXT,
    album_artist_id TEXT,
    album_id TEXT,
    genre_id TEXT,
    provider_ids TEXT,
    -- The day of release, or the first of the tagged year. Empty for a track without a date.
    released TEXT,
    -- The words in the tags of the file. Empty for a track without them.
    tagged_lyrics TEXT
);
CREATE INDEX IF NOT EXISTS music_artist ON music_tracks(artist_id);
CREATE INDEX IF NOT EXISTS music_album_artist ON music_tracks(album_artist_id);
CREATE INDEX IF NOT EXISTS music_album ON music_tracks(album_id);
CREATE INDEX IF NOT EXISTS music_genre ON music_tracks(genre_id);
CREATE INDEX IF NOT EXISTS music_genre_present ON music_tracks(genre_id, genre, item_id) WHERE genre_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS music_year_present ON music_tracks(year, item_id) WHERE year IS NOT NULL;
CREATE INDEX IF NOT EXISTS music_album_present ON music_tracks(album_id, album, item_id) WHERE album_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS music_artist_present ON music_tracks(artist_id, artist, item_id) WHERE artist_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS music_album_artist_present ON music_tracks(album_artist_id, album_artist, artist_id, item_id) WHERE album_artist_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS music_tagged_artists ON music_tracks(album_artist_id, artist_id, item_id) WHERE album_artist_id IS NOT NULL OR artist_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS music_disc_track ON music_tracks(item_id, disc, track) WHERE disc IS NOT NULL OR track IS NOT NULL;
-- Keep the common single-value case in music_tracks, including the primary sort keys.
CREATE TABLE IF NOT EXISTS additional_music_tags(
    item_id TEXT NOT NULL REFERENCES music_tracks(item_id) ON DELETE CASCADE,
    role TEXT NOT NULL,
    position INTEGER NOT NULL,
    id TEXT NOT NULL,
    name TEXT NOT NULL,
    PRIMARY KEY(item_id,role,position)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS music_tag_id ON additional_music_tags(id);
-- Tracks that were out of reach when their tag options changed. Reading one replaces its row in
-- music_tracks, which clears it here.
CREATE TABLE IF NOT EXISTS unread_tracks(
    item_id TEXT PRIMARY KEY REFERENCES music_tracks(item_id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS entity_metadata(
    entity_id TEXT PRIMARY KEY,
    details TEXT NOT NULL CHECK(json_type(details) = 'object'),
    pending TEXT NOT NULL DEFAULT '[]' CHECK(json_type(pending) = 'array')
);
CREATE INDEX IF NOT EXISTS release_artist_albums ON entity_metadata(entity_id)
    WHERE json_array_length(details,'$.AlbumArtists')>0;
-- Providers store what they know of an album under its `album_id`.
CREATE VIEW IF NOT EXISTS release_artists AS
    SELECT e.entity_id AS album_id,e.details->'AlbumArtists' AS credits
    FROM entity_metadata e LEFT JOIN music_files f ON f.owner=e.entity_id
    WHERE json_array_length(e.details,'$.AlbumArtists')>0
        AND e.details->>'LockData' IS NOT 1 AND f.details->>'LockData' IS NOT 1
        AND NOT EXISTS(SELECT 1 FROM json_each(e.details,'$.LockedFields') WHERE value='Cast')
        AND NOT EXISTS(SELECT 1 FROM json_each(f.details,'$.LockedFields') WHERE value='Cast');
CREATE INDEX IF NOT EXISTS album_people_edits ON entity_metadata(entity_id)
    WHERE json_array_length(details,'$.People')>0;
-- People edited on an album; tracks carry library visibility for person queries.
CREATE VIEW IF NOT EXISTS album_people(item_id,album_id,entity_id,name,person_type) AS
    SELECT t.item_id,t.album_id,p.value->>'Id',p.value->>'Name',coalesce(p.value->>'Type','')
    FROM entity_metadata e JOIN music_tracks t ON t.album_id=e.entity_id
        JOIN json_each(e.details,'$.People') p
    WHERE json_array_length(e.details,'$.People')>0
        AND p.value->>'Id' IS NOT NULL AND p.value->>'Name' IS NOT NULL;
-- The file tags stay in their tables, so locking an album brings them back.
CREATE VIEW IF NOT EXISTS music_tags(item_id,role,position,id,name) AS
    SELECT item_id,'Artist',0,artist_id,artist FROM music_tracks WHERE artist_id IS NOT NULL
    UNION ALL SELECT item_id,'AlbumArtist',0,album_artist_id,album_artist FROM music_tracks
        WHERE album_artist_id IS NOT NULL AND (album_id IS NULL OR album_id NOT IN (SELECT album_id FROM release_artists))
    UNION ALL SELECT item_id,'Genre',0,genre_id,genre FROM music_tracks WHERE genre_id IS NOT NULL
    UNION ALL SELECT * FROM additional_music_tags WHERE role!='AlbumArtist' OR item_id NOT IN (
        SELECT item_id FROM music_tracks JOIN release_artists USING(album_id))
    UNION ALL SELECT t.item_id,'AlbumArtist',a.key,a.value->>'Id',a.value->>'Name'
        FROM release_artists r JOIN music_tracks t USING(album_id) JOIN json_each(r.credits) a;

-- ReplayGain values in dB from scanned tags. Replacing music_tracks rows removes old tags.
-- Jellyfin's SortName of the albums, artists and genres that tracks name.
CREATE TABLE IF NOT EXISTS group_names(
    id TEXT PRIMARY KEY,
    sort_name TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS replay_gain(
    item_id TEXT PRIMARY KEY REFERENCES music_tracks(item_id) ON DELETE CASCADE,
    track_gain REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS subtitles(
    owner TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    stream_index INTEGER NOT NULL,
    path TEXT NOT NULL,
    stream TEXT NOT NULL,
    PRIMARY KEY(owner,stream_index)
);
CREATE TABLE IF NOT EXISTS subtitle_uploads(
    id INTEGER PRIMARY KEY,
    owner TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    stream TEXT NOT NULL,
    content TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS subtitle_uploads_owner ON subtitle_uploads(owner);
CREATE TABLE IF NOT EXISTS item_languages(
    owner TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    language TEXT NOT NULL DEFAULT '' COLLATE NOCASE,
    PRIMARY KEY(owner, kind, language)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS item_languages_kind_lang ON item_languages(kind, language, owner);
DROP VIEW IF EXISTS track_languages;
CREATE VIEW track_languages AS
    SELECT owner, kind, nullif(language, '') AS language FROM item_languages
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
-- Catalog entities without an items row. /Persons distinguishes an explicit
-- removal from a person the user has never marked.
CREATE TABLE IF NOT EXISTS entity_preferences(
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    entity_id TEXT NOT NULL,
    favorite BOOLEAN NOT NULL,
    PRIMARY KEY(user_id,entity_id)
) WITHOUT ROWID;
CREATE VIEW IF NOT EXISTS entity_favorites AS
    SELECT user_id,entity_id FROM entity_preferences WHERE favorite;
CREATE INDEX IF NOT EXISTS by_resume ON progress(user_id, last_played DESC) WHERE position > 0;
CREATE INDEX IF NOT EXISTS progress_user_played ON progress(user_id, item_id) WHERE played;

CREATE TABLE IF NOT EXISTS track_selections(
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    item_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    audio INTEGER,
    subtitle INTEGER,
    PRIMARY KEY(user_id, item_id)
);
CREATE INDEX IF NOT EXISTS track_selections_item ON track_selections(item_id);

CREATE TABLE IF NOT EXISTS entries(
    rowid INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL COLLATE NOCASE,
    search_name TEXT NOT NULL,
    joined_name TEXT,
    kind TEXT NOT NULL CHECK(kind IN ('Movie','Video','Audio','Series','Season','Episode')),
    parent_id TEXT NOT NULL,
    series_id TEXT,
    season_number INTEGER,
    episode_number INTEGER,
    year INTEGER,
    episode_end INTEGER,
    -- Jellyfin's SortName. Empty until library::settle_sort_names fills it.
    sort_name TEXT NOT NULL DEFAULT ''
);
-- Only placeholders created by the TMDb task. Physical episodes are never owned by this table.
CREATE TABLE IF NOT EXISTS tmdb_virtual_episodes(
    id TEXT PRIMARY KEY REFERENCES entries(id) ON DELETE CASCADE,
    air_date TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS entry_series ON entries(series_id,kind,season_number,episode_number);
CREATE TABLE IF NOT EXISTS library_roots(
    kind TEXT PRIMARY KEY,
    name TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS extras(
    child TEXT PRIMARY KEY REFERENCES entries(id) ON DELETE CASCADE,
    owner TEXT NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    position INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS extras_by_owner ON extras(owner,kind,position);
CREATE VIRTUAL TABLE IF NOT EXISTS titles USING fts5(search_name,joined_name,content='entries',content_rowid='rowid',tokenize='trigram case_sensitive 1');
CREATE TRIGGER IF NOT EXISTS title_insert AFTER INSERT ON entries BEGIN
    INSERT INTO titles(rowid,search_name,joined_name) VALUES(new.rowid,new.search_name,new.joined_name);
END;
CREATE TRIGGER IF NOT EXISTS title_delete AFTER DELETE ON entries BEGIN
    INSERT INTO titles(titles,rowid,search_name,joined_name) VALUES('delete',old.rowid,old.search_name,old.joined_name);
END;
CREATE TRIGGER IF NOT EXISTS title_update AFTER UPDATE OF search_name,joined_name ON entries BEGIN
    INSERT INTO titles(titles,rowid,search_name,joined_name) VALUES('delete',old.rowid,old.search_name,old.joined_name);
    INSERT INTO titles(rowid,search_name,joined_name) VALUES(new.rowid,new.search_name,new.joined_name);
END;
CREATE TABLE IF NOT EXISTS metadata(
    owner TEXT PRIMARY KEY REFERENCES entries(id) ON DELETE CASCADE,
    fingerprint TEXT NOT NULL,
    refreshed INTEGER NOT NULL DEFAULT 0,
    fallback TEXT NOT NULL,
    summary TEXT NOT NULL,
    details TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS metadata_year ON metadata(owner,
    CASE WHEN json_valid(summary) THEN summary->>'ProductionYear' END)
    WHERE CASE WHEN json_valid(summary) THEN summary->>'ProductionYear' END IS NOT NULL;
-- What the files beside albums and artists say about them. Tags name these, so they have no entry.
CREATE TABLE IF NOT EXISTS music_files(
    owner TEXT PRIMARY KEY,
    fingerprint TEXT NOT NULL,
    details TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS facets(
    owner TEXT NOT NULL REFERENCES metadata(owner) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    name TEXT NOT NULL COLLATE NOCASE,
    entity_id TEXT NOT NULL,
    person_type TEXT NOT NULL,
    PRIMARY KEY(owner,kind,entity_id,person_type)
);
CREATE INDEX IF NOT EXISTS facet_name ON facets(kind,name,owner);
CREATE INDEX IF NOT EXISTS facet_id ON facets(entity_id,owner);
-- Pictures beside media files, rebuilt whenever they change. An owner can be an album.
CREATE TABLE IF NOT EXISTS artwork(
    owner TEXT NOT NULL,
    image_type TEXT NOT NULL,
    path TEXT NOT NULL,
    tag TEXT NOT NULL,
    size INTEGER NOT NULL,
    position INTEGER NOT NULL,
    PRIMARY KEY(owner,image_type,position)
);
-- Nearly every picture is a poster. Finds the others, or that there are none, without reading those.
CREATE INDEX IF NOT EXISTS artwork_other ON artwork(image_type,owner) WHERE image_type<>'Primary';
CREATE TRIGGER IF NOT EXISTS artwork_delete AFTER DELETE ON entries BEGIN
    DELETE FROM artwork WHERE owner=old.id;
END;
CREATE TABLE IF NOT EXISTS downloaded_images(
    owner TEXT NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
    image_type TEXT NOT NULL,
    path TEXT NOT NULL,
    tag TEXT NOT NULL,
    size INTEGER NOT NULL,
    data BLOB NOT NULL,
    PRIMARY KEY(owner,image_type)
);
CREATE TABLE IF NOT EXISTS activity_log(
    id INTEGER PRIMARY KEY,
    created_ms INTEGER NOT NULL,
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    overview TEXT NOT NULL,
    severity TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS virtual_folders(
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE COLLATE NOCASE,
    kind TEXT NOT NULL,
    options TEXT NOT NULL,
    paths TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS client_logs(
    name TEXT PRIMARY KEY,
    created TEXT NOT NULL,
    content TEXT NOT NULL
);

-- Activate the dashboard packages queued for this launch in the schema transaction.
INSERT OR REPLACE INTO settings(key,value)
    SELECT replace(key,'dashboard:pending:','dashboard:installed:'),value FROM settings
    WHERE key GLOB 'dashboard:pending:*';
DELETE FROM settings WHERE key GLOB 'dashboard:pending:*';

-- Books and photos exist only in explicitly configured libraries. Keeping them
-- separate from AV items prevents the playback pipeline from probing them.
CREATE TABLE IF NOT EXISTS epub_metadata(
    tag TEXT PRIMARY KEY,
    title TEXT,
    author TEXT,
    overview TEXT
);
CREATE TABLE IF NOT EXISTS library_files(
    id TEXT PRIMARY KEY,
    library TEXT NOT NULL REFERENCES virtual_folders(id) ON DELETE CASCADE,
    root TEXT NOT NULL,
    parent TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('Book','Photo','PhotoAlbum','Folder')),
    name TEXT NOT NULL COLLATE NOCASE,
    path TEXT NOT NULL,
    search_name TEXT NOT NULL,
    sort_name TEXT NOT NULL,
    -- An album shows its first photo, whose path, size and tag these are.
    cover TEXT,
    size INTEGER NOT NULL,
    tag TEXT NOT NULL,
    modified INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS library_files_parent ON library_files(parent);
CREATE INDEX IF NOT EXISTS library_files_library ON library_files(library);
CREATE VIEW IF NOT EXISTS active_library_files AS
    SELECT d.* FROM library_files d JOIN virtual_folders f ON f.id=d.library
    WHERE f.options->>'Enabled'=1
        AND f.kind=CASE WHEN d.kind='Book' THEN 'books' ELSE 'homevideos' END
        AND d.root IN (SELECT value FROM json_each(f.paths));
