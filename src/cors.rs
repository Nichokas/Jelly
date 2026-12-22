//! Cross-origin access for web clients hosted on another origin, such as a Jellyfin Web build
//! served from its own domain.
//!
//! Jellyfin 12.4 allows any origin unless `CorsHosts` lists some. Jelly allows none until the
//! operator lists exact origins in `JFRS_CORS_HOSTS`, separated by commas or spaces, for example
//! `JFRS_CORS_HOSTS=https://web.example.com,http://192.168.1.20:8080`. Wildcards and `null` are
//! rejected at startup. With no origins configured, responses are left exactly as they were.

use anyhow::{Context, bail, ensure};
use axum::{
    extract::Request,
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::OnceLock;

static HOSTS: OnceLock<Vec<String>> = OnceLock::new();

/// Request headers a cross-origin client may send: Jellyfin's authorization and token headers,
/// its legacy client description headers, and the headers players and caches use.
const ALLOWED_HEADERS: &str = "Accept, Accept-Language, Authorization, Cache-Control, \
    Content-Type, If-Match, If-Modified-Since, If-None-Match, If-Range, Pragma, Range, \
    X-Emby-Authorization, X-Emby-Client, X-Emby-Client-Version, X-Emby-Device-Id, \
    X-Emby-Device-Name, X-Emby-Token, X-MediaBrowser-Token, X-Requested-With";

const ALLOWED_METHODS: &str = "GET, HEAD, POST, PUT, PATCH, DELETE";

/// Response headers outside the CORS safelist that clients read: download names, byte ranges
/// for seeking, the encoding, validators, redirects and authentication challenges.
const EXPOSED_HEADERS: &str = "Accept-Ranges, Content-Disposition, Content-Encoding, \
    Content-Length, Content-Range, ETag, Location, Retry-After, WWW-Authenticate";

/// How long a browser may reuse a preflight answer, in seconds.
const MAX_AGE: &str = "600";

const REQUEST_PRIVATE_NETWORK: HeaderName =
    HeaderName::from_static("access-control-request-private-network");
const ALLOW_PRIVATE_NETWORK: HeaderName =
    HeaderName::from_static("access-control-allow-private-network");

/// Reads `JFRS_CORS_HOSTS` once at startup. An invalid entry stops the server.
pub(crate) fn init() -> anyhow::Result<()> {
    let value = match std::env::var_os("JFRS_CORS_HOSTS") {
        Some(value) => value
            .into_string()
            .ok()
            .context("Set JFRS_CORS_HOSTS to ASCII origins")?,
        None => String::new(),
    };
    let hosts = parse(&value)?;
    ensure!(HOSTS.set(hosts).is_ok(), "CORS origins were already set");
    Ok(())
}

/// The origins the operator allowed, normalized as browsers send them in `Origin`.
pub(crate) fn hosts() -> &'static [String] {
    HOSTS.get().map_or(&[], Vec::as_slice)
}

fn parse(value: &str) -> anyhow::Result<Vec<String>> {
    let mut hosts: Vec<String> = Vec::new();
    for entry in value.split([',', ' ', '\t', '\n', '\r']) {
        if entry.is_empty() {
            continue;
        }
        let origin = normalize(entry)
            .with_context(|| format!("JFRS_CORS_HOSTS entry {entry:?} is not a web origin"))?;
        if !hosts.contains(&origin) {
            hosts.push(origin);
        }
    }
    Ok(hosts)
}

/// Serializes `scheme://host[:port]` the way browsers write the `Origin` header: lowercase,
/// without a default port or trailing slash.
fn normalize(entry: &str) -> anyhow::Result<String> {
    ensure!(
        !entry.contains('*'),
        "list exact origins such as https://web.example.com; wildcards are not allowed"
    );
    ensure!(
        entry.is_ascii(),
        "write international domain names in punycode (xn--)"
    );
    let entry = entry.to_ascii_lowercase();
    ensure!(entry != "null", "the null origin is not allowed");
    let entry = entry.strip_suffix('/').unwrap_or(&entry);
    let Some((scheme, authority)) = entry.split_once("://") else {
        bail!("use scheme://host[:port], for example https://web.example.com");
    };
    let default_port = match scheme {
        "http" => 80,
        "https" => 443,
        _ => bail!("use an http or https origin"),
    };
    ensure!(
        !authority.contains(['/', '?', '#', '@', '\\']),
        "use only scheme://host[:port], without a path, query or user name"
    );
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (address, rest) = rest
            .split_once(']')
            .context("close the IPv6 address with ]")?;
        let address: std::net::Ipv6Addr = address.parse().context("use a valid IPv6 address")?;
        let port = match rest {
            "" => None,
            rest => Some(rest.strip_prefix(':').context("put a port after the ]")?),
        };
        (format!("[{address}]"), port)
    } else {
        let (host, port) = match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        };
        ensure!(
            !host.is_empty()
                && !host.starts_with(['.', '-'])
                && host
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-')),
            "use a host name or IP address"
        );
        (host.to_owned(), port)
    };
    let port = match port {
        None => None,
        Some(port) => {
            ensure!(
                !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()),
                "use a numeric port"
            );
            let port: u16 = port.parse().context("use a port from 1 to 65535")?;
            ensure!(port != 0, "use a port from 1 to 65535");
            (port != default_port).then_some(port)
        }
    };
    Ok(match port {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

/// The request's `Origin`, when the operator allowed it.
fn allowed_origin(headers: &HeaderMap) -> Option<HeaderValue> {
    let origin = headers.get(header::ORIGIN)?;
    let text = origin.to_str().ok()?;
    hosts()
        .iter()
        .any(|host| host.eq_ignore_ascii_case(text))
        .then(|| origin.clone())
}

fn add_vary(headers: &mut HeaderMap, name: &'static str) {
    let present = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|token| token == "*" || token.eq_ignore_ascii_case(name));
    if !present {
        headers.append(header::VARY, HeaderValue::from_static(name));
    }
}

fn preflight(origin: HeaderValue, request: &HeaderMap) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(ALLOWED_METHODS),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(ALLOWED_HEADERS),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static(MAX_AGE),
    );
    // Chrome asks before a public page reaches a server on a private network.
    if request
        .get(REQUEST_PRIVATE_NETWORK)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"true"))
    {
        headers.insert(ALLOW_PRIVATE_NETWORK, HeaderValue::from_static("true"));
    }
    for name in [
        "Origin",
        "Access-Control-Request-Method",
        "Access-Control-Request-Headers",
    ] {
        add_vary(headers, name);
    }
    response
}

/// Answers preflights from allowed origins and marks their responses readable. Requests from
/// other origins reach the routes unchanged, so they fail in the browser as before.
pub(crate) async fn handle(request: Request, next: Next) -> Response {
    if hosts().is_empty() {
        return next.run(request).await;
    }
    let origin = allowed_origin(request.headers());
    if let Some(origin) = &origin
        && request.method() == Method::OPTIONS
        && request
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
    {
        return preflight(origin.clone(), request.headers());
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    // Caches must not hand one origin's answer to another, even when this one was refused.
    add_vary(headers, "Origin");
    if let Some(origin) = origin {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static(EXPOSED_HEADERS),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_origins_like_browsers() {
        let hosts = parse(
            " HTTPS://Web.Example.com/, http://192.168.1.20:8080 https://a.test:443 \
             http://[::1]:80,http://[0:0:0:0:0:0:0:1]:8096 https://web.example.com",
        )
        .unwrap();
        assert_eq!(
            hosts,
            [
                "https://web.example.com",
                "http://192.168.1.20:8080",
                "https://a.test",
                "http://[::1]",
                "http://[::1]:8096",
            ]
        );
        assert!(parse("").unwrap().is_empty());
        assert!(parse(" , ").unwrap().is_empty());
    }

    #[test]
    fn rejects_anything_but_exact_origins() {
        for entry in [
            "*",
            "https://*.example.com",
            "null",
            "web.example.com",
            "ftp://web.example.com",
            "https://web.example.com/app",
            "https://web.example.com?x=1",
            "https://user@web.example.com",
            "https://",
            "https://web.example.com:",
            "https://web.example.com:0",
            "https://web.example.com:70000",
            "https://web.example.com:8a",
            "https://[::1",
            "https://[nothost]",
            "https://wéb.example.com",
            "https://web_example.com",
        ] {
            assert!(parse(entry).is_err(), "{entry}");
        }
    }
}
