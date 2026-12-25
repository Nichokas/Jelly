//! Tests of the coverage accounting. They need the pinned specification at `$JFRS_CONTRACT`.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

use super::contract::{Contract, Key};
use super::{Client, Fake, Headers, Json, Reply, Response};
use crate::json;

/// A private copy of the contract, or None (and a note) without a specification.
fn pinned() -> Option<&'static Contract> {
    let path = std::env::var("JFRS_CONTRACT").ok().filter(|path| !path.is_empty());
    if path.is_none() {
        eprintln!("skipped: set JFRS_CONTRACT to the pinned specification");
    }
    // Cargo runs tests inside the package, and the variable is relative to the repository.
    path.map(|path| &*Box::leak(Box::new(Contract::load(&super::repository().join(Path::new(&path))))))
}

fn key(method: &str, route: &str) -> Key {
    (method.into(), route.into())
}

fn response(status: u16, media_type: &str, body: impl Into<Vec<u8>>) -> Response {
    let headers = Headers(vec![("Content-Type".into(), media_type.into())]);
    Response { status, headers, body: body.into() }
}

fn json_response(body: Json) -> Response {
    response(200, "application/json", body.to_string())
}

fn counts() -> Json {
    json!({"MovieCount": 1, "SeriesCount": 0})
}

fn seen(contract: &Contract) -> Vec<Key> {
    contract.seen().iter().cloned().collect()
}

/// Sends one request to a server that always gives `reply`. Returns the panic message, if any.
fn exchange(
    contract: &'static Contract,
    method: &str,
    path: &str,
    status: u16,
    reply: (u16, &'static str, &'static [u8]),
) -> Option<String> {
    let server = Fake::serve(move |_| Reply::new(reply.0, reply.1, reply.2));
    let client = Client::new(&server.address(), None).with_contract(contract);
    let failure = catch_unwind(AssertUnwindSafe(|| client.call(method, path, status))).err()?;
    Some(failure.downcast_ref::<String>().cloned().unwrap_or_default())
}

#[track_caller]
fn mismatch(contract: &'static Contract, path: &str, reply: (u16, &'static str, &'static [u8])) {
    let message = exchange(contract, "GET", path, 200, reply).expect("the response is rejected");
    assert!(message.starts_with("OpenAPI mismatch: GET "), "{message}");
    assert!(seen(contract).is_empty());
}

#[test]
fn the_most_literal_route_gets_the_credit() {
    let Some(contract) = pinned() else { return };
    for (path, route) in [
        ("/Items/Counts", "/Items/Counts"),
        ("/Artists/AlbumArtists", "/Artists/AlbumArtists"),
        ("/MusicGenres/InstantMix", "/MusicGenres/InstantMix"),
        ("/Items/abc", "/Items/{itemId}"),
    ] {
        assert_eq!(contract.find("GET", path), Some(&key("GET", route)));
    }
    for operation in contract.operations().filter(|(_, route)| !route.contains('{')) {
        assert_eq!(contract.find(&operation.0, &operation.1), Some(operation));
    }
}

#[test]
fn head_and_get_are_separate_operations() {
    let Some(contract) = pinned() else { return };
    let route = "/Items/{itemId}/Images/{imageType}";
    contract.check("HEAD", "/Items/abc/Images/Primary", &response(200, "image/png", "")).unwrap();
    assert_eq!(seen(contract), [key("HEAD", route)]);
    contract.check("GET", "/Items/abc/Images/Primary", &response(200, "image/png", "x")).unwrap();
    assert_eq!(seen(contract), [key("GET", route), key("HEAD", route)]);
    assert!(contract.check("HEAD", "/Users/Me", &response(200, "", "")).is_err());
}

#[test]
fn unofficial_aliases_are_not_credited() {
    let Some(contract) = pinned() else { return };
    for path in ["/Users/u/Items/i", "/Users/u/Items", "/Users/u/Items/i/Intros", "/Items/", "/items/Counts"] {
        assert!(contract.check("GET", path, &json_response(json!({}))).is_err(), "{path}");
    }
    assert!(seen(contract).is_empty());
}

#[test]
fn web_files_are_ignored_but_the_dashboard_operations_are_not() {
    let Some(contract) = pinned() else { return };
    let page = (200, "text/html", b"<html></html>".as_slice());
    assert_eq!(exchange(contract, "GET", "/web/index.html", 200, page), None);
    assert!(seen(contract).is_empty());
    mismatch(contract, "/web/ConfigurationPages", (404, "", b""));
    assert_eq!(exchange(contract, "GET", "/web/ConfigurationPage?name=example", 200, page), None);
    assert_eq!(seen(contract), [key("GET", "/web/ConfigurationPage")]);
}

#[test]
fn queries_do_not_change_the_operation() {
    let Some(contract) = pinned() else { return };
    contract.check("GET", "/Items/Counts?isFavorite=true&ids=a&ids=b&ids=a", &json_response(counts())).unwrap();
    contract.check("GET", "/Items/Counts", &json_response(counts())).unwrap();
    assert_eq!(seen(contract), [key("GET", "/Items/Counts")]);
}

#[test]
fn undeclared_statuses_and_wrong_schemas_are_rejected() {
    let Some(contract) = pinned() else { return };
    assert!(contract.check("GET", "/Items/Counts", &response(204, "", "")).is_err());
    assert!(contract.check("POST", "/Sessions/Logout", &response(200, "", "")).is_err());
    assert!(contract.check("GET", "/Items/Counts", &json_response(json!({"MovieCount": "one"}))).is_err());
    assert!(seen(contract).is_empty());
}

#[test]
fn empty_and_binary_successes_are_credited() {
    let Some(contract) = pinned() else { return };
    assert_eq!(exchange(contract, "POST", "/Sessions/Logout", 204, (204, "", b"")), None);
    let image = (200, "image/png", b"\x89PNG".as_slice());
    assert_eq!(exchange(contract, "GET", "/Items/abc/Images/Primary", 200, image), None);
    assert_eq!(exchange(contract, "HEAD", "/Items/abc/Images/Primary", 200, image), None);
    let route = "/Items/{itemId}/Images/{imageType}";
    assert_eq!(seen(contract), [key("GET", route), key("HEAD", route), key("POST", "/Sessions/Logout")]);
}

#[test]
fn requests_reject_responses_outside_the_contract() {
    let Some(contract) = pinned() else { return };
    // A configuration file has a binary wire schema, and its decoded document is checked too.
    mismatch(contract, "/System/Configuration/network", (200, "application/json", br#"{"EnableRemoteAccess": "yes"}"#));
    mismatch(contract, "/Items/abc/Images/Primary", (200, "text/plain", b"not an image"));
    mismatch(contract, "/Items/Counts", (200, "application/json; charset=utf-8", br#"{"MovieCount": "one"}"#));
    mismatch(contract, "/Items/Counts", (200, "application/json", b""));
    // A missing route is a contract failure, not only an unexpected status.
    mismatch(contract, "/Items/Counts", (404, "text/plain", b"no"));
    mismatch(contract, "/Items/Counts", (405, "text/plain", b"no"));
    mismatch(contract, "/System/Ping", (200, "text/plain; charset=utf-8", b"Jellyfin Server"));
    mismatch(contract, "/System/Ping", (200, "application/json", b"null"));
    mismatch(contract, "/System/Ping", (200, "application/jsonp", br#""Jellyfin Server""#));
}

#[test]
fn the_inventory_lists_what_was_seen() {
    let Some(contract) = pinned() else { return };
    contract.check("GET", "/Items/Counts", &json_response(counts())).unwrap();
    contract.check("HEAD", "/Items/abc/Images/Primary", &response(200, "image/png", "")).unwrap();
    let total = contract.operations().count();
    assert_eq!(contract.summary(), format!("OpenAPI: 2/{total} operations exercised successfully"));
    let inventory = contract.inventory();
    assert_eq!(inventory.lines().count(), total + 1);
    let observed: Vec<_> =
        inventory.lines().filter(|row| row.ends_with("\tyes")).map(|row| row.split('\t').nth(1).unwrap()).collect();
    assert_eq!(observed, ["/Items/Counts", "/Items/{itemId}/Images/{imageType}"]);
}
