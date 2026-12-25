//! Compares the pinned Jellyfin OpenAPI document with the latest stable release.
//!
//! Statuses: `current` (the pin is the latest document and the suites pass), `behind` (a newer
//! document exists and the suites still pass), `incompatible` (the suites pass with the pin but fail
//! twice with the latest document), `regression` (repeated mismatch with the pin) and `infra`
//! (network, invalid download, other failures). Only `infra` exits 2.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use clap::{Parser, Subcommand};
use sha2::{Digest, Sha256};

use crate::harness::{Json, Process, mkdir, read, repository, secs, write};
use crate::json;

const LATEST_URL: &str = "https://repo.jellyfin.org/files/openapi/jellyfin-openapi-stable.json";
const LABEL: &str = "spec-drift";
const MARKER: &str = "<!-- jelly-spec-drift key=";
const MISMATCH: &str = "OpenAPI mismatch:";
const METHODS: [&str; 8] = ["get", "put", "post", "delete", "options", "head", "patch", "trace"];
const DOCUMENTATION: [&str; 5] = ["description", "summary", "example", "examples", "externalDocs"];
/// Objects whose keys are names that the API chose, not keywords.
const NAME_MAPS: [&str; 6] = ["properties", "patternProperties", "responses", "content", "headers", "encoding"];
const LIST_LIMIT: usize = 60;

/// Compare the pinned Jellyfin specification with the latest release.
#[derive(Parser)]
#[command(name = "spec-drift")]
struct Options {
    #[command(subcommand)]
    command: Task,
}

#[derive(Subcommand)]
enum Task {
    /// Diff the latest document and run the suites against both
    Check {
        #[arg(long, default_value = "target/spec-drift.json")]
        report: PathBuf,
        /// Use a local document instead of the latest download
        #[arg(long)]
        latest_file: Option<PathBuf>,
        /// Use a local copy of the pinned document (its SHA-256 is checked)
        #[arg(long)]
        baseline_file: Option<PathBuf>,
    },
    /// Open, update or close the tracking issue from a report
    Issue {
        #[arg(long, default_value = "target/spec-drift.json")]
        report: PathBuf,
        #[arg(long, env = "GITHUB_REPOSITORY")]
        repo: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Pin the latest document in spec/lock.json after a person has reviewed the drift
    Refresh,
}

/// A failure that says nothing about compatibility.
type Infra<T> = Result<T, String>;

fn sha256(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn fetch(url: &str, retries: u32) -> Infra<Vec<u8>> {
    let mut command = Command::new("curl");
    command.args([
        "-fsSL",
        "--max-time",
        "60",
        "--retry-all-errors",
        "--retry-delay",
        "5",
        "--retry",
        &retries.to_string(),
        url,
    ]);
    let done = command.output().map_err(|error| format!("curl: {error}"))?;
    if !done.status.success() {
        return Err(format!("GET {url} failed: {}", String::from_utf8_lossy(&done.stderr).trim()));
    }
    Ok(done.stdout)
}

fn load(data: &[u8], source: &str) -> Infra<Json> {
    let document = Json::parse(data).map_err(|error| format!("{source} is not JSON: {error}"))?;
    let field = |name| document.get(name);
    let valid = matches!(field("openapi"), Some(Json::Str(version)) if version.starts_with("3."))
        && matches!(field("info").and_then(|info| info.get("version")), Some(Json::Str(_)))
        && matches!(field("paths"), Some(Json::Obj(paths)) if !paths.is_empty());
    if valid { Ok(document) } else { Err(format!("{source} is not an OpenAPI 3 document with paths")) }
}

/// Serializes the contract in `node` with sorted keys and without documentation. Adds the
/// components it references to `references` and leaves them as names.
fn canonical(node: &Json, names: bool, references: &mut BTreeSet<String>) -> String {
    match node {
        Json::Obj(map) => {
            if let Some(Json::Str(reference)) = map.get("$ref") {
                references.insert(reference.clone());
                return format!("{{$ref:{reference:?}}}");
            }
            let kept = map.iter().filter(|(key, _)| names || !DOCUMENTATION.contains(&key.as_str()));
            let sorted: BTreeMap<_, _> = kept.collect();
            let mut field = |(key, value): (&String, &Json)| {
                format!("{key:?}:{}", canonical(value, !names && NAME_MAPS.contains(&key.as_str()), references))
            };
            format!("{{{}}}", sorted.into_iter().map(&mut field).collect::<Vec<_>>().join(","))
        }
        Json::Arr(values) => {
            let values: Vec<_> = values.iter().map(|value| canonical(value, false, references)).collect();
            format!("[{}]", values.join(","))
        }
        scalar => scalar.to_string(),
    }
}

/// Maps `METHOD /path` to its contract: the operation and every component it reaches, each once,
/// so cycles and traversal order cannot change the result.
fn operations(document: &Json) -> BTreeMap<String, String> {
    let mut components: BTreeMap<String, (String, BTreeSet<String>)> = BTreeMap::new();
    let resolve = |reference: &str| {
        let mut parts = reference.trim_start_matches("#/").split('/');
        let found = parts.try_fold(document, |node, part| node.get(&part.replace("~1", "/").replace("~0", "~")));
        let mut references = BTreeSet::new();
        (canonical(found.unwrap_or(&Json::Null), false, &mut references), references)
    };
    let mut result = BTreeMap::new();
    for (path, item) in document["paths"].obj() {
        for method in METHODS {
            let Some(operation @ Json::Obj(_)) = item.get(method) else { continue };
            let mut references = BTreeSet::new();
            let shared = item.get("parameters").map(|shared| canonical(shared, false, &mut references));
            let mut contract =
                format!("{}|{}", shared.unwrap_or("[]".into()), canonical(operation, false, &mut references));
            let mut pending: Vec<_> = references.into_iter().collect();
            let mut reached = BTreeSet::new();
            while let Some(reference) = pending.pop() {
                if reached.insert(reference.clone()) {
                    let (_, next) = components.entry(reference.clone()).or_insert_with(|| resolve(&reference));
                    pending.extend(next.iter().cloned());
                }
            }
            for reference in reached {
                contract += &format!("|{reference}={}", components[&reference].0);
            }
            result.insert(format!("{} {path}", method.to_uppercase()), sha256(contract.as_bytes()));
        }
    }
    result
}

#[derive(Debug, Default, PartialEq)]
struct Drift {
    added: Vec<String>,
    removed: Vec<String>,
    changed: Vec<String>,
}

fn diff(old: &Json, new: &Json) -> Drift {
    let (old, new) = (operations(old), operations(new));
    let only = |a: &BTreeMap<String, String>, b: &BTreeMap<String, String>| {
        a.keys().filter(|key| !b.contains_key(*key)).cloned().collect()
    };
    let changed = old.iter().filter(|(key, contract)| new.get(*key).is_some_and(|other| other != *contract));
    Drift { added: only(&new, &old), removed: only(&old, &new), changed: changed.map(|(key, _)| key.clone()).collect() }
}

/// Runs every suite against one document. Returns whether they passed and the end of the output.
fn run_suites(document: &Path) -> (bool, String) {
    run_suites_with(Command::new(std::env::current_exe().expect("this program has a path")), document)
}

/// The same with `command`, which starts this program.
fn run_suites_with(mut command: Command, document: &Path) -> (bool, String) {
    let limit = secs(1200);
    command.arg("suites").current_dir(repository()).env("JFRS_CONTRACT", document);
    if document.file_name().is_none_or(|name| name != "pinned.json") {
        command.env_remove("JFRS_COVERAGE");
    }
    let mut process = Process::spawn(command.stdout(Stdio::piped()).stderr(Stdio::piped()));
    let read_all = |mut stream: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = stream.read_to_end(&mut text);
            String::from_utf8_lossy(&text).into_owned()
        })
    };
    let stdout = read_all(Box::new(process.child.stdout.take().unwrap()));
    let stderr = read_all(Box::new(process.child.stderr.take().unwrap()));
    let status = process.wait(limit);
    if status.is_none() {
        let _ = process.child.kill();
    }
    let mut output = stdout.join().unwrap() + &stderr.join().unwrap();
    if status.is_none() {
        output = format!("Timed out after {limit:?}\n{output}");
    }
    let lines: Vec<_> = output.trim().lines().collect();
    (status.is_some_and(|status| status.success()), lines[lines.len().saturating_sub(30)..].join("\n"))
}

fn blank_report(lock: &Json) -> Json {
    json!({"status": "infra", "baseline": lock, "latest": {"url": LATEST_URL},
        "added": [], "removed": [], "changed": [], "contract": {}, "detail": ""})
}

fn mismatch(output: &str) -> Option<&str> {
    output.lines().rfind(|line| line.starts_with(MISMATCH))
}

/// Classifies the drift. `run` checks Jelly against the document at a path.
fn evaluate(lock: &Json, latest: &[u8], pinned: &[u8], mut run: impl FnMut(&Path) -> (bool, String)) -> Infra<Json> {
    let mut report = blank_report(lock);
    let url = lock["url"].str();
    if lock["sha256"] != sha256(pinned) {
        return Err(format!("{url} no longer matches the sha256 in spec/lock.json"));
    }
    let old = load(pinned, url)?;
    let new = load(latest, LATEST_URL)?;
    let digest = sha256(latest);
    report.set("latest", json!({"url": LATEST_URL, "version": new["info"]["version"], "sha256": digest}));

    let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
    let path = directory.path().join("pinned.json");
    write(&path, pinned);
    let (mut passed, mut output) = run(&path);
    if !passed {
        report.set("contract", json!({"pinned": "fail"}));
        if mismatch(&output).is_some() {
            (passed, output) = run(&path);
            if let (false, Some(line)) = (passed, mismatch(&output)) {
                report.set("status", "regression");
                report.set("contract", json!({"pinned": "fail, fail"}));
                report.set("detail", line);
                return Ok(report);
            }
        }
        report.set("detail", "Pinned check failed or was flaky. See the workflow logs.");
        eprintln!("{output}");
        return Ok(report);
    }
    if lock["sha256"] == digest {
        report.set("contract", json!({"pinned": "pass"}));
        report.set("status", "current");
        return Ok(report);
    }

    let drift = diff(&old, &new);
    report.set("added", drift.added);
    report.set("removed", drift.removed);
    report.set("changed", drift.changed);
    let path = directory.path().join("latest.json");
    write(&path, latest);
    let mut runs = Vec::new();
    while runs.len() < 2 && runs.last() != Some(&"pass") {
        (passed, output) = run(&path);
        runs.push(if passed { "pass" } else { "fail" });
    }
    report.set("contract", json!({"pinned": "pass", "latest": runs.join(", ")}));
    report.set("status", if passed { "behind" } else { "incompatible" });
    if runs.len() > 1 {
        eprintln!("{output}");
        report.set("detail", mismatch(&output).unwrap_or("See the workflow logs for the contract check result."));
    }
    Ok(report)
}

fn text<'a>(object: &'a Json, key: &str) -> &'a str {
    object.get(key).map_or("?", Json::str)
}

fn issue_key(report: &Json) -> String {
    let latest = &report["latest"];
    let digest = latest.get("sha256").map_or("", Json::str);
    format!("{}/{}/{}", text(latest, "version"), &digest[..digest.len().min(12)], report["status"].str())
}

fn markdown(report: &Json, run_url: Option<&str>) -> String {
    let (base, latest, status) = (&report["baseline"], &report["latest"], report["status"].str());
    let short = |object: &Json| text(object, "sha256").chars().take(12).collect::<String>();
    let mut lines = vec![
        format!("{MARKER}{} -->", issue_key(report)),
        format!("**Status:** `{status}`"),
        String::new(),
        format!("- Pinned: `{}` ({}, sha256 `{}`)", text(base, "version"), text(base, "url"), short(base)),
        format!("- Latest stable: `{}` ({}, sha256 `{}`)", text(latest, "version"), text(latest, "url"), short(latest)),
    ];
    for (name, result) in report["contract"].obj() {
        lines.push(format!("- API suites with the {name} spec: {}", result.str()));
    }
    let drifted = matches!(status, "behind" | "incompatible");
    if drifted {
        let count = |kind: &str| report[kind].len();
        lines.push(format!(
            "\nOperations: {} added, {} removed, {} changed (documentation-only edits ignored).",
            count("added"),
            count("removed"),
            count("changed")
        ));
        for (kind, title) in [("added", "Added"), ("removed", "Removed"), ("changed", "Changed")] {
            let total = count(kind);
            if total > 0 {
                lines.push(format!("\n<details><summary>{title} ({total})</summary>\n"));
                lines.extend(report[kind].iter().take(LIST_LIMIT).map(|item| format!("- `{}`", item.str())));
                if total > LIST_LIMIT {
                    lines.push(format!("- ... {} more", total - LIST_LIMIT));
                }
                lines.push("\n</details>".into());
            }
        }
    }
    if report["detail"].truthy() {
        lines.push(format!("\n```text\n{}\n```", report["detail"].str().replace("```", "'''")));
    }
    if drifted {
        lines.push(
            "\nNext steps: review the operations above, change the server if needed, then \
                    follow spec/README.md to refresh the pin. Nothing is accepted automatically."
                .into(),
        );
    }
    if status == "regression" {
        lines.push("\nFix the mismatch with the pinned contract before refreshing it.".into());
    }
    if let Some(url) = run_url {
        lines.push(format!("\nRun: {url}"));
    }
    lines.join("\n") + "\n"
}

#[derive(Debug, PartialEq)]
enum Action {
    Create { title: String, body: String },
    Edit { number: i64, title: String, body: String },
    Comment { number: i64, body: String },
    Close { number: i64, comment: String },
}

impl Action {
    fn arguments(&self) -> Vec<String> {
        let words: Vec<&str> = match self {
            Action::Create { title, body } => vec!["create", "--label", LABEL, "--title", title, "--body", body],
            Action::Edit { number, title, body } => {
                return ["edit", &number.to_string(), "--title", title, "--body", body].map(String::from).into();
            }
            Action::Comment { number, body } => {
                return ["comment", &number.to_string(), "--body", body].map(String::from).into();
            }
            Action::Close { number, comment } => {
                return ["close", &number.to_string(), "--comment", comment].map(String::from).into();
            }
        };
        words.into_iter().map(String::from).collect()
    }
}

/// What to do so that exactly one open issue describes the drift. `open` are the labelled issues.
fn plan(report: &Json, open: &Json) -> Vec<Action> {
    let body_of = |issue: &Json| issue["body"].str().to_string();
    let mut open: Vec<_> = open.iter().filter(|issue| body_of(issue).starts_with(MARKER)).collect();
    open.sort_by_key(|issue| issue["number"].int());
    let version = text(&report["latest"], "version");
    let title = match report["status"].str() {
        "infra" => return vec![],
        "current" => {
            let comment = format!("Resolved: spec/lock.json pins the latest stable spec `{version}`.");
            let close = |issue: &&Json| Action::Close { number: issue["number"].int(), comment: comment.clone() };
            return open.iter().map(close).collect();
        }
        "behind" => format!("Jellyfin {version} OpenAPI: Jelly is behind"),
        "regression" => format!("Jelly fails the pinned Jellyfin {} contract", text(&report["baseline"], "version")),
        _ => format!("Jellyfin {version} OpenAPI: Jelly fails the contract"),
    };
    let body = report["markdown"].str().to_string();
    let Some((first, duplicates)) = open.split_first() else { return vec![Action::Create { title, body }] };
    let number = first["number"].int();
    let close =
        |issue: &&Json| Action::Close { number: issue["number"].int(), comment: format!("Duplicate of #{number}.") };
    let mut actions: Vec<_> = duplicates.iter().map(close).collect();
    if !body_of(first).contains(&format!("key={} ", issue_key(report))) {
        let comment = format!("Drift changed: {title}. Body updated.");
        actions.extend([Action::Edit { number, title, body }, Action::Comment { number, body: comment }]);
    }
    actions
}

fn gh(arguments: &[String]) -> Infra<String> {
    let done =
        Command::new("gh").args(arguments).stderr(Stdio::inherit()).output().map_err(|error| format!("gh: {error}"))?;
    let output = String::from_utf8_lossy(&done.stdout).into_owned();
    if done.status.success() { Ok(output) } else { Err(format!("gh {} failed", arguments[..2].join(" "))) }
}

/// Applies the plan through `gh`, which tests replace.
fn track(
    report: &Json,
    repo: Option<&str>,
    dry_run: bool,
    mut gh: impl FnMut(&[String]) -> Infra<String>,
) -> Infra<()> {
    if report["status"] == "infra" {
        println!("Infrastructure failure: no issue changes.");
        return Ok(());
    }
    let mut call = |words: &[&str]| {
        let repo = repo.iter().flat_map(|repo| ["--repo", repo]);
        gh(&words.iter().copied().chain(repo).map(String::from).collect::<Vec<_>>())
    };
    let open = call(&["issue", "list", "--label", LABEL, "--state", "open", "--limit", "20", "--json", "number,body"])?;
    let actions = plan(report, &Json::parse(open.as_bytes()).map_err(|error| error.to_string())?);
    if actions.is_empty() {
        println!("Tracking issue already up to date.");
    }
    if !dry_run && matches!(actions.first(), Some(Action::Create { .. })) {
        let description = "Jellyfin OpenAPI drift detected by cargo e2e spec-drift";
        call(&["label", "create", LABEL, "--force", "--color", "D93F0B", "--description", description])?;
    }
    for action in &actions {
        let arguments = action.arguments();
        println!("{} {}", arguments[0], arguments[1]);
        if !dry_run {
            let words: Vec<_> = ["issue"].into_iter().chain(arguments.iter().map(String::as_str)).collect();
            call(&words)?;
        }
    }
    Ok(())
}

fn append(variable: &str, text: &str) {
    if let Some(path) = std::env::var_os(variable).filter(|path| !path.is_empty()) {
        let file = OpenOptions::new().append(true).create(true).open(path);
        file.and_then(|mut file| file.write_all(text.as_bytes())).expect("the workflow file is writable");
    }
}

fn check(report_path: &Path, latest: Option<&Path>, pinned: Option<&Path>) -> ExitCode {
    let lock = Json::parse(&read(repository().join("spec/lock.json"))).expect("spec/lock.json is JSON");
    let load = |local: Option<&Path>, url: &str| match local {
        Some(path) => std::fs::read(path).map_err(|error| format!("{}: {error}", path.display())),
        None => fetch(url, 2),
    };
    let result = load(latest, LATEST_URL).and_then(|latest| {
        let pinned = load(pinned, lock["url"].str())?;
        evaluate(&lock, &latest, &pinned, run_suites)
    });
    let mut report = result.unwrap_or_else(|problem| blank_report(&lock).with("detail", problem));
    let variable = |name| std::env::var(name).unwrap_or_default();
    let run = variable("GITHUB_RUN_ID");
    let url = format!("{}/{}/actions/runs/{run}", variable("GITHUB_SERVER_URL"), variable("GITHUB_REPOSITORY"));
    let summary = markdown(&report, (!run.is_empty()).then_some(&url));
    println!("{summary}");
    report.set("markdown", &summary);
    mkdir(report_path.parent().unwrap());
    write(report_path, report.pretty() + "\n");
    append("GITHUB_STEP_SUMMARY", &summary);
    append("GITHUB_OUTPUT", &format!("status={}\n", report["status"].str()));
    match report["status"].str() {
        "current" => ExitCode::SUCCESS,
        "infra" => ExitCode::from(2),
        _ => ExitCode::FAILURE,
    }
}

fn refresh() -> Infra<()> {
    let path = repository().join("spec/lock.json");
    let lock = Json::parse(&read(&path)).map_err(|error| error.to_string())?;
    let data = fetch(LATEST_URL, 2)?;
    let (latest, digest) = (load(&data, LATEST_URL)?, sha256(&data));
    let version = latest["info"]["version"].str();
    let names = [version, version.strip_suffix(".0").unwrap_or(version)];
    let urls = names.map(|name| format!("https://repo.jellyfin.org/files/openapi/stable/jellyfin-openapi-{name}.json"));
    let immutable = urls.iter().find(|url| fetch(url, 0).is_ok_and(|copy| sha256(&copy) == digest));
    let url = immutable.ok_or_else(|| format!("no immutable copy of {version} matches sha256 {digest}"))?;
    let old = load(&fetch(lock["url"].str(), 2)?, lock["url"].str())?;
    let drift = diff(&old, &latest);
    write(&path, format!("{{\n  \"version\": \"{version}\",\n  \"url\": \"{url}\",\n  \"sha256\": \"{digest}\"\n}}\n"));
    println!(
        "Pinned {version}: {} added, {} removed, {} changed",
        drift.added.len(),
        drift.removed.len(),
        drift.changed.len()
    );
    println!("Now run cargo e2e spec-drift check and commit spec/lock.json with any server and test changes.");
    Ok(())
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let done = match Options::parse_from(arguments).command {
        Task::Check { report, latest_file, baseline_file } => {
            return check(&report, latest_file.as_deref(), baseline_file.as_deref());
        }
        Task::Issue { report, repo, dry_run } => {
            let report = Json::parse(&read(report)).expect("the report is JSON");
            track(&report, repo.as_deref().filter(|repo| !repo.is_empty()), dry_run, gh)
        }
        Task::Refresh => refresh(),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("{problem}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCHEMAS: [&str; 2] = ["components", "schemas"];

    fn base() -> Json {
        json!({
            "openapi": "3.0.4",
            "info": {"title": "Jellyfin API", "version": "12.4.0"},
            "paths": {
                "/Items": {"get": {"summary": "Items", "responses": {"200": {"content": {"application/json": {
                    "schema": {"$ref": "#/components/schemas/Result"}}}}}}},
                "/System/Info/Public": {"get": {"responses": {"200": {"description": "OK"}}}}},
            "components": {"schemas": {
                "Result": {"type": "object", "description": "Page", "properties": {
                    "Items": {"type": "array", "items": {"$ref": "#/components/schemas/Item"}},
                    "description": {"type": "string"}}},
                "Item": {"type": "object", "properties": {"Name": {"type": "string"},
                    "Parent": {"$ref": "#/components/schemas/Item"}}}}},
        })
    }

    /// Sets the value at a path of keys, creating the last one.
    fn set(document: &mut Json, path: &[&str], value: impl Into<Json>) {
        let (last, parents) = path.split_last().unwrap();
        let parent = parents.iter().fold(document, |node, key| node.obj_mut().get_mut(*key).unwrap());
        parent.set(last, value);
    }

    fn newer() -> Json {
        let mut new = base();
        set(&mut new, &["info", "version"], "12.5.0");
        set(&mut new, &["paths", "/Items", "post"], json!({"responses": {}}));
        new
    }

    fn bytes(document: &Json) -> Vec<u8> {
        document.to_string().into_bytes()
    }

    fn lock() -> Json {
        json!({"version": "12.4.0", "url": "https://example.invalid/pinned.json", "sha256": sha256(&bytes(&base()))})
    }

    fn drift(added: &[&str], removed: &[&str], changed: &[&str]) -> Drift {
        let own = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        Drift { added: own(added), removed: own(removed), changed: own(changed) }
    }

    #[test]
    fn documentation_edits_are_not_drift() {
        let mut new = base();
        set(&mut new, &["info", "version"], "12.5.0");
        set(&mut new, &["paths", "/Items", "get", "summary"], "Reworded");
        set(&mut new, &[&SCHEMAS[..], &["Result", "description"]].concat(), "Reworded");
        assert_eq!(diff(&base(), &new), Drift::default());
    }

    #[test]
    fn finds_added_removed_and_nested_changes() {
        let mut new = newer();
        set(&mut new, &[&SCHEMAS[..], &["Item", "properties", "Name", "type"]].concat(), "integer");
        let paths = new["paths"].without("/System/Info/Public");
        new.set("paths", paths);
        assert_eq!(diff(&base(), &new), drift(&["POST /Items"], &["GET /System/Info/Public"], &["GET /Items"]));
    }

    #[test]
    fn a_property_named_description_is_part_of_the_contract() {
        let mut new = base();
        set(&mut new, &[&SCHEMAS[..], &["Result", "properties", "description", "type"]].concat(), "integer");
        assert_eq!(diff(&base(), &new), drift(&[], &[], &["GET /Items"]));
    }

    #[test]
    fn shared_path_parameters_are_part_of_the_contract() {
        let mut new = base();
        set(&mut new, &["paths", "/Items", "parameters"], json!([{"name": "userId", "in": "query"}]));
        assert_eq!(diff(&base(), &new), drift(&[], &[], &["GET /Items"]));
    }

    /// Evaluates with scripted suite results. Returns the report and the versions checked.
    fn evaluated(latest: &Json, outcomes: &[bool], output: &str) -> (Json, Vec<String>) {
        let mut outcomes = outcomes.iter();
        let mut versions = Vec::new();
        let report = evaluate(&lock(), &bytes(latest), &bytes(&base()), |path| {
            versions.push(Json::parse(&read(path)).unwrap()["info"]["version"].str().to_string());
            (*outcomes.next().expect("no more runs"), output.to_string())
        });
        assert!(outcomes.next().is_none(), "every run was needed");
        (report.unwrap(), versions)
    }

    #[test]
    fn classifies_by_the_suites_that_pass() {
        let (report, versions) = evaluated(&base(), &[true], "tail");
        assert!(report["status"] == "current" && versions == ["12.4.0"]);
        let (report, versions) = evaluated(&newer(), &[true, true], "tail");
        assert!(report["status"] == "behind" && report["added"] == ["POST /Items"] && versions == ["12.4.0", "12.5.0"]);
        // One failure with the latest document may be a flake.
        let (report, versions) = evaluated(&newer(), &[true, false, false], "tail");
        assert!(
            report["status"] == "incompatible" && report["contract"]["latest"] == "fail, fail" && versions.len() == 3
        );
        assert_eq!(evaluated(&newer(), &[true, false, true], "tail").0["status"], "behind");
        assert_eq!(evaluated(&newer(), &[false], "tail").0["status"], "infra");
    }

    #[test]
    fn a_repeated_mismatch_with_the_pin_is_a_regression() {
        let output =
            "thread 'main' panicked at tests/src/suites/years.rs:1:1:\nOpenAPI mismatch: GET /Items\nnote: more";
        let (mut report, _) = evaluated(&base(), &[false, false], output);
        assert!(report["status"] == "regression" && report["detail"] == "OpenAPI mismatch: GET /Items");
        report.set("markdown", markdown(&report, None));
        assert!(matches!(&plan(&report, &json!([{"number": 2, "body": "manual"}]))[..], [Action::Create { .. }]));
        assert_eq!(evaluated(&base(), &[false, true], output).0["status"], "infra");
    }

    #[test]
    fn invalid_downloads_are_infrastructure_failures() {
        let never = |_: &Path| -> (bool, String) { panic!("the suites must not run") };
        assert!(evaluate(&lock(), &bytes(&base()), &bytes(&newer()), never).is_err());
        for junk in ["<html>maintenance</html>", r#"{"openapi": "3.0.4", "paths": {}}"#] {
            assert!(evaluate(&lock(), junk.as_bytes(), &bytes(&base()), never).is_err());
        }
    }

    #[test]
    fn check_reports_infrastructure_failures_without_a_network() {
        let directory = tempfile::tempdir().unwrap();
        let (junk, report) = (directory.path().join("junk.json"), directory.path().join("report.json"));
        write(&junk, "not json");
        assert_eq!(check(&report, Some(&junk), Some(&junk)), ExitCode::from(2));
        assert_eq!(Json::parse(&read(&report)).unwrap()["status"], "infra");
    }

    fn report(status: &str, version: &str, digest: char) -> Json {
        let latest = json!({"url": LATEST_URL, "version": version, "sha256": digest.to_string().repeat(64)});
        let report =
            blank_report(&lock()).with("status", status).with("latest", latest).with("changed", ["GET /Items"]);
        report.with("markdown", markdown(&report, None))
    }

    #[test]
    fn one_issue_tracks_the_drift() {
        let behind = report("behind", "12.5.0", 'a');
        let created = plan(&behind, &json!([]));
        assert!(matches!(&created[..], [Action::Create { title, .. }] if title.contains("12.5.0")), "{created:?}");
        assert_eq!(plan(&behind, &json!([{"number": 4, "body": behind["markdown"]}])), []);

        let old = &report("behind", "12.5.0", 'b')["markdown"];
        let updated = plan(
            &report("incompatible", "12.6.0", 'a'),
            &json!([{"number": 9, "body": old}, {"number": 4, "body": old}]),
        );
        assert!(
            matches!(
                &updated[..],
                [Action::Close { number: 9, .. }, Action::Edit { number: 4, .. }, Action::Comment { number: 4, .. }]
            ),
            "{updated:?}"
        );

        let open = json!([{"number": 4, "body": behind["markdown"]}, {"number": 5, "body": "manual"}]);
        assert!(matches!(&plan(&report("current", "12.5.0", 'a'), &open)[..], [Action::Close { number: 4, .. }]));
        assert_eq!(plan(&report("infra", "12.5.0", 'a'), &open), []);
    }

    #[test]
    fn a_dry_run_only_lists_issues() {
        let run = |dry_run| {
            let mut calls = Vec::new();
            track(&report("behind", "12.5.0", 'a'), Some("o/r"), dry_run, |arguments| {
                calls.push(arguments[..2].join(" "));
                Ok("[]".into())
            })
            .unwrap();
            calls
        };
        assert_eq!(run(true), ["issue list"]);
        assert_eq!(run(false), ["issue list", "label create", "issue create"]);
    }

    #[test]
    fn long_lists_are_truncated() {
        let paths: Vec<_> = (0..500).map(|index| format!("GET /x{index}")).collect();
        assert!(markdown(&report("behind", "12.5.0", 'a').with("changed", paths), None).len() < 10_000);
    }

    /// Runs the real suites: a compatible document passes and a breaking one is caught.
    #[test]
    #[ignore = "slow: needs a release build and the pinned document at $JFRS_CONTRACT"]
    fn the_suites_catch_a_breaking_document() {
        let pinned = read(std::env::var("JFRS_CONTRACT").expect("JFRS_CONTRACT is set"));
        let document = Json::parse(&pinned).unwrap();
        let lock = json!({"version": document["info"]["version"], "url": "local", "sha256": sha256(&pinned)});
        let mut renamed = document.clone();
        set(&mut renamed, &["info", "version"], "99.0.0");
        let mut broken = renamed.clone();
        set(&mut broken, &[&SCHEMAS[..], &["PublicSystemInfo", "properties", "Id", "type"]].concat(), "integer");
        let removed = renamed.with("paths", renamed["paths"].without("/UserViews"));
        // This process is the unit tests, so cargo starts the program. The pinned document runs once.
        let mut pinned_result = None;
        let mut run = |path: &Path| {
            let suites = || {
                let mut command = Command::new(env!("CARGO"));
                command.args(["run", "--quiet", "--package", "jelly-tests", "--"]);
                run_suites_with(command, path)
            };
            if path.ends_with("pinned.json") { pinned_result.get_or_insert_with(suites).clone() } else { suites() }
        };
        for (latest, status) in [
            (pinned.clone(), "current"),
            (bytes(&renamed), "behind"),
            (bytes(&broken), "incompatible"),
            (bytes(&removed), "incompatible"),
        ] {
            let report = evaluate(&lock, &latest, &pinned, &mut run).unwrap();
            assert_eq!(report["status"], status, "{report}");
        }
        assert_eq!(diff(&document, &removed).removed, ["GET /UserViews"]);
    }
}
