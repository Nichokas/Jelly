//! Which catalog entries an account may see.
//!
//! `Limits` holds the `UserPolicy` fields that hide items: library folders, the parental rating
//! ceiling, unrated item types and tags. Each request turns them into one JSON document, and
//! `HIDDEN` reads that document to list the entries the account may not see. Every query over
//! `entries` excludes that list, and a lookup of a hidden id answers 404, as Jellyfin 12.4 does.
//! An account without limits gets no document, and its queries are unchanged.
//!
//! The rules follow Jellyfin 12.4, administrators included. An item uses its own
//! `CustomRating`, else its season's, else its series', and only then `OfficialRating` in the same
//! order. Tags add up the same way, and extras use
//! their owner's. Movies belong to the Movies library, songs to Music, and shows to TV Shows. An
//! extra library holds the files under its paths.

mod ratings;

use crate::{
    ApiError, ApiResult,
    library::{MOVIES, MUSIC, TV},
};
use axum::http::StatusCode;
pub use ratings::score;
use serde_json::json;
use sqlx::{QueryBuilder, Sqlite, SqliteExecutor};
use std::sync::{Arc, LazyLock};

/// `BlockUnratedItems` values Jelly can enforce.
pub const UNRATED_KINDS: [&str; 6] = ["Movie", "Trailer", "Series", "Music", "Book", "Other"];

#[derive(Clone, Debug, PartialEq, sqlx::FromRow)]
pub struct Limits {
    pub all_folders: bool,
    #[sqlx(json)]
    pub enabled_folders: Vec<String>,
    pub max_parental_rating: Option<i32>,
    pub max_parental_sub_rating: Option<i32>,
    #[sqlx(json)]
    pub block_unrated_items: Vec<String>,
    #[sqlx(json)]
    pub blocked_tags: Vec<String>,
    #[sqlx(json)]
    pub allowed_tags: Vec<String>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            all_folders: true,
            enabled_folders: Vec::new(),
            max_parental_rating: None,
            max_parental_sub_rating: None,
            block_unrated_items: Vec::new(),
            blocked_tags: Vec::new(),
            allowed_tags: Vec::new(),
        }
    }
}

/// Columns of `users` that hold `Limits`, for `ALTER TABLE` and `SELECT`.
pub const COLUMNS: [(&str, &str); 7] = [
    ("all_folders", "INTEGER NOT NULL DEFAULT 1"),
    ("enabled_folders", "TEXT NOT NULL DEFAULT '[]'"),
    ("max_parental_rating", "INTEGER"),
    ("max_parental_sub_rating", "INTEGER"),
    ("block_unrated_items", "TEXT NOT NULL DEFAULT '[]'"),
    ("blocked_tags", "TEXT NOT NULL DEFAULT '[]'"),
    ("allowed_tags", "TEXT NOT NULL DEFAULT '[]'"),
];

impl Limits {
    fn is_open(&self) -> bool {
        self.all_folders
            && self.max_parental_rating.is_none()
            && self.block_unrated_items.is_empty()
            && self.blocked_tags.is_empty()
            && self.allowed_tags.is_empty()
    }

    /// Whether a query has to test every entry to find the hidden ones. Blocked tags alone are
    /// looked up from the tag.
    pub fn tests_every_entry(&self) -> bool {
        // Names every field, so that a new limit does not compile until it is decided here.
        let Self {
            all_folders,
            enabled_folders: _,
            max_parental_rating,
            max_parental_sub_rating: _,
            block_unrated_items,
            blocked_tags: _,
            allowed_tags,
        } = self;
        !all_folders
            || max_parental_rating.is_some()
            || !block_unrated_items.is_empty()
            || !allowed_tags.is_empty()
    }

    /// Whether a library view, the Collections folder included, is open to the account. Playlists
    /// have rights of their own, so their folder always is.
    pub fn folder(&self, id: &str) -> bool {
        self.all_folders
            || id == crate::catalog::PLAYLISTS
            || self.enabled_folders.iter().any(|folder| folder == id)
    }

    /// The document `HIDDEN` reads, or `None` when every entry is visible. Rating names are
    /// scored here, so the query compares the names the catalog holds right now.
    pub async fn document(&self, db: impl SqliteExecutor<'_>) -> sqlx::Result<Option<Arc<str>>> {
        if self.is_open() {
            return Ok(None);
        }
        let names: Vec<String> =
            if self.max_parental_rating.is_some() || !self.block_unrated_items.is_empty() {
                sqlx::query_scalar(
                "SELECT DISTINCT name FROM facets WHERE kind IN ('OfficialRating','CustomRating')",
            )
            .fetch_all(db)
            .await?
            } else {
                Vec::new()
            };
        let (mut unrated, mut allowed) = (Vec::new(), Vec::new());
        for name in names {
            match score(&name) {
                None => unrated.push(name),
                Some(score) => {
                    if ratings::allows(
                        self.max_parental_rating,
                        self.max_parental_sub_rating,
                        score,
                    ) {
                        allowed.push(name);
                    }
                }
            }
        }
        let tags = |names: &[String]| -> Vec<String> {
            names
                .iter()
                .map(|name| crate::metadata::facet_id("Tag", name))
                .collect()
        };
        let document = json!({
            "folders": (!self.all_folders).then_some(&self.enabled_folders),
            "unrated": unrated,
            "allowed": self.max_parental_rating.map(|_| allowed),
            "block": self.block_unrated_items,
            "blocked": tags(&self.blocked_tags),
            "tags": tags(&self.allowed_tags),
        });
        Ok(Some(document.to_string().into()))
    }
}

// The entries hidden by the document bound between HEAD and TAIL. `x.chain` lists the entry, the
// extra's owner, the season and the series, whose tags the entry inherits. `x.rating` is the first
// custom rating along that chain, else the first official one.
//
// Until ANALYZE has run, SQLite would find the tags and ratings of a title by their kind, which reads
// those of every title. The `ORDER BY` and the `CROSS JOIN` make it look them up by owner.
const HEAD: &str = "SELECT x.id FROM (SELECT e.id, p.doc, coalesce(o.kind,e.kind) subject,
    CASE WHEN ex.kind='Trailer' THEN 'Trailer' WHEN ex.child IS NOT NULL THEN 'Other'
        WHEN e.kind IN ('Series','Season','Episode') THEN 'Series'
        WHEN e.kind='Audio' THEN 'Music' WHEN e.kind='Video' THEN 'Other' ELSE 'Movie' END unrated,
    json_array(e.id, o.id,
        CASE WHEN coalesce(o.kind,e.kind) IN ('Season','Episode') THEN coalesce(o.parent_id,e.parent_id) END,
        coalesce(o.series_id,e.series_id)) chain,
    coalesce(CASE WHEN EXISTS(SELECT 1 FROM facets WHERE kind='CustomRating') THEN coalesce(
        (SELECT name FROM facets WHERE owner=e.id AND kind='CustomRating' ORDER BY entity_id LIMIT 1),
        (SELECT name FROM facets WHERE owner=o.id AND kind='CustomRating' ORDER BY entity_id LIMIT 1),
        (SELECT name FROM facets WHERE kind='CustomRating' AND owner=CASE
            WHEN coalesce(o.kind,e.kind) IN ('Season','Episode') THEN coalesce(o.parent_id,e.parent_id) END ORDER BY entity_id LIMIT 1),
        (SELECT name FROM facets WHERE owner=coalesce(o.series_id,e.series_id) AND kind='CustomRating' ORDER BY entity_id LIMIT 1)) END,
        (SELECT name FROM facets WHERE owner=e.id AND kind='OfficialRating' ORDER BY entity_id LIMIT 1),
        (SELECT name FROM facets WHERE owner=o.id AND kind='OfficialRating' ORDER BY entity_id LIMIT 1),
        (SELECT name FROM facets WHERE kind='OfficialRating' AND owner=CASE
            WHEN coalesce(o.kind,e.kind) IN ('Season','Episode') THEN coalesce(o.parent_id,e.parent_id) END ORDER BY entity_id LIMIT 1),
        (SELECT name FROM facets WHERE owner=coalesce(o.series_id,e.series_id) AND kind='OfficialRating' ORDER BY entity_id LIMIT 1)) rating
    FROM (SELECT ";

const ENTRIES: &str = ") p CROSS JOIN entries e LEFT JOIN extras ex ON ex.child=e.id LEFT JOIN entries o ON o.id=ex.owner) x";

static TAIL: LazyLock<String> = LazyLock::new(|| {
    format!(
        " AS doc{ENTRIES} WHERE (
    json_array_length(x.doc,'$.blocked')>0 AND EXISTS(SELECT 1 FROM json_each(x.chain) c CROSS JOIN facets t ON t.owner=c.value AND t.kind='Tag'
        WHERE t.entity_id IN (SELECT value FROM json_each(x.doc,'$.blocked')))
    OR {})",
        RULES.as_str()
    )
});

// Every rule of `HIDDEN` except the blocked tags.
static RULES: LazyLock<String> = LazyLock::new(|| {
    format!(
        "(json_type(x.doc,'$.folders')='array'
        AND CASE x.subject WHEN 'Movie' THEN '{MOVIES}' WHEN 'Video' THEN '' WHEN 'Audio' THEN '{MUSIC}' ELSE '{TV}' END
            NOT IN (SELECT value FROM json_each(x.doc,'$.folders'))
        AND NOT EXISTS(SELECT 1 FROM virtual_folders f JOIN json_each(f.paths) path
            JOIN entries m ON m.id=x.id OR m.series_id=x.id OR m.parent_id=x.id
            JOIN items i ON i.id=m.id AND instr(i.path,path.value || '/')=1
            WHERE f.id IN (SELECT value FROM json_each(x.doc,'$.folders')) AND f.options->>'Enabled'=1
            AND (f.kind='unknown' OR f.kind='movies' AND m.kind='Movie'
                OR f.kind='homevideos' AND m.kind='Video'
                OR f.kind='music' AND m.kind='Audio' OR f.kind='tvshows' AND m.kind='Episode')))
    OR (json_array_length(x.doc,'$.tags')>0 AND NOT EXISTS(SELECT 1 FROM json_each(x.chain) c
        CROSS JOIN facets t ON t.owner=c.value AND t.kind='Tag'
        WHERE t.entity_id IN (SELECT value FROM json_each(x.doc,'$.tags'))))
    OR (json_type(x.doc,'$.allowed')='array' OR json_array_length(x.doc,'$.block')>0)
        AND CASE WHEN x.rating IS NULL OR x.rating IN (SELECT value FROM json_each(x.doc,'$.unrated'))
        THEN x.unrated IN (SELECT value FROM json_each(x.doc,'$.block'))
        ELSE json_type(x.doc,'$.allowed')='array'
            AND x.rating NOT IN (SELECT value FROM json_each(x.doc,'$.allowed')) END"
    )
});

// The same entries as HEAD and TAIL give, for a query that needs all of them. Blocked tags are
// looked up from the tag: its titles, the seasons and episodes below them, and the extras of both.
// An extra can have a season of its own. Check the candidates against the owner first, as in HEAD.
// Only the other rules have to walk every entry, so an account without them skips that.
const LIST_HEAD: &str = "WITH limits(doc) AS NOT MATERIALIZED (SELECT ";

static LIST_TAIL: LazyLock<String> = LazyLock::new(|| {
    format!(
        ") SELECT e.id FROM limits
        CROSS JOIN json_each(limits.doc,'$.blocked') tag
        CROSS JOIN facets t ON t.entity_id=tag.value AND t.kind='Tag'
        CROSS JOIN entries tagged ON tagged.id=t.owner
        CROSS JOIN entries title ON title.id=tagged.id OR title.parent_id=tagged.id OR title.series_id=tagged.id
        CROSS JOIN entries e ON e.id=title.id
            OR e.id IN (SELECT child FROM extras WHERE owner=title.id)
        LEFT JOIN extras ex ON ex.child=e.id
        LEFT JOIN entries o ON o.id=ex.owner
        WHERE tagged.id IN (e.id, o.id,
            CASE WHEN coalesce(o.kind,e.kind) IN ('Season','Episode') THEN coalesce(o.parent_id,e.parent_id) END,
            coalesce(o.series_id,e.series_id))
        UNION ALL {HEAD}doc FROM limits
            WHERE json_type(doc,'$.folders')='array' OR json_type(doc,'$.allowed')='array'
                OR json_array_length(doc,'$.tags')>0 OR json_array_length(doc,'$.block')>0{ENTRIES}
        WHERE {}",
        RULES.as_str()
    )
});

/// `AND column NOT IN (hidden entries)` for queries written as text, reading the document from
/// `parameter`, such as `?` or `?5`.
pub fn clause(column: &str, parameter: &str) -> String {
    format!(
        " AND {column} NOT IN ({LIST_HEAD}{parameter}{})",
        LIST_TAIL.as_str()
    )
}

/// `clause` for a query that stops at the first visible entry. It looks at one entry at a time,
/// while `clause` finds every hidden entry of the server first.
pub fn clause_each(column: &str, parameter: &str) -> String {
    format!(
        " AND NOT EXISTS(SELECT 1 FROM ({HEAD}{parameter}{}) hidden WHERE hidden.id={column})",
        TAIL.as_str()
    )
}

/// Adds `AND column NOT IN (hidden entries)` when the account has limits.
pub fn restrict(sql: &mut QueryBuilder<Sqlite>, hidden: Option<&Arc<str>>, column: &str) {
    if let Some(document) = hidden {
        sql.push(" AND ").push(column).push(" NOT IN (");
        list(sql, document);
        sql.push(")");
    }
}

/// Adds the query for the ids of all hidden entries.
pub fn list(sql: &mut QueryBuilder<Sqlite>, document: &str) {
    sql.push(LIST_HEAD)
        .push_bind(document.to_owned())
        .push(LIST_TAIL.as_str());
}

/// Hidden entries and collections with no visible members answer 404.
pub async fn check(
    db: impl SqliteExecutor<'_>,
    hidden: Option<&Arc<str>>,
    id: &str,
) -> ApiResult<()> {
    let Some(document) = hidden else {
        return Ok(());
    };
    let found: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "WITH hidden AS NOT MATERIALIZED ({HEAD}?1{})
         SELECT EXISTS(SELECT 1 FROM hidden WHERE id=?2)
             OR EXISTS(SELECT 1 FROM collections c WHERE c.id=?2 AND NOT EXISTS(
                 SELECT 1 FROM collection_items m WHERE m.collection_id=c.id
                 AND NOT EXISTS(SELECT 1 FROM hidden WHERE id=m.entry_id)))",
        TAIL.as_str()
    )))
    .bind(document.to_string())
    .bind(id.replace('-', "").to_ascii_lowercase())
    .fetch_one(db)
    .await?;
    if found {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    Ok(())
}

/// The item a request path names, such as `/Videos/{id}/stream` or `/Users/{userId}/Items/{id}`.
/// The session middleware checks it, so every item route answers 404 for a hidden entry.
pub fn path_item(path: &str) -> Option<String> {
    let mut parts = path.trim_start_matches('/').split('/');
    let first = parts.next()?.to_ascii_lowercase();
    let id = match first.as_str() {
        "items" | "videos" | "audio" | "useritems" | "userfavoriteitems" | "userplayeditems"
        | "mediasegments" | "shows" | "movies" | "trailers" | "songs" => parts.next()?,
        "users" => {
            parts.next()?;
            match parts.next()?.to_ascii_lowercase().as_str() {
                "items" | "favoriteitems" | "playeditems" | "playingitems" => parts.next()?,
                _ => return None,
            }
        }
        _ => return None,
    };
    // Handlers receive this segment decoded, so an escaped id must name the same item here.
    let id = percent_encoding::percent_decode_str(id)
        .decode_utf8()
        .ok()?;
    uuid::Uuid::parse_str(&id)
        .ok()
        .map(|id| id.simple().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_routes_name_their_item() {
        let id = "7a0c5a42c34541b1b27f3dc265cad5f5";
        for path in [
            "/Videos/7A0C5A42-C345-41B1-B27F-3DC265CAD5F5/stream.mp4",
            "/Items/7a0c5a42c34541b1b27f3dc265cad5f5",
            "/Users/ab/Items/7a0c5a42c34541b1b27f3dc265cad5f5/Intros",
            "/UserPlayedItems/7a0c5a42c34541b1b27f3dc265cad5f5",
            "/Audio/7a0c5a42c34541b1b27f3dc265cad5f5/universal",
            "/Shows/7a0c5a42c34541b1b27f3dc265cad5f5/Episodes",
            "/Videos/%37a0c5a42c34541b1b27f3dc265cad5f5/master.m3u8",
            "/Users/ab/Items/7a0c5a42%2Dc345%2d41b1-b27f-3dc265cad5f5/Intros",
        ] {
            assert_eq!(path_item(path).as_deref(), Some(id), "{path}");
        }
        for path in [
            "/Items/Latest",
            "/Shows/NextUp",
            "/Users/Me",
            "/Library/MediaFolders",
        ] {
            assert_eq!(path_item(path), None, "{path}");
        }
    }

    #[tokio::test]
    async fn a_custom_rating_decides_before_the_official_one() -> sqlx::Result<()> {
        use sqlx::Connection;
        let mut db = sqlx::SqliteConnection::connect(":memory:").await?;
        sqlx::raw_sql(include_str!("schema.sql"))
            .execute(&mut db)
            .await?;
        sqlx::raw_sql(
            "INSERT INTO entries(id,name,search_name,kind,parent_id,series_id) VALUES
                ('plain','Plain','','Movie','m',NULL), ('strict','Strict','','Movie','m',NULL),
                ('lenient','Lenient','','Movie','m',NULL), ('show','Show','','Series','t',NULL),
                ('episode','Episode','','Episode','season','show');
            INSERT INTO metadata(owner,fingerprint,fallback,summary,details)
                SELECT id,'','','{}','{}' FROM entries;
            INSERT INTO facets(owner,kind,name,entity_id,person_type) VALUES
                ('plain','OfficialRating','PG','',''),
                ('strict','OfficialRating','PG','',''), ('strict','CustomRating','R','',''),
                ('lenient','OfficialRating','R','',''), ('lenient','CustomRating','PG','',''),
                ('show','CustomRating','R','',''), ('episode','OfficialRating','PG','','')",
        )
        .execute(&mut db)
        .await?;
        let limits = Limits {
            max_parental_rating: Some(10),
            ..Limits::default()
        };
        let document = limits.document(&mut db).await?;
        let mut sql = QueryBuilder::new("SELECT id FROM entries entry WHERE 1");
        restrict(&mut sql, document.as_ref(), "entry.id");
        sql.push(" ORDER BY id");
        let shown: Vec<String> = sql.build_query_scalar().fetch_all(&mut db).await?;
        assert_eq!(shown, ["lenient", "plain"]);
        Ok(())
    }

    #[tokio::test]
    async fn a_blocked_tag_hides_what_inherits_it() -> sqlx::Result<()> {
        use sqlx::Connection;
        let mut db = sqlx::SqliteConnection::connect(":memory:").await?;
        sqlx::raw_sql(include_str!("schema.sql"))
            .execute(&mut db)
            .await?;
        sqlx::raw_sql(
            "INSERT INTO entries(id,name,search_name,kind,parent_id,series_id) VALUES
                ('film','Film','','Movie','m',NULL), ('trailer','Trailer','','Video','m',NULL),
                ('show','Show','','Series','t',NULL),
                ('s1','Season 1','','Season','show','show'), ('s2','Season 2','','Season','show','show'),
                ('e1','One','','Episode','s1','show'), ('e2','Two','','Episode','s2','show'),
                ('scene','Scene','','Episode','s2','show');
            INSERT INTO extras(child,owner,kind,position) VALUES
                ('trailer','film','Trailer',0), ('scene','e1','Scene',0);
            INSERT INTO metadata(owner,fingerprint,fallback,summary,details)
                SELECT id,'','','{}','{}' FROM entries;
            CREATE TABLE collections(id TEXT);
            CREATE TABLE collection_items(collection_id TEXT, entry_id TEXT)",
        )
        .execute(&mut db)
        .await?;
        let all = ["e1", "e2", "film", "s1", "s2", "scene", "show", "trailer"];
        let tag = crate::metadata::facet_id("Tag", "secret");
        for (tagged, hidden) in [
            ("film", &["film", "trailer"][..]),
            ("trailer", &["trailer"]),
            ("show", &["e1", "e2", "s1", "s2", "scene", "show"]),
            ("s1", &["e1", "s1", "scene"]),
            ("s2", &["e2", "s2"]),
            ("e1", &["e1", "scene"]),
            ("nothing", &[]),
        ] {
            sqlx::raw_sql("DELETE FROM facets").execute(&mut db).await?;
            sqlx::query(
                "INSERT INTO facets(owner,kind,name,entity_id,person_type)
                 SELECT id,'Tag','secret',?,'' FROM entries WHERE id=?",
            )
            .bind(&tag)
            .bind(tagged)
            .execute(&mut db)
            .await?;
            // A rating limit that hides nothing here makes the query walk every entry as well.
            for max_parental_rating in [None, Some(10)] {
                let limits = Limits {
                    max_parental_rating,
                    blocked_tags: vec!["Secret".into()],
                    ..Limits::default()
                };
                let document = limits.document(&mut db).await?;
                let mut sql = QueryBuilder::new("SELECT id FROM entries WHERE 1");
                restrict(&mut sql, document.as_ref(), "id");
                sql.push(" ORDER BY id");
                let shown: Vec<String> = sql.build_query_scalar().fetch_all(&mut db).await?;
                for id in all {
                    let listed = shown.iter().any(|shown| shown == id);
                    assert_eq!(listed, !hidden.contains(&id), "{tagged}: {id}");
                    let found = check(&mut db, document.as_ref(), id).await.is_ok();
                    assert_eq!(found, listed, "{tagged}: {id}");
                }
            }
        }
        Ok(())
    }
}
