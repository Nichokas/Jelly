//! Swaps a real Jellyfin for Jelly on one loopback port with a fake systemctl, and back after an
//! HTTP 500.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use clap::Parser;

use crate::harness::upstream::{self, wait_healthy};
use crate::harness::*;

/// The test owns both processes. The fake unit asks it to stop or start Jellyfin.
const SYSTEMCTL: &str = r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$1" in
    list-units) echo 'jellyfin.service loaded active running Jellyfin' ;;
    is-active) test -f active ;;
    start|stop) touch "$1"; while test -f "$1"; do sleep 0.05; done ;;
    *) exit 1 ;;
esac
"#;

/// Kills the trial and the Jelly it started, if the test ends before the trial does.
struct Trial<'a> {
    process: Process,
    state: &'a Path,
    jelly: &'a Path,
}

impl Drop for Trial<'_> {
    fn drop(&mut self) {
        if !self.process.running() {
            return;
        }
        let _ = self.process.child.kill();
        let _ = self.process.child.wait();
        let marker = std::fs::read(self.state.join("cutover.json")).ok().and_then(|bytes| Json::parse(&bytes).ok());
        if let Some(Json::Num(pid)) = marker.as_ref().and_then(|marker| marker.get("jelly_pid"))
            && std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|path| path == self.jelly)
        {
            let _ = Command::new("kill").arg(pid.to_string()).status();
        }
    }
}

fn check(root: &Path, original: &Path, jelly: &Path) {
    let port = free_port();
    let address = &format!("127.0.0.1:{port}");
    let state = root.join("trial");
    let media = mkdir(root.join("media"));
    let password = secret();
    write_executable(root.join("systemctl"), SYSTEMCTL);
    symlink("/bin/false", root.join("docker"));
    let [active, stop, start] = ["active", "stop", "start"].map(|name| root.join(name));
    let launch = || {
        let mut command = upstream::command(original, &root.join("original"), port);
        let server = Process::spawn(command.current_dir(root).stdout(Stdio::null()));
        wait_healthy(address, secs(60));
        write(&active, "");
        server
    };
    let mut server = launch();
    let guest = Client::new(address, None);
    let identity = || guest.get("/System/Info/Public")["Id"].clone();
    let before = identity();

    let mut command = Command::new(repository().join("scripts/jellyup"));
    for (name, _) in std::env::vars().filter(|(name, _)| name.starts_with("JFRS_")) {
        command.env_remove(name);
    }
    command.args(["trial", "--instance", "systemd:jellyfin.service", "--yes-stop-original", "--interval", "0.25"]);
    command.arg("--state").arg(&state).arg("--jelly").arg(jelly).args(["--bind", address]);
    command.env("PATH", format!("{}:{}", root.display(), std::env::var("PATH").unwrap()));
    command.env("JFRS_TMDB_AUTO", "0");
    command.env("JFRS_MEDIA", &media).env("JFRS_ADMIN", "1").env("JFRS_PASSWORD", &password).env("JFRS_USER", "viewer");
    let mut trial = Trial { process: Process::spawn(&mut command), state: &state, jelly };
    let status = wait_for(secs(90), "failover", || {
        if stop.exists() {
            server.stop();
            remove(&active);
            remove(&stop);
            wait_healthy(address, secs(60));
            let client = login(address, "viewer", &password);
            assert!(listdir(state.join("reports")).is_empty());
            // Break Jelly for good, so it answers 500 and jellyup hands the port back.
            database(state.join("jelly.db")).execute("DROP TABLE activity_log", []).unwrap();
            client.call("GET", "/System/ActivityLog/Entries", 500);
        }
        if start.exists() {
            server = launch();
            remove(&start);
        }
        trial.process.child.try_wait().unwrap()
    });
    assert_eq!(status.code(), Some(1));
    let failures = state.join("failures");
    let incidents: Vec<_> = listdir(&failures).into_iter().filter(|name| name.ends_with(".json")).collect();
    let [incident] = &incidents[..] else { panic!("expected one incident, got {incidents:?}") };
    let report = Json::parse(&read(failures.join(incident))).unwrap();
    assert!(report["restored"] == true && report["reason"] == "jelly-report", "{report}");
    assert_eq!(identity(), before);
    assert!(!state.join("cutover.json").exists());
    println!("Jelly's HTTP 500 restored the original Jellyfin on the same port");
}

/// Swap a real Jellyfin for Jelly and back with jellyup.
#[derive(Parser)]
#[command(name = "jellyup-live")]
struct Options {
    /// The Jellyfin 12.4 executable
    jellyfin: PathBuf,
    /// The Jelly executable
    jelly: PathBuf,
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let options = Options::parse_from(arguments);
    let directory = tempfile::tempdir().unwrap();
    check(directory.path(), &options.jellyfin.canonicalize().unwrap(), &options.jelly.canonicalize().unwrap());
    ExitCode::SUCCESS
}
