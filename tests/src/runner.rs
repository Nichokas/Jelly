//! Runs suites in parallel, each in its own process, and adds up the operations they exercised.

use std::collections::VecDeque;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::sync::Mutex;
use std::time::Instant;

use clap::Parser;

use crate::harness::{Json, Key, contract, read, write};
use crate::suites::SUITES;

/// Run the API suites against the release binary.
#[derive(Parser)]
#[command(name = "suites")]
struct Options {
    /// Suites to run (default: all)
    suites: Vec<String>,
    /// Suites to run at once (default: the CPU count)
    #[arg(long, env = "JFRS_JOBS")]
    jobs: Option<usize>,
    /// Print the suite names and exit
    #[arg(long)]
    list: bool,
    /// Run one suite in this process and save the operations it exercised here
    #[arg(long, hide = true)]
    worker: Option<std::path::PathBuf>,
}

fn work(name: &str, seen: &Path) {
    let (_, run) = SUITES.iter().find(|(suite, _)| *suite == name).expect("a known suite");
    let directory = tempfile::tempdir().expect("a temporary directory");
    run(directory.path());
    if let Some(contract) = contract() {
        let seen_keys = contract.seen().iter().map(|(method, route)| Json::from([method, route])).collect::<Vec<_>>();
        write(seen, Json::from(seen_keys).to_string());
    }
}

/// Runs every suite, even after a failure, and returns whether all of them passed.
pub fn run_suites(names: &[&str], jobs: usize) -> bool {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let queue = Mutex::new(names.iter().copied().collect::<VecDeque<_>>());
    let failures = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..jobs.max(1) {
            scope.spawn(|| {
                loop {
                    let Some(name) = queue.lock().unwrap().pop_front() else {
                        break;
                    };
                    let started = Instant::now();
                    let seen = directory.path().join(name);
                    let mut command = Command::new(std::env::current_exe().expect("this program has a path"));
                    command.args(["suites", "--worker"]).arg(&seen).arg(name).env_remove("JFRS_COVERAGE");
                    let done = command.output().expect("the suite starts");
                    let passed = done.status.success();
                    println!(
                        "{:4} {:6.1}s {name}",
                        if passed { "ok" } else { "FAIL" },
                        started.elapsed().as_secs_f64()
                    );
                    if !passed {
                        let output = [done.stdout, done.stderr].concat();
                        failures.lock().unwrap().push((name, String::from_utf8_lossy(&output).into_owned()));
                    } else if let Some(contract) = contract() {
                        let keys = Json::parse(&read(&seen)).expect("the suite saved its operations");
                        let key = |row: &Json| -> Key { (row[0].str().into(), row[1].str().into()) };
                        contract.seen().extend(keys.iter().map(key));
                    }
                }
            });
        }
    });
    // spec-drift reads the end of the output, so schema mismatches go last.
    let mut failures = failures.into_inner().unwrap();
    failures.sort_by_key(|(_, output)| output.contains("OpenAPI mismatch:"));
    for (name, output) in &failures {
        eprintln!("\n--- {name} failed\n{}", output.trim_end());
    }
    failures.is_empty()
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let options = Options::parse_from(arguments);
    let known: Vec<&str> = SUITES.iter().map(|(name, _)| *name).collect();
    if options.list {
        println!("{}", known.join("\n"));
        return ExitCode::SUCCESS;
    }
    let chosen: Vec<&str> = options.suites.iter().map(String::as_str).collect();
    let unknown: Vec<&str> = chosen.iter().copied().filter(|name| !known.contains(name)).collect();
    if !unknown.is_empty() {
        eprintln!("unknown suites: {}", unknown.join(", "));
        return ExitCode::from(2);
    }
    if let Some(seen) = options.worker {
        work(chosen[0], &seen);
        return ExitCode::SUCCESS;
    }
    let jobs = options.jobs.unwrap_or_else(|| std::thread::available_parallelism().map_or(2, Into::into));
    if !run_suites(if chosen.is_empty() { &known } else { &chosen }, jobs) {
        return ExitCode::FAILURE;
    }
    if let Some(contract) = contract() {
        println!("{}", contract.summary());
        if let Ok(path) = std::env::var("JFRS_COVERAGE") {
            write(path, contract.inventory());
        }
    }
    ExitCode::SUCCESS
}
