use super::{Browse, COLUMNS, Item, contains, item_columns, search_key};
use crate::{ApiError, ApiResult, App, Reply, artwork, auth::User};
use axum::{
    Extension, Json, Router,
    extract::{FromRequestParts, Path, Query, State},
    http::{StatusCode, request::Parts},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{FromRow, SqliteConnection};
use std::collections::{HashMap, VecDeque};
use uuid::Uuid;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/Playlists", post(create))
        .route("/Playlists/{id}", get(playlist).post(update))
        .route("/Playlists/{id}/Items", get(items).post(add).delete(remove))
        .route(
            "/Playlists/{id}/Items/{entry}/Move/{index}",
            post(move_entry),
        )
        .route("/Playlists/{id}/InstantMix", get(instant_mix))
        .route("/Playlists/{id}/Users", get(users))
        .route(
            "/Playlists/{id}/Users/{user}",
            get(permission).post(set_user).delete(remove_user),
        )
}

const BAD_REQUEST: ApiError = ApiError(StatusCode::BAD_REQUEST);
const NOT_FOUND: ApiError = ApiError(StatusCode::NOT_FOUND);

/// `PlaylistsController` answers an unknown or unreadable playlist with a message.
fn missing_playlist(error: ApiError) -> axum::response::Response {
    if error.0 == StatusCode::NOT_FOUND {
        crate::not_found("Playlist not found")
    } else {
        error.into()
    }
}
const FORBIDDEN: ApiError = ApiError(StatusCode::FORBIDDEN);

fn uuid(value: &str) -> ApiResult<String> {
    Uuid::parse_str(value.trim())
        .map(|id| id.simple().to_string())
        .map_err(|_| BAD_REQUEST)
}

fn new_id() -> String {
    Uuid::new_v4().simple().to_string()
}

#[derive(FromRow)]
struct Playlist {
    id: String,
    name: String,
    media_type: String,
    is_public: bool,
    owner_id: String,
    can_edit: bool,
}

enum Access {
    Read,
    Edit,
    Owner,
}

pub(super) const VISIBLE: &str = "SELECT p.*, coalesce(u.can_edit,0) can_edit,
    EXISTS(SELECT 1 FROM entity_favorites f WHERE f.user_id=?1 AND f.entity_id=p.id) favorite
    FROM playlists p
    LEFT JOIN playlist_users u ON p.id=u.playlist_id AND u.user_id=?1
    WHERE (p.owner_id=?1 OR p.is_public OR u.user_id IS NOT NULL)";

pub(crate) const FOLDER: &str = "bf79f3055bed4a178d65bcf7439fde81";

pub(super) async fn has_visible(app: &App, user: &User) -> ApiResult<bool> {
    if !user.sees_folder(FOLDER) {
        return Ok(false);
    }
    Ok(
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT EXISTS({VISIBLE})")))
            .bind(&user.id)
            .fetch_one(&app.db)
            .await?,
    )
}

fn user_data(id: &str, favorite: bool) -> Value {
    let mut data = super::blank_user_data(id);
    data["IsFavorite"] = json!(favorite);
    data
}

pub(super) async fn favorite_data(app: &App, user: &User, id: &str) -> ApiResult<Option<Value>> {
    if !user.sees_folder(FOLDER) {
        return Ok(None);
    }
    let id = id.replace('-', "").to_ascii_lowercase();
    let favorite = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT favorite FROM ({VISIBLE} AND p.id=?2)"
    )))
    .bind(&user.id)
    .bind(&id)
    .fetch_optional(&app.db)
    .await?;
    Ok(favorite.map(|value| user_data(&id, value)))
}

impl Playlist {
    async fn load(
        db: &mut SqliteConnection,
        user: &User,
        id: &str,
        access: Access,
    ) -> ApiResult<Self> {
        let playlist: Self = sqlx::query_as(sqlx::AssertSqlSafe(format!("{VISIBLE} AND p.id=?2")))
            .bind(&user.id)
            .bind(uuid(id)?)
            .fetch_optional(db)
            .await?
            .ok_or(NOT_FOUND)?;
        if playlist.owner_id == user.id
            || matches!(access, Access::Read)
            || (matches!(access, Access::Edit) && playlist.can_edit)
        {
            Ok(playlist)
        } else {
            Err(FORBIDDEN)
        }
    }

    async fn shares(&self, db: &mut SqliteConnection) -> ApiResult<Vec<Share>> {
        Ok(sqlx::query_as(
            "SELECT user_id,can_edit FROM playlist_users WHERE playlist_id=? ORDER BY user_id",
        )
        .bind(&self.id)
        .fetch_all(db)
        .await?)
    }

    async fn share(&self, db: &mut SqliteConnection, share: Share) -> ApiResult<()> {
        // Clients also list the owner. Jellyfin keeps accounts it does not know, which nobody can use.
        sqlx::query(
            "INSERT INTO playlist_users(playlist_id,user_id,can_edit)
            SELECT ?,id,? FROM users WHERE id=?
            ON CONFLICT(playlist_id,user_id) DO UPDATE SET can_edit=excluded.can_edit",
        )
        .bind(&self.id)
        .bind(share.can_edit)
        .bind(uuid(&share.user_id)?)
        .execute(db)
        .await?;
        Ok(())
    }

    async fn entries(&self, db: &mut SqliteConnection) -> ApiResult<Vec<Entry>> {
        Ok(sqlx::query_as(
            "SELECT entry_id,item_id FROM playlist_entries WHERE playlist_id=? ORDER BY ordinal",
        )
        .bind(&self.id)
        .fetch_all(db)
        .await?)
    }

    async fn move_entry(&self, db: &mut SqliteConnection, id: &str, index: usize) -> ApiResult<()> {
        // Clients can send either id. Move the first matching copy in playlist order.
        let from: Option<i64> = sqlx::query_scalar(
            "SELECT ordinal FROM playlist_entries WHERE +playlist_id=?1
            AND (entry_id=?2 OR item_id=?2) ORDER BY ordinal LIMIT 1",
        )
        .bind(&self.id)
        .bind(id)
        .fetch_optional(&mut *db)
        .await?;
        let Some(from) = from else { return Ok(()) };

        // Positions count surviving entries, even when deletions have left gaps.
        let (to, has_negative): (i64, bool) = sqlx::query_as(
            "SELECT coalesce(
                (SELECT ordinal FROM playlist_entries WHERE playlist_id=?1 ORDER BY ordinal LIMIT 1 OFFSET ?2),
                (SELECT max(ordinal) FROM playlist_entries WHERE playlist_id=?1)),
                EXISTS(SELECT 1 FROM playlist_entries WHERE playlist_id=?1 AND ordinal<0)",
        )
        .bind(&self.id)
        .bind(i64::try_from(index).unwrap_or(i64::MAX))
        .fetch_one(&mut *db)
        .await?;
        if from == to {
            return Ok(());
        }

        // The schema permits negative ordinals. Rebuild those lists in order instead
        // of using positions that may already be occupied as temporary storage.
        if has_negative {
            let mut entries = self.entries(db).await?;
            if let Some(current) = entries
                .iter()
                .position(|e| e.entry_id == id || e.item_id == id)
            {
                let entry = entries.remove(current);
                entries.insert(index.min(entries.len()), entry);
                self.save_entries(db, &entries).await?;
            }
            return Ok(());
        }

        // SQLite checks uniqueness row by row. Park the range at negative ordinals
        // so shifting it one slot never collides with a neighbor.
        sqlx::query(
            "UPDATE playlist_entries SET ordinal=~ordinal
            WHERE playlist_id=? AND ordinal BETWEEN ? AND ?",
        )
        .bind(&self.id)
        .bind(from.min(to))
        .bind(from.max(to))
        .execute(&mut *db)
        .await?;
        sqlx::query(
            "UPDATE playlist_entries SET ordinal=CASE WHEN ordinal=~?2 THEN ?3 ELSE (~ordinal)+?4 END
            WHERE playlist_id=?1 AND ordinal<0",
        )
        .bind(&self.id)
        .bind(from)
        .bind(to)
        .bind((from - to).signum())
        .execute(db)
        .await?;
        Ok(())
    }

    async fn make_room(
        &self,
        db: &mut SqliteConnection,
        index: usize,
        count: usize,
    ) -> ApiResult<Option<i64>> {
        // Positions count surviving entries. Rebuild if negative ordinals are in use
        // or there isn't room to fill the playlist without integer overflow.
        let (start, first, last): (i64, i64, i64) = sqlx::query_as(
            "SELECT ordinal,
                (SELECT min(ordinal) FROM playlist_entries WHERE playlist_id=?1),
                (SELECT max(ordinal) FROM playlist_entries WHERE playlist_id=?1)
            FROM playlist_entries WHERE playlist_id=?1 ORDER BY ordinal LIMIT 1 OFFSET ?2",
        )
        .bind(&self.id)
        .bind(index as i64)
        .fetch_one(&mut *db)
        .await?;
        if first < 0 || last > i64::MAX - MAX_ENTRIES as i64 {
            return Ok(None);
        }

        // As in move_entry, park the affected rows to avoid transient key collisions.
        sqlx::query(
            "UPDATE playlist_entries SET ordinal=~ordinal WHERE playlist_id=? AND ordinal>=?",
        )
        .bind(&self.id)
        .bind(start)
        .execute(&mut *db)
        .await?;
        sqlx::query(
            "UPDATE playlist_entries SET ordinal=(~ordinal)+? WHERE playlist_id=? AND ordinal<0",
        )
        .bind(count as i64)
        .bind(&self.id)
        .execute(db)
        .await?;
        Ok(Some(start))
    }

    async fn save_entries(&self, db: &mut SqliteConnection, entries: &[Entry]) -> ApiResult<()> {
        if entries.len() > MAX_ENTRIES {
            return Err(BAD_REQUEST);
        }
        sqlx::query("DELETE FROM playlist_entries WHERE playlist_id=?")
            .bind(&self.id)
            .execute(&mut *db)
            .await?;
        self.insert_entries(db, entries, Some(0)).await
    }

    async fn insert_entries(
        &self,
        db: &mut SqliteConnection,
        entries: &[Entry],
        start: Option<i64>,
    ) -> ApiResult<()> {
        // Deleting media can leave gaps in the ordinals.
        let result = sqlx::query(
            "INSERT INTO playlist_entries(playlist_id,ordinal,entry_id,item_id)
            SELECT ?1,coalesce(?3,(SELECT max(ordinal)+1 FROM playlist_entries WHERE playlist_id=?1),0)
                + e.key,e.value->>'entry_id',i.id FROM json_each(?2) e
            JOIN items i ON i.id=e.value->>'item_id'",
        )
        .bind(&self.id)
        .bind(
            serde_json::to_string(entries)
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?,
        )
        .bind(start)
        .execute(db)
        .await?;
        if result.rows_affected() != entries.len() as u64 {
            return Err(NOT_FOUND);
        }
        Ok(())
    }
}

#[derive(FromRow, Serialize)]
struct Entry {
    entry_id: String,
    item_id: String,
}

const MAX_ENTRIES: usize = 10_000;

/// The files `ids` stand for: an album, artist, genre, show or folder adds what is in it.
/// Jellyfin skips ids that it does not know.
async fn expand(app: &App, user: &User, ids: &[String]) -> ApiResult<Vec<String>> {
    if ids.len() > 4096 {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let mut files = Vec::new();
    for id in ids {
        match crate::user_data::files(app, user, &uuid(id)?).await {
            Ok(found) if files.len() + found.len() <= MAX_ENTRIES => files.extend(found),
            Ok(_) => return Err(ApiError(StatusCode::BAD_REQUEST)),
            Err(ApiError(StatusCode::NOT_FOUND)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(files)
}

fn replace(previous: Vec<Entry>, ids: Vec<String>) -> ApiResult<Vec<Entry>> {
    let mut existing = HashMap::<String, VecDeque<String>>::new();
    for entry in previous {
        existing
            .entry(entry.item_id)
            .or_default()
            .push_back(entry.entry_id);
    }
    ids.into_iter()
        .map(|id| {
            let item_id = uuid(&id)?;
            let entry_id = existing
                .get_mut(&item_id)
                .and_then(VecDeque::pop_front)
                .unwrap_or_else(new_id);
            Ok(Entry { entry_id, item_id })
        })
        .collect()
}

#[derive(FromRow, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Share {
    #[serde(alias = "userId")]
    user_id: String,
    #[serde(default, alias = "canEdit")]
    can_edit: bool,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Changes {
    #[serde(alias = "name")]
    name: Option<String>,
    #[serde(alias = "ids")]
    ids: Option<Vec<String>>,
    #[serde(alias = "userId")]
    user_id: Option<String>,
    #[serde(alias = "mediaType")]
    media_type: Option<String>,
    #[serde(alias = "users")]
    users: Option<Vec<Share>>,
    #[serde(alias = "isPublic")]
    is_public: Option<bool>,
}

#[derive(Default)]
struct Options {
    ids: Vec<String>,
    entry_ids: Vec<String>,
    name: Option<String>,
    media_type: Option<String>,
    position: Option<usize>,
    start: u32,
    limit: Option<u32>,
    fields: String,
    enable_images: Option<bool>,
    enable_user_data: Option<bool>,
    image_type_limit: Option<u32>,
    image_types: Vec<String>,
}

impl FromRequestParts<App> for Options {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &App) -> ApiResult<Self> {
        let Query(pairs) =
            Query::<Vec<(String, String)>>::try_from_uri(&parts.uri).map_err(|_| BAD_REQUEST)?;
        let mut options = Self::default();
        for (key, value) in pairs {
            let values = || value.split(',').map(|s| s.trim().to_owned());
            match key.to_ascii_lowercase().as_str() {
                "name" => options.name = Some(value),
                "mediatype" => options.media_type = Some(value),
                "ids" => options.ids.extend(values()),
                "entryids" => options.entry_ids.extend(values()),
                "fields" => {
                    options.fields.push(',');
                    options.fields.push_str(&value);
                }
                "position" => options.position = Some(value.parse().map_err(|_| BAD_REQUEST)?),
                "startindex" => options.start = value.parse().map_err(|_| BAD_REQUEST)?,
                "limit" => options.limit = Some(value.parse().map_err(|_| BAD_REQUEST)?),
                "enableimages" => {
                    options.enable_images = Some(value.parse().map_err(|_| BAD_REQUEST)?)
                }
                "enableuserdata" => {
                    options.enable_user_data = Some(value.parse().map_err(|_| BAD_REQUEST)?)
                }
                "imagetypelimit" => {
                    options.image_type_limit = Some(value.parse().map_err(|_| BAD_REQUEST)?)
                }
                "enableimagetypes" => options.image_types.extend(values()),
                _ => {}
            }
        }
        Ok(options)
    }
}

fn name(value: &str) -> ApiResult<&str> {
    let value = value.trim();
    if value.is_empty() {
        Err(BAD_REQUEST)
    } else {
        Ok(value)
    }
}

async fn create(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Options,
    body: Option<Json<Changes>>,
) -> Reply<Json<Value>> {
    // `CreatePlaylistDto.Name` is a required JSON property.
    if body
        .as_ref()
        .is_some_and(|Json(changes)| changes.name.is_none())
        && query.name.is_none()
    {
        return Err(crate::missing_property(
            "Jellyfin.Api.Models.PlaylistDtos.CreatePlaylistDto",
            "Name",
        ));
    }
    let named = body.as_ref().and_then(|Json(dto)| dto.user_id.as_deref());
    let user = user.acting_for(&app, named).await?;
    Ok(create_playlist(app, user, query, body).await?)
}

async fn create_playlist(
    app: App,
    user: User,
    query: Options,
    body: Option<Json<Changes>>,
) -> ApiResult<Json<Value>> {
    // A playlist is public unless the body says otherwise, and private without a body.
    let public = body.is_some();
    let changes = body.map(|Json(dto)| dto).unwrap_or_default();
    let ids = if query.ids.is_empty() {
        changes.ids.unwrap_or_default()
    } else {
        query.ids
    };
    let entries = replace(vec![], expand(&app, &user, &ids).await?)?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let owned: i64 = sqlx::query_scalar("SELECT count(*) FROM playlists WHERE owner_id=?")
        .bind(&user.id)
        .fetch_one(&mut *tx)
        .await?;
    if owned >= 1_000 {
        return Err(ApiError(StatusCode::CONFLICT));
    }
    let media_type = match changes.media_type.or(query.media_type) {
        Some(value) => ["Unknown", "Video", "Audio", "Photo", "Book"]
            .into_iter()
            .find(|kind| kind.eq_ignore_ascii_case(&value))
            .ok_or(BAD_REQUEST)?,
        None => {
            let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM items WHERE id=?")
                .bind(entries.first().map(|entry| &entry.item_id))
                .fetch_optional(&mut *tx)
                .await?;
            if kind.as_deref() == Some("Movie") {
                "Video"
            } else {
                "Audio"
            }
        }
    };
    let id = new_id();
    sqlx::query("INSERT INTO playlists(id,owner_id,name,media_type,is_public) VALUES (?,?,?,?,?)")
        .bind(&id)
        .bind(&user.id)
        .bind(name(&changes.name.or(query.name).ok_or(BAD_REQUEST)?)?)
        .bind(media_type)
        .bind(changes.is_public.unwrap_or(public))
        .execute(&mut *tx)
        .await?;
    let playlist = Playlist::load(&mut tx, &user, &id, Access::Owner).await?;
    playlist.save_entries(&mut tx, &entries).await?;
    for share in changes.users.unwrap_or_default() {
        playlist.share(&mut tx, share).await?;
    }
    tx.commit().await?;
    Ok(Json(json!({"Id":id})))
}

async fn playlist(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Reply<Json<Value>> {
    let mut tx = app.db.begin().await.map_err(ApiError::from)?;
    let playlist = Playlist::load(&mut tx, &user, &id, Access::Read)
        .await
        .map_err(missing_playlist)?;
    let shares = if playlist.owner_id == user.id {
        playlist.shares(&mut tx).await?
    } else {
        Vec::new()
    };
    let ids: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT item_id FROM playlist_entries WHERE playlist_id=?1{} ORDER BY ordinal",
        user.visible("item_id", "?2")
    )))
    .bind(&playlist.id)
    .bind(user.visibility())
    .fetch_all(&mut *tx)
    .await
    .map_err(ApiError::from)?;
    tx.commit().await.map_err(ApiError::from)?;
    Ok(Json(
        json!({"OpenAccess":playlist.is_public,"Shares":shares,"ItemIds":ids}),
    ))
}

async fn update(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Json(changes): Json<Changes>,
) -> Reply<StatusCode> {
    if changes.ids.is_some() {
        check_edit(&app, &user, &id).await?;
    }
    let ids = match &changes.ids {
        Some(ids) => Some(expand(&app, &user, ids).await?),
        None => None,
    };
    let mut tx = app
        .db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(ApiError::from)?;
    let playlist = Playlist::load(&mut tx, &user, &id, Access::Edit)
        .await
        .map_err(missing_playlist)?;
    // Unlike Jellyfin, only the owner decides who sees the playlist. Clients send the
    // visibility along with a new name, so one that stays the same is fine.
    let opens = changes
        .is_public
        .is_some_and(|value| value != playlist.is_public);
    if playlist.owner_id != user.id && (opens || changes.users.is_some()) {
        return Err(FORBIDDEN.into());
    }
    sqlx::query(
        "UPDATE playlists SET name=coalesce(?,name),is_public=coalesce(?,is_public) WHERE id=?",
    )
    .bind(changes.name.as_deref().map(name).transpose()?)
    .bind(changes.is_public)
    .bind(&playlist.id)
    .execute(&mut *tx)
    .await
    .map_err(ApiError::from)?;
    if let Some(ids) = ids {
        let entries = replace(playlist.entries(&mut tx).await?, ids)?;
        playlist.save_entries(&mut tx, &entries).await?;
    }
    if let Some(shares) = changes.users {
        sqlx::query("DELETE FROM playlist_users WHERE playlist_id=?")
            .bind(&playlist.id)
            .execute(&mut *tx)
            .await
            .map_err(ApiError::from)?;
        for share in shares {
            playlist.share(&mut tx, share).await?;
        }
    }
    tx.commit().await.map_err(ApiError::from)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn delete(db: &mut SqliteConnection, user: &User, id: &str) -> ApiResult<()> {
    let playlist = Playlist::load(db, user, id, Access::Owner).await?;
    sqlx::query("DELETE FROM entity_preferences WHERE entity_id=?")
        .bind(&playlist.id)
        .execute(&mut *db)
        .await?;
    sqlx::query("DELETE FROM entity_metadata WHERE entity_id=?")
        .bind(&playlist.id)
        .execute(&mut *db)
        .await?;
    sqlx::query("DELETE FROM playlists WHERE id=?")
        .bind(playlist.id)
        .execute(db)
        .await?;
    Ok(())
}

enum Edit {
    Add(Vec<Entry>, Option<usize>),
    Move(String, usize),
    Remove(Vec<String>),
}

impl Edit {
    async fn apply(self, app: &App, user: &User, id: &str) -> Reply<StatusCode> {
        let begin = app.db.begin_with("BEGIN IMMEDIATE").await;
        let mut tx = begin.map_err(ApiError::from)?;
        let playlist = Playlist::load(&mut tx, user, id, Access::Edit)
            .await
            .map_err(missing_playlist)?;
        match self {
            Edit::Add(new, position) => {
                let kept: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM playlist_entries WHERE playlist_id=?")
                        .bind(&playlist.id)
                        .fetch_one(&mut *tx)
                        .await
                        .map_err(ApiError::from)?;
                let kept = kept as usize;
                if kept + new.len() > MAX_ENTRIES {
                    return Err(BAD_REQUEST.into());
                }
                if let Some(index) = position.filter(|&index| index < kept && !new.is_empty()) {
                    if let Some(start) = playlist.make_room(&mut tx, index, new.len()).await? {
                        playlist.insert_entries(&mut tx, &new, Some(start)).await?;
                    } else {
                        let mut entries = playlist.entries(&mut tx).await?;
                        entries.splice(index..index, new);
                        playlist.save_entries(&mut tx, &entries).await?;
                    }
                } else {
                    playlist.insert_entries(&mut tx, &new, None).await?;
                }
            }
            Edit::Move(id, index) => playlist.move_entry(&mut tx, &id, index).await?,
            Edit::Remove(ids) => {
                // Unary + keeps SQLite from scanning the playlist instead of using both id indexes.
                sqlx::query(
                    "WITH ids AS (SELECT value FROM json_each(?2))
                    DELETE FROM playlist_entries WHERE +playlist_id=?1
                    AND (entry_id IN ids OR item_id IN ids)",
                )
                .bind(&playlist.id)
                .bind(sqlx::types::Json(ids))
                .execute(&mut *tx)
                .await
                .map_err(ApiError::from)?;
            }
        }
        tx.commit().await.map_err(ApiError::from)?;
        Ok(StatusCode::NO_CONTENT)
    }
}

async fn check_edit(app: &App, user: &User, id: &str) -> Reply<()> {
    let mut db = app.db.acquire().await.map_err(ApiError::from)?;
    Playlist::load(&mut db, user, id, Access::Edit)
        .await
        .map_err(missing_playlist)?;
    Ok(())
}

async fn add(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    query: Options,
) -> Reply<StatusCode> {
    check_edit(&app, &user, &id).await?;
    let files = expand(&app, &user, &query.ids).await?;
    Edit::Add(replace(vec![], files)?, query.position)
        .apply(&app, &user, &id)
        .await
}

async fn move_entry(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path((id, entry, index)): Path<(String, String, usize)>,
) -> Reply<StatusCode> {
    Edit::Move(entry.replace('-', "").to_ascii_lowercase(), index)
        .apply(&app, &user, &id)
        .await
}

async fn remove(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    query: Options,
) -> Reply<StatusCode> {
    let ids = query.entry_ids.iter();
    let ids = ids.map(|id| id.replace('-', "").to_ascii_lowercase());
    Edit::Remove(ids.collect()).apply(&app, &user, &id).await
}

async fn users(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Reply<Json<Vec<Share>>> {
    let mut tx = app.db.begin().await.map_err(ApiError::from)?;
    let playlist = Playlist::load(&mut tx, &user, &id, Access::Owner)
        .await
        .map_err(missing_playlist)?;
    let shares = playlist.shares(&mut tx).await?;
    tx.commit().await.map_err(ApiError::from)?;
    Ok(Json(shares))
}

async fn permission(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path((id, target)): Path<(String, String)>,
) -> Reply<Json<Share>> {
    let mut user_id = uuid(&target)?;
    let mut tx = app.db.begin().await.map_err(ApiError::from)?;
    let playlist = Playlist::load(&mut tx, &user, &id, Access::Read)
        .await
        .map_err(missing_playlist)?;
    let can_edit = if playlist.owner_id == user.id {
        // Whoever the owner asks about, Jellyfin answers with the owner.
        user_id.clone_from(&user.id);
        true
    } else if !playlist.can_edit && user_id != user.id {
        return Err(FORBIDDEN.into());
    } else {
        sqlx::query_scalar("SELECT can_edit FROM playlist_users WHERE playlist_id=? AND user_id=?")
            .bind(playlist.id)
            .bind(&user_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(ApiError::from)?
            .ok_or_else(|| crate::not_found("User permissions not found"))?
    };
    tx.commit().await.map_err(ApiError::from)?;
    Ok(Json(Share { user_id, can_edit }))
}

#[derive(Deserialize)]
struct UpdateUser {
    #[serde(rename = "CanEdit", alias = "canEdit")]
    can_edit: Option<bool>,
}

async fn set_user(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path((id, user_id)): Path<(String, String)>,
    Json(update): Json<UpdateUser>,
) -> ApiResult<StatusCode> {
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let playlist = Playlist::load(&mut tx, &user, &id, Access::Owner).await?;
    let can_edit = update.can_edit.unwrap_or(false);
    playlist.share(&mut tx, Share { user_id, can_edit }).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_user(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path((id, target)): Path<(String, String)>,
) -> Reply<StatusCode> {
    let mut tx = app
        .db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(ApiError::from)?;
    let playlist = Playlist::load(&mut tx, &user, &id, Access::Owner)
        .await
        .map_err(missing_playlist)?;
    let result = sqlx::query("DELETE FROM playlist_users WHERE playlist_id=? AND user_id=?")
        .bind(playlist.id)
        .bind(uuid(&target)?)
        .execute(&mut *tx)
        .await
        .map_err(ApiError::from)?;
    if result.rows_affected() == 0 {
        return Err(crate::not_found("User permissions not found"));
    }
    tx.commit().await.map_err(ApiError::from)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(FromRow)]
struct Track {
    #[sqlx(flatten)]
    item: Item,
    entry_id: Option<String>,
}

async fn items(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    query: Options,
) -> Reply<Json<Value>> {
    // Checked before `tracks` so only this route answers with the playlist message.
    let mut db = app.db.acquire().await.map_err(ApiError::from)?;
    Playlist::load(&mut db, &user, &id, Access::Read)
        .await
        .map_err(missing_playlist)?;
    drop(db);
    Ok(tracks(&app, &user, &id, query, false).await?)
}

pub(super) async fn mix_from_item(
    app: &App,
    user: &User,
    id: &str,
    query: Browse,
) -> ApiResult<Json<Value>> {
    let options = Options {
        start: query.start_index,
        image_type_limit: query.image_type_limit,
        image_types: vec![query.enable_image_types],
        fields: query.fields,
        limit: query.limit,
        enable_user_data: if user.unknown {
            Some(false)
        } else {
            query.enable_user_data
        },
        enable_images: query.enable_images,
        ..Default::default()
    };
    tracks(app, user, id, options, true).await
}

async fn instant_mix(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    query: Browse,
) -> ApiResult<Json<Value>> {
    mix_from_item(&app, &user, &id, query).await
}

async fn tracks(
    app: &App,
    user: &User,
    id: &str,
    query: Options,
    mix: bool,
) -> ApiResult<Json<Value>> {
    let mut tx = app.db.begin().await?;
    let playlist = Playlist::load(&mut tx, user, id, Access::Read).await?;
    let (entry_id, filter, order) = if mix {
        (
            "NULL",
            "WHERE entry.kind='Audio' AND entry.id NOT IN (SELECT child FROM extras) AND entry.id IN (
            SELECT item_id FROM playlist_entries WHERE playlist_id=?2
            UNION SELECT candidate.item_id FROM playlist_entries p
            JOIN music_tracks seed ON seed.item_id=p.item_id
            JOIN music_tracks candidate ON candidate.album_id=seed.album_id
            WHERE p.playlist_id=?2 AND seed.item_id NOT IN (SELECT child FROM extras)
            UNION SELECT item_id FROM music_tags WHERE role!='Composer' AND id IN (
                SELECT id FROM music_tags WHERE role!='Composer' AND item_id IN (
                    SELECT item_id FROM playlist_entries WHERE playlist_id=?2
                        AND item_id NOT IN (SELECT child FROM extras)))
            UNION SELECT related.owner FROM playlist_entries seed
            JOIN entries audio ON audio.id=seed.item_id AND audio.kind='Audio'
            JOIN facets f ON f.owner=audio.id AND f.kind IN ('Genre','Tag')
            JOIN facets related ON related.entity_id=f.entity_id AND related.kind=f.kind
            WHERE seed.playlist_id=?2)",
            "ORDER BY random()",
        )
    } else {
        (
            "pe.entry_id",
            "JOIN playlist_entries pe ON pe.item_id=entry.id WHERE pe.playlist_id=?2",
            "ORDER BY pe.ordinal",
        )
    };
    let hidden = user.visible("entry.id", "?5");
    let (metadata, streams) = item_columns(&query.fields);
    let sql = format!(
        "{COLUMNS}coalesce(progress.favorite,0) AS favorite,{extra_columns}{metadata}{streams},{entry_id} AS entry_id
        FROM entries entry JOIN items ON items.id=entry.id
        LEFT JOIN metadata ON metadata.owner=entry.id
        LEFT JOIN progress ON progress.item_id=entry.id AND progress.user_id=?1
        {filter}{hidden} {order} LIMIT ?3 OFFSET ?4",
        extra_columns = super::EXTRA_COLUMNS
    );
    let default = if mix { 100 } else { super::MAX_PAGE };
    let limit = i64::from(query.limit.unwrap_or(default).min(super::MAX_PAGE));
    let mut rows = sqlx::query_as::<_, Track>(sqlx::AssertSqlSafe(sql))
        .bind(&user.id)
        .bind(&playlist.id)
        .bind(limit)
        .bind(query.start)
        .bind(user.visibility())
        .fetch_all(&mut *tx)
        .await?;
    super::music::attach(
        &mut tx,
        user,
        rows.iter_mut().map(|row| &mut row.item),
        false,
    )
    .await?;
    let total = if mix && query.start == 0 && (rows.len() as i64) < limit {
        rows.len() as i64
    } else if mix {
        let hidden = user.visible("entry.id", "?1");
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM entries entry JOIN items ON items.id=entry.id {filter}{hidden}"
        )))
        .bind(user.visibility())
        .bind(&playlist.id)
        .fetch_one(&mut *tx)
        .await?
    } else {
        let hidden = user.visible("item_id", "?2");
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM playlist_entries WHERE playlist_id=?1{hidden}"
        )))
        .bind(&playlist.id)
        .bind(user.visibility())
        .fetch_one(&mut *tx)
        .await?
    };
    tx.commit().await?;
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let mut dto = row.item.dto(app, user, &query.fields)?;
        if let Some(id) = row.entry_id {
            dto["PlaylistItemId"] = json!(id);
        }
        if query.enable_user_data == Some(false) {
            dto.as_object_mut().unwrap().remove("UserData");
        }
        items.push(dto);
    }
    let types = query.image_types.join(",");
    let images = artwork::ImageOptions {
        enabled: query.enable_images != Some(false),
        types: &types,
        limit: query.image_type_limit.map_or(usize::MAX, |n| n as usize),
    };
    for chunk in items.chunks_mut(500) {
        artwork::attach_selected(app, chunk, images).await?;
    }
    for item in &mut items {
        super::dto::project(item, &query.fields);
    }
    Ok(Json(
        json!({"Items":items,"StartIndex":query.start,"TotalRecordCount":total}),
    ))
}

#[derive(FromRow)]
struct Summary {
    #[sqlx(flatten)]
    playlist: Playlist,
    child_count: i64,
    ticks: i64,
    favorite: bool,
    created: i64,
}

impl Summary {
    fn dto(&self, app: &App, user: &User, include_user_data: bool) -> Value {
        let p = &self.playlist;
        let mut dto = json!({"Id":p.id,"Name":p.name,"Type":"Playlist","IsFolder":true,"MediaType":p.media_type,
            "ServerId":app.server_id,"ParentId":FOLDER,"ChannelId":null,"LocationType":"FileSystem",
            "RecursiveItemCount":self.child_count,"CumulativeRunTimeTicks":self.ticks,"Etag":p.id,
            "SortName":p.name.to_lowercase(),"ImageBlurHashes":{},"ChildCount":self.child_count,"RunTimeTicks":self.ticks,
            "DisplayPreferencesId":p.id,"ImageTags":{},"BackdropImageTags":[],
            "CanDelete":user.id==p.owner_id,"CanDownload":false,"PlayAccess":"Full"});
        if let Ok(created) = jiff::Timestamp::from_second(self.created) {
            dto["DateCreated"] = json!(super::dto::date(crate::dates::utc(created)));
            dto["DateLastMediaAdded"] = dto["DateCreated"].clone();
        }
        if include_user_data {
            dto["UserData"] = user_data(&p.id, self.favorite);
        }
        dto
    }
}

fn summary(user: &User, parameter: &str) -> String {
    format!(
        "SELECT visible.*,count(pe.entry_id) child_count,coalesce(sum(i.duration_ticks),0) ticks
    FROM visible LEFT JOIN playlist_entries pe ON pe.playlist_id=visible.id{}
    LEFT JOIN items i ON i.id=pe.item_id GROUP BY visible.id",
        user.visible("pe.item_id", parameter)
    )
}

pub(super) async fn detail(app: &App, user: &User, id: &str) -> ApiResult<Option<Json<Value>>> {
    if !user.sees_folder(FOLDER) {
        return Ok(None);
    }
    let sql = format!(
        "WITH visible AS ({VISIBLE} AND p.id=?2) {}",
        summary(user, "?3")
    );
    let row = sqlx::query_as::<_, Summary>(sqlx::AssertSqlSafe(sql))
        .bind(&user.id)
        .bind(id.replace('-', "").to_ascii_lowercase())
        .bind(user.visibility())
        .fetch_optional(&app.db)
        .await?;
    let Some(row) = row else { return Ok(None) };
    let mut item = [row.dto(app, user, true)];
    crate::providers::attach(app, &mut item).await?;
    let [item] = item;
    Ok(Some(Json(item)))
}

/// Rows of a playlist list with the fields the request asks for.
async fn rows(app: &App, user: &User, query: &Browse, rows: &[Summary]) -> ApiResult<Vec<Value>> {
    let mut items: Vec<_> = rows
        .iter()
        .skip(query.start_index as usize)
        .take(query.limit.unwrap_or(u32::MAX) as usize)
        .map(|row| row.dto(app, user, query.enable_user_data != Some(false)))
        .collect();
    if query.fields == "*" || contains(&query.fields, "Genres") {
        let mut db = app.db.acquire().await?;
        super::hierarchy::playlist_genres(&mut db, user, &mut items).await?;
    }
    artwork::attach_selected(app, &mut items, query.images()).await?;
    for item in &mut items {
        super::dto::project(item, &query.fields);
    }
    Ok(items)
}

/// Other playlists the caller can see, ranked by how many media items they share with `id`, or
/// `None` when `id` is not a playlist the caller can see.
pub(super) async fn similar(
    app: &App,
    user: &User,
    id: &str,
    query: &Browse,
) -> ApiResult<Option<Json<Value>>> {
    if !user.sees_folder(FOLDER) {
        return Ok(None);
    }
    let Ok(id) = uuid(id) else { return Ok(None) };
    let mut tx = app.db.begin().await?;
    let visible: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS({VISIBLE} AND p.id=?2)"
    )))
    .bind(&user.id)
    .bind(&id)
    .fetch_one(&mut *tx)
    .await?;
    if !visible {
        return Ok(None);
    }
    let sql = format!(
        "WITH shared AS (SELECT other.playlist_id id,count(DISTINCT other.item_id) score
            FROM playlist_entries mine JOIN playlist_entries other
            ON other.item_id=mine.item_id AND other.playlist_id<>mine.playlist_id
            WHERE mine.playlist_id=?2{} GROUP BY other.playlist_id),
        visible AS ({VISIBLE} AND p.id IN (SELECT id FROM shared))
        {} ORDER BY (SELECT score FROM shared WHERE shared.id=visible.id) DESC,
            visible.name,visible.id",
        user.visible("mine.item_id", "?3"),
        summary(user, "?3")
    );
    let rows = sqlx::query_as::<_, Summary>(sqlx::AssertSqlSafe(sql))
        .bind(&user.id)
        .bind(&id)
        .bind(user.visibility())
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    let items = self::rows(app, user, query, &rows).await?;
    Ok(Some(Json(
        json!({"Items":items,"TotalRecordCount":rows.len(),"StartIndex":query.start_index}),
    )))
}

pub(super) async fn list(app: &App, user: &User, query: &Browse) -> ApiResult<Json<Value>> {
    if !user.sees_folder(FOLDER) {
        return Ok(Json(
            json!({"Items":[],"TotalRecordCount":0,"StartIndex":query.start_index}),
        ));
    }
    let sort = if contains(&query.sort_by, "DateCreated") {
        "created"
    } else {
        "name"
    };
    let direction = if contains(&query.sort_order, "Descending") {
        "DESC"
    } else {
        "ASC"
    };
    let sql = format!(
        "WITH visible AS ({VISIBLE}) {} ORDER BY visible.{sort} {direction}, visible.id",
        summary(user, "?2")
    );
    let mut rows = sqlx::query_as::<_, Summary>(sqlx::AssertSqlSafe(sql))
        .bind(&user.id)
        .bind(user.visibility())
        .fetch_all(&app.db)
        .await?;
    let term = search_key(&query.search_term);
    let ids = query.ids.replace('-', "");
    let favorite = query.is_favorite.or_else(|| {
        (contains(&query.filters, "IsFavorite") || contains(&query.filters, "IsFavoriteOrLikes"))
            .then_some(true)
    });
    rows.retain(|row| {
        let p = &row.playlist;
        favorite.is_none_or(|wanted| wanted == row.favorite)
            && (term.is_empty() || search_key(&p.name).contains(&term))
            && (ids.is_empty() || contains(&ids, &p.id))
            && (query.media_types.is_empty() || contains(&query.media_types, &p.media_type))
            && !contains(&query.exclude_item_types, "Playlist")
    });
    let found = super::matching(app, user, query, "Playlist").await?;
    let ranks: HashMap<_, _> = found
        .into_iter()
        .enumerate()
        .map(|(rank, id)| (id, rank))
        .collect();
    rows.retain(|row| ranks.contains_key(&row.playlist.id));
    if super::special_order(query) {
        rows.sort_by_key(|row| ranks[&row.playlist.id]);
    }
    let items = self::rows(app, user, query, &rows).await?;
    Ok(Json(
        json!({"Items":items,"TotalRecordCount":rows.len(),"StartIndex":query.start_index}),
    ))
}
