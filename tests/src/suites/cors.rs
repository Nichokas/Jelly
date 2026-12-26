//! Cross-origin access: off by default, no wildcards, and only for the origins the operator lists.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;
use std::process::Stdio;

use crate::harness::*;
use crate::json;

const ALLOWED: &str = "https://web.example.test";
const LOCAL: &str = "http://127.0.0.1:8080";
const OTHER: &str = "https://evil.example.test";
const ALLOW_ORIGIN: &str = "Access-Control-Allow-Origin";

/// Sends without checking the contract, because preflights are outside it.
fn send(server: &Server, method: &str, path: &str, headers: &[(&str, &str)]) -> Response {
    let client = server.anonymous();
    let request = client.request(method, path);
    headers
        .iter()
        .fold(request, |request, (name, value)| request.header(name, value))
        .send()
        .unwrap_or_else(|error| panic!("{method} {path}: {error}"))
}

/// The lowercase names in every copy of a comma-separated header.
fn names(reply: &Response, header: &str) -> BTreeSet<String> {
    reply.headers.all(header).flat_map(|value| value.split(',')).map(|name| name.trim().to_lowercase()).collect()
}

fn has_all(names: &BTreeSet<String>, expected: &[&str]) -> bool {
    expected.iter().all(|name| names.contains(*name))
}

fn preflight(server: &Server, path: &str, origin: &str, method: &str, extra: &[(&str, &str)]) -> Response {
    let headers = [
        ("Origin", origin),
        ("Access-Control-Request-Method", method),
        ("Access-Control-Request-Headers", "content-type,x-emby-authorization"),
    ];
    send(server, "OPTIONS", path, &[&headers, extra].concat())
}

fn refuses_to_start(launch: &Launch, database: &Path, hosts: &str) {
    let launch = launch.clone().set("JFRS_DB", database).set("JFRS_CORS_HOSTS", hosts);
    let mut process = Process::spawn(launch.command().stdout(Stdio::null()).stderr(Stdio::piped()));
    let status = process.wait(secs(30)).expect("Jelly gives up");
    let mut errors = String::new();
    let mut stderr = process.child.stderr.take().unwrap();
    stderr.read_to_string(&mut errors).unwrap();
    assert!(!status.success() && errors.contains("JFRS_CORS_HOSTS"), "{hosts}: {errors}");
}

pub fn run(directory: &Path) {
    mkdir(directory.join("media"));
    let password = secret();
    let launch = Launch::new(directory, &password);
    for hosts in ["*", "https://*.example.test", "null", "web.example.test", "https://web.example.test/app"] {
        refuses_to_start(&launch, &directory.join("bad.db"), hosts);
    }
    let sign_in = "/Users/AuthenticateByName";
    let public = "/System/Info/Public";

    // Without JFRS_CORS_HOSTS nothing changes: no preflight answer and no CORS headers.
    let server = launch.clone().set("JFRS_CORS_HOSTS", "").start();
    let reply = preflight(&server, sign_in, ALLOWED, "POST", &[]);
    assert_eq!((reply.status, reply.header(ALLOW_ORIGIN)), (405, None));
    let reply = send(&server, "GET", public, &[("Origin", ALLOWED)]);
    assert_eq!((reply.status, reply.header(ALLOW_ORIGIN)), (200, None));
    assert!(!names(&reply, "Vary").contains("origin"));
    server.stop();

    let hosts = " HTTPS://Web.Example.test/, http://127.0.0.1:8080";
    let launch = launch.set("JFRS_CORS_HOSTS", hosts);
    let server = launch.start();
    // A preflight from a listed origin is answered before authentication.
    for path in [sign_in, "/Items", "/web/index.html"] {
        let reply = preflight(&server, path, ALLOWED, "POST", &[]);
        assert_eq!(reply.status, 204, "{path}");
        assert_eq!(reply.header(ALLOW_ORIGIN), Some(ALLOWED));
        assert_eq!(reply.header("Access-Control-Allow-Credentials"), None);
        assert!(has_all(
            &names(&reply, "Access-Control-Allow-Headers"),
            &["authorization", "x-emby-authorization", "x-emby-token", "content-type", "range"]
        ));
        let methods = reply.header("Access-Control-Allow-Methods").unwrap();
        assert!(methods.contains("POST"));
        let age = reply.header("Access-Control-Max-Age").unwrap();
        assert!(age.parse::<i64>().unwrap() > 0);
        assert!(has_all(
            &names(&reply, "Vary"),
            &["origin", "access-control-request-method", "access-control-request-headers"]
        ));
        assert_eq!(reply.header("Access-Control-Allow-Private-Network"), None);
    }
    let private = [("Access-Control-Request-Private-Network", "true")];
    let reply = preflight(&server, "/Items", LOCAL, "GET", &private);
    assert_eq!(reply.status, 204);
    assert_eq!(reply.header("Access-Control-Allow-Private-Network"), Some("true"));
    assert_eq!(reply.header(ALLOW_ORIGIN), Some(LOCAL));

    // Unlisted origins, a different scheme or port, and the null origin get no permission.
    for origin in [
        OTHER,
        "http://web.example.test",
        "https://web.example.test:8443",
        "null",
        "http://127.0.0.1:8081",
        &format!("{ALLOWED}.evil.test"),
    ] {
        let reply = preflight(&server, sign_in, origin, "POST", &[]);
        assert_eq!((reply.status, reply.header(ALLOW_ORIGIN)), (405, None), "{origin}");
        let reply = send(&server, "GET", public, &[("Origin", origin)]);
        assert_eq!((reply.status, reply.header(ALLOW_ORIGIN)), (200, None), "{origin}");
        assert!(names(&reply, "Vary").contains("origin"), "{origin}");
    }

    // Actual responses, including errors and compressed ones, are readable by the listed origin.
    let reply = server
        .anonymous()
        .request("POST", sign_in)
        .header("Origin", ALLOWED)
        .json(json!({"Username": "viewer", "Pw": password}))
        .expect(200);
    assert_eq!(reply.header(ALLOW_ORIGIN), Some(ALLOWED));
    assert!(has_all(
        &names(&reply, "Access-Control-Expose-Headers"),
        &["content-disposition", "content-range", "accept-ranges", "etag", "www-authenticate"]
    ));
    let session = reply.json();
    let token = ("X-Emby-Token", session["AccessToken"].str());
    let config = server.client(token.1).request("GET", "/System/Configuration").header("Origin", ALLOWED).expect(403);
    assert_eq!(config.header(ALLOW_ORIGIN), Some(ALLOWED));
    let get = |path: &str, headers: &[(&str, &str)]| {
        let reply = send(&server, "GET", path, headers);
        (reply.status, reply.header(ALLOW_ORIGIN).map(String::from), names(&reply, "Vary"))
    };
    let listed = Some(ALLOWED.to_string());
    let compressed = [("Origin", ALLOWED), token, ("Accept-Encoding", "gzip")];
    let (status, origin, vary) = get("/Users/Me", &compressed);
    assert_eq!((status, &origin), (200, &listed));
    assert!(has_all(&vary, &["origin", "accept-encoding"]), "{vary:?}");
    let (status, origin, _) = get("/Items", &[("Origin", ALLOWED)]);
    assert_eq!((status, origin), (401, listed));
    let (status, origin, _) = get("/Users/Me", &[("Origin", OTHER), token]);
    assert_eq!((status, origin), (200, None));
    // Same-origin requests without an Origin header are unchanged apart from Vary.
    let (status, origin, _) = get("/Users/Me", &[token]);
    assert_eq!((status, origin), (200, None));
    // An OPTIONS request that is not a preflight still reaches the routes.
    let reply = send(&server, "OPTIONS", "/Items", &[("Origin", ALLOWED)]);
    assert!(reply.status != 204 && reply.header(ALLOW_ORIGIN) == Some(ALLOWED));
    server.stop();

    let server = launch.admin().start();
    let admin = server.login("viewer", &password);
    assert_eq!(admin.get("/System/Configuration")["CorsHosts"], [ALLOWED, LOCAL]);
}
