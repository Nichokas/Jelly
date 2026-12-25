//! Summarizes the samples of `compare-clients` and renders them as one interactive page.

use std::process::ExitCode;

use crate::harness::{Json, read};
use crate::json;

pub const LOADS: [i64; 3] = [1, 4, 8];
pub const OPERATIONS: [&str; 4] = ["search", "detail", "playback", "range"];

/// The nearest-rank percentile.
pub fn percentile(values: &[f64], percent: usize) -> f64 {
    let mut values = values.to_vec();
    values.sort_by(f64::total_cmp);
    values[(percent * values.len()).div_ceil(100) - 1]
}

/// The rounds of one server, client count and operation.
pub fn rounds<'a>(data: &'a Json, server: &str, clients: i64, operation: &str) -> Vec<&'a Json> {
    let found = |row: &&Json| row["server"] == server && row["clients"] == clients && row["operation"] == operation;
    data["rows"].iter().filter(found).collect()
}

pub fn milliseconds(round: &Json) -> Vec<f64> {
    round["ms"].iter().map(Json::float).collect()
}

fn rounded(value: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    (value * scale).round() / scale
}

/// One row per server, client count and operation, with its rounds pooled.
pub fn aggregate(data: &Json) -> Json {
    let mut rows = Vec::new();
    for server in ["Jelly", "Jellyfin"] {
        for clients in LOADS {
            for operation in OPERATIONS {
                let group = rounds(data, server, clients, operation);
                let mut numbers: Vec<_> = group.iter().map(|row| row["round"].int()).collect();
                numbers.sort();
                assert_eq!(numbers, [1, 2, 3], "{server} {clients} {operation}");
                let ms: Vec<_> = group.iter().flat_map(|row| milliseconds(row)).collect();
                assert!(ms.iter().all(|value| value.is_finite() && *value >= 0.0));
                let seconds: f64 = group.iter().map(|row| row["seconds"].float()).sum();
                let errors: i64 = group.iter().map(|row| row["errors"].int()).sum();
                let at = |percent| (!ms.is_empty()).then(|| rounded(percentile(&ms, percent), 3));
                rows.push(json!({"server": server, "clients": clients, "op": operation, "count": ms.len(),
                    "errors": errors, "rate": rounded(ms.len() as f64 / seconds, 2), "p50": at(50), "p95": at(95),
                    "p99": at(99)}));
            }
        }
    }
    json!({"movies": data["movies"], "rows": rows})
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let [_, samples] = &arguments[..] else {
        eprintln!("usage: cargo e2e client-report SAMPLES.json > REPORT.html");
        return ExitCode::from(2);
    };
    let data = Json::parse(&read(samples)).expect("the samples are JSON");
    print!("{}", include_str!("../../client_report.html").replace("__DATA__", &aggregate(&data).to_string()));
    ExitCode::SUCCESS
}
