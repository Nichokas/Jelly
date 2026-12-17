//! Live TV recordings: files the DVR in `livetv/recorder.rs` captured, with the guide data
//! of their program, and completed video files an external recorder placed directly in
//! the recording folder.
use crate::{
    ApiError, ApiResult, App,
    auth::User,
    livetv::{Options, recorder},
    stream,
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
    routing::get,
};
use cap_std::fs::Dir;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::ErrorKind;
use tokio::task;
use uuid::Uuid;

const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);
const FORBIDDEN: ApiError = ApiError(StatusCode::FORBIDDEN);
const UNAVAILABLE: ApiError = ApiError(StatusCode::SERVICE_UNAVAILABLE);
const FOLDER: &str = "6f09a2d8a02047d0a60df58df21239b7";

pub fn routes() -> Router<App> {
    Router::new()
        .route("/LiveTv/Recordings", get(list))
        .route("/LiveTv/Recordings/Folders", get(folders))
        // Jellyfin 12.4 keeps these obsolete operations and always answers with no items.
        .route("/LiveTv/Recordings/Series", get(empty))
        .route("/LiveTv/Recordings/Groups", get(empty))
        .route("/LiveTv/Recordings/{id}", get(detail).delete(remove))
        .route("/LiveTv/LiveRecordings/{id}/stream", get(play))
}

/// The folder IDs for the default, movie and series recording folders.
fn folder_id(key: &str) -> String {
    match key {
        "movies" | "series" => Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!("jelly:recordings:{key}").as_bytes(),
        )
        .simple()
        .to_string(),
        _ => FOLDER.into(),
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Filter {
    #[serde(alias = "UserId")]
    user_id: Option<String>,
    #[serde(alias = "StartIndex")]
    start_index: u32,
    #[serde(alias = "Limit")]
    limit: Option<u32>,
    #[serde(alias = "EnableTotalRecordCount")]
    enable_total_record_count: Option<bool>,
    #[serde(alias = "Status")]
    status: Option<String>,
    #[serde(alias = "ChannelId")]
    channel_id: Option<String>,
    #[serde(alias = "SeriesTimerId")]
    series_timer_id: Option<String>,
    #[serde(alias = "IsInProgress")]
    is_in_progress: Option<bool>,
    #[serde(alias = "IsLibraryItem")]
    is_library_item: Option<bool>,
    #[serde(alias = "IsMovie")]
    is_movie: Option<bool>,
    #[serde(alias = "IsSeries")]
    is_series: Option<bool>,
    #[serde(alias = "IsNews")]
    is_news: Option<bool>,
    #[serde(alias = "IsKids")]
    is_kids: Option<bool>,
    #[serde(alias = "IsSports")]
    is_sports: Option<bool>,
}

fn same_id(a: &str, b: &str) -> bool {
    Uuid::parse_str(a).is_ok_and(|a| Uuid::parse_str(b).is_ok_and(|b| a == b))
}

impl Filter {
    fn check_user(&self, user: &User) -> ApiResult<()> {
        if let Some(id) = &self.user_id
            && !same_id(id, &user.id)
        {
            return Err(MISSING);
        }
        Ok(())
    }

    fn matches_dvr(&self, r: &Dvr) -> bool {
        let in_progress = r.status == "InProgress";
        self.status
            .as_deref()
            .is_none_or(|s| s.eq_ignore_ascii_case(&r.status))
            && self
                .channel_id
                .as_deref()
                .is_none_or(|id| same_id(id, &r.channel_id))
            && self.series_timer_id.as_deref().is_none_or(|id| {
                r.series_timer_id
                    .as_deref()
                    .is_some_and(|series| same_id(id, series))
            })
            && self.is_in_progress.is_none_or(|v| v == in_progress)
            && self.is_library_item != Some(true)
            && [
                (self.is_movie, r.is_movie),
                (self.is_series, r.is_series),
                (self.is_news, r.is_news),
                (self.is_kids, r.is_kids),
                (self.is_sports, r.is_sports),
            ]
            .iter()
            .all(|(wanted, actual)| wanted.is_none_or(|v| v == *actual))
    }

    // Local files have no guide, timer or category metadata.
    fn matches_local(&self) -> bool {
        self.status
            .as_deref()
            .is_none_or(|s| s.eq_ignore_ascii_case("Completed"))
            && self.channel_id.is_none()
            && self.series_timer_id.is_none()
            && self.is_in_progress != Some(true)
            && self.is_library_item != Some(true)
            && [
                self.is_movie,
                self.is_series,
                self.is_news,
                self.is_kids,
                self.is_sports,
            ]
            .iter()
            .all(|wanted| *wanted != Some(true))
    }
}

/// The deletion right for a recording folder: `EnableLiveTvManagement` plus content
/// deletion, from everywhere or from that folder.
fn can_delete(app: &App, user: &User, folder: &str) -> bool {
    user.manages_live_tv(app) && user.can_delete(app, folder)
}

/// A recording the DVR made.
#[derive(sqlx::FromRow)]
struct Dvr {
    id: String,
    timer_id: String,
    series_timer_id: Option<String>,
    program_id: Option<String>,
    channel_id: String,
    channel_name: Option<String>,
    path: String,
    folder: String,
    name: String,
    episode_title: Option<String>,
    overview: Option<String>,
    season: Option<i64>,
    episode: Option<i64>,
    year: Option<i64>,
    rating: Option<String>,
    genres: String,
    is_movie: bool,
    is_series: bool,
    is_news: bool,
    is_kids: bool,
    is_sports: bool,
    is_repeat: bool,
    start_at: i64,
    end_at: i64,
    pre_padding: i64,
    post_padding: i64,
    status: String,
    created_at: i64,
    duration_ticks: Option<i64>,
}

fn iso(seconds: i64) -> String {
    DateTime::from_timestamp(seconds, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn stream_url(id: &str) -> String {
    format!("/LiveTv/LiveRecordings/{id}/stream")
}

impl Dvr {
    fn size(&self, app: &App) -> u64 {
        app.media_dir.metadata(&self.path).map_or(0, |m| m.len())
    }

    fn runtime(&self) -> i64 {
        self.duration_ticks.unwrap_or_else(|| {
            (self.end_at - self.start_at + self.pre_padding + self.post_padding) * 10_000_000
        })
    }

    fn source(&self, app: &App) -> Value {
        let in_progress = self.status == "InProgress";
        let mut source = json!({
            "Id": self.id, "Name": self.title(), "Path": stream_url(&self.id), "Protocol": "Http",
            "Type": "Default", "Container": "ts", "Size": self.size(app), "IsRemote": false,
            "SupportsDirectPlay": true, "SupportsDirectStream": true, "SupportsTranscoding": false,
            "IsInfiniteStream": in_progress, "RequiresOpening": false, "RequiresClosing": false,
            "MediaStreams": [], "MediaAttachments": [], "Formats": [], "RequiredHttpHeaders": {},
        });
        if !in_progress {
            source["RunTimeTicks"] = json!(self.runtime());
        }
        source
    }

    fn title(&self) -> &str {
        match &self.episode_title {
            Some(title) if self.is_series => title,
            _ => &self.name,
        }
    }

    fn dto(&self, app: &App, user: Option<&User>) -> Value {
        let genres: Vec<String> = serde_json::from_str(&self.genres).unwrap_or_default();
        let parent = folder_id(&self.folder);
        let mut dto = json!({
            "Id": self.id, "Name": self.title(), "ServerId": app.server_id, "ParentId": parent,
            "Type": "Recording", "Status": self.status, "IsFolder": false, "MediaType": "Video",
            "CanDelete": user.is_some_and(|user| can_delete(app, user, &parent)), "Container": "ts",
            "ChannelId": self.channel_id, "StartDate": iso(self.start_at),
            "EndDate": iso(self.end_at), "DateCreated": iso(self.created_at),
            "RunTimeTicks": self.runtime(), "TimerId": self.timer_id,
            "Genres": genres, "IsMovie": self.is_movie, "IsSeries": self.is_series,
            "IsNews": self.is_news, "IsKids": self.is_kids, "IsSports": self.is_sports,
            "IsRepeat": self.is_repeat, "ImageTags": {},
            "MediaSources": [self.source(app)],
        });
        let optional = [
            ("ChannelName", self.channel_name.as_ref().map(|v| json!(v))),
            (
                "SeriesTimerId",
                self.series_timer_id.as_ref().map(|v| json!(v)),
            ),
            ("ProgramId", self.program_id.as_ref().map(|v| json!(v))),
            ("Overview", self.overview.as_ref().map(|v| json!(v))),
            (
                "EpisodeTitle",
                self.episode_title.as_ref().map(|v| json!(v)),
            ),
            ("SeriesName", self.is_series.then(|| json!(self.name))),
            ("IndexNumber", self.episode.map(|v| json!(v))),
            ("ParentIndexNumber", self.season.map(|v| json!(v))),
            ("ProductionYear", self.year.map(|v| json!(v))),
            ("OfficialRating", self.rating.as_ref().map(|v| json!(v))),
        ];
        for (key, value) in optional {
            if let Some(value) = value {
                dto[key] = value;
            }
        }
        if self.status == "InProgress" {
            // Jellyfin's formula: elapsed ticks over the padded window.
            let start = (self.start_at - self.pre_padding) as f64;
            let end = (self.end_at + self.post_padding) as f64;
            let now = Utc::now().timestamp() as f64;
            dto["CompletionPercentage"] =
                json!(((now - start) / (end - start) * 100.0).clamp(0.0, 100.0));
        }
        dto
    }
}

async fn dvr_recordings(app: &App) -> ApiResult<Vec<Dvr>> {
    Ok(
        sqlx::query_as("SELECT * FROM livetv_recordings ORDER BY created_at DESC, id")
            .fetch_all(&app.db)
            .await?,
    )
}

async fn dvr_recording(app: &App, id: &str) -> ApiResult<Option<Dvr>> {
    let Ok(id) = Uuid::parse_str(id) else {
        return Ok(None);
    };
    Ok(
        sqlx::query_as("SELECT * FROM livetv_recordings WHERE id = ?")
            .bind(id.simple().to_string())
            .fetch_optional(&app.db)
            .await?,
    )
}

/// A file an external recorder left in the recording folder.
struct Recording {
    id: String,
    filename: String,
    container: String,
    size: u64,
}

impl Recording {
    fn dto(&self, app: &App, user: Option<&User>) -> Value {
        let name = self.filename.rsplit_once('.').unwrap().0;
        json!({
            "Id": self.id,"Name":name,"ServerId":app.server_id,"ParentId":FOLDER,
            "Type":"Recording","Status":"Completed","IsFolder":false,"MediaType":"Video",
            "CanDelete":user.is_some_and(|user| can_delete(app, user, FOLDER)), "Container":self.container,
            "MediaSources":[self.source()]
        })
    }

    fn source(&self) -> Value {
        let name = self.filename.rsplit_once('.').unwrap().0;
        json!({"Id":self.id,"Name":name,"Size":self.size,"Container":self.container,
            "Protocol":"Http","SupportsDirectPlay":true,"SupportsDirectStream":true,
            "SupportsTranscoding":false,"Path":stream_url(&self.id)})
    }
}

/// Opens a media-relative folder without following symlinks.
fn directory(root: &Dir, path: &str) -> ApiResult<Option<Dir>> {
    let mut dir = root.try_clone().map_err(|_| UNAVAILABLE)?;
    for component in path.split('/') {
        let expected = match dir.symlink_metadata(component) {
            Ok(meta) if meta.is_dir() => meta,
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(UNAVAILABLE),
        };
        dir = dir.open_dir(component).map_err(|_| UNAVAILABLE)?;
        stream::check_file(&expected, &dir.dir_metadata().map_err(|_| UNAVAILABLE)?)?;
    }
    Ok(Some(dir))
}

fn inventory(dir: &Dir) -> ApiResult<Vec<Recording>> {
    let mut files = Vec::new();
    for entry in dir.entries().map_err(|_| UNAVAILABLE)? {
        let entry = entry.map_err(|_| UNAVAILABLE)?;
        let Ok(filename) = entry.file_name().into_string() else {
            continue;
        };
        if filename.starts_with('.') || !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let Some((_, ext)) = filename.rsplit_once('.') else {
            continue;
        };
        let container = ext.to_ascii_lowercase();
        if !matches!(container.as_str(), "mp4" | "mkv" | "ts" | "m2ts" | "webm") {
            continue;
        }
        let Ok(meta) = dir.symlink_metadata(&filename) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let id = Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!("jelly:recording:{filename}").as_bytes(),
        );
        files.push(Recording {
            id: id.simple().to_string(),
            filename,
            container,
            size: meta.len(),
        });
    }
    files.sort_unstable_by(|a, b| a.filename.cmp(&b.filename));
    Ok(files)
}

/// The recording folder, which external recordings sit directly in.
async fn default_folder(app: &App) -> ApiResult<String> {
    Ok(Options::load(app).await?.recordings(app))
}

async fn local_files(app: &App) -> ApiResult<Vec<Recording>> {
    let root = app.media_dir.clone();
    let folder = default_folder(app).await?;
    task::spawn_blocking(move || match directory(&root, &folder)? {
        Some(dir) => inventory(&dir),
        None => Ok(Vec::new()),
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

async fn find_local(app: &App, id: &str) -> ApiResult<(Dir, Recording)> {
    let id = Uuid::parse_str(id)
        .map_err(|_| MISSING)?
        .simple()
        .to_string();
    let root = app.media_dir.clone();
    let folder = default_folder(app).await?;
    task::spawn_blocking(move || {
        let dir = directory(&root, &folder)?.ok_or(MISSING)?;
        let record = inventory(&dir)?
            .into_iter()
            .find(|r| r.id == id)
            .ok_or(MISSING)?;
        Ok((dir, record))
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(q): Query<Filter>,
) -> ApiResult<Json<Value>> {
    let viewer = crate::livetv::viewer(&app, &user, q.user_id.as_deref()).await?;
    let mut items: Vec<Value> = dvr_recordings(&app)
        .await?
        .iter()
        .filter(|r| q.matches_dvr(r))
        .map(|r| r.dto(&app, viewer))
        .collect();
    if q.matches_local() {
        items.extend(local_files(&app).await?.iter().map(|r| r.dto(&app, viewer)));
    }
    let total = if q.enable_total_record_count == Some(false) {
        0
    } else {
        items.len()
    };
    let items: Vec<_> = items
        .into_iter()
        .skip(q.start_index as usize)
        .take(q.limit.unwrap_or(500).min(500) as usize)
        .collect();
    Ok(Json(
        json!({"Items":items,"TotalRecordCount":total,"StartIndex":q.start_index}),
    ))
}

async fn empty(
    Extension(user): Extension<User>,
    Query(q): Query<Filter>,
) -> ApiResult<Json<Value>> {
    q.check_user(&user)?;
    Ok(Json(
        json!({"Items":[],"TotalRecordCount":0,"StartIndex":0}),
    ))
}

/// The recording folders that exist, sorted by name as Jellyfin sorts them.
async fn folders(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(q): Query<Filter>,
) -> ApiResult<Json<Value>> {
    q.check_user(&user)?;
    let options = Options::load(&app).await?;
    let candidates = [
        (
            "Recorded Movies",
            "movies",
            Some("movies"),
            options.movies(&app),
        ),
        (
            "Recorded Shows",
            "series",
            Some("tvshows"),
            options.series(&app),
        ),
        (
            "Recordings",
            "default",
            None,
            Some(options.recordings(&app)),
        ),
    ];
    let mut items = Vec::new();
    for (name, key, collection, path) in candidates {
        let Some(path) = path else { continue };
        let root = app.media_dir.clone();
        let exists = task::spawn_blocking(move || directory(&root, &path))
            .await
            .map_err(|_| UNAVAILABLE)??
            .is_some();
        if exists {
            let mut folder = json!({"Id":folder_id(key),"ServerId":app.server_id,"Name":name,
                "Type":"Folder","IsFolder":true,"MediaType":"Unknown"});
            if let Some(collection) = collection {
                folder["CollectionType"] = json!(collection);
            }
            items.push(folder);
        }
    }
    Ok(Json(
        json!({"Items":items,"TotalRecordCount":items.len(),"StartIndex":0}),
    ))
}

async fn detail(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(q): Query<Filter>,
) -> ApiResult<Json<Value>> {
    q.check_user(&user)?;
    if let Some(recording) = dvr_recording(&app, &id).await? {
        return Ok(Json(recording.dto(&app, Some(&user))));
    }
    let (_, recording) = find_local(&app, &id).await?;
    Ok(Json(recording.dto(&app, Some(&user))))
}

/// The media sources `PlaybackInfo` offers for a recording ID.
pub async fn playback_sources(app: &App, user: &User, id: &str) -> ApiResult<Vec<Value>> {
    if !user.watches_live_tv(app) {
        return Err(MISSING);
    }
    if let Some(recording) = dvr_recording(app, id).await? {
        return Ok(vec![recording.source(app)]);
    }
    let (_, recording) = find_local(app, id).await?;
    Ok(vec![recording.source()])
}

/// Streams a recording with byte ranges, so clients can seek. A recording in progress
/// serves what has been written so far.
async fn play(
    State(app): State<App>,
    Path(id): Path<String>,
    method: Method,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let (dir, filename, container) = match dvr_recording(&app, &id).await? {
        Some(recording) => (
            (*app.media_dir).try_clone().map_err(|_| UNAVAILABLE)?,
            recording.path,
            "ts".to_owned(),
        ),
        None => {
            let (dir, recording) = find_local(&app, &id).await?;
            (dir, recording.filename, recording.container)
        }
    };
    let (file, size) = task::spawn_blocking(move || stream::open_media(&dir, &filename))
        .await
        .map_err(|_| UNAVAILABLE)??;
    stream::send_file(
        file,
        size,
        stream::mime(&container),
        &method,
        &headers,
        Response::builder(),
    )
    .await
}

/// Deletes a DVR recording and its NFO, stopping it first if it is still recording. An
/// external file moves to a hidden `.archive-<uuid>` folder instead, so it can be restored.
async fn remove(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    if !user.manages_live_tv(&app) {
        return Err(FORBIDDEN);
    }
    if let Some(recording) = dvr_recording(&app, &id).await? {
        if !can_delete(&app, &user, &folder_id(&recording.folder)) {
            return Err(FORBIDDEN);
        }
        recorder::stop(&recording.timer_id);
        let path = recording.path.clone();
        let files = app.clone();
        task::spawn_blocking(move || recorder::remove_files(&files, &path))
            .await
            .map_err(|_| UNAVAILABLE)?;
        sqlx::query("DELETE FROM livetv_recordings WHERE id = ?")
            .bind(&recording.id)
            .execute(&app.db)
            .await?;
        return Ok(StatusCode::NO_CONTENT);
    }
    let (dir, recording) = find_local(&app, &id).await?;
    if !can_delete(&app, &user, FOLDER) {
        return Err(FORBIDDEN);
    }
    task::spawn_blocking(move || {
        let archive = format!(".archive-{}", Uuid::new_v4().simple());
        dir.create_dir(&archive).map_err(|_| UNAVAILABLE)?;
        let dest = dir.open_dir(archive).map_err(|_| UNAVAILABLE)?;
        dir.rename(&recording.filename, &dest, &recording.filename)
            .map_err(|_| UNAVAILABLE)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}
