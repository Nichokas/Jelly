use crate::{ApiError, ApiResult, stream::open_media};
use anyhow::{Context, ensure};
use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::{Method, StatusCode, header},
    response::{Redirect, Response},
    routing::get,
};
use cap_std::fs::Dir;
use std::{env, sync::Arc};
use tokio::task;
use tokio_util::io::ReaderStream;

pub fn routes() -> anyhow::Result<Router> {
    let Some(directory) = env::var_os("JFRS_WEB") else {
        return Ok(Router::new());
    };
    let root = Dir::open_ambient_dir(directory, cap_std::ambient_authority())
        .context("Cannot open JFRS_WEB")?;
    ensure!(
        root.symlink_metadata("index.html")
            .is_ok_and(|metadata| metadata.is_file()),
        "JFRS_WEB must point at a Jellyfin Web distribution containing index.html"
    );
    let redirect = get(|| async { Redirect::temporary("/web/") });
    Ok(Router::new()
        .route("/", redirect.clone())
        .route("/web", redirect)
        .route("/web/", get(index))
        .route("/web/{*path}", get(asset))
        .with_state(Arc::new(root)))
}

async fn index(root: State<Arc<Dir>>, method: Method) -> ApiResult<Response> {
    asset(root, Path("index.html".to_owned()), method).await
}

async fn asset(
    State(root): State<Arc<Dir>>,
    Path(path): Path<String>,
    method: Method,
) -> ApiResult<Response> {
    let mime = mime_guess::from_path(&path).first_or_octet_stream();
    let (file, length) = task::spawn_blocking(move || open_media(&root, &path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from_stream(ReaderStream::new(file))
    };
    Response::builder()
        .header(header::CONTENT_TYPE, mime.as_ref())
        .header(header::CONTENT_LENGTH, length)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(body)
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
}
