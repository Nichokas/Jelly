//! How the server binds each declared parameter, as its validation errors show.

use std::collections::{BTreeMap, BTreeSet};

use super::document::{Field, Operation, is_reference, kind};
use super::{Errors, GARBAGE, Lab, UNKNOWN, each};
use crate::harness::{Json, mkdir, quote};
use crate::json;

/// A date that only the older format of `datePlayed` allows.
const COMPACT_DATE: &str = "20200102030405";
/// The lists whose separator no document gives. [`separators`] checks all but the last one. Clients
/// send that one as a comma list, such as `opus,webm|opus,mp3` from Jellyfin Web.
const COMMA_LISTS: [(&str, &str); 3] =
    [("/Collections", "ids"), ("/Library/VirtualFolders", "paths"), ("/Audio/{itemId}/universal", "container")];

/// One row's path and parameters in the notation of the table, and the enums it mentions.
pub struct Fields {
    pub path: String,
    pub parameters: String,
    pub enums: BTreeSet<String>,
}

/// The answers to three requests: with bad values, with empty ones and with none.
struct Answers {
    garbage: Errors,
    empty: Errors,
    missing: Errors,
}

fn query(fields: &[&Field], value: &str) -> String {
    fields.iter().map(|field| format!("{}={}", field.name, quote(value))).collect::<Vec<_>>().join("&")
}

fn ask(lab: &Lab, operation: &Operation) -> Answers {
    let path = operation.fill(|_| GARBAGE.into());
    let body = operation.body.is_some().then_some("{");
    let send = |query: String| lab.errors(&operation.method, &format!("{path}?{query}"), body);
    // A list of numbers throws at a bad member, which hides the other errors.
    let sent: Vec<_> =
        operation.query().filter(|field| !matches!(kind(&field.schema), (kind, true) if kind == "int")).collect();
    if sent.is_empty() && !operation.fields.iter().any(|field| field.in_path) {
        return Answers { garbage: Errors::new(), empty: Errors::new(), missing: Errors::new() };
    }
    let garbage = send(query(&sent, GARBAGE));
    let empty = send(query(&sent, ""));
    // One bad value that may be left out keeps the action from running.
    let spoiler = sent.iter().find(|field| !field.required && garbage.contains_key(&field.name));
    let blocked = operation.fields.iter().any(|field| field.in_path && garbage.contains_key(&field.name));
    let spoiler = spoiler.filter(|_| !blocked && body.is_none());
    let missing = send(spoiler.map_or(String::new(), |field| query(&[field], GARBAGE)));
    Answers { garbage, empty, missing }
}

/// The type behind a value that a document calls text, but that refuses some text.
fn refused_text(lab: &Lab, operation: &Operation, field: &Field) -> &'static str {
    let tries = [("guid", UNKNOWN), ("version", "1.0.0.0")];
    let fits = |value: &str| {
        let path = operation.fill(|other| if other.name == field.name { value } else { GARBAGE }.into());
        let query = if field.in_path { String::new() } else { query(&[field], value) };
        !lab.errors(&operation.method, &format!("{path}?{query}"), None).contains_key(&field.name)
    };
    tries.into_iter().find(|(_, value)| fits(value)).expect("a type that takes one of the values").0
}

/// The declaration of one parameter, or `None` when the server no longer reads it.
fn declare(lab: &Lab, operation: &Operation, field: &Field, answers: &Answers) -> Option<String> {
    let place = format!("{} {} {}", operation.method, operation.path, field.name);
    let (mut kind, list) = kind(&field.schema);
    let refused = answers.garbage.get(&field.name);
    let pattern = field.schema.get("pattern").map_or("", Json::str);
    if list {
        // Lists of ids say "pipe delimited" too, but only commas split them.
        let piped = kind == "string" && field.description.contains("pipe delimited")
            || PIPED.contains(&(&operation.path, &field.name));
        let separator = match () {
            () if refused.is_some() || operation.path == "/Devices" => "*",
            () if piped => "|",
            () => ",",
        };
        if kind == "string" && separator == "," {
            let known = COMMA_LISTS.contains(&(&operation.path, &field.name));
            assert!(known || field.description.contains("comma"), "{place}: unknown separator");
        }
        return Some(format!("{kind}{separator}"));
    }
    if kind == "dictionary" {
        return Some(kind);
    }
    if kind == "string" && pattern.is_empty() {
        if refused.is_some() {
            kind = refused_text(lab, operation, field).into();
        }
    } else if refused.is_none() && !is_reference(&kind) && pattern.is_empty() {
        // `{id}` with a constraint: other text makes it an unknown route.
        let constrained = field.in_path && !operation.retired;
        assert!(constrained || operation.retired, "{place}: {GARBAGE} was accepted");
        if !constrained {
            println!("{place}: dropped, the server ignores it");
            return None;
        }
    }
    if kind == "date" {
        let path = operation.fill(|_| GARBAGE.into());
        let others =
            operation.query().find(|other| other.name != field.name && answers.garbage.contains_key(&other.name));
        let mut text = query(&[field], COMPACT_DATE);
        if let Some(other) = others {
            text += &format!("&{}", query(&[other], GARBAGE));
        }
        if !lab.errors(&operation.method, &format!("{path}?{text}"), None).contains_key(&field.name) {
            kind = "legacydate".into();
        }
    }
    let missing = answers.missing.get(&field.name).map_or("", String::as_str);
    if missing.starts_with("A value for the") {
        kind += "!!";
    } else if field.required || field.in_path || missing.ends_with("field is required.") {
        kind += "!";
    } else if !answers.empty.get(&field.name).is_some_and(|message| message.ends_with("is invalid.")) {
        kind += "?";
    }
    if field.schema.has("maximum") {
        kind += "~size";
    }
    kind += match pattern {
        "" => "",
        pattern if pattern.starts_with("^[a-zA-Z0-9") => "~container",
        pattern if pattern.starts_with("-?[0-9]") => "~level",
        pattern if pattern.contains(r"\S") => "~library",
        other => panic!("{place}: unknown pattern {other}"),
    };
    Some(kind)
}

/// The names in this list hold several values between `|`, although the document does not say so.
const PIPED: [(&str, &str); 1] = [("/LiveTv/Programs", "genres")];

/// Checks the separators that no document gives by what each value does.
fn separators(lab: &Lab) {
    let server = &lab.server;
    let folders = ["one", "two"].map(|name| mkdir(lab.directory.path().join(name)).to_str().unwrap().to_string());
    let query = format!("name=Both&collectionType=movies&paths={}", quote(&folders.join(",")));
    server.post(&format!("/Library/VirtualFolders?{query}"), json!({}));
    let libraries = server.get("/Library/VirtualFolders");
    assert_eq!(libraries.find("Name", "Both")["Locations"].len(), 2, "`paths` is a comma list");

    let devices = |query: &str| lab.send(&server.token, "DELETE", &format!("/Devices?{query}"), None).status;
    for device in ["one", "two"] {
        let header = format!(r#"MediaBrowser Client="Tables", Device="Loopback", DeviceId="{device}", Version="1.0""#);
        let form = json!({"Username": "root", "Pw": "password"}).to_string();
        let headers = [("Authorization", header.as_str()), ("Content-Type", "application/json")];
        let answer = crate::harness::fetch(
            &server.address,
            "POST",
            "/Users/AuthenticateByName",
            &headers,
            Some(form.as_bytes()),
            crate::harness::secs(20),
        );
        assert_eq!(answer.unwrap().status, 200);
    }
    assert_eq!(devices("id=one,two"), 400, "`id` is no comma list");
    assert_eq!(devices("id=one&id=two"), 204, "`id` may be repeated");
}

pub fn observe(lab: &Lab, operations: &[Operation]) -> BTreeMap<String, Fields> {
    separators(lab);
    let rows = each(operations, |operation| {
        let answers = ask(lab, operation);
        let (mut path, mut shown, mut enums) = (operation.path.clone(), Vec::new(), BTreeSet::new());
        for field in &operation.fields {
            let Some(mut kind) = declare(lab, operation, field, &answers) else { continue };
            let plain = kind.trim_end_matches(['?', '!', ',', '|', '*']);
            if is_reference(plain) {
                enums.insert(plain.to_string());
            }
            if field.in_path && kind == "guid!" && !answers.garbage.contains_key(&field.name) {
                path = path.replace(&format!("{{{}}}", field.name), &format!("{{{}:guid}}", field.name));
                kind = "guid".into();
            }
            shown.push(format!("{}{}:{kind}", if field.in_path { "/" } else { "" }, field.name));
        }
        Fields { path, parameters: shown.join(" "), enums }
    });
    operations.iter().map(Operation::key).zip(rows).collect()
}
