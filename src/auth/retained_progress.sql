-- Keep watch state across temporary media outages. Item IDs derive from paths.
CREATE TABLE IF NOT EXISTS detached_progress(
    item_id TEXT NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    played BOOLEAN NOT NULL,
    favorite BOOLEAN NOT NULL,
    play_count INTEGER NOT NULL,
    last_played TEXT,
    rating REAL,
    removed INTEGER NOT NULL DEFAULT (unixepoch()),
    PRIMARY KEY(item_id, user_id)
);
CREATE INDEX IF NOT EXISTS progress_item ON progress(item_id);
CREATE TRIGGER IF NOT EXISTS retain_progress BEFORE DELETE ON items BEGIN
    INSERT OR REPLACE INTO detached_progress(item_id,user_id,position,played,favorite,play_count,last_played,rating)
    SELECT item_id,user_id,position,played,favorite,play_count,last_played,rating
    FROM progress WHERE item_id=OLD.id AND user_id IN (SELECT id FROM users);
END;
CREATE TRIGGER IF NOT EXISTS recover_progress AFTER INSERT ON items
WHEN EXISTS(SELECT 1 FROM detached_progress WHERE item_id=NEW.id) BEGIN
    INSERT INTO progress(item_id,user_id,position,played,favorite,play_count,last_played,rating)
    SELECT item_id,user_id,position,played,favorite,play_count,last_played,rating
    FROM detached_progress WHERE item_id=NEW.id;
    DELETE FROM detached_progress WHERE item_id=NEW.id;
END;
