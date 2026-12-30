//! Extra folder rows returned by recursive library browsing. Root views are
//! navigation links. Their underlying directories are separate catalog items.
use super::{ApiResult, App, Browse, MOVIES, MUSIC, TV, User, collections, contains, playlists};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Default)]
pub(super) struct Hierarchy {
    pub files: Option<super::files::Files>,
    pub nodes: Vec<Value>,
    pub music: bool,
    pub global_suggestions: bool,
    pub suggestion_facets: bool,
}

fn folder(name: &str, parent: &str) -> Value {
    let id = Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("library-folder/{parent}/{name}").as_bytes(),
    );
    json!({"id":id.simple().to_string(),"name":name,"kind":"Folder","parent":parent})
}

/// Recomputes and stores the library root folders in `library_roots`.
pub(crate) async fn refresh_roots(db: &mut sqlx::SqliteConnection) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM library_roots")
        .execute(&mut *db)
        .await?;
    sqlx::query(
        "WITH files AS (SELECT e.kind, substr(i.path,1,instr(i.path,'/')-1) dir,
            length(i.path)-length(replace(i.path,'/','')) depth, e.series_id
            FROM items i JOIN entries e ON e.id=i.id
            WHERE i.id NOT IN (SELECT child FROM extras)
            AND i.id NOT IN (SELECT alternate FROM video_versions)
        ) INSERT INTO library_roots(kind, name)
        SELECT kind, min(dir) FROM files
        WHERE NOT EXISTS (SELECT 1 FROM files WHERE dir='')
        GROUP BY kind HAVING min(dir)=max(dir)
        AND (kind='Movie' AND (count(*)>1 OR min(depth)=1)
            OR kind='Audio' AND min(depth)>=2
            OR kind='Episode' AND (count(DISTINCT series_id)>1 OR max(depth)>=3))",
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

pub(super) async fn roots(app: &App, user: Option<&User>) -> ApiResult<Vec<Value>> {
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT kind, name FROM library_roots")
        .fetch_all(&app.db)
        .await?;
    let mut roots = Vec::new();
    for (kind, name) in rows {
        let parent = match kind.as_str() {
            "Movie" => MOVIES,
            "Audio" => MUSIC,
            "Episode" => TV,
            _ => continue,
        };
        if let Some(user) = user
            && (!user.sees_folder(parent)
                || (user.hidden().is_some()
                    && super::library_children(app, user, parent).await? == 0))
        {
            continue;
        }
        roots.push(folder(&name, parent));
    }
    if user.is_none_or(|u| u.sees_folder(collections::FOLDER))
        && sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM collections)")
            .fetch_one(&app.db)
            .await?
    {
        roots.push(folder("collections", collections::FOLDER));
    }
    Ok(roots)
}

/// Names the directory a title sits in where Jelly files it under the library view.
pub(super) async fn physical_parents(app: &App, items: &mut [Value]) -> ApiResult<()> {
    let filed = |item: &Value| {
        !matches!(item["Type"].as_str(), Some("Folder" | "CollectionFolder"))
            && matches!(item["ParentId"].as_str(), Some(MOVIES | MUSIC | TV))
    };
    if !items.iter().any(filed) {
        return Ok(());
    }
    let roots = roots(app, None).await?;
    for item in items.iter_mut().filter(|item| filed(item)) {
        if let Some(root) = roots.iter().find(|root| root["parent"] == item["ParentId"]) {
            item["ParentId"] = root["id"].clone();
        }
    }
    Ok(())
}

pub(super) async fn known(app: &App, id: &str) -> ApiResult<bool> {
    // Folder identity is independent of the viewer. Apply access rules when browsing.
    Ok(id.as_bytes().get(12) == Some(&b'5')
        && roots(app, None).await?.iter().any(|n| n["id"] == id))
}

pub(super) async fn prepare(app: &App, user: &User, q: &mut Browse) -> ApiResult<()> {
    let parent = q.parent_id.replace('-', "").to_ascii_lowercase();
    if !parent.is_empty() {
        if q.recursive
            && matches!(parent.as_str(), MOVIES | MUSIC | TV)
            && q.allows_type("Folder")
            && (q.media_types.is_empty() || contains(&q.media_types, "Unknown"))
        {
            q.hierarchy.nodes = roots(app, Some(user))
                .await?
                .into_iter()
                .filter(|node| node["parent"] == parent)
                .collect();
            q.hierarchy.music =
                parent == MUSIC && !q.hierarchy.nodes.is_empty() && q.include_item_types.is_empty();
        } else if parent.as_bytes().get(12) == Some(&b'5')
            && !matches!(parent.as_str(), MOVIES | MUSIC | TV)
            && let Some(node) = roots(app, Some(user))
                .await?
                .iter()
                .find(|n| n["id"] == parent)
        {
            q.parent_id = node["parent"].as_str().unwrap().into();
            q.hierarchy.music =
                q.parent_id == MUSIC && q.recursive && q.include_item_types.is_empty();
        }
        return Ok(());
    }
    if !q.include_item_types.is_empty()
        && !["Folder", "Playlist", "ManualPlaylistsFolder", "BoxSet"]
            .iter()
            .any(|k| q.allows_type(k))
    {
        return Ok(());
    }
    let mut nodes = roots(app, Some(user)).await?;
    q.hierarchy.music =
        q.include_item_types.is_empty() && nodes.iter().any(|n| n["parent"] == MUSIC);
    if user.sees_folder(collections::FOLDER) && q.allows_type("BoxSet") {
        let rows: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT c.id,c.name FROM collections c WHERE 1{}",
            collections::visible(user, "?1")
        )))
        .bind(user.visibility())
        .fetch_all(&app.db)
        .await?;
        for (id, name) in rows {
            nodes.push(json!({"id":id,"name":name,"kind":"BoxSet","parent":collections::FOLDER}));
        }
    }
    if user.sees_folder(playlists::FOLDER) {
        let rows: Vec<(String, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT id,name,media_type FROM ({})",
            playlists::VISIBLE
        )))
        .bind(&user.id)
        .fetch_all(&app.db)
        .await?;
        if !rows.is_empty() {
            nodes.push(json!({"id":playlists::FOLDER,"name":"Playlists","kind":"ManualPlaylistsFolder","parent":super::ROOT}));
        }
        for (id, name, media) in rows {
            nodes.push(json!({"id":id,"name":name,"kind":"Playlist","parent":playlists::FOLDER,"media":media}));
        }
    }
    nodes.retain(|n| {
        q.allows_type(n["kind"].as_str().unwrap())
            && (q.media_types.is_empty()
                || contains(&q.media_types, n["media"].as_str().unwrap_or("Unknown")))
    });
    q.hierarchy.nodes = nodes;
    Ok(())
}

pub(super) async fn detail(app: &App, user: &User, id: &str) -> ApiResult<Option<Value>> {
    if id.as_bytes().get(12) != Some(&b'5') {
        return Ok(None);
    }
    let Some(node) = roots(app, Some(user))
        .await?
        .into_iter()
        .find(|n| n["id"] == id)
    else {
        return Ok(None);
    };
    let mut folder = json!({"Id":id,"Name":node["name"],"ParentId":node["parent"],"Type":"Folder"});
    if node["parent"] == collections::FOLDER {
        // Jelly keeps collections in SQLite, so this folder has no path.
        folder["ChildCount"] = json!(collections::count(app, user, None).await?);
    } else {
        if user.is_admin(app) {
            folder["Path"] = json!(app.root.join(node["name"].as_str().unwrap_or_default()));
        }
        let library = node["parent"].as_str().unwrap_or_default();
        folder["ChildCount"] = json!(super::library_children(app, user, library).await?);
    }
    complete(app, user, folder).await.map(Some)
}

/// Fills in everything a detail page sends for a folder, playlist or collection. The counts,
/// genres and watched state come from the query behind recursive lists, so the two agree.
pub(super) async fn complete(app: &App, user: &User, summary: Value) -> ApiResult<Value> {
    let id = summary["Id"].as_str().unwrap_or_default();
    let mut query = Browse {
        recursive: true,
        ids: id.to_owned(),
        include_item_types: summary["Type"].as_str().unwrap_or_default().to_owned(),
        fields: "*".into(),
        ..Default::default()
    };
    prepare(app, user, &mut query).await?;
    let super::Json(mut page) = super::browse(app, user, query, super::Page::Library).await?;
    let mut item = page["Items"]
        .as_array_mut()
        .and_then(Vec::pop)
        .unwrap_or_else(|| json!({}));
    let playlist = summary["Type"] == "Playlist";
    let Value::Object(mut defaults) =
        super::folder_dto(app, id, summary["Name"].as_str().unwrap_or_default())
    else {
        unreachable!()
    };
    defaults.insert(
        "PlayAccess".into(),
        json!(if user.can_play() { "Full" } else { "None" }),
    );
    defaults.insert("UserData".into(), super::blank_user_data(id));
    let fields = item.as_object_mut().expect("items are objects");
    for (key, value) in summary.as_object().into_iter().flatten() {
        // The list row knows how much of a collection is watched. The summary knows the rest.
        if key != "UserData" || playlist {
            fields.insert(key.clone(), value.clone());
        }
    }
    for (key, value) in defaults {
        fields.entry(key).or_insert(value);
    }
    let children = fields.get("ChildCount").cloned().unwrap_or(json!(0));
    fields
        .entry("RecursiveItemCount")
        .and_modify(|count| {
            if *count == 0 {
                *count = children.clone();
            }
        })
        .or_insert(children);
    let added = fields["DateCreated"].clone();
    fields.entry("DateLastMediaAdded").or_insert(added);
    if playlist {
        let ticks = fields.get("RunTimeTicks").cloned().unwrap_or(json!(0));
        fields.insert("CumulativeRunTimeTicks".into(), ticks);
        fields.remove("CollectionType");
    }
    Ok(item)
}

// Folder-level filters use the same visible descendants as the list. A
// collection may contain a movie as well as an entire series.
pub(super) fn family_end(q: &Browse) -> &'static str {
    if q.hierarchy.nodes.is_empty() {
        return super::FAMILY_END;
    }
    ") , matches(id) AS (
        SELECT id FROM matched WHERE id IN visible_entries
        UNION SELECT parent_id FROM entries WHERE kind='Episode' AND id IN matched AND id IN visible_entries
        UNION SELECT series_id FROM entries WHERE kind IN ('Episode','Season') AND id IN matched
            AND id IN visible_entries AND series_id IS NOT NULL
    ), sets(id) AS (SELECT collection_id FROM collection_items WHERE entry_id IN matches)
    SELECT id FROM matches
    UNION ALL SELECT id FROM sets
    UNION ALL SELECT id FROM catalog WHERE kind='Folder' AND parent_id IN
        (SELECT parent_id FROM catalog WHERE id IN matches OR id IN sets)
    UNION ALL SELECT id FROM members WHERE item_id IN matches AND kind IN ('MusicAlbum','MusicArtist'))"
}

// Media properties such as resolution and trailers propagate to sets and
// physical media folders, but not to the directory holding the sets.
pub(super) fn media_family_end(sql: &mut sqlx::QueryBuilder<sqlx::Sqlite>, q: &Browse) {
    sql.push(family_end(q));
    if !q.hierarchy.nodes.is_empty() {
        sql.push(" AND NOT (entry.kind='Folder' AND entry.parent_id=")
            .push_bind(collections::FOLDER)
            .push(")");
    }
}

// Project visible leaf counts onto the current page. The collection directory
// counts a title once even when it belongs to several collections.
pub(super) async fn hydrate(
    db: &mut sqlx::SqliteConnection,
    user: &User,
    rows: &mut [super::Item],
) -> ApiResult<()> {
    let mut counts = std::collections::HashMap::<String, (i64, i64, Option<i64>)>::new();
    let mut other = Vec::new();
    for r in rows
        .iter()
        .filter(|r| matches!(r.kind.as_str(), "Folder" | "Playlist"))
    {
        let leaf_kind = if r.kind == "Folder" {
            match r.parent_id.as_str() {
                MOVIES => Some("Movie"),
                MUSIC => Some("Audio"),
                TV => Some("Episode"),
                _ => None,
            }
        } else {
            None
        };
        if let Some(kind) = leaf_kind {
            // Count directly from covering indexes instead of building a deduplicated leaves CTE
            // and probing `progress` for every item in the library.
            let mut total_sql = sqlx::QueryBuilder::new("SELECT count(*) FROM entries WHERE kind=");
            total_sql.push_bind(kind).push(
                " AND id NOT IN (SELECT child FROM extras)
                  AND id NOT IN (SELECT alternate FROM video_versions)",
            );
            crate::access::restrict(&mut total_sql, user.hidden(), "id");
            let total: i64 = total_sql.build_query_scalar().fetch_one(&mut *db).await?;
            let mut played_sql = sqlx::QueryBuilder::new(
                "SELECT count(*) FROM progress pr JOIN entries e ON e.id=pr.item_id
                 WHERE pr.user_id=",
            );
            played_sql
                .push_bind(&user.id)
                .push(" AND pr.played AND e.kind=")
                .push_bind(kind)
                .push(
                    " AND e.id NOT IN (SELECT child FROM extras)
                      AND e.id NOT IN (SELECT alternate FROM video_versions)",
                );
            crate::access::restrict(&mut played_sql, user.hidden(), "e.id");
            let played: i64 = played_sql.build_query_scalar().fetch_one(&mut *db).await?;
            counts.insert(r.id.clone(), (total, played, None));
        } else {
            other.push(json!({"id":r.id,"kind":r.kind,"parent":r.parent_id}));
        }
    }
    if !other.is_empty() {
        let mut sql = sqlx::QueryBuilder::new(
            "WITH page AS (
            SELECT value->>'id' id,value->>'kind' kind,value->>'parent' parent FROM json_each(",
        );
        sql.push_bind(json!(other).to_string())
            .push(
                ")), leaves(id,item) AS (
            SELECT DISTINCT p.id,c.entry_id FROM page p JOIN collection_items c
                ON p.parent=",
            )
            .push_bind(collections::FOLDER)
            .push(
                " WHERE p.kind='Folder'
            UNION ALL SELECT p.id,pe.item_id FROM page p JOIN playlist_entries pe ON p.id=pe.playlist_id)
            SELECT l.id,count(*),count(*) FILTER (WHERE pr.played),
                sum((SELECT duration_ticks FROM items WHERE id=l.item))
            FROM leaves l LEFT JOIN progress pr ON pr.item_id=l.item AND pr.user_id=",
            )
            .push_bind(&user.id)
            .push(
                " WHERE l.item NOT IN (SELECT child FROM extras)
                AND l.item NOT IN (SELECT alternate FROM video_versions)",
            );
        crate::access::restrict(&mut sql, user.hidden(), "l.item");
        sql.push(" GROUP BY l.id");
        for (id, n, played, ticks) in sql
            .build_query_as::<(String, i64, i64, Option<i64>)>()
            .fetch_all(&mut *db)
            .await?
        {
            counts.insert(id, (n, played, ticks));
        }
    }
    if counts.is_empty() {
        return Ok(());
    }
    for row in rows {
        if let Some(&(n, played, ticks)) = counts.get(&row.id) {
            row.child_count = Some(n);
            if row.kind == "Playlist" {
                row.duration_ticks = ticks;
            } else {
                row.episode_counts = Some((n, played));
                row.played = n == played;
            }
        }
    }
    Ok(())
}

/// Project genres once per page, in order of first appearance among visible tracks.
pub(super) async fn playlist_genres(
    db: &mut sqlx::SqliteConnection,
    user: &User,
    items: &mut [Value],
) -> ApiResult<()> {
    let ids: Vec<_> = items
        .iter()
        .filter(|i| i["Type"] == "Playlist")
        .map(|i| &i["Id"])
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let mut sql = sqlx::QueryBuilder::new(
        "SELECT p.playlist_id, m.name FROM playlist_entries p
        JOIN music_tags m ON m.item_id=p.item_id
        WHERE m.role='Genre' AND p.playlist_id IN (SELECT value FROM json_each(",
    );
    sql.push_bind(json!(ids).to_string()).push("))");
    crate::access::restrict(&mut sql, user.hidden(), "p.item_id");
    sql.push(" GROUP BY p.playlist_id,m.id ORDER BY min(p.ordinal),m.position");
    let mut genres = std::collections::HashMap::<String, Vec<Value>>::new();
    for (playlist, name) in sql
        .build_query_as::<(String, String)>()
        .fetch_all(db)
        .await?
    {
        // Playlists link to /Genres, while their tracks link to /MusicGenres.
        let id = crate::metadata::facet_id("Genre", &name);
        genres
            .entry(playlist)
            .or_default()
            .push(json!({"Name":name,"Id":id}));
    }
    for item in items {
        if let Some(values) = genres.remove(item["Id"].as_str().unwrap_or_default()) {
            item["Genres"] = values.iter().map(|g| g["Name"].clone()).collect();
            item["GenreItems"] = Value::Array(values);
        }
    }
    Ok(())
}
