//! What an account did with an item: played, favorite, rating and resume position.
//!
//! Files keep their state in `progress`. Everything else, such as series, people and libraries,
//! keeps its own in `entity_preferences`. As in Jellyfin, marking a container played marks the
//! files in it, and the container then reports what its files add up to.
use crate::{
    ApiError, ApiResult, App,
    auth::User,
    catalog, dates, sessions,
    sessions::{PlaybackInfo, Report},
    versions,
};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Path, Query, State as AppState},
    http::{Method, StatusCode},
    routing::post,
};
use jiff::{Timestamp, civil::DateTime};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::SqliteConnection;

pub fn routes() -> Router<App> {
    let reports = [
        ("/Sessions/Playing", Report::Start),
        ("/Sessions/Playing/Progress", Report::Progress),
        ("/Sessions/Playing/Stopped", Report::Stop),
    ];
    let router = reports
        .into_iter()
        .fold(Router::new(), |router, (path, kind)| {
            router.route(path, post(report).layer(Extension(kind)))
        });
    router
        .route("/Sessions/Playing/Ping", post(ping))
        .route(
            "/PlayingItems/{id}",
            post(obsolete_report).delete(obsolete_report),
        )
        .route("/PlayingItems/{id}/Progress", post(obsolete_report))
        .route("/UserFavoriteItems/{id}", post(favorite).delete(favorite))
        .route("/UserPlayedItems/{id}", post(played).delete(played))
        .route("/UserItems/{id}/UserData", post(update).get(read))
        .route("/UserItems/{id}/Rating", post(rate).delete(rate))
}

/// Changes to one item's stored state. `None` keeps the stored value.
#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Changes {
    rating: Option<f64>,
    likes: Option<bool>,
    is_favorite: Option<bool>,
    played: Option<bool>,
    play_count: Option<i64>,
    playback_position_ticks: Option<i64>,
    last_played_date: Option<String>,
    #[serde(skip)]
    clear_rating: bool,
}

impl Changes {
    async fn save(
        &self,
        db: &mut SqliteConnection,
        user: &str,
        subject: &Subject,
    ) -> ApiResult<()> {
        let (table, key, id) = match subject {
            Subject::File(id) => ("progress", "item_id", id),
            Subject::Container(id) | Subject::Entity(id) => ("entity_preferences", "entity_id", id),
        };
        let rating = self
            .rating
            .or_else(|| self.likes.map(|liked| if liked { 10.0 } else { 1.0 }));
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {table}(user_id,{key},rating,favorite,played,play_count,position,last_played)
             VALUES (?1,?2,?3,coalesce(?4,0),coalesce(?5,0),coalesce(?6,0),coalesce(?7,0),?8)
             ON CONFLICT(user_id,{key}) DO UPDATE SET
                rating=CASE WHEN ?9 THEN ?3 ELSE coalesce(?3,rating) END,
                favorite=coalesce(?4,favorite), played=coalesce(?5,played),
                play_count=coalesce(?6,play_count), position=coalesce(?7,position),
                last_played=coalesce(?8,last_played)"
        )))
        .bind(user)
        .bind(id)
        .bind(rating)
        .bind(self.is_favorite)
        .bind(self.played)
        .bind(self.play_count)
        .bind(self.playback_position_ticks)
        .bind(&self.last_played_date)
        .bind(self.clear_rating)
        .execute(db)
        .await?;
        Ok(())
    }
}

/// Where the state of an item lives.
enum Subject {
    File(String),
    /// Played state belongs to the files inside.
    Container(String),
    Entity(String),
}

impl Subject {
    /// The item `id` when `user` may see it, 404 otherwise.
    async fn find(app: &App, user: &User, id: &str) -> ApiResult<Self> {
        let id = id.replace('-', "").to_ascii_lowercase();
        crate::access::check(&app.db, user.hidden(), &id).await?;
        let (file, container): (bool, bool) = sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM items WHERE id=?1),
                EXISTS(SELECT 1 FROM entries WHERE id=?1)
                OR EXISTS(SELECT 1 FROM collections WHERE id=?1)
                OR EXISTS(SELECT 1 FROM playlists WHERE id=?1)
                OR EXISTS(SELECT 1 FROM music_tracks WHERE album_id=?1)
                OR EXISTS(SELECT 1 FROM music_tags WHERE role IN ('Artist','AlbumArtist') AND id=?1)
                OR EXISTS(SELECT 1 FROM library_files WHERE id=?1 AND kind IN ('Folder','PhotoAlbum'))",
        )
        .bind(&id)
        .fetch_one(&app.db)
        .await?;
        if file {
            return Ok(Self::File(id));
        }
        if user.sees_folder(&id) && catalog::is_library(app, &id).await? {
            return Ok(Self::Container(id));
        }
        let _ = catalog::item_user_data(app, user, &id).await?;
        Ok(if container {
            Self::Container(id)
        } else {
            Self::Entity(id)
        })
    }

    fn id(&self) -> &str {
        match self {
            Self::File(id) | Self::Container(id) | Self::Entity(id) => id,
        }
    }

    /// The files whose played state follows this item, extras and other versions left out.
    async fn files(&self, app: &App, user: &User) -> ApiResult<Vec<String>> {
        let id = match self {
            Self::File(id) => return Ok(vec![id.clone()]),
            Self::Entity(_) => return Ok(Vec::new()),
            Self::Container(id) => id,
        };
        let root = id == catalog::ROOT || *id == *catalog::AGGREGATE;
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT e.id FROM entries e JOIN items i ON i.id=e.id
            LEFT JOIN music_tracks t ON t.item_id=e.id LEFT JOIN entries s ON s.id=e.series_id
            WHERE e.id NOT IN (SELECT alternate FROM video_versions)
              AND e.id NOT IN (SELECT child FROM extras)
              AND (?2 OR e.parent_id=?1 OR e.series_id=?1 OR (?1=?4 AND e.kind='Episode')
                OR t.album_id=?1 OR t.item_id IN (SELECT item_id FROM music_tags WHERE role='AlbumArtist' AND id=?1)
                OR EXISTS(SELECT 1 FROM playlist_entries p WHERE p.playlist_id=?1 AND p.item_id=e.id)
                OR EXISTS(SELECT 1 FROM collection_items c
                    WHERE c.collection_id=?1 AND c.entry_id IN (e.id,e.parent_id,e.series_id))
                OR EXISTS(SELECT 1 FROM library_files f
                    WHERE f.id=?1 AND f.kind IN ('Folder','PhotoAlbum') AND instr(i.path,f.path || '/')=1)
                OR EXISTS(SELECT 1 FROM virtual_folders f JOIN json_each(f.paths) path
                    WHERE f.id=?1 AND f.options->>'Enabled'=1 AND instr(i.path,path.value || '/')=1))
              {}
            ORDER BY t.album_artist, t.album, t.disc, t.track, s.sort_name,
                e.season_number, e.episode_number, e.sort_name, e.id",
            user.visible("e.id", "?3")
        )))
        .bind(id)
        .bind(root)
        .bind(user.visibility())
        .bind(crate::library::TV)
        .fetch_all(&app.db)
        .await?)
    }
}

/// The files an item stands for in a playlist, in playing order. Unlike a played mark, an artist
/// brings the tracks they perform on besides those of their albums, and a music genre its tracks.
pub(crate) async fn files(app: &App, user: &User, id: &str) -> ApiResult<Vec<String>> {
    let subject = Subject::find(app, user, id).await?;
    // A playlist brings its entries in their order, repeated ones too.
    let mut files: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT item_id FROM (
            SELECT item_id,ordinal,NULL album_artist,NULL album,NULL disc,NULL track,NULL title
            FROM playlist_entries WHERE playlist_id=?1
            UNION ALL
            SELECT item_id,NULL,album_artist,album,disc,track,title
            FROM music_tracks WHERE item_id IN (SELECT item_id FROM music_tags WHERE id=?1 AND role!='Composer')
        ) WHERE true{}
        ORDER BY ordinal, album_artist, album, disc, track, title",
        user.visible("item_id", "?2")
    )))
    .bind(subject.id())
    .bind(user.visibility())
    .fetch_all(&app.db)
    .await?;
    if files.is_empty() {
        files = subject.files(app, user).await?;
    }
    Ok(files)
}

/// Stored state of an item that is not a file, laid over the state its files add up to.
pub(crate) async fn overlay(app: &App, user: &User, id: &str, data: &mut Value) -> ApiResult<()> {
    type Row = (Option<f64>, bool, bool, i64, i64, Option<String>);
    let row: Option<Row> = sqlx::query_as(
        "SELECT rating,favorite,played,play_count,position,last_played FROM entity_preferences
         WHERE user_id=? AND entity_id=?",
    )
    .bind(&user.id)
    .bind(id.replace('-', "").to_ascii_lowercase())
    .fetch_optional(&app.db)
    .await?;
    let Some((rating, favorite, played, plays, position, last_played)) = row else {
        return Ok(());
    };
    data["IsFavorite"] = json!(favorite);
    if let Some(rating) = rating {
        data["Rating"] = json!(rating);
        data["Likes"] = json!(rating >= 6.5);
    }
    if played && data.get("UnplayedItemCount").is_none() {
        data["Played"] = json!(true);
    }
    data["PlayCount"] = json!(plays);
    data["PlaybackPositionTicks"] = json!(position);
    if let Some(date) = last_played {
        data["LastPlayedDate"] = json!(date);
        catalog::dto::rewrite(&mut data["LastPlayedDate"]);
    }
    Ok(())
}

async fn answer(app: &App, user: &User, subject: &Subject) -> ApiResult<Json<Value>> {
    sessions::user_data_changed(app, user, subject.id()).await?;
    current(app, user, subject.id()).await
}

async fn current(app: &App, user: &User, id: &str) -> ApiResult<Json<Value>> {
    match catalog::item_user_data(app, user, id).await {
        // Libraries and roots have no state of their own until someone marks them.
        Err(ApiError(StatusCode::NOT_FOUND))
            if user.sees_folder(id) && catalog::is_library(app, id).await? =>
        {
            let mut data = catalog::blank_user_data(id);
            overlay(app, user, id, &mut data).await?;
            Ok(Json(data))
        }
        result => result,
    }
}

async fn read(
    AppState(app): AppState<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let id = id.replace('-', "").to_ascii_lowercase();
    crate::access::check(&app.db, user.hidden(), &id).await?;
    current(&app, &user, &id).await
}

async fn favorite(
    AppState(app): AppState<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    method: Method,
) -> ApiResult<Json<Value>> {
    let changes = Changes {
        is_favorite: Some(method == Method::POST),
        ..Default::default()
    };
    apply(app, user, &id, changes).await
}

#[derive(Deserialize)]
struct Likes {
    #[serde(alias = "Likes")]
    likes: Option<bool>,
}

async fn rate(
    AppState(app): AppState<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(query): Query<Likes>,
    method: Method,
) -> ApiResult<Json<Value>> {
    let changes = Changes {
        likes: query.likes.filter(|_| method == Method::POST),
        clear_rating: true,
        ..Default::default()
    };
    apply(app, user, &id, changes).await
}

async fn update(
    AppState(app): AppState<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Json(changes): Json<Changes>,
) -> ApiResult<Json<Value>> {
    if changes
        .rating
        .is_some_and(|value| !(0.0..=10.0).contains(&value))
    {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    apply(app, user, &id, changes).await
}

async fn apply(app: App, user: User, id: &str, changes: Changes) -> ApiResult<Json<Value>> {
    let subject = Subject::find(&app, &user, id).await?;
    let mut db = app.db.acquire().await?;
    changes.save(&mut db, &user.id, &subject).await?;
    drop(db);
    answer(&app, &user, &subject).await
}

#[derive(Deserialize)]
struct Marking {
    #[serde(rename = "datePlayed", alias = "DatePlayed")]
    date_played: Option<String>,
}

/// `datePlayed`, which older clients write as `yyyyMMddHHmmss`.
fn date_played(text: &str) -> ApiResult<String> {
    let compact = DateTime::strptime("%Y%m%d%H%M%S", text);
    match compact {
        Ok(time) if text.len() == 14 => Ok(dates::rfc3339(dates::from_utc(time))),
        _ => crate::body::date(text).ok_or(ApiError(StatusCode::BAD_REQUEST)),
    }
}

async fn played(
    AppState(app): AppState<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(options): Query<Marking>,
    method: Method,
) -> ApiResult<Json<Value>> {
    let requested = options
        .date_played
        .as_deref()
        .filter(|date| !date.is_empty());
    let requested = requested.map(date_played).transpose()?;
    let subject = Subject::find(&app, &user, &id).await?;
    let files = subject.files(&app, &user).await?;
    let set = method == Method::POST;
    let marked = if let Subject::Entity(id) = &subject {
        json!([id])
    } else {
        // Every version of a video is watched or unwatched together.
        let versions: Vec<String> = sqlx::query_scalar(
            "SELECT alternate FROM video_versions WHERE main IN (SELECT value FROM json_each(?1))
             UNION SELECT main FROM video_versions WHERE alternate IN (SELECT value FROM json_each(?1))
             UNION SELECT other.alternate FROM video_versions one JOIN video_versions other
                ON other.main=one.main WHERE one.alternate IN (SELECT value FROM json_each(?1))
             UNION SELECT value FROM json_each(?1)",
        )
        .bind(json!(files).to_string())
        .fetch_all(&app.db)
        .await?;
        json!(versions)
    };
    let (table, key) = match subject {
        Subject::Entity(_) => ("entity_preferences", "entity_id"),
        _ => ("progress", "item_id"),
    };
    let statement = if set {
        format!(
            "INSERT INTO {table}(user_id,{key},favorite,played,play_count,last_played)
            SELECT ?1,value,0,1,1,coalesce(?3,?4) FROM json_each(?2) WHERE true
            ON CONFLICT(user_id,{key}) DO UPDATE SET position=0, played=1,
                play_count=max(1,play_count + (?3 IS NOT NULL)),
                last_played=coalesce(?3,last_played,?4)"
        )
    } else {
        format!(
            "UPDATE {table} SET position=0, played=0, play_count=0, last_played=NULL
            WHERE user_id=?1 AND {key} IN (SELECT value FROM json_each(?2))"
        )
    };
    let mut query = sqlx::query(sqlx::AssertSqlSafe(statement))
        .bind(&user.id)
        .bind(marked.to_string());
    if set {
        query = query.bind(requested).bind(dates::rfc3339(Timestamp::now()));
    }
    query.execute(&app.db).await?;
    // Announcing a whole library would cost a lookup per file. Clients reload such a view anyway.
    if files.len() <= 200 {
        for file in &files {
            sessions::user_data_changed(&app, &user, file).await?;
        }
    }
    answer(&app, &user, &subject).await
}

async fn ping(AppState(app): AppState<App>, Extension(user): Extension<User>) -> StatusCode {
    sessions::ping(&app, &user);
    StatusCode::NO_CONTENT
}

/// The file a report is about and how it was played before.
#[derive(sqlx::FromRow)]
struct Playback {
    video: bool,
    /// Whether playback can resume: videos other than trailers, samples and theme videos.
    resumable: bool,
    duration: i64,
    position: i64,
    played: bool,
    play_count: i64,
    last_played: Option<String>,
}

/// The thresholds under which a stopped file is not started, or is finished.
#[derive(sqlx::FromRow)]
struct Thresholds {
    low: i64,
    high: i64,
    minimum: i64,
}

impl Playback {
    /// Applies a reported position and says whether the file is finished.
    fn stopped_at(&mut self, position: i64, limits: &Thresholds) -> bool {
        const SECOND: i64 = 10_000_000;
        // A position far past the end still counts as the end.
        let (mut position, duration) = (position.clamp(0, i64::MAX / 100), self.duration);
        let finished = if duration <= 0 {
            true
        } else if position == 0 || position * 100 < duration * limits.low {
            position = 0;
            false
        } else {
            position * 100 > duration * limits.high
                || position >= duration - SECOND
                || duration < limits.minimum
        };
        self.played |= finished;
        self.position = if finished || !self.resumable {
            0
        } else {
            position
        };
        finished
    }
}

/// The obsolete `/PlayingItems` reports, which carry in the query what the body has now.
async fn obsolete_report(
    AppState(app): AppState<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(pairs): Query<Vec<(String, String)>>,
    request: axum::extract::Request,
) -> ApiResult<StatusCode> {
    let kind = if request.method() == Method::DELETE {
        Report::Stop
    } else if request.uri().path().ends_with("/Progress") {
        Report::Progress
    } else {
        Report::Start
    };
    let mut event = json!({"ItemId":id});
    for (key, value) in pairs {
        let value = match key.as_str() {
            "positionTicks" | "audioStreamIndex" | "subtitleStreamIndex" | "volumeLevel" => {
                json!(value.parse::<i64>().ok())
            }
            "canSeek" | "isPaused" | "isMuted" => json!(value == "true"),
            _ => json!(value),
        };
        event[format!("{}{}", key[..1].to_ascii_uppercase(), &key[1..])] = value;
    }
    self::report(
        AppState(app),
        Extension(user),
        Extension(kind),
        event.to_string().into(),
    )
    .await
}

async fn report(
    AppState(app): AppState<App>,
    Extension(user): Extension<User>,
    Extension(kind): Extension<Report>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let event = PlaybackInfo::parse(&body)?;
    if matches!(kind, Report::Stop) && event.position_ticks.is_some_and(|ticks| ticks < 0) {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let id = event.item_id.replace('-', "").to_ascii_lowercase();
    crate::access::check(&app.db, user.hidden(), &id).await?;
    let file = versions::played_version(&app, &id, event.media_source_id.as_deref()).await?;
    crate::access::check(&app.db, user.hidden(), &file).await?;
    let failed = matches!(kind, Report::Stop) && event.failed == Some(true);
    if !failed && (event.position_ticks.is_some() || !matches!(kind, Report::Progress)) {
        save_report(&app, &user, &file, kind, event.position_ticks).await?;
        for id in sessions::additional_users(&app, &user) {
            let Some(account) = User::by_id(&app, &id).await? else {
                continue;
            };
            match crate::access::check(&app.db, account.hidden(), &file).await {
                Ok(()) => save_report(&app, &account, &file, kind, event.position_ticks).await?,
                Err(ApiError(StatusCode::NOT_FOUND)) => continue,
                Err(error) => return Err(error),
            }
        }
        // Jellyfin skips progress reports, which arrive every few seconds.
        if !matches!(kind, Report::Progress) {
            sessions::user_data_changed(&app, &user, &file).await?;
        }
    }
    if matches!(kind, Report::Progress) {
        remember_tracks(&app, &user, &file, &event).await?;
    }
    if let (Report::Stop, Some(encodings), Some(session)) =
        (kind, &app.encoder, event.play_session_id.as_deref())
    {
        encodings.end_session(&user.id, session).await;
    }
    sessions::report(&app, &user, kind, event).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Updates one account's state for `file`. A report about anything else changes nothing.
async fn save_report(
    app: &App,
    account: &User,
    file: &str,
    kind: Report,
    position: Option<i64>,
) -> ApiResult<()> {
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let state: Option<Playback> = sqlx::query_as(
        "SELECT i.kind='Movie' AS video, i.kind='Movie' AND NOT EXISTS(SELECT 1 FROM extras
                WHERE child=i.id AND kind IN ('Sample','ThemeVideo','Trailer')) AS resumable,
            coalesce(i.duration_ticks,0) AS duration, coalesce(p.position,0) AS position,
            coalesce(p.played,0) AS played, coalesce(p.play_count,0) AS play_count, p.last_played
        FROM items i JOIN users u ON u.id=?2 AND NOT u.is_disabled
        LEFT JOIN progress p ON p.item_id=i.id AND p.user_id=u.id WHERE i.id=?1",
    )
    .bind(file)
    .bind(&account.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(mut state) = state else {
        return Ok(());
    };
    let now = dates::rfc3339(Timestamp::now());
    match (kind, position) {
        (Report::Start, _) => {
            state.play_count += 1;
            if !state.played || !state.resumable {
                state.last_played = Some(now);
            }
            state.played |= !state.resumable;
        }
        (_, Some(position)) => {
            let limits: Thresholds = sqlx::query_as(
                "SELECT coalesce(max(value->>'MinResumePct'),?1) AS low,
                    coalesce(max(value->>'MaxResumePct'),?2) AS high,
                    coalesce(max(value->>'MinResumeDurationSeconds') * 10000000,?3) AS minimum
                FROM settings WHERE key='configuration'",
            )
            .bind(crate::configuration::MIN_RESUME_PCT)
            .bind(crate::configuration::MAX_RESUME_PCT)
            .bind(app.min_resume_ticks)
            .fetch_one(&mut *tx)
            .await?;
            if state.stopped_at(position, &limits) || state.position > 0 {
                state.last_played = Some(now);
            }
        }
        (_, None) => {
            state.play_count += 1;
            state.played = true;
            state.position = 0;
            state.last_played = Some(now);
        }
    }
    sqlx::query(
        "INSERT INTO progress(user_id,item_id,position,played,play_count,last_played)
        VALUES (?,?,?,?,?,?) ON CONFLICT(user_id,item_id) DO UPDATE SET position=excluded.position,
            played=excluded.played, play_count=excluded.play_count, last_played=excluded.last_played",
    )
    .bind(&account.id)
    .bind(file)
    .bind(state.position)
    .bind(state.played)
    .bind(state.play_count)
    .bind(&state.last_played)
    .execute(&mut *tx)
    .await?;
    if state.video && state.played && !matches!(kind, Report::Start) {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO progress(user_id,item_id,played)
            SELECT ?1,id,1 FROM (
                SELECT alternate id FROM video_versions WHERE main=?2
                UNION SELECT main FROM video_versions WHERE alternate=?2
                UNION SELECT other.alternate FROM video_versions one JOIN video_versions other
                    ON other.main=one.main WHERE one.alternate=?2
            ) WHERE id<>?2{}
            ON CONFLICT(user_id,item_id) DO UPDATE SET played=1, position=0",
            account.visible("id", "?3")
        )))
        .bind(&account.id)
        .bind(file)
        .bind(account.visibility())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Keeps the audio and subtitle tracks of a video when the account wants them remembered, and
/// forgets them when it does not.
async fn remember_tracks(
    app: &App,
    user: &User,
    file: &str,
    event: &PlaybackInfo,
) -> ApiResult<()> {
    if event.audio_stream_index.is_none() && event.subtitle_stream_index.is_none() {
        return Ok(());
    }
    let config = user.configuration(app).await?;
    let order = crate::streams::StreamOrder::load(&app.db, file).await?;
    let stored = |index: i32| match index {
        -1 => Some(-1),
        _ => order.stored(index as u32).map(|index| index as i32),
    };
    let audio = event
        .audio_stream_index
        .filter(|&index| index >= 0 && config["RememberAudioSelections"] == true)
        .and_then(stored);
    let subtitle = event
        .subtitle_stream_index
        .filter(|&index| index >= -1 && config["RememberSubtitleSelections"] == true)
        .and_then(stored);
    sqlx::query(
        "INSERT INTO track_selections(user_id,item_id,audio,subtitle)
        SELECT ?,id,?,? FROM items WHERE id=? AND kind='Movie'
        ON CONFLICT(user_id,item_id) DO UPDATE SET
            audio=CASE WHEN ?5 THEN excluded.audio ELSE audio END,
            subtitle=CASE WHEN ?6 THEN excluded.subtitle ELSE subtitle END
        WHERE (?5 AND audio IS NOT excluded.audio) OR (?6 AND subtitle IS NOT excluded.subtitle)",
    )
    .bind(&user.id)
    .bind(audio)
    .bind(subtitle)
    .bind(file)
    .bind(event.audio_stream_index.is_some())
    .bind(event.subtitle_stream_index.is_some())
    .execute(&app.db)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_resumes_finishes_or_starts_over() {
        const MINUTE: i64 = 600_000_000;
        let limits = Thresholds {
            low: 5,
            high: 90,
            minimum: 5 * MINUTE,
        };
        let stop = |duration, at, resumable| {
            let mut file = Playback {
                video: true,
                resumable,
                duration,
                position: 0,
                played: false,
                play_count: 0,
                last_played: None,
            };
            let finished = file.stopped_at(at, &limits);
            assert_eq!(finished, file.played);
            (file.position, finished)
        };
        assert_eq!(stop(100 * MINUTE, 4 * MINUTE, true), (0, false));
        assert_eq!(stop(100 * MINUTE, 50 * MINUTE, true), (50 * MINUTE, false));
        assert_eq!(stop(100 * MINUTE, 91 * MINUTE, true), (0, true));
        // A short file that was barely started is not watched, and one past that is.
        assert_eq!(stop(4 * MINUTE, MINUTE / 60, true), (0, false));
        assert_eq!(stop(4 * MINUTE, MINUTE, true), (0, true));
        assert_eq!(stop(100 * MINUTE, 50 * MINUTE, false), (0, false));
        assert_eq!(stop(0, MINUTE, true), (0, true));
    }
}
