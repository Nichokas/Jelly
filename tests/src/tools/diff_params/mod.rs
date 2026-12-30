//! Sends the same requests to Jellyfin 12.4 and Jelly and compares the answers after normalizing
//! ids, dates and paths. Accepted differences are in `tests/diff_params_allowlist.json`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};

use clap::Parser;
use jiff::Timestamp;

use super::response_contract::audit;
use crate::harness::*;
use crate::json;

pub mod cases;
mod compare;
pub mod servers;

use cases::Case;
use compare::{Difference, Side};
use servers::{Pair, Server};

/// Compare parameters, bodies and errors with Jellyfin 12.4.
#[derive(Parser)]
#[command(name = "diff-params")]
struct Options {
    /// Holds the Jellyfin archive, the specification, the Jelly build and the last run
    #[arg(long, default_value = servers::SCRATCH)]
    scratch: PathBuf,
    /// Recorded in the report. The cases do not depend on it
    #[arg(long, default_value_t = 20261214)]
    seed: i64,
    /// Run only cases whose id or route contains this text. May be repeated
    #[arg(long)]
    only: Vec<String>,
    /// Use the Jelly build that is already in the scratch directory
    #[arg(long)]
    skip_build: bool,
    /// Where to write the report (default: params-report.json in the scratch directory)
    #[arg(long)]
    report: Option<PathBuf>,
    /// Also check every answer of both servers against the OpenAPI document
    #[arg(long)]
    check_contract: bool,
}

/// One case and what both servers answered.
pub struct Row {
    pub case: Case,
    pub sides: [Side; 2],
    difference: Option<Difference>,
}

fn render(body: &Json, server: &Server) -> Json {
    match body {
        Json::Str(text) => server.resolve(text, str::to_string).into(),
        Json::Arr(values) => values.iter().map(|value| render(value, server)).collect::<Vec<_>>().into(),
        Json::Obj(map) => Json::Obj(map.iter().map(|(key, value)| (key.clone(), render(value, server))).collect()),
        other => other.clone(),
    }
}

fn execute(case: Case, servers: &Pair) -> Row {
    let sides = servers.each_ref().map(|server| {
        let encoded = |text: &str| server.resolve(text, quote);
        let raw = |text: &str| server.resolve(text, str::to_string);
        let mut path = cases::fill_valid(&encoded(&case.route), |value| quote(&raw(value)));
        if !case.query.is_empty() {
            path += &format!("?{}", query(case.query.iter().map(|(key, value)| (key, raw(value)))));
        }
        let body = case.body.as_ref().map(|body| render(body, server));
        // Status 0 stands for a connection that failed.
        let response = server.request(case.method, &path, body.as_ref()).unwrap_or_default();
        let mut json = servers::decode(&response);
        if case.route.ends_with("/Suggestions")
            && let Json::Obj(page) = &mut json
            && let Some(Json::Arr(items)) = page.get_mut("Items")
        {
            // Line up the same items on both servers. Their order is random.
            items.sort_by_cached_key(|row| compare::identity(row, server));
        }
        Side { response, json }
    });
    let difference = compare::compare(&case, servers, &sides);
    Row { case, sides, difference }
}

/// Runs the cases four at a time and returns the rows in the order of the cases.
fn execute_parallel(cases: &[Case], servers: &Pair) -> Vec<Row> {
    let next = AtomicUsize::new(0);
    let work = || {
        let claim = || cases.get(next.fetch_add(1, Ordering::Relaxed));
        std::iter::from_fn(claim).map(|case| (case.id.clone(), execute(case.clone(), servers))).collect::<Vec<_>>()
    };
    let mut rows: BTreeMap<String, Row> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4).map(|_| scope.spawn(work)).collect();
        workers.into_iter().flat_map(|worker| worker.join().unwrap()).collect()
    });
    cases.iter().map(|case| rows.remove(&case.id).unwrap()).collect()
}

/// Creates a playlist and a collection on both servers. Later cases use them.
pub fn provision(servers: &mut Pair) -> Vec<Row> {
    let playlist = [("name", "Diff Playlist"), ("ids", "@audio,@audio2"), ("mediaType", "Audio")];
    let collection = [("name", "Diff Collection"), ("ids", "@movie,@feature")];
    let body = json!({"Name": "Diff Playlist"});
    let rows = [
        ("playlist", Case::post("/Playlists", "CreatePlaylist", "setup", "valid", &playlist, Some(body))),
        ("collection", Case::post("/Collections", "CreateCollection", "setup", "valid", &collection, None)),
    ]
    .map(|(logical, case)| {
        let row = execute(case, servers);
        for (server, side) in servers.iter_mut().zip(&row.sides) {
            assert!(side.response.status != 0, "{} did not answer {}", server.name, row.case.id);
            server.name_created(logical, &side.response);
        }
        row
    });
    servers::wait_for_collection(&servers[0]);
    rows.into()
}

/// The allowlist entry that accepts a difference. A pattern can end in `*`.
fn allowlisted<'a>(allowlist: &'a Json, case: &str, bucket: &str, upstream: u16, jelly: u16) -> Option<&'a str> {
    if !(1..500).contains(&jelly) {
        return None;
    }
    let matches = |entry: &&Json| {
        let pattern = entry["case"].str();
        entry["bucket"] == bucket
            && entry.get("upstream_status").is_none_or(|status| *status == upstream)
            && entry.get("jelly_status").is_none_or(|status| *status == jelly)
            && (pattern == case || pattern.strip_suffix('*').is_some_and(|prefix| case.starts_with(prefix)))
    };
    allowlist.iter().find(matches).map(|entry| entry["reason"].str())
}

/// Counts types on the returned page, independently of TotalRecordCount.
fn page_types(side: &Side) -> Json {
    let mut types: BTreeMap<&str, usize> = BTreeMap::new();
    if let Some(Json::Arr(items)) = side.json.get("Items") {
        for item in items {
            if let Some(Json::Str(kind)) = item.get("Type") {
                *types.entry(kind).or_default() += 1;
            }
        }
    }
    json!(types)
}

fn describe(row: &Row, difference: &Difference, bucket: &str, allowlist: &Json) -> Json {
    let case = &row.case;
    let [upstream, jelly] = row.sides.each_ref().map(|side| side.response.status);
    // Some server errors come and go with timing, so the list cannot name them all.
    let failed = upstream >= 500 && (1..500).contains(&jelly);
    let reason = allowlisted(allowlist, &case.id, bucket, upstream, jelly)
        .or(failed.then_some("Jellyfin failed with a server error, so there is no answer to compare."));
    let mut record = json!({
        "case_id": case.id, "operation": case.operation, "method": case.method, "route": case.route,
        "family": case.family, "note": case.note, "dimension": difference.dimension, "bucket": bucket,
        "details": difference.details.iter().take(4).collect::<Vec<_>>(), "reproduction": case.reproduction(),
        "upstream_status": upstream, "jelly_status": jelly, "suspect": compare::suspect(&case.route),
        "allowlisted": reason.is_some(), "allowlist_reason": reason,
    });
    if case.operation == "GetItems" {
        let [upstream, jelly] = row.sides.each_ref().map(page_types);
        record.set("page_types", json!({"upstream": upstream, "jelly": jelly}));
    }
    record
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let options = Options::parse_from(arguments);
    let scratch = std::path::absolute(&options.scratch).unwrap();
    let upstream = servers::ensure_upstream(&scratch.join("jellyfin"));
    let specification = servers::ensure_spec(&scratch);
    let jelly = servers::build_jelly(&scratch, options.skip_build);
    let allowlist = Json::parse(&read(repository().join("tests/diff_params_allowlist.json"))).expect("a JSON list");

    let root = scratch.join("run");
    if root.exists() {
        remove_dir(&root);
    }
    let media = media::library(&mkdir(&root));
    // Jellyfin starts to list a music genre among the video genres once a case asks for it by name.
    // A film of that genre gives both servers the same list from the start.
    let film = media.join("movies/Beta Crossing (2020).nfo");
    write(&film, read_text(&film).replace("<studio>", "<genre>Soundtrack</genre><studio>"));
    let started = Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string();
    let providers = servers::loopback_providers();
    servers::seed_poster(&root);
    let settings = servers::equal_settings(&providers, &upstream.with_file_name("jellyfin-web"));
    let reference = Server::start_upstream(&upstream, &root);
    let mut servers = [reference, Server::start_jelly(&jelly, &root, &settings)];
    servers::equal_configuration(&servers, &providers);
    for server in &mut servers {
        server.tokens.insert("media_path".into(), media.to_str().unwrap().into());
        server.tokens.insert("scratch".into(), scratch.to_str().unwrap().into());
        server.discover();
    }
    servers::cross_map(&mut servers);
    let mut rows = provision(&mut servers);

    let mut cases = cases::all(&specification, &read_text(repository().join("docs/operations.tsv")));
    let chosen = |case: &Case| options.only.iter().any(|text| case.id.contains(text) || case.route.contains(text));
    cases.retain(|case| options.only.is_empty() || chosen(case));
    let (serial, parallel): (Vec<_>, Vec<_>) = cases.into_iter().partition(Case::serial);
    rows.extend(execute_parallel(&parallel, &servers));
    rows.extend(serial.into_iter().map(|case| execute(case, &servers)));

    let mut differences = Vec::new();
    let mut groups: BTreeMap<&str, Vec<Json>> = BTreeMap::new();
    for (row, bucket) in rows.iter().zip(compare::buckets(&rows)) {
        if let (Some(difference), Some(bucket)) = (&row.difference, bucket) {
            let record = describe(row, difference, bucket, &allowlist);
            if record["allowlisted"] == false {
                groups.entry(bucket).or_default().push(record.clone());
            }
            differences.push(record);
        }
    }
    let matched = rows.len() - differences.len();
    let open: usize = groups.values().map(Vec::len).sum();
    let percent = (10_000.0 * matched as f64 / rows.len() as f64).round() / 100.0;
    let group = |(bucket, records): (&&str, &Vec<Json>)| {
        let ids: Vec<_> = records.iter().map(|record| &record["case_id"]).collect();
        (bucket.to_string(), json!({"count": records.len(), "cases": ids, "example": records[0]}))
    };
    let mut report = json!({
        "seed": options.seed, "started": started, "upstream_version": "12.4.0", "cases": rows.len(),
        "matched": matched, "different": differences.len(), "unallowlisted_differences": open,
        "match_percent": percent, "buckets": Json::Obj(groups.iter().map(group).collect()),
        "differences": differences,
        "artifacts": {"run_root": root, "upstream_log": root.join("upstream.log"), "jelly_log": root.join("jelly.log")},
    });
    let mut failed = open > 0;
    if options.check_contract {
        let answers = rows.iter().map(|row| (&row.case, row.sides.each_ref().map(|side| &side.response)));
        let contract = audit(answers, &specification);
        println!("OpenAPI {}", contract["counts"]);
        failed |= contract["counts"]["jelly_only"] != 0;
        report.set("contract", contract);
    }
    let path = options.report.unwrap_or_else(|| scratch.join("params-report.json"));
    write(&path, report.pretty() + "\n");

    let different = differences.len();
    println!("cases={} matched={matched} ({percent}%) different={different} unallowlisted={open}", rows.len());
    println!("report={}", path.display());
    let mut largest: Vec<_> = groups.iter().collect();
    largest.sort_by_key(|(bucket, records)| (std::cmp::Reverse(records.len()), **bucket));
    for (bucket, records) in largest.into_iter().take(10) {
        println!("{:4} {bucket}: {}", records.len(), records[0]["case_id"].str());
    }
    ExitCode::from(failed as u8)
}
