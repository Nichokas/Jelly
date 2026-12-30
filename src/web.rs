use crate::{
    ApiError, ApiResult, App,
    stream::{open_media_file, send_file},
};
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
use jiff::{Timestamp, fmt::rfc2822};
use std::{
    env,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{fs::File, task};

pub fn routes() -> anyhow::Result<Router<App>> {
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
    let redirect = get(|State(app): State<App>| async move {
        Redirect::temporary(&format!("{}/web/", app.base_url))
    });
    Ok(Router::new()
        .route("/web/", get(index))
        .route("/web/{*path}", get(asset))
        .with_state(Arc::new(root))
        .route("/", redirect.clone())
        .route("/web", redirect))
}

async fn index(root: State<Arc<Dir>>, method: Method, headers: HeaderMap) -> ApiResult<Response> {
    asset(root, Path("index.html".to_owned()), method, headers).await
}

/// Serves a Jellyfin Web file with the validators and conditional answers of
/// ASP.NET Core's static file middleware, which Jellyfin 12.4 uses.
async fn asset(
    State(root): State<Arc<Dir>>,
    Path(path): Path<String>,
    method: Method,
    mut headers: HeaderMap,
) -> ApiResult<Response> {
    let mime = mime_guess::from_path(&path).first_or_octet_stream();
    let no_cache = path == "index.html";
    let (file, length) = task::spawn_blocking(move || open_media_file(&root, &path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    let modified = file
        .metadata()
        .and_then(|metadata| metadata.modified())
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    let validators = Validators::new(modified, length);
    let mut response = Response::builder()
        .header(header::ETAG, &validators.etag)
        .header(header::LAST_MODIFIED, validators.last_modified())
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if no_cache {
        response = response.header(header::CACHE_CONTROL, "no-cache");
    }
    match validators.precondition(&headers) {
        // `send_file` adds Content-Type, Accept-Ranges and the range handling.
        Precondition::Process => {
            if headers.contains_key(header::RANGE)
                && let Some(value) = headers.get(header::IF_RANGE).and_then(|v| v.to_str().ok())
                && !validators.allows_range(value.trim())
            {
                headers.remove(header::RANGE);
            }
            send_file(
                File::from_std(file),
                length,
                mime.as_ref(),
                &method,
                &headers,
                response,
            )
            .await
        }
        Precondition::NotModified => response
            .header(header::CONTENT_TYPE, mime.as_ref())
            .header(header::ACCEPT_RANGES, "bytes")
            .status(StatusCode::NOT_MODIFIED)
            .body(Body::empty())
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR)),
        Precondition::Failed => Err(ApiError(StatusCode::PRECONDITION_FAILED)),
    }
}

/// The result of evaluating conditional request headers, ordered like ASP.NET's
/// `PreconditionState` so the strictest answer wins when several headers apply.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Precondition {
    NotModified,
    Process,
    Failed,
}

/// A date from a conditional request header, in seconds since the Unix epoch.
fn http_date(value: &str) -> Option<i64> {
    let date = rfc2822::DateTimeParser::new().parse_timestamp(value).ok()?;
    Some(date.as_second())
}

pub(crate) struct Validators {
    /// Modification time in whole seconds since the Unix epoch.
    seconds: i64,
    /// Empty for media files, which Jellyfin identifies by date only.
    etag: String,
}

impl Validators {
    /// ASP.NET truncates the modification time to seconds and builds the strong
    /// `ETag` from its Windows file time XOR the length, in hexadecimal.
    fn new(modified: SystemTime, length: u64) -> Self {
        let seconds = match modified.duration_since(UNIX_EPOCH) {
            Ok(after) => after.as_secs() as i64,
            Err(before) => -(before.duration().as_secs_f64().ceil() as i64),
        };
        let file_time = (seconds + 11_644_473_600) * 10_000_000;
        let etag = format!("\"{:x}\"", file_time ^ length as i64);
        Self { seconds, etag }
    }

    pub(crate) fn dated(modified: SystemTime) -> Self {
        Self {
            etag: String::new(),
            ..Self::new(modified, 0)
        }
    }

    pub(crate) fn last_modified(&self) -> String {
        crate::dates::utc(crate::dates::from_seconds(self.seconds))
            .strftime("%a, %d %b %Y %H:%M:%S GMT")
            .to_string()
    }

    pub(crate) fn allows_range(&self, value: &str) -> bool {
        if value.starts_with('"') || value.starts_with("W/") {
            return self.etag.is_empty() || value == self.etag;
        }
        // Jellyfin ignores an unparseable date and accepts dates after the file's mtime.
        http_date(value).is_none_or(|date| date >= self.seconds)
    }

    pub(crate) fn precondition(&self, headers: &HeaderMap) -> Precondition {
        let tags = |name| {
            let values = headers
                .get_all(name)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .flat_map(|value| value.split(','))
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
                .collect::<Vec<_>>();
            (!values.is_empty() && !self.etag.is_empty()).then_some(values)
        };
        let matches = |tag: &&str| *tag == "*" || *tag == self.etag;
        let date = |name| {
            let value = headers.get(name)?.to_str().ok()?;
            let date = http_date(value)?;
            (date <= Timestamp::now().as_second()).then_some(date)
        };
        let if_match = tags(header::IF_MATCH).map(|tags| {
            if tags.iter().any(matches) {
                Precondition::Process
            } else {
                Precondition::Failed
            }
        });
        let if_none_match = tags(header::IF_NONE_MATCH).map(|tags| {
            if tags.iter().any(matches) {
                Precondition::NotModified
            } else {
                Precondition::Process
            }
        });
        let if_modified_since = date(header::IF_MODIFIED_SINCE).map(|date| {
            if date < self.seconds {
                Precondition::Process
            } else {
                Precondition::NotModified
            }
        });
        let if_unmodified_since = date(header::IF_UNMODIFIED_SINCE).map(|date| {
            if date >= self.seconds {
                Precondition::Process
            } else {
                Precondition::Failed
            }
        });
        [
            if_match,
            if_none_match,
            if_modified_since,
            if_unmodified_since,
        ]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(Precondition::Process)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use std::time::Duration;

    fn validators() -> Validators {
        // A file measured on Jellyfin 12.4: 3548 bytes, mtime 1797527686.
        Validators::new(UNIX_EPOCH + Duration::from_millis(1_797_527_686_900), 3548)
    }

    fn check(pairs: &[(header::HeaderName, &str)]) -> Precondition {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(name, HeaderValue::from_str(value).unwrap());
        }
        validators().precondition(&headers)
    }

    #[tokio::test]
    async fn asset_headers_appear_once_and_revalidate() {
        let directory = std::env::temp_dir().join(format!("jelly-web-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("app.js"), "let a = 1;").unwrap();
        let root =
            Arc::new(Dir::open_ambient_dir(&directory, cap_std::ambient_authority()).unwrap());
        let get = |headers: HeaderMap| {
            asset(
                State(root.clone()),
                Path("app.js".to_owned()),
                Method::GET,
                headers,
            )
        };
        let response = get(HeaderMap::new()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        for name in [header::CONTENT_TYPE, header::ACCEPT_RANGES, header::ETAG] {
            assert_eq!(
                response.headers().get_all(&name).iter().count(),
                1,
                "{name}"
            );
        }
        assert!(!response.headers().contains_key(header::CACHE_CONTROL));
        let etag = response.headers()[header::ETAG].to_str().unwrap();
        let modified = response.headers()[header::LAST_MODIFIED].to_str().unwrap();
        let weak = format!("W/{etag}");
        for (validator, partial) in [
            (etag, true),
            (&weak, false),
            ("\"stale\"", false),
            (modified, true),
            ("Thu, 01 Jan 1970 00:00:00 GMT", false),
            ("invalid", true),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::RANGE, HeaderValue::from_static("bytes=0-2"));
            headers.insert(header::IF_RANGE, HeaderValue::from_str(validator).unwrap());
            let result = get(headers).await.unwrap();
            let (status, expected) = if partial {
                (StatusCode::PARTIAL_CONTENT, "let")
            } else {
                (StatusCode::OK, "let a = 1;")
            };
            assert_eq!(result.status(), status, "{validator}");
            assert_eq!(
                result.headers().contains_key(header::CONTENT_RANGE),
                partial
            );
            assert_eq!(
                axum::body::to_bytes(result.into_body(), 10).await.unwrap(),
                expected
            );
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            header::IF_NONE_MATCH,
            response.headers()[header::ETAG].clone(),
        );
        let response = get(headers).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "text/javascript");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn validators_match_jellyfin() {
        let validators = validators();
        assert_eq!(validators.etag, "\"1dd8e4a1d394adc\"");
        assert_eq!(validators.last_modified(), "Thu, 17 Dec 2026 17:14:46 GMT");
    }

    #[test]
    fn conditional_requests_follow_aspnet() {
        use Precondition::*;
        let etag = "\"1dd8e4a1d394adc\"";
        let date = "Thu, 17 Dec 2026 17:14:46 GMT";
        let earlier = "Thu, 17 Dec 2026 17:14:45 GMT";
        assert_eq!(check(&[]), Process);
        assert_eq!(check(&[(header::IF_NONE_MATCH, etag)]), NotModified);
        assert_eq!(check(&[(header::IF_NONE_MATCH, "*")]), NotModified);
        let list = format!("\"a\", {etag}");
        assert_eq!(check(&[(header::IF_NONE_MATCH, &list)]), NotModified);
        let weak = format!("W/{etag}");
        assert_eq!(check(&[(header::IF_NONE_MATCH, &weak)]), Process);
        assert_eq!(check(&[(header::IF_MODIFIED_SINCE, date)]), NotModified);
        assert_eq!(check(&[(header::IF_MODIFIED_SINCE, earlier)]), Process);
        assert_eq!(
            check(&[
                (header::IF_NONE_MATCH, "\"zz\""),
                (header::IF_MODIFIED_SINCE, date)
            ]),
            Process
        );
        assert_eq!(check(&[(header::IF_MATCH, "\"zz\"")]), Failed);
        assert_eq!(check(&[(header::IF_UNMODIFIED_SINCE, earlier)]), Failed);
    }
}
