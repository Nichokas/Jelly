use crate::{ApiError, ApiResult, stream::open_media_std};
use anyhow::{Context, ensure};
use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{Redirect, Response},
    routing::get,
};
use cap_std::fs::Dir;
use std::{env, io::Read, sync::Arc, time::UNIX_EPOCH};
use tokio::task;
use tokio_util::io::ReaderStream;

const INLINE_WEB_LIMIT: u64 = 512 * 1024;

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

fn etag_matches(values: &[String], etag: &str) -> bool {
    values.iter().any(|v| {
        v.split(',')
            .map(str::trim)
            .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag)
    })
}

async fn index(root: State<Arc<Dir>>, method: Method, headers: HeaderMap) -> ApiResult<Response> {
    asset(root, Path("index.html".to_owned()), method, headers).await
}

async fn asset(
    State(root): State<Arc<Dir>>,
    Path(path): Path<String>,
    method: Method,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let mime = mime_guess::from_path(&path).first_or_octet_stream();
    let is_head = method == Method::HEAD;
    let if_none_match: Vec<String> = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_owned))
        .collect();

    enum Prepared {
        NotModified(String),
        Found {
            etag: String,
            length: u64,
            body: Body,
        },
    }

    let prepared = task::spawn_blocking(move || -> ApiResult<Prepared> {
        let (mut file, length) = open_media_std(&root, &path)?;
        let mtime = file
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let etag = format!("\"{length:x}-{mtime:x}\"");
        if etag_matches(&if_none_match, &etag) {
            return Ok(Prepared::NotModified(etag));
        }
        if is_head {
            return Ok(Prepared::Found {
                etag,
                length,
                body: Body::empty(),
            });
        }
        if length <= INLINE_WEB_LIMIT {
            let mut buf = Vec::with_capacity(length as usize);
            (&mut file)
                .take(length)
                .read_to_end(&mut buf)
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
            if buf.len() as u64 != length {
                return Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR));
            }
            return Ok(Prepared::Found {
                etag,
                length,
                body: Body::from(buf),
            });
        }
        Ok(Prepared::Found {
            etag,
            length,
            body: Body::from_stream(ReaderStream::with_capacity(
                tokio::fs::File::from_std(file),
                112 * 1024,
            )),
        })
    })
    .await
    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;

    match prepared {
        Prepared::NotModified(etag) => Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, "public, no-cache")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .body(Body::empty())
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR)),
        Prepared::Found { etag, length, body } => Response::builder()
            .header(header::CONTENT_TYPE, mime.as_ref())
            .header(header::CONTENT_LENGTH, length)
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, "public, no-cache")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .body(body)
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}
