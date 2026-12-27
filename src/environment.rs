mod folders;
pub(crate) use folders::{
    MusicOptions, TagOptions, detail, include_members, music_options, push_tracks,
    storage_libraries, views,
};

use crate::{ApiError, ApiResult, App, diagnostics::Admin};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};

pub fn routes() -> Router<App> {
    Router::new()
        .route(
            "/Environment/DefaultDirectoryBrowser",
            get(default_directory),
        )
        .route("/Environment/Drives", get(drives))
        .route("/Environment/DirectoryContents", get(contents))
        .route("/Environment/ParentPath", get(parent))
        .route("/Environment/ValidatePath", post(validate))
        .merge(folders::routes())
}

async fn default_directory(_: Admin) -> Json<Value> {
    // No preferred directory is configured. The media root is listed by /Environment/Drives.
    Json(json!({}))
}

fn entry(path: &Path, directory: bool) -> Value {
    json!({"Path":path,"Name":path.file_name().and_then(|s| s.to_str()).unwrap_or("/"),
        "Type":if directory {"Directory"} else {"File"}})
}

async fn drives(_: Admin, State(app): State<App>) -> Json<Value> {
    Json(json!([entry(&app.root, true)]))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Directory {
    #[serde(alias = "Path")]
    path: PathBuf,
    #[serde(default, alias = "IncludeFiles")]
    include_files: bool,
    #[serde(default, alias = "IncludeDirectories")]
    include_directories: bool,
}

const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);

fn relative<'a>(app: &App, path: &'a Path) -> ApiResult<&'a Path> {
    let suffix = path.strip_prefix(&*app.root).map_err(|_| MISSING)?;
    if suffix
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(MISSING);
    }
    Ok(if suffix.as_os_str().is_empty() {
        Path::new(".")
    } else {
        suffix
    })
}

async fn parent(
    _: Admin,
    State(app): State<App>,
    Query(query): Query<Directory>,
) -> ApiResult<Json<PathBuf>> {
    relative(&app, &query.path)?;
    Ok(Json(
        query
            .path
            .parent()
            .filter(|p| p.starts_with(&*app.root))
            .unwrap_or(&app.root)
            .to_owned(),
    ))
}

async fn contents(
    _: Admin,
    State(app): State<App>,
    Query(query): Query<Directory>,
) -> ApiResult<Json<Vec<Value>>> {
    tokio::task::spawn_blocking(move || {
        let dir = app
            .media_dir
            .read_dir(relative(&app, &query.path)?)
            .map_err(|_| MISSING)?;
        let mut items = Vec::new();
        for child in dir {
            let child = child.map_err(|_| MISSING)?;
            let kind = child.file_type().map_err(|_| MISSING)?;
            if (kind.is_file() && query.include_files)
                || (kind.is_dir() && query.include_directories)
            {
                let path = query.path.join(child.file_name());
                if path.to_str().is_some() {
                    items.push(entry(&path, kind.is_dir()));
                }
            }
        }
        items.sort_by(|a, b| a["Name"].as_str().cmp(&b["Name"].as_str()));
        Ok(Json(items))
    })
    .await
    .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Validation {
    path: PathBuf,
    is_file: Option<bool>,
    #[serde(default)]
    validate_writable: bool,
}

async fn validate(
    _: Admin,
    State(app): State<App>,
    Json(request): Json<Validation>,
) -> ApiResult<StatusCode> {
    let meta = app
        .media_dir
        .metadata(relative(&app, &request.path)?)
        .map_err(|_| MISSING)?;
    if !match request.is_file {
        Some(true) => meta.is_file(),
        Some(false) => meta.is_dir(),
        None => meta.is_file() || meta.is_dir(),
    } {
        return Err(MISSING);
    }
    // The server treats the media mount as read-only.
    if request.validate_writable {
        return Err(ApiError(StatusCode::SERVICE_UNAVAILABLE));
    }
    Ok(StatusCode::NO_CONTENT)
}
