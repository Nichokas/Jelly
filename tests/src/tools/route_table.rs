//! Rebuilds `docs/routes.tsv` and `docs/enums.tsv`: what Jellyfin 12.4 declares about every route.
//!
//! The OpenAPI document leaves out the obsolete routes, the authorization policies, the numbers behind
//! enum names and which values may be null. This reads them from the attributes and signatures of the
//! decompiled controllers (ilspycmd, one directory per assembly).
//!
//!     cargo e2e route-table /path/to/decompiled
//!
//! Columns of docs/routes.tsv:
//!   method, path
//!   policy      the policies a request must pass, `default` for any account, `-` for no sign-in
//!   account     `account` when the action acts for the account in `userId`
//!   body        `json` when a body is required, `json?` when it may be empty, else `-`
//!   parameters  `name:type` in declared order, with a path parameter written `/name:type`
//!
//! Types: bool int long float double guid date legacydate string dictionary version, or an enum name.
//! `a,` is a comma list of a, `a|` a pipe list and `a*` a repeated parameter. Then `?` marks a value
//! that may be null, `!` a required one, and `~container`, `~level`, `~library` or `~size` a rule to
//! match.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use regex::Regex;
use walkdir::WalkDir;

use crate::harness::{listdir, read_text, repository, write};

/// These manage accounts and devices for the caller, who names the account they change.
const CALLER_ONLY: [&str; 4] = ["User", "Image", "QuickConnect", "Devices"];
/// Declared outside the decompiled assemblies.
const LOG_LEVEL: &str = "Trace=0,Debug=1,Information=2,Warning=3,Error=4,Critical=5,None=6";
const ACTION: &str =
    r"(?s)((?:\n\t\[[^\n]+\])*)\n\tp\w+ (?:static )?(?:async )?[^\n(]+? (\w+)\(([^\n]*)\)\n\t\{\n(.*?)\n\t\}";

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap()
}

/// The table's name for a C# type that is no enum.
fn scalar(declared: &str) -> Option<&'static str> {
    Some(match declared {
        "bool" => "bool",
        "int" => "int",
        "long" => "long",
        "float" => "float",
        "double" => "double",
        "Guid" => "guid",
        "DateTime" => "date",
        "string" => "string",
        "Dictionary<string, string>" => "dictionary",
        "Version" => "version",
        _ => return None,
    })
}

/// Splits at the commas outside brackets and strings.
fn split(text: &str) -> Vec<&str> {
    let (mut parts, mut depth, mut quoted, mut start) = (Vec::new(), 0, false, 0);
    for (at, character) in text.char_indices() {
        match character {
            '"' => quoted = !quoted,
            _ if quoted => {}
            '(' | '[' | '<' | '{' => depth += 1,
            ')' | ']' | '>' | '}' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(text[start..at].trim());
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.extend(Some(text[start..].trim()).filter(|part| !part.is_empty()));
    parts
}

/// The leading `[Attributes]` of a parameter and what follows them.
fn attributes(mut text: &str) -> (String, &str) {
    let mut found = Vec::new();
    while text.starts_with('[') {
        let (mut depth, mut quoted, mut previous) = (0, false, ' ');
        let end = text.char_indices().find(|(_, character)| {
            match character {
                '"' if previous != '\\' => quoted = !quoted,
                '[' if !quoted => depth += 1,
                ']' if !quoted => depth -= 1,
                _ => {}
            }
            previous = *character;
            depth == 0
        });
        let (end, _) = end.expect("a closing bracket");
        found.push(&text[1..end]);
        text = text[end + 1..].trim();
    }
    (found.join(" "), text)
}

/// `(name, type)` of one parameter, or `("body", kind)` for the request body.
fn parameter(text: &str, enums: &mut BTreeSet<String>) -> Option<(String, String)> {
    let (marks, rest) = attributes(text);
    let marked = |mark: &str| marks.contains(mark);
    let (declared, name) = rest.split(" = ").next()?.rsplit_once(' ').expect("a type and a name");
    if declared == "CancellationToken" {
        return None;
    }
    let bare = declared.strip_suffix('?');
    if marked("FromBody") {
        let empty = marked("EmptyBodyBehavior.Allow") || bare.is_some();
        return Some(("body".into(), if empty { "json?" } else { "json" }.into()));
    }
    let nullable = bare.is_some();
    let declared = bare.unwrap_or(declared);
    let list =
        ["IReadOnlyList<", "IEnumerable<"].iter().find_map(|start| declared.strip_prefix(start)?.strip_suffix('>'));
    let list = list.or_else(|| declared.strip_suffix("[]"));
    let inner = list.map_or(declared, |inner| inner.strip_suffix('?').unwrap_or(inner));
    let mut kind = scalar(inner).unwrap_or(inner).to_string();
    if scalar(inner).is_none() {
        enums.insert(inner.into());
    }
    if marked("LegacyDateTime") {
        kind = "legacydate".into();
    }
    if list.is_some() {
        kind += match () {
            () if marked("CommaDelimited") => ",",
            () if marked("PipeDelimited") => "|",
            () => "*",
        };
    }
    let bound = marked("BindRequired");
    if bound || regex(r"\bRequired\b").is_match(&marks) || kind == "string" && !nullable {
        kind += if bound { "!!" } else { "!" };
    } else if nullable {
        kind += "?";
    }
    if marked("Range(") {
        kind += "~size";
    }
    if marked("RegularExpression") {
        kind += match () {
            () if marked("[0-9]+") => "~level",
            () if marked("ErrorMessage") => "~library",
            () => "~container",
        };
    }
    // C# writes `@static` for a name that is also one of its words.
    let slash = if marked("FromRoute") { "/" } else { "" };
    Some((format!("{slash}{}", name.trim_start_matches('@')), kind))
}

fn policies(marks: &str) -> Vec<String> {
    let found = regex(r#"\[Authorize(?:\(Policy = "(\w+)"\))?\]"#);
    let name = |captures: regex::Captures| captures.get(1).map_or("default", |name| name.as_str()).to_string();
    found.captures_iter(marks).map(name).collect()
}

/// Actions that resolve `userId`, themselves or by handing it to one that does.
fn acting_actions(sources: &[(String, String)]) -> BTreeSet<String> {
    let action = regex(ACTION);
    let code: BTreeMap<String, String> = sources
        .iter()
        .flat_map(|(_, source)| action.captures_iter(source))
        .map(|captures| (captures[2].to_string(), captures[4].to_string()))
        .collect();
    let matching = |pattern: Regex| -> BTreeSet<String> {
        code.iter().filter(|(_, text)| pattern.is_match(text)).map(|(name, _)| name.clone()).collect()
    };
    let mut acting = matching(regex(r"RequestHelpers\.GetUserId\([\w.]+, userId\)"));
    loop {
        let names: Vec<_> = acting.iter().map(String::as_str).collect();
        let more = matching(regex(&format!(r"\b(?:{})\([^;]*\buserId\b", names.join("|"))));
        if more.is_subset(&acting) {
            return acting;
        }
        acting.extend(more);
    }
}

fn routes(sources: &[(String, String)], enums: &mut BTreeSet<String>) -> Vec<[String; 6]> {
    let acting = acting_actions(sources);
    let action = regex(ACTION);
    let route = regex(r#"\[Route\("([^"]*)"\)\]"#);
    let verb = regex(r#"\[Http(\w+?)(?:\("([^"]*)"[^\n]*?\))?\]"#);
    let slot = regex(r"\{(\w+)");
    let mut rows = Vec::new();
    for (controller, source) in sources {
        let (head, body) = source.split_once("\npublic class ").unwrap_or((source, ""));
        let prefix = route.captures(head).map_or("[controller]".into(), |found| found[1].to_string());
        let prefix = prefix.replace("[controller]", controller);
        let shared = policies(head);
        for found in action.captures_iter(body) {
            let (marks, name) = (&found[1], &found[2]);
            if !verb.is_match(marks) {
                continue;
            }
            let bound: Vec<_> = split(&found[3]).into_iter().filter_map(|text| parameter(text, enums)).collect();
            let payload = bound.iter().find(|(key, _)| key == "body").map_or("-", |(_, kind)| kind);
            let mut needed = shared.clone();
            for policy in policies(marks) {
                if !needed.contains(&policy) {
                    needed.push(policy);
                }
            }
            let policy =
                if marks.contains("AllowAnonymous") || needed.is_empty() { "-".into() } else { needed.join(" ") };
            let account = acting.contains(name) && !CALLER_ONLY.contains(&controller.as_str());
            for verb in verb.captures_iter(marks) {
                let template = verb.get(2).map_or("", |template| template.as_str());
                let path = match template {
                    "" => format!("/{prefix}"),
                    template if template.starts_with('/') => template.into(),
                    template if prefix.is_empty() => format!("/{template}"),
                    template => format!("/{prefix}/{template}"),
                };
                let inside: Vec<_> = slot.captures_iter(&path).map(|slot| slot[1].to_string()).collect();
                let field = |(key, kind): &(String, String)| {
                    let slash = if inside.contains(key) { "/" } else { "" };
                    format!("{slash}{key}:{kind}")
                };
                let fields: Vec<_> = bound.iter().filter(|(key, _)| key != "body").map(field).collect();
                let account = if account { "account" } else { "-" };
                let method = verb[1].to_uppercase();
                rows.push([path, method, policy.clone(), account.into(), payload.into(), fields.join(" ")]);
            }
        }
    }
    rows.sort();
    rows
}

/// The names of an enum with their numbers.
fn members(files: &[PathBuf], name: &str) -> String {
    if name == "LogLevel" {
        return LOG_LEVEL.into();
    }
    let body = regex(&format!(r"(?s)enum {name}\b[^{{]*\{{(.*?)\n\}}"));
    let member = regex(r"^(\w+)(?: = (-?\w+))?,?$");
    let declares = |file: &&PathBuf| file.file_name().is_some_and(|file| *file == *format!("{name}.cs"));
    let sources = files.iter().filter(declares).map(read_text);
    let found = sources.filter_map(|source| Some(body.captures(&source)?[1].to_string())).next();
    let (mut rows, mut number) = (Vec::new(), 0);
    for line in found.unwrap_or_else(|| panic!("no definition of {name}")).lines() {
        let Some(line) = member.captures(line.trim()) else { continue };
        if let Some(value) = line.get(2).map(|value| value.as_str()) {
            let value = value.strip_prefix("0x").map_or(value.parse(), |digits| i64::from_str_radix(digits, 16));
            number = value.expect("a number");
        }
        rows.push(format!("{}={number}", &line[1]));
        number += 1;
    }
    rows.join(",")
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let [_, source] = &arguments[..] else {
        eprintln!("usage: cargo e2e route-table DECOMPILED_DIRECTORY");
        return ExitCode::from(2);
    };
    let folder = Path::new(source).join("Jellyfin.Api/Jellyfin.Api.Controllers");
    let controllers = listdir(&folder).into_iter().filter_map(|file| {
        let controller = file.strip_suffix("Controller.cs")?.to_string();
        Some((controller, read_text(folder.join(&file))))
    });
    let mut enums = BTreeSet::new();
    let rows = routes(&controllers.collect::<Vec<_>>(), &mut enums);
    assert!(!rows.is_empty(), "no controllers in {source}");
    let mut table = String::from("method\tpath\tpolicy\taccount\tbody\tparameters\n");
    for [path, method, rest @ ..] in &rows {
        table += &format!("{method}\t{path}\t{}\n", rest.join("\t"));
    }
    write(repository().join("docs/routes.tsv"), table);
    let files = WalkDir::new(source).min_depth(3).max_depth(3).sort_by_file_name().into_iter();
    let mut files: Vec<_> = files.map(|entry| entry.unwrap().into_path()).collect();
    // `Emby.Naming` has a `MediaType` of its own, which no route takes.
    files.sort_by_key(|file| {
        !file.strip_prefix(source).is_ok_and(|path| path.to_string_lossy().starts_with("Jellyfin."))
    });
    let lines: String = enums.iter().map(|name| format!("{name}\t{}\n", members(&files, name))).collect();
    write(repository().join("docs/enums.tsv"), format!("enum\tmembers\n{lines}"));
    println!("{} routes, {} enums", rows.len(), enums.len());
    ExitCode::SUCCESS
}
