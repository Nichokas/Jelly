//! Completed video files placed in the local recordings directory by an external recorder.
use crate::{ApiError, ApiResult, App, auth::User, diagnostics::Admin, stream};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
    routing::get,
};
use cap_std::fs::Dir;
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::ErrorKind;
use tokio::task;
use uuid::Uuid;

const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);
const UNAVAILABLE: ApiError = ApiError(StatusCode::SERVICE_UNAVAILABLE);
const FOLDER: &str = "6f09a2d8a02047d0a60df58df21239b7";

pub fn routes() -> Router<App> {
    Router::new()
        .route("/LiveTv/Recordings", get(list))
        .route("/LiveTv/Recordings/Folders", get(folders))
        .route("/LiveTv/Recordings/{id}", get(detail).delete(archive))
        .route("/LiveTv/LiveRecordings/{id}/stream", get(play))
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
    is_in_progress: bool,
    #[serde(alias = "IsLibraryItem")]
    is_library_item: bool,
    #[serde(alias = "IsMovie")]
    is_movie: bool,
    #[serde(alias = "IsSeries")]
    is_series: bool,
    #[serde(alias = "IsNews")]
    is_news: bool,
    #[serde(alias = "IsKids")]
    is_kids: bool,
    #[serde(alias = "IsSports")]
    is_sports: bool,
}

impl Filter {
    fn check_user(&self, user: &User) -> ApiResult<()> {
        if let Some(id) = &self.user_id
            && !Uuid::parse_str(id).is_ok_and(|u| u.simple().to_string() == user.id)
        {
            return Err(MISSING);
        }
        Ok(())
    }
    // Local files have no guide, timer or category metadata.
    fn matches_local(&self) -> bool {
        self.status
            .as_deref()
            .is_none_or(|s| s.eq_ignore_ascii_case("Completed"))
            && self.channel_id.is_none()
            && self.series_timer_id.is_none()
            && !(self.is_in_progress
                || self.is_library_item
                || self.is_movie
                || self.is_series
                || self.is_news
                || self.is_kids
                || self.is_sports)
    }
}

struct Recording {
    id: String,
    filename: String,
    container: String,
    size: u64,
}

impl Recording {
    fn dto(&self, app: &App, user: &User) -> Value {
        let name = self.filename.rsplit_once('.').unwrap().0;
        json!({
            "Id": self.id,"Name":name,"ServerId":app.server_id,"ParentId":FOLDER,
            "Type":"Recording","Status":"Completed","IsFolder":false,"MediaType":"Video",
            "CanDelete":user.is_admin(app), "Container":self.container,
            "MediaSources":[{"Id":self.id,"Name":name,"Size":self.size,"Container":self.container,
                "Protocol":"Http","SupportsDirectStream":true,"SupportsTranscoding":false,
                "Path":format!("/LiveTv/LiveRecordings/{}/stream",self.id)}]
        })
    }
}

fn directory(root: &Dir) -> ApiResult<Option<Dir>> {
    let mut dir = root.try_clone().map_err(|_| UNAVAILABLE)?;
    for component in [".jelly", "LiveTv", "Recordings"] {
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

async fn find(app: App, id: String) -> ApiResult<(Dir, Recording)> {
    let id = Uuid::parse_str(&id)
        .map_err(|_| MISSING)?
        .simple()
        .to_string();
    task::spawn_blocking(move || {
        let dir = directory(&app.media_dir)?.ok_or(MISSING)?;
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
    q.check_user(&user)?;
    let root = app.media_dir.clone();
    let files = if q.matches_local() {
        task::spawn_blocking(move || match directory(&root)? {
            Some(dir) => inventory(&dir),
            None => Ok(Vec::new()),
        })
        .await
        .map_err(|_| UNAVAILABLE)??
    } else {
        Vec::new()
    };
    let total = if q.enable_total_record_count == Some(false) {
        0
    } else {
        files.len()
    };
    let items: Vec<_> = files
        .iter()
        .skip(q.start_index as usize)
        .take(q.limit.unwrap_or(500).min(500) as usize)
        .map(|r| r.dto(&app, &user))
        .collect();
    Ok(Json(
        json!({"Items":items,"TotalRecordCount":total,"StartIndex":q.start_index}),
    ))
}

async fn folders(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(q): Query<Filter>,
) -> ApiResult<Json<Value>> {
    q.check_user(&user)?;
    let root = app.media_dir.clone();
    let exists = task::spawn_blocking(move || directory(&root))
        .await
        .map_err(|_| UNAVAILABLE)??
        .is_some();
    let mut items = Vec::new();
    if exists {
        items.push(json!({"Id":FOLDER,"ServerId":app.server_id,"Name":"Recordings","Type":"Folder","IsFolder":true,"MediaType":"Unknown"}));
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
    let (_, recording) = find(app.clone(), id).await?;
    Ok(Json(recording.dto(&app, &user)))
}

async fn play(
    State(app): State<App>,
    Path(id): Path<String>,
    method: Method,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let (dir, recording) = find(app, id).await?;
    let (file, size) = task::spawn_blocking(move || stream::open_media(&dir, &recording.filename))
        .await
        .map_err(|_| UNAVAILABLE)??;
    stream::send_file(
        file,
        size,
        stream::mime(&recording.container),
        &method,
        &headers,
        Response::builder(),
    )
    .await
}

async fn archive(
    _: Admin,
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let (dir, recording) = find(app, id).await?;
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
