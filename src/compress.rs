//! Response compression with the rules of ASP.NET Core's `ResponseCompression`
//! middleware, which Jellyfin 12.4 enables with default options.
//!
//! Jellyfin also offers Brotli and prefers it. Jelly only has gzip, so it picks
//! between gzip and identity the way ASP.NET does with a single gzip provider.

use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::Response,
};
use flate2::{Compression, write::GzEncoder};
use futures_util::{StreamExt, stream};
use std::io::{self, Write};

/// `ResponseCompressionDefaults.MimeTypes`.
const MIME_TYPES: [&str; 10] = [
    "text/plain",
    "text/css",
    "application/javascript",
    "text/javascript",
    "text/html",
    "application/xml",
    "text/xml",
    "application/json",
    "text/json",
    "application/wasm",
];

/// A wildcard supplies gzip's quality only if the client never named gzip.
/// On equal positive quality gzip beats identity.
fn prefers_gzip(value: &str) -> bool {
    let mut gzip: Option<f64> = None;
    let mut wildcard: Option<f64> = None;
    let mut identity: Option<f64> = None;
    for item in value.split(',') {
        let mut parts = item.split(';');
        let coding = parts.next().unwrap_or_default().trim();
        if coding.is_empty() {
            continue;
        }
        let mut quality = 1.0;
        for parameter in parts {
            let Some((name, value)) = parameter.split_once('=') else {
                return false;
            };
            if name.trim().eq_ignore_ascii_case("q") {
                match value.trim().parse::<f64>() {
                    Ok(q) if (0.0..=1.0).contains(&q) => quality = q,
                    _ => return false,
                }
            }
        }
        let preference = if coding.eq_ignore_ascii_case("gzip") {
            &mut gzip
        } else if coding == "*" {
            &mut wildcard
        } else if coding.eq_ignore_ascii_case("identity") {
            &mut identity
        } else {
            continue;
        };
        *preference = Some(preference.map_or(quality, |q| q.max(quality)));
    }
    gzip.or(wildcard)
        .is_some_and(|g| g > 0.0 && identity.is_none_or(|i| g >= i))
}

fn compressible(headers: &HeaderMap) -> bool {
    !headers.contains_key(header::CONTENT_RANGE)
        && !headers.contains_key(header::CONTENT_ENCODING)
        && headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.split(';').next().unwrap_or_default().trim())
            .is_some_and(|mime| MIME_TYPES.iter().any(|m| m.eq_ignore_ascii_case(mime)))
}

/// Gzips JSON, text, script and style responses for clients that ask for it.
/// Like Jellyfin, the compressed body is chunked and keeps its strong `ETag`.
pub async fn gzip(request: Request, next: Next) -> Response {
    let accept = request
        .headers()
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect::<Vec<_>>()
        .join(",");
    let head = request.method() == Method::HEAD;
    let mut response = next.run(request).await;
    let status = response.status();
    if accept.trim().is_empty()
        || status.is_informational()
        || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED)
        || !compressible(response.headers())
    {
        return response;
    }
    let headers = response.headers_mut();
    if !headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case("accept-encoding"))
    {
        headers.append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    if !prefers_gzip(&accept) {
        return response;
    }
    headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    headers.remove(header::CONTENT_LENGTH);
    let (parts, body) = response.into_parts();
    if head {
        return Response::from_parts(parts, Body::empty());
    }
    let encoder = GzEncoder::new(Vec::new(), Compression::fast());
    let chunks = stream::unfold(
        Some((body.into_data_stream(), encoder)),
        |state| async move {
            let (mut data, mut encoder) = state?;
            loop {
                let chunk = match data.next().await {
                    Some(Ok(chunk)) => chunk,
                    Some(Err(error)) => return Some((Err(io::Error::other(error)), None)),
                    None => return Some((encoder.finish().map(Bytes::from), None)),
                };
                if let Err(error) = encoder.write_all(&chunk) {
                    return Some((Err(error), None));
                }
                let output = std::mem::take(encoder.get_mut());
                if !output.is_empty() {
                    return Some((Ok(Bytes::from(output)), Some((data, encoder))));
                }
            }
        },
    );
    Response::from_parts(parts, Body::from_stream(chunks))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, middleware, routing::get};
    use flate2::read::GzDecoder;
    use std::io::Read;
    use tower_service::Service;

    #[test]
    fn negotiation_respects_explicit_encoding_preferences() {
        for (value, expected) in [
            ("gzip", true),
            ("gzip, deflate, br", true),
            ("br", false),
            ("*", true),
            ("GZIP;q=0.5", true),
            ("gzip;q=0", false),
            ("gzip;q=0, *", false),
            ("*, GZIP;q=0", false),
            ("gzip;q=0.3, *, identity;q=0.6", false),
            ("*;q=0, gzip", true),
            ("identity", false),
            ("gzip;q=0.5, identity", false),
            ("gzip, identity", true),
            ("x-gzip", false),
            ("gzip;q=abc", false),
            ("gzip;q=2", false),
        ] {
            assert_eq!(prefers_gzip(value), expected, "{value}");
        }
    }

    async fn call(path: &str, method: Method, accept: Option<&str>) -> Response {
        let mut app = Router::new()
            .route(
                "/json",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
                        "{\"a\":1}",
                    )
                }),
            )
            .route(
                "/svg",
                get(|| async { ([(header::CONTENT_TYPE, "image/svg+xml")], "<svg/>") }),
            )
            .route(
                "/range",
                get(|| async {
                    (
                        StatusCode::PARTIAL_CONTENT,
                        [
                            (header::CONTENT_TYPE, "text/plain"),
                            (header::CONTENT_RANGE, "bytes 0-1/4"),
                        ],
                        "ab",
                    )
                }),
            )
            .layer(middleware::from_fn(gzip));
        let mut request = Request::builder().method(method).uri(path);
        if let Some(accept) = accept {
            request = request.header(header::ACCEPT_ENCODING, accept);
        }
        app.call(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn body(response: Response) -> Vec<u8> {
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    #[tokio::test]
    async fn compresses_small_json_and_keeps_it_decodable() {
        let response = call("/json", Method::GET, Some("gzip, deflate, br")).await;
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(response.headers()[header::VARY], "Accept-Encoding");
        assert!(!response.headers().contains_key(header::CONTENT_LENGTH));
        let mut text = String::new();
        GzDecoder::new(&body(response).await[..])
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "{\"a\":1}");
    }

    #[tokio::test]
    async fn varies_without_compressing_when_gzip_is_refused() {
        let response = call("/json", Method::GET, Some("gzip;q=0, *")).await;
        assert!(!response.headers().contains_key(header::CONTENT_ENCODING));
        assert_eq!(response.headers()[header::VARY], "Accept-Encoding");
        assert_eq!(body(response).await, b"{\"a\":1}");
    }

    #[tokio::test]
    async fn leaves_other_responses_alone() {
        for (path, accept) in [
            ("/json", None),
            ("/svg", Some("gzip")),
            ("/range", Some("gzip")),
        ] {
            let response = call(path, Method::GET, accept).await;
            assert!(!response.headers().contains_key(header::CONTENT_ENCODING));
            assert!(!response.headers().contains_key(header::VARY), "{path}");
        }
    }

    #[tokio::test]
    async fn head_reports_the_encoding_without_a_body() {
        let response = call("/json", Method::HEAD, Some("gzip")).await;
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
        assert!(body(response).await.is_empty());
    }
}
