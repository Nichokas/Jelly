//! Drives unmodified Jellyfin Web 12.4 against Jelly and Jellyfin 12.4.0 and diffs what happened.
//!
//! Each run generates one media fixture, then starts each server on a fresh data directory and runs
//! the same scenarios in a browser: the setup wizard, browsing every library type, editing, playback,
//! user settings, the dashboard, Live TV, SyncPlay and Quick Connect. For every scenario it records
//! the outcome, what the UI rendered, console and page errors, WebSocket message types, and every API
//! request the page made with its status and the shape of its JSON body. The diff lists outcome,
//! status, field, type and render differences.
//!
//! The whole run happens in a private network namespace with only loopback, so neither server, the
//! browser nor ffmpeg can reach another host.

use std::any::Any;
use std::backtrace::Backtrace;
use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clap::Parser;

use self::context::{Ctx, Server, Target};
use self::record::{Report, redact};
use self::scenarios::{SCENARIOS, setup};
use super::browser::Browser;
use crate::harness::{mkdir, pause, read, write};

mod context;
mod diff;
mod fixture;
mod record;
mod scenarios;

const FAKE_PORT: u16 = 18223;
const ADMIN: &str = "admin";
const ADMIN_PW: &str = "e2e-Admin-pw1";
const MOVIE_SECONDS: u64 = 360;
/// Set inside the private network namespace.
const ISOLATED: &str = "JF_E2E_NETNS";

/// Run the Jellyfin Web scenarios on Jelly and Jellyfin and compare the results.
#[derive(Parser)]
#[command(name = "web-e2e")]
struct Options {
    #[arg(long, default_value = "jellyfin,jelly", value_delimiter = ',')]
    targets: Vec<String>,
    /// Run only these scenarios, after the ones that set up the server
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
    /// Only rewrite diff.md from saved reports
    #[arg(long)]
    diff: bool,
    #[arg(long, env = "JF_SCRATCH", default_value = "/scratch/cache", hide = true)]
    scratch: PathBuf,
    /// Where to write <target>.json, diff.md and screenshots [default: web-e2e in $JF_SCRATCH]
    #[arg(long, env = "JF_E2E_OUT")]
    out: Option<PathBuf>,
    /// The extracted Jellyfin Web directory
    #[arg(long, env = "JFRS_WEB", default_value = "/tmp/jfrs-upstream/jellyfin/jellyfin-web")]
    web: PathBuf,
    /// The Jellyfin 12.4.0 executable [default: jellyfin next to the web directory]
    #[arg(long, env = "JFRS_UPSTREAM")]
    upstream: Option<PathBuf>,
    /// Chrome or Chromium (default: the one on PATH)
    #[arg(long, env = "CHROME")]
    chrome: Option<PathBuf>,
}

thread_local! {
    /// Where the last panic happened.
    static TRACE: RefCell<String> = const { RefCell::new(String::new()) };
}

fn message(panic: &(dyn Any + Send)) -> String {
    let text = panic.downcast_ref::<String>().map(String::as_str).or(panic.downcast_ref::<&str>().copied());
    redact(text.unwrap_or("panicked"))
}

fn run_target(target: Target, options: &Options, out: &Path, template: &Path) -> Report {
    let name = target.name();
    let results = out.join(name);
    let directory = results.join("run");
    let _ = std::fs::remove_dir_all(&directory);
    mkdir(&directory);
    fixture::copy_media(template, &directory.join("media"));
    let web = std::path::absolute(&options.web).unwrap();
    let mut server = Server::new(target, &directory, &web, &options.jellyfin());
    server.start();
    let origin = format!("http://{}", server.address);
    let autoplay = "--autoplay-policy=no-user-gesture-required";
    let browser = Browser::launch(options.chrome.as_deref(), &origin, &[autoplay]);
    let mut ctx = Ctx::new(server, &browser);
    for (scenario, run, jelly_only) in SCENARIOS {
        let required = ["setup_wizard", "sign_in", "libraries_add_scan"].contains(scenario);
        if !options.only.is_empty() && !required && !options.only.iter().any(|only| only == scenario) {
            continue;
        }
        ctx.recorder.begin(scenario);
        println!("[{name}] {scenario} ...");
        if *jelly_only && target != Target::Jelly {
            ctx.recorder.end(None, Some("skipped: only runs on jelly".into()));
        } else {
            let done = catch_unwind(AssertUnwindSafe(|| {
                ctx.page.press("Escape");
                run(&mut ctx);
            }));
            let error = done.err().map(|panic| message(&*panic));
            let summary =
                |error: &String| error.lines().take(4).collect::<Vec<_>>().join(" ").chars().take(600).collect();
            ctx.recorder.end(Some(error.is_none()), error.as_ref().map(summary));
            if let Some(error) = error {
                ctx.dump(&results, scenario);
                let trace = TRACE.with_borrow(|trace| redact(trace));
                write(results.join(format!("{scenario}.trace.txt")), format!("{error}\n{trace}"));
            }
        }
        ctx.close_second_page();
        pause(300);
        if let Some(status) = ctx.server.revive() {
            ctx.note(format!("server ended with {status}; restarted"));
            let current = ctx.recorder.current();
            if current.ok == Some(true) {
                (current.ok, current.error) = (Some(false), Some("server exited during the scenario".into()));
            }
        }
        let current = ctx.recorder.current();
        let outcome = current.ok.map_or("SKIP", |ok| if ok { "PASS" } else { "FAIL" });
        println!("[{name}] {scenario}: {outcome} {}", current.error.as_deref().unwrap_or(""));
        let failed = current.ok == Some(false);
        // Finish the setup through the API, so later scenarios still compare.
        match *scenario {
            "setup_wizard" => setup::ensure_wizard(&mut ctx),
            "sign_in" if failed => setup::inject_credentials(&mut ctx),
            "libraries_add_scan" if failed => setup::ensure_libraries(&mut ctx),
            _ => {}
        }
    }
    ctx.recorder.collect();
    ctx.page.close();
    let report = Report { target: name.into(), scenarios: ctx.recorder.scenarios };
    write(out.join(format!("{name}.json")), serde_json::to_string_pretty(&report).unwrap());
    report
}

/// Reruns this command in a user and network namespace whose only interface is loopback.
fn rerun_isolated() -> ExitCode {
    let script = r#"ip link set lo up && exec "$@""#;
    let status = Command::new("unshare")
        .args(["--user", "--map-root-user", "--net", "--", "sh", "-c", script, "sh"])
        .arg(std::env::current_exe().expect("this program has a path"))
        .args(std::env::args_os().skip(1))
        .env(ISOLATED, "1")
        .status();
    ExitCode::from(status.expect("unshare runs").code().unwrap_or(1) as u8)
}

impl Options {
    fn jellyfin(&self) -> PathBuf {
        self.upstream.clone().unwrap_or_else(|| self.web.with_file_name("jellyfin"))
    }
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let options = Options::parse_from(arguments);
    let isolated = std::env::var(ISOLATED).is_ok_and(|value| value == "1");
    if !options.diff && !isolated {
        return rerun_isolated();
    }
    match compare(&options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("{problem}");
            ExitCode::FAILURE
        }
    }
}

fn compare(options: &Options) -> Result<(), String> {
    let out = options.out.clone().unwrap_or_else(|| options.scratch.join("web-e2e"));
    let out = std::path::absolute(mkdir(out)).unwrap();
    let mut failed = Vec::new();
    if !options.diff {
        if !options.web.join("index.html").is_file() {
            return Err(format!("Set JFRS_WEB to a Jellyfin Web directory, not {}", options.web.display()));
        }
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let trace = format!("{}\n{}", info.location().unwrap(), Backtrace::force_capture());
            TRACE.with_borrow_mut(|last| *last = trace);
            hook(info);
        }));
        let template = fixture::template(&out);
        let _fake = fixture::fake(&template);
        for target in &options.targets {
            let target = match target.as_str() {
                "jelly" => Target::Jelly,
                "jellyfin" if options.jellyfin().is_file() => Target::Jellyfin,
                "jellyfin" => {
                    let path = options.jellyfin();
                    return Err(format!(
                        "Set JFRS_UPSTREAM to the Jellyfin 12.4.0 server binary, not {}",
                        path.display()
                    ));
                }
                other => return Err(format!("Unknown target {other}")),
            };
            let report = run_target(target, options, &out, &template);
            println!("{}: {}/{} scenarios passed", report.target, report.passed(), report.scenarios.len());
            let failures = report.scenarios.iter().filter(|scenario| scenario.ok == Some(false));
            failed.extend(failures.map(|scenario| format!("{}/{}", report.target, scenario.name)));
        }
    }
    let load = |name: &str| {
        let path = out.join(format!("{name}.json"));
        path.exists().then(|| serde_json::from_slice::<Report>(&read(path)).expect("a report"))
    };
    if let (Some(jelly), Some(jellyfin)) = (load("jelly"), load("jellyfin")) {
        let path = out.join("diff.md");
        write(&path, diff::markdown(&jelly, &jellyfin));
        println!("Diff: {}", path.display());
    }
    if failed.is_empty() { Ok(()) } else { Err(format!("Failed: {}", failed.join(", "))) }
}
