use axum::{
    body::{Body, HttpBody, to_bytes},
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::Response,
};
use flate2::{Compression, write::GzEncoder};
use std::io::Write;

const MIN_COMPRESS_BYTES: u64 = 1024;
const MAX_COMPRESS_BYTES: usize = 8 * 1024 * 1024;

/// Parses `Accept-Encoding` and returns true when `gzip` (or `x-gzip`) is accepted with `q > 0`.
pub fn accepts_gzip(headers: &HeaderMap) -> bool {
    let mut found_gzip = false;
    let mut gzip_allowed = false;
    let mut wildcard_allowed = false;
    for raw in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(value) = raw.to_str() else {
            continue;
        };
        for item in value.split(',') {
            let mut parts = item.split(';');
            let coding = parts.next().unwrap_or_default().trim();
            if coding.is_empty() {
                continue;
            }
            let mut q: f32 = 1.0;
            for param in parts {
                let param = param.trim();
                if let Some(rest) = param
                    .strip_prefix("q=")
                    .or_else(|| param.strip_prefix("Q="))
                    && let Ok(parsed) = rest.trim().parse::<f32>()
                {
                    q = parsed;
                }
            }
            if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
                found_gzip = true;
                if q > 0.0 {
                    gzip_allowed = true;
                }
            } else if coding == "*" && q > 0.0 {
                wildcard_allowed = true;
            }
        }
    }
    if found_gzip {
        gzip_allowed
    } else {
        wildcard_allowed
    }
}

fn is_compressible_type(headers: &HeaderMap) -> bool {
    let Some(ct) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let mime = ct.split(';').next().unwrap_or_default().trim();
    mime.eq_ignore_ascii_case("application/json")
        || mime.eq_ignore_ascii_case("application/javascript")
        || mime.eq_ignore_ascii_case("application/xml")
        || mime.eq_ignore_ascii_case("application/xhtml+xml")
        || mime.eq_ignore_ascii_case("application/manifest+json")
        || mime.eq_ignore_ascii_case("image/svg+xml")
        || mime
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("text/"))
}

fn append_vary_accept_encoding(headers: &mut HeaderMap) {
    let already = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|t| t.trim().eq_ignore_ascii_case("accept-encoding") || t.trim() == "*");
    if !already {
        headers.append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
}

fn weaken_etag(headers: &mut HeaderMap) {
    let Some(val) = headers.get(header::ETAG).and_then(|v| v.to_str().ok()) else {
        return;
    };
    if val.starts_with("W/") || val.starts_with("w/") {
        return;
    }
    if let Ok(weak) = HeaderValue::from_str(&format!("W/{val}")) {
        headers.insert(header::ETAG, weak);
    }
}

/// Transparently gzip-compresses buffered JSON/text/JS/CSS/SVG responses (`>= 1 KiB`)
/// when the client sends `Accept-Encoding: gzip`. Non-gzip clients pay a single header
/// check with zero allocations; streaming media and binary artwork are never touched.
pub async fn gzip(request: Request, next: Next) -> Response {
    if *request.method() == Method::HEAD || !accepts_gzip(request.headers()) {
        return next.run(request).await;
    }

    let response = next.run(request).await;
    let status = response.status();
    if status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
    {
        return response;
    }
    let headers = response.headers();
    if headers.contains_key(header::CONTENT_ENCODING)
        || headers.contains_key(header::CONTENT_RANGE)
        || !is_compressible_type(headers)
    {
        return response;
    }
    let Some(exact_len) = response.body().size_hint().exact() else {
        return response;
    };
    if exact_len < MIN_COMPRESS_BYTES || exact_len as usize > MAX_COMPRESS_BYTES {
        return response;
    }

    let (mut parts, body) = response.into_parts();
    let Ok(raw) = to_bytes(body, MAX_COMPRESS_BYTES).await else {
        return Response::from_parts(parts, Body::empty());
    };
    if (raw.len() as u64) < MIN_COMPRESS_BYTES {
        return Response::from_parts(parts, Body::from(raw));
    }

    let mut encoder = GzEncoder::new(Vec::with_capacity(raw.len() / 4 + 64), Compression::fast());
    if encoder.write_all(&raw).is_err() {
        return Response::from_parts(parts, Body::from(raw));
    }
    let Ok(compressed) = encoder.finish() else {
        return Response::from_parts(parts, Body::from(raw));
    };

    if compressed.len() >= raw.len() {
        return Response::from_parts(parts, Body::from(raw));
    }

    parts
        .headers
        .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    parts
        .headers
        .insert(header::CONTENT_LENGTH, HeaderValue::from(compressed.len()));
    append_vary_accept_encoding(&mut parts.headers);
    weaken_etag(&mut parts.headers);
    Response::from_parts(parts, Body::from(compressed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, middleware, routing::get};
    use flate2::read::GzDecoder;
    use std::io::Read;

    #[test]
    fn accepts_gzip_handles_q_values() {
        let check = |val: &str| {
            let mut h = HeaderMap::new();
            if !val.is_empty() {
                h.insert(header::ACCEPT_ENCODING, HeaderValue::from_str(val).unwrap());
            }
            accepts_gzip(&h)
        };
        assert!(!check(""));
        assert!(!check("br, deflate"));
        assert!(!check("gzip;q=0"));
        assert!(!check("br, gzip;q=0.0, *"));
        assert!(check("gzip"));
        assert!(check("br, gzip, deflate"));
        assert!(check("x-gzip;q=0.5"));
        assert!(check("*"));
    }

    #[tokio::test]
    async fn compresses_large_json_and_skips_small_or_binary() {
        let big_json = format!(
            "{{\"Items\":[{}]}}",
            (0..80)
                .map(|i| format!(
                    "{{\"Id\":\"id-{i:04}\",\"Name\":\"Movie Title {i}\",\"Type\":\"Movie\"}}"
                ))
                .collect::<Vec<_>>()
                .join(",")
        );
        let big_clone = big_json.clone();
        let app = Router::new()
            .route(
                "/big",
                get(move || {
                    let body = big_clone.clone();
                    async move {
                        (
                            [
                                (header::CONTENT_TYPE, "application/json"),
                                (header::ETAG, "\"abc123\""),
                            ],
                            body,
                        )
                    }
                }),
            )
            .route(
                "/small",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        "{\"ok\":true}",
                    )
                }),
            )
            .route(
                "/img",
                get(|| async { ([(header::CONTENT_TYPE, "image/png")], vec![0x42u8; 4096]) }),
            )
            .layer(middleware::from_fn(gzip));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{addr}");

        // 1. Large JSON with Accept-Encoding: gzip -> compressed, valid gunzip, weakened ETag
        let res = client
            .get(format!("{base}/big"))
            .header(header::ACCEPT_ENCODING, "br, gzip, deflate")
            .send()
            .await
            .unwrap();
        assert_eq!(res.headers().get(header::CONTENT_ENCODING).unwrap(), "gzip");
        assert_eq!(res.headers().get(header::ETAG).unwrap(), "W/\"abc123\"");
        assert!(
            res.headers()
                .get(header::VARY)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("Accept-Encoding")
        );
        let compressed = res.bytes().await.unwrap();
        assert!(
            compressed.len() * 4 < big_json.len(),
            "expected >=4x compression, got {} vs {}",
            compressed.len(),
            big_json.len()
        );
        let mut decoded = String::new();
        GzDecoder::new(&compressed[..])
            .read_to_string(&mut decoded)
            .unwrap();
        assert_eq!(decoded, big_json);

        // 2. Large JSON without Accept-Encoding -> uncompressed
        let res = client.get(format!("{base}/big")).send().await.unwrap();
        assert!(res.headers().get(header::CONTENT_ENCODING).is_none());
        let plain = res.bytes().await.unwrap();
        assert_eq!(plain.as_ref(), big_json.as_bytes());

        // 3. Small JSON (< 1 KiB) -> untouched
        let res = client
            .get(format!("{base}/small"))
            .header(header::ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .unwrap();
        assert!(res.headers().get(header::CONTENT_ENCODING).is_none());

        // 4. Binary image/png -> untouched
        let res = client
            .get(format!("{base}/img"))
            .header(header::ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .unwrap();
        assert!(res.headers().get(header::CONTENT_ENCODING).is_none());

        // 5. HEAD request -> untouched
        let res = client
            .head(format!("{base}/big"))
            .header(header::ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .unwrap();
        assert!(res.headers().get(header::CONTENT_ENCODING).is_none());

        server.abort();
    }
}
