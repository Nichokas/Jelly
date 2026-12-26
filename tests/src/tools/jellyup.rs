//! Checks scripts/jellyup against a fake systemctl, docker and Jelly. Touches no real service.
//!
//! The fakes are this same program under other names. They share one JSON file with the state of
//! each service and a log of every change.

use std::collections::HashMap;
use std::io::{BufRead, Read};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use sha2::{Digest, Sha256};

use crate::harness::*;
use crate::json;

const UNIT: &str = "jellyfin.service";
const GO: &str = "--yes-stop-original";
const STOPPED: &str = "systemctl stop jellyfin.service";
const STARTED: &str = "systemctl start jellyfin.service";

/// What to do when a test runs this program as one of the fakes.
pub fn fake() -> Option<ExitCode> {
    let state = PathBuf::from(std::env::var_os("FAKE_STATE")?);
    let mut arguments = std::env::args();
    let program = arguments.next()?;
    let arguments: Vec<_> = arguments.collect();
    let failed = match Path::new(&program).file_name()?.to_str()? {
        "jelly" => fake_jelly(&state, &arguments),
        "jellyfin" => {
            pause(60_000);
            false
        }
        tool @ ("systemctl" | "docker") => !fake_control(tool, &state, arguments),
        _ => return None,
    };
    Some(ExitCode::from(failed as u8))
}

fn variable(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

fn load(path: &Path) -> Json {
    Json::parse(&read(path)).unwrap()
}

/// Adds a line to the log and saves the state. The rename keeps a reader from finding a half-written file.
fn save(path: &Path, mut state: Json, line: String) {
    state.obj_mut()["log"].arr_mut().push(line.into());
    let partial = path.with_extension("tmp");
    write(&partial, state.to_string());
    rename(&partial, path);
}

/// Returns whether the command succeeded.
fn fake_control(tool: &str, path: &Path, mut arguments: Vec<String>) -> bool {
    let mut state = load(path);
    if tool == "docker" {
        assert_eq!(arguments.drain(..2).collect::<Vec<_>>(), ["--host", "unix:///var/run/docker.sock"]);
        if !variable("FAKE_DOCKER_DENIED").is_empty() {
            eprintln!("permission denied while trying to connect to the docker API");
            return false;
        }
    }
    let up = if tool == "docker" { "running" } else { "active" };
    let last = arguments.last().unwrap().clone();
    if tool == "systemctl" && last == "jelly" && arguments[0] != "enable" {
        return fake_unit(path, &arguments[0]);
    }
    let is_up = state[tool].get(&last).is_some_and(|status| *status == up);
    match arguments[0].as_str() {
        "list-units" => {
            for (name, status) in state[tool].obj() {
                let detail = if *status == "active" { "running" } else { "dead" };
                println!("{name} loaded {} {detail} Jellyfin Media Server", status.str());
            }
        }
        "ps" if arguments.iter().any(|arg| arg == "--quiet") => {
            let label = last.strip_prefix("label=").unwrap();
            for (id, _) in state["containers"].obj().iter().filter(|(_, container)| container["label"] == label) {
                println!("{id}");
            }
        }
        "ps" => {
            for (name, status) in state[tool].obj() {
                let row = json!({"Names": name, "Image": "jellyfin/jellyfin", "State": status,
                    "Command": "\"/jellyfin/jellyfin --api-key=SECRET\"", "Ports": "0.0.0.0:8096->8096/tcp"});
                println!("{row}");
            }
        }
        "is-active" => return is_up,
        "inspect" if arguments[2] == "{{.HostConfig.AutoRemove}}" => {
            println!("{}", std::env::var("FAKE_AUTO_REMOVE").unwrap_or("false".into()));
        }
        "inspect" if arguments[2] == "container" => {
            if let Some((_, container)) = find_container(&state, &last) {
                // Docker reports a crashing container as restarting, or as running again.
                let crashed = !alive(&container);
                let again = crashed && variable("FAKE_JELLY_MODE") == "crash-loop";
                let status = if crashed && !again { "restarting" } else { "running" };
                println!("{}", json!([{"State": {"Status": status}, "RestartCount": again as i32}]));
                return true;
            }
            if !is_up {
                return false;
            }
            let env = ["JELLYFIN_DATA_DIR=/data", "JELLYFIN_CONFIG_DIR=/config", "JELLYFIN_WEB_DIR=/web"];
            let ports = json!({"8096/tcp": [{"HostIp": "127.0.0.1", "HostPort": variable("FAKE_PORT")}]});
            let info = json!([{"Image": "jf-image", "Config": {"Env": env}, "Mounts": [],
                "HostConfig": {"NetworkMode": "bridge", "PortBindings": ports},
                "NetworkSettings": {"Networks": {"bridge": {}}}}]);
            println!("{info}");
        }
        "inspect" => println!("{is_up}"),
        "run" if last == "--version" => return variable("FAKE_FAILS") != "version",
        "run" => {
            assert!(std::env::var_os("JFRS_PASSWORD").is_none());
            if arguments.iter().any(|arg| arg == "import") {
                save(path, state, arguments.join(" "));
                return variable("FAKE_JELLY_MODE") != "import-breaks";
            }
            assert!(arguments.iter().any(|arg| arg == "--detach"), "{arguments:?}");
            return start_container(path, state, &arguments);
        }
        "logs" => print!("{}", read_text(path.with_file_name("container.log"))),
        "rm" => {
            let Some((id, container)) = find_container(&state, &last) else { return false };
            if !variable("FAKE_RM_FAILS").is_empty() {
                return false;
            }
            kill_container(&container);
            let left = state["containers"].without(&id);
            state.set("containers", left);
            write(path, state.to_string());
        }
        "daemon-reload" | "enable" | "disable" => save(path, state, arguments.join(" ")),
        action @ ("start" | "stop") => {
            if !variable(&format!("FAKE_{}_FAILS", action.to_uppercase())).is_empty() {
                return false;
            }
            let down = if tool == "docker" { "exited" } else { "inactive" };
            state.obj_mut()[tool].set(&last, if action == "start" { up } else { down });
            save(path, state, format!("{tool} {action} {last}"));
        }
        _ => {}
    }
    true
}

/// The ID and record of the container with this ID or name.
fn find_container(state: &Json, wanted: &str) -> Option<(String, Json)> {
    let mut containers = state["containers"].obj().iter();
    let (id, container) = containers.find(|(id, container)| *id == wanted || container["name"] == wanted)?;
    Some((id.clone(), container.clone()))
}

fn alive(container: &Json) -> bool {
    Path::new(&format!("/proc/{}", container["pid"])).exists()
}

fn kill_container(container: &Json) {
    if let Some(pid) = container["pid"].to_string().parse().ok().filter(|pid| *pid > 0) {
        // SAFETY: kill has no memory effects.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        wait_until(secs(10), "the container to stop", || !alive(container));
    }
}

/// `docker run --detach`. As in Docker, a container that cannot start still exists afterwards.
fn start_container(path: &Path, mut state: Json, arguments: &[String]) -> bool {
    let option = |name: &str| arguments[arguments.iter().position(|arg| arg == name).unwrap() + 1].as_str();
    if find_container(&state, option("--name")).is_some() {
        eprintln!("the container name is already in use");
        return false;
    }
    let fails = !variable("FAKE_RUN_FAILS").is_empty();
    let pid = if fails {
        0
    } else {
        let log = std::fs::File::create(path.with_file_name("container.log")).unwrap();
        let mut jelly = Command::new(path.with_file_name("jelly"));
        jelly.current_dir(option("--workdir")).process_group(0);
        jelly.stdin(Stdio::null()).stdout(Stdio::null()).stderr(log).spawn().unwrap().id()
    };
    let id = format!("id-{}", std::process::id());
    let container = json!({"name": option("--name"), "label": option("--label"), "pid": pid});
    state.obj_mut()["containers"].set(&id, container);
    save(path, state, arguments.join(" "));
    if fails {
        eprintln!("port is already allocated");
    } else {
        println!("{id}");
    }
    !fails
}

/// The unit that `jellyup install` writes. It runs the installed files, so a test sees which ones took over.
fn fake_unit(path: &Path, action: &str) -> bool {
    let host = path.with_file_name("host");
    let saved = host.join("jelly.pid");
    let pid: Option<i32> = std::fs::read_to_string(&saved).ok().and_then(|pid| pid.parse().ok());
    // A process that ended but was not reaped has an empty command line.
    let up = || pid.is_some_and(|pid| std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| !line.is_empty()));
    if action == "is-active" {
        println!("{}", if up() { "active" } else { "inactive" });
        return up();
    }
    if action == "stop" {
        if up() {
            // SAFETY: kill has no memory effects.
            unsafe { libc::kill(pid.unwrap(), libc::SIGTERM) };
        }
        wait_until(secs(60), "the end of the Jelly service", || !up());
        save(path, load(path), "systemctl stop jelly".into());
        return true;
    }
    assert_eq!(action, "start");
    save(path, load(path), "systemctl start jelly".into());
    let state = host.join("var/lib/jelly");
    let mut service = Command::new("python3");
    service.arg(host.join("opt/jelly/jellyup")).args(["trial", "--instance", "systemd:jellyfin.service", GO]);
    service.arg("--jelly").arg(host.join("opt/jelly/jelly")).arg("--state").arg(&state);
    service.arg("--import-from").arg(host.join("var/lib/jellyfin")).arg(host.join("etc/jellyfin"));
    service.args(["--interval", ".3", "--bind", &format!("127.0.0.1:{}", variable("FAKE_PORT"))]);
    let journal = std::fs::File::options().create(true).append(true).open(host.join("journal")).unwrap();
    service.current_dir(state).stdin(Stdio::null()).stdout(Stdio::null()).stderr(journal);
    write(saved, service.spawn().unwrap().id().to_string());
    true
}

/// Returns whether Jelly failed. `FAKE_JELLY_MODE` says how.
fn fake_jelly(path: &Path, arguments: &[String]) -> bool {
    let mode = variable("FAKE_JELLY_MODE");
    assert!(std::env::var_os("JFRS_NFO_SAVER").is_none());
    if arguments.first().is_some_and(|command| command == "import") {
        assert!(std::env::var_os("JFRS_PASSWORD").is_none());
        let state = load(path);
        let running = state["systemctl"][UNIT] == "active";
        save(path, state, format!("{} {}", arguments.join(" "), if running { "beside" } else { "after" }));
        return mode == "import-breaks" || mode == "late-import-breaks" && !running;
    }
    let reports = variable("JELLY_REPORT_DIR");
    let cwd = std::env::current_dir().unwrap();
    let own_id = std::env::var("JFRS_IMPORT_OWN_ID").ok();
    let seen = json!({"cwd": cwd.to_str().unwrap(), "db": variable("JFRS_DB"), "reports": reports, "own_id": own_id});
    write(variable("FAKE_JELLY_SEEN"), seen.to_string());
    if mode.starts_with("crash") {
        eprintln!("fake Jelly crashed");
        return true;
    }
    let (started, behaviour) = (Instant::now(), mode.clone());
    let listener = std::net::TcpListener::bind(variable("JFRS_BIND")).unwrap();
    let _server = Fake::serve_on(listener, move |_| {
        let sick = behaviour == "never-healthy" || behaviour == "unhealthy" && started.elapsed() > secs(1);
        Reply::new(if sick { 500 } else { 200 }, "", "Healthy")
    });
    pause(1000);
    if mode == "report" {
        write(Path::new(&reports).join("jelly-panic.json"), "{}");
    }
    if mode != "exit" {
        pause(3_600_000);
    }
    false
}

fn mode(path: &Path) -> u32 {
    path.metadata().unwrap().permissions().mode() & 0o777
}

/// A directory that only its owner can read.
fn private(path: &Path) {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path).unwrap();
}

struct Rig {
    root: PathBuf,
    jelly: PathBuf,
    services: PathBuf,
    seen: PathBuf,
    runs: std::cell::Cell<u32>,
}

type Env<'a> = &'a [(&'a str, &'a str)];

/// A failed check must not leave a detached Jelly behind.
impl Drop for Rig {
    fn drop(&mut self) {
        if self.services.exists() {
            load(&self.services)["containers"].obj().values().for_each(kill_container);
        }
    }
}

impl Rig {
    fn new(root: &Path) -> Rig {
        let bin = mkdir(root.join("bin"));
        let program = std::env::current_exe().unwrap();
        for tool in ["systemctl", "docker"] {
            symlink(&program, bin.join(tool));
        }
        symlink(&program, root.join("jellyfin"));
        let jelly = root.join("jelly");
        copy(program, &jelly);
        mkdir(root.join("media"));
        let (services, seen) = (root.join("services.json"), root.join("seen.json"));
        Rig { root: root.into(), jelly, services, seen, runs: 0.into() }
    }

    /// Puts the services in these states, clears the log and names a new trial directory.
    fn reset_to(&self, systemd: &str, docker: &str) -> PathBuf {
        let services = json!({"systemctl": {UNIT: systemd}, "docker": {"jf": docker}, "containers": {}, "log": []});
        write(&self.services, services.to_string());
        self.runs.set(self.runs.get() + 1);
        self.root.join(format!("state{}", self.runs.get()))
    }

    fn reset(&self) -> PathBuf {
        self.reset_to("active", "running")
    }

    fn status(&self) -> String {
        load(&self.services)["systemctl"][UNIT].str().into()
    }

    fn containers(&self) -> Vec<String> {
        load(&self.services)["containers"].obj().keys().cloned().collect()
    }

    /// Adds a container that belongs to someone else.
    fn add_container(&self, name: &str) {
        let mut services = load(&self.services);
        let container = json!({"name": name, "label": "jellyup.state=/elsewhere", "pid": 0});
        services.obj_mut()["containers"].set("foreign", container);
        write(&self.services, services.to_string());
    }

    #[track_caller]
    fn logged<const N: usize>(&self, expected: [&str; N]) {
        assert_eq!(load(&self.services)["log"], expected);
    }

    fn jellyup(&self, arguments: &[&str], env: Env) -> Command {
        let mut command = Command::new("python3");
        command.arg(repository().join("scripts/jellyup")).args(arguments);
        let path = format!("{}:{}", self.root.join("bin").display(), variable("PATH"));
        command.env("PATH", path).env("JFRS_MEDIA", self.root.join("media")).env("JFRS_PASSWORD", "test");
        command.env("FAKE_STATE", &self.services).env("FAKE_JELLY_SEEN", &self.seen).env("FAKE_JELLY_MODE", "ok");
        command.envs(env.iter().copied()).stdout(Stdio::piped()).stderr(Stdio::piped());
        command
    }

    /// Exit status, stdout and stderr.
    fn run(&self, arguments: &[&str], env: Env) -> (i32, String, String) {
        let done = self.jellyup(arguments, env).output().unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (done.status.code().unwrap_or(-1), text(done.stdout), text(done.stderr))
    }

    /// Starts a trial. An `--instance` in `extra` replaces the usual one.
    fn start(&self, state: &Path, extra: &[&str], env: Env) -> Process {
        // The service runs jellyup inside the state directory, as Jelly itself does.
        private(state);
        let bind = format!("127.0.0.1:{}", free_port());
        let (jelly, directory) = (self.jelly.to_str().unwrap(), state.to_str().unwrap());
        let mut arguments = vec!["trial", "--instance", "systemd:jellyfin.service", "--jelly", jelly, "--state"];
        arguments.extend([directory, "--bind", &bind, "--interval", ".3"]);
        arguments.extend(extra);
        Process::spawn(self.jellyup(&arguments, env).current_dir(state).stdout(Stdio::null()))
    }

    fn trial(&self, state: &Path, extra: &[&str], env: Env) -> (i32, String) {
        finish(self.start(state, extra, env))
    }

    /// Starts Jelly on `bind`, next to a Jellyfin that keeps running.
    fn beside(&self, state: &Path, bind: &str, extra: &[&str], env: Env) -> Process {
        let (jelly, directory) = (self.jelly.to_str().unwrap(), state.to_str().unwrap());
        let arguments = [&["beside", "--jelly", jelly, "--state", directory, "--bind", bind], extra].concat();
        Process::spawn(self.jellyup(&arguments, env).stdout(Stdio::null()))
    }

    /// Runs a trial that must change nothing. Returns what it said.
    fn refuse(&self, state: &Path, extra: &[&str], env: Env) -> String {
        let (code, error) = self.trial(state, extra, env);
        assert_ne!(code, 0, "{error}");
        self.logged([]);
        error
    }

    /// Runs a trial that must fail, restore the original and leave one sanitized record.
    fn fail(&self, reason: &str, extra: &[&str], env: Env) -> Json {
        let state = self.reset();
        let (code, error) = self.trial(&state, extra, env);
        assert!(code == 1 && self.status() == "active", "{reason}: {error}");
        let records = failures(&state);
        let [record] = &records[..] else { panic!("one record, not {records:?}") };
        let data = load(record);
        assert!(data["reason"] == reason && data["restored"] == true, "{data}");
        let mut keys: Vec<_> = data.obj().keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["detail", "instance", "jelly_reports", "reason", "restored", "time", "version"]);
        assert_eq!(mode(record), 0o600);
        assert!(!state.join("cutover.json").exists());
        data
    }
}

fn finish(mut trial: Process) -> (i32, String) {
    let status = trial.wait(secs(60)).expect("the trial ends");
    let mut error = String::new();
    trial.child.stderr.take().unwrap().read_to_string(&mut error).unwrap();
    (status.code().unwrap_or(-1), error)
}

fn failures(state: &Path) -> Vec<PathBuf> {
    let folder = state.join("failures");
    let names = if folder.exists() { listdir(&folder) } else { vec![] };
    let records = names.iter().filter(|name| name.starts_with("jellyup-") && name.ends_with(".json"));
    records.map(|name| folder.join(name)).collect()
}

pub fn main(_arguments: Vec<String>) -> ExitCode {
    container();
    let directory = tempfile::tempdir().unwrap();
    let rig = Rig::new(directory.path());
    detect(&rig);
    trials(&rig);
    interruptions(&rig);
    install(&rig);
    let installed = Installed::new(&rig);
    update(&installed);
    channels(&installed);
    drop(installed);
    beside(&rig);
    docker_beside(&rig);
    println!(
        "ok: jellyup detect, timed trial, docker, import, failure kinds, Ctrl-C, killed trial, refusals, install, update, channels, beside, wait"
    );
    ExitCode::SUCCESS
}

/// Detection is read-only and never prints command lines.
fn detect(rig: &Rig) {
    rig.reset();
    let mut stray = Command::new(rig.root.join("jellyfin"));
    let stray = Process::spawn(stray.arg("--api-key=SECRET").env("FAKE_STATE", &rig.services));
    pause(300);
    let before = read(&rig.services);
    let (code, out, error) = rig.run(&["detect", "--json"], &[]);
    assert_eq!(code, 0, "{error}");
    let instances = Json::parse(out.as_bytes()).unwrap()["instances"].clone();
    for id in ["systemd:jellyfin.service", "docker:jf"] {
        assert!(instances.find("id", id)["supported"].truthy(), "{instances}");
    }
    assert_eq!(instances.find("id", format!("process:{}", stray.pid()))["supported"], false);
    assert!(!out.contains("SECRET") && read(&rig.services) == before);
}

/// What the fake Jelly notes about its environment when jellyup runs it on `state`.
fn environment(state: &Path, own_id: impl Into<Json>) -> Json {
    let text = |path: &Path| path.to_str().unwrap().to_string();
    json!({"cwd": text(state), "db": text(&state.join("jelly.db")), "reports": text(&state.join("reports")),
        "own_id": own_id.into()})
}

fn trials(rig: &Rig) {
    // A timed trial stops the original, runs Jelly on separate state and restores. No record.
    let state = rig.reset();
    let reports = state.join("reports");
    private(&state);
    std::fs::DirBuilder::new().mode(0o755).create(&reports).unwrap();
    write(reports.join("jelly-old.json"), "{}");
    let (code, error) =
        rig.trial(&state, &[GO, "--duration", "2"], &[("JFRS_NFO_SAVER", "1"), ("JFRS_IMPORT_OWN_ID", "1")]);
    assert_eq!(code, 0, "{error}");
    rig.logged([STOPPED, STARTED]);
    assert_eq!(load(&rig.seen), environment(&state, Json::Null));
    assert_eq!(mode(&reports), 0o700);
    assert!(failures(&state).is_empty() && !state.join("cutover.json").exists());

    // Docker instances go through docker stop and docker start.
    let docker = [GO, "--instance", "docker:jf"];
    let (code, error) = rig.trial(&rig.reset(), &[&docker[..], &["--duration", "1"]].concat(), &[]);
    assert_eq!(code, 0, "{error}");
    rig.logged(["docker stop jf", "docker start jf"]);
    let error = rig.refuse(&rig.reset(), &docker, &[("FAKE_AUTO_REMOVE", "true")]);
    assert!(error.contains("docker stop"), "{error}");

    // Every failure restores the original and writes one sanitized record.
    let broken = |reason: &str, mode: &str, extra: &[&str]| {
        rig.fail(reason, &[&[GO], extra].concat(), &[("FAKE_JELLY_MODE", mode)])
    };
    broken("startup-failed", "crash", &[]);
    broken("startup-failed", "never-healthy", &["--start-timeout", "2"]);
    broken("health-failed", "unhealthy", &[]);
    broken("jelly-exited", "exit", &[]);
    assert_eq!(broken("jelly-report", "report", &[])["jelly_reports"], ["jelly-panic.json"]);
    let data = rig.fail("stop-original-failed", &[GO], &[("FAKE_STOP_FAILS", "1")]);
    assert_eq!(data["instance"], "systemd:jellyfin.service");

    // When the original does not start again, the marker stays for `restore`, which is safe to repeat.
    let state = rig.reset();
    let (code, error) = rig.trial(&state, &[GO, "--duration", "0.5"], &[("FAKE_START_FAILS", "1")]);
    assert!(code == 1 && error.contains("jellyup restore"), "{error}");
    let records = failures(&state);
    assert_eq!(records.len(), 1);
    let failure = load(&records[0]);
    assert!(failure["reason"] == "restore-failed" && failure["restored"] == false);
    assert!(state.join("cutover.json").exists() && rig.status() == "inactive");
    for _ in 0..2 {
        assert_eq!(rig.run(&["restore", "--state", state.to_str().unwrap()], &[]).0, 0);
    }
    assert!(!state.join("cutover.json").exists() && rig.status() == "active");
    rig.logged([STOPPED, STARTED]);

    // An import runs beside the original and again once it has stopped. The hold file spans the trial.
    let import = [GO, "--import-from", "/data", "/config"];
    let hold = rig.root.join("hold");
    let extra = [&import[..], &["--hold", hold.to_str().unwrap(), "--duration", "2"]].concat();
    let mut trial = rig.start(&rig.reset(), &extra, &[("JFRS_PASSWORD", "")]);
    wait_until(secs(20), "the hold file", || {
        assert!(trial.running());
        hold.exists()
    });
    let (code, error) = finish(trial);
    assert!(code == 0 && !hold.exists(), "{error}");
    rig.logged(["import /data /config beside", STOPPED, "import /data /config after", STARTED]);
    let (code, error) = rig.trial(&rig.reset(), &import, &[("FAKE_JELLY_MODE", "import-breaks")]);
    assert_ne!(code, 0, "{error}");
    rig.logged(["import /data /config beside"]);
    // Relative folders start at the caller's directory. `start` runs jellyup inside the state directory.
    let state = rig.reset();
    let relative = [GO, "--import-from", "data", "config"];
    let (code, error) = rig.trial(&state, &relative, &[("FAKE_JELLY_MODE", "import-breaks")]);
    assert_ne!(code, 0, "{error}");
    let folder = state.display();
    rig.logged([&format!("import {folder}/data {folder}/config beside")]);
    rig.fail("import-failed", &import, &[("FAKE_JELLY_MODE", "late-import-breaks")]);
}

fn interruptions(rig: &Rig) {
    // Ctrl-C ends the trial and restores without a failure record.
    let state = rig.reset();
    let trial = rig.start(&state, &[GO], &[]);
    wait_until(secs(20), "the cutover", || rig.seen.exists() && rig.status() != "active");
    pause(1500);
    let (code, _, error) = rig.run(&["restore", "--state", state.to_str().unwrap()], &[]);
    assert!(code != 0 && error.contains("another jellyup"), "{error}");
    rig.logged([STOPPED]);
    trial.signal(libc::SIGINT);
    let (code, error) = finish(trial);
    assert!(code == 0 && rig.status() == "active" && failures(&state).is_empty(), "{error}");

    // A killed trial leaves a marker. restore stops the orphan Jelly and starts the original.
    let state = rig.reset();
    remove(&rig.seen);
    let mut trial = rig.start(&state, &[GO], &[]);
    let marker = state.join("cutover.json");
    let saved = wait_for(secs(20), "Jelly's pid in the marker", || {
        marker.exists().then(|| load(&marker)).filter(|marker| marker.has("jelly_pid"))
    });
    trial.signal(libc::SIGKILL);
    trial.wait(secs(10)).expect("the trial dies");
    // The trial can die between starting Jelly and saving its pid.
    write(&marker, saved.without("jelly_pid").to_string());
    assert_eq!(rig.status(), "inactive");
    let (code, _, error) = rig.run(&["restore", "--state", state.to_str().unwrap()], &[]);
    assert!(code == 0 && rig.status() == "active" && !marker.exists(), "{error}");
    assert!(!Path::new(&format!("/proc/{}", saved["jelly_pid"])).exists());

    // Refusals change nothing.
    rig.refuse(&rig.reset(), &[], &[]);
    for instance in ["systemd:other.service", "process:1"] {
        rig.refuse(&rig.reset(), &[GO, "--instance", instance], &[]);
    }
    for bad in [("JFRS_PASSWORD", ""), ("JFRS_MEDIA", "relative")] {
        rig.refuse(&rig.reset(), &[GO], &[bad]);
    }
    let state = rig.reset();
    private(&state);
    write(state.join("jellyfin.db"), "keep");
    rig.refuse(&state, &[GO], &[]);
    assert_eq!(read(state.join("jellyfin.db")), b"keep");
    let error = rig.refuse(&rig.reset_to("inactive", "running"), &[GO], &[]);
    assert!(error.contains("not running"), "{error}");
}

/// Jelly runs next to a Jellyfin that is never stopped, under its own server id.
fn check_beside(rig: &Rig, state: &Path, mut running: Process) {
    wait_until(secs(20), "Jelly to start", || {
        if !running.running() {
            let mut error = String::new();
            running.child.stderr.take().unwrap().read_to_string(&mut error).unwrap();
            panic!("{error}");
        }
        rig.seen.exists() && !read(&rig.seen).is_empty()
    });
    // jellyup says where Jelly answers once it is healthy.
    let mut lines = std::io::BufReader::new(running.child.stderr.take().unwrap()).lines();
    let line = lines.find(|line| line.as_ref().unwrap().contains("serves on"));
    assert!(line.is_some(), "jellyup never said that Jelly serves");
    assert_eq!(load(&rig.seen), environment(state, "1"));
    running.signal(libc::SIGINT);
    let status = running.wait(secs(30)).expect("jellyup stops");
    assert!(status.success(), "{:?}", lines.collect::<Vec<_>>());
}

fn beside(rig: &Rig) {
    let import = ["--import-from", "/data", "/config"];
    let free = || format!("127.0.0.1:{}", free_port());
    let state = rig.reset();
    remove(&rig.seen);
    let running = rig.beside(&state, &free(), &import, &[("JFRS_PASSWORD", "secret"), ("JFRS_NFO_SAVER", "1")]);
    check_beside(rig, &state, running);
    rig.logged(["import /data /config beside"]);
    assert_eq!(rig.status(), "active");

    let refused = |state: &Path, bind: &str, extra: &[&str], mode: &str, message: &str| {
        let (code, error) = finish(rig.beside(state, bind, extra, &[("FAKE_JELLY_MODE", mode)]));
        assert!(code != 0 && error.contains(message), "{error}");
        assert_eq!(rig.status(), "active");
    };
    // Jellyfin keeps its port, so a busy one stops jellyup before it copies anything.
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    refused(&rig.reset(), &taken.local_addr().unwrap().to_string(), &import, "ok", "in use");
    rig.logged([]);

    refused(&rig.reset(), &free(), &["--import-from", "data", "config"], "import-breaks", "import failed");
    let here = std::env::current_dir().unwrap();
    rig.logged([&format!("import {0}/data {0}/config beside", here.display())]);

    refused(&rig.reset(), &free(), &import, "import-breaks", "import failed");
    refused(&rig.reset(), &free(), &import, "crash", "before it was healthy");
    refused(&rig.reset(), &free(), &[], "ok", "--import-from");
}

fn docker_beside(rig: &Rig) {
    rig.reset();
    let original = Fake::serve(|_| Reply::new(200, "", "Healthy"));
    let port = original.port.to_string();
    let env = [("FAKE_PORT", port.as_str()), ("JFRS_PASSWORD", "private-password")];
    let (code, _, error) = rig.run(&["wait", "--container", "jf"], &env);
    assert_eq!(code, 0, "{error}");
    assert_eq!(original.log()[0].path(), "/health");
    let state = rig.reset();
    let both = ["beside", "--docker", "--jelly", "j", "--state", state.to_str().unwrap(), "--container", "jf"];
    assert_eq!(rig.run(&both, &env).0, 2);
    rig.logged([]);

    let data = mkdir(rig.root.join("data"));
    let config = mkdir(rig.root.join("config"));
    let media = rig.root.join("media");
    let nested = data.join("jelly");
    let invalid = [
        "beside",
        "--docker",
        "--state",
        nested.to_str().unwrap(),
        "--import-from",
        data.to_str().unwrap(),
        config.to_str().unwrap(),
    ];
    let (code, _, error) = rig.run(&invalid, &env);
    assert!(code != 0 && error.contains("separate") && !nested.exists(), "{error}");
    rig.logged([]);

    for container in [false, true] {
        let state = rig.reset();
        let bind = format!("127.0.0.1:{}", free_port());
        let mut args = vec!["beside", "--docker", "--state", state.to_str().unwrap(), "--bind", &bind];
        if container {
            args.extend(["--container", "jf", "--media", "/movies"]);
        } else {
            args.extend(["--import-from", data.to_str().unwrap(), config.to_str().unwrap()]);
        }
        remove(&rig.seen);
        let run =
            |mode| finish(Process::spawn(&mut rig.jellyup(&args, &[&env[..], &[("FAKE_JELLY_MODE", mode)]].concat())));
        let (code, error) = run("ok");
        assert!(code == 0 && error.contains(&format!("serves on {bind}")), "{error}");
        assert!(error.contains("docker rm --force jelly"), "{error}");
        upstream::wait_healthy(&bind, secs(5));
        assert_eq!(load(&rig.seen), environment(&state, "1"));
        let services = load(&rig.services);
        let [import, serve] = &services["log"].arr()[..] else { panic!("{services}") };
        for call in [import.str(), serve.str()] {
            assert!(!call.contains("JFRS_PASSWORD") && !call.contains("private-password"), "{call}");
            assert!(
                call.contains("--env JFRS_IMPORT_OWN_ID") && call.contains("ghcr.io/nichokas/jelly:alpha"),
                "{call}"
            );
            assert!(call.contains(&format!("--volume {0}:{0} ", state.display())), "{call}");
            if container {
                assert!(call.contains("--volumes-from jf:ro") && call.contains("JFRS_MEDIA=/movies"), "{call}");
            } else {
                assert!(call.contains(&format!("--volume {0}:{0}:ro", media.display())), "{call}");
                for folder in [&data, &config] {
                    assert_eq!(call.contains(&format!("--volume {0}:{0}:ro", folder.display())), call == import.str());
                }
            }
        }
        assert!(serve.str().starts_with("run --detach --restart unless-stopped --init "), "{serve}");
        assert!(import.str().starts_with("run --rm --init ") && !import.str().contains("--restart"), "{import}");
        assert!(
            import.str().contains("--network none") && import.str().contains("ghcr.io/nichokas/jelly:alpha import ")
        );
        assert!(serve.str().contains(&format!("--publish {bind}:8096/tcp")) && !serve.str().contains("--network"));
        assert!(services["systemctl"][UNIT] == "active" && services["docker"]["jf"] == "running");

        // The same command copies again and replaces the container.
        let first = rig.containers();
        let (code, error) = run("ok");
        assert_eq!(code, 0, "{error}");
        let second = rig.containers();
        assert!(first.len() == 1 && second.len() == 1 && first != second, "{first:?} {second:?}");
        let services = load(&rig.services);
        assert_eq!(services["log"].arr()[2..], [import.clone(), serve.clone()]);
        upstream::wait_healthy(&bind, secs(5));
        let (code, error) = run("import-breaks");
        assert!(code == 1 && error.contains("Jelly is not running"), "{error}");
        assert!(rig.containers().is_empty());
    }
    failed_starts(rig, &env);
}

/// A container that does not become healthy is removed, and no other container is touched.
fn failed_starts(rig: &Rig, env: Env) {
    let start = |state: &Path, extra: &[&str], more: Env| {
        let bind = format!("127.0.0.1:{}", free_port());
        let usual = ["beside", "--docker", "--container", "jf", "--media", "/movies", "--bind", &bind, "--state"];
        let args = [&usual[..], &[state.to_str().unwrap()], extra].concat();
        Process::spawn(&mut rig.jellyup(&args, &[env, more].concat()))
    };
    let never = ("FAKE_JELLY_MODE", "never-healthy");
    for (more, extra, messages) in [
        (("FAKE_JELLY_MODE", "crash"), &[][..], ["before it was healthy", "fake Jelly crashed"]),
        (("FAKE_JELLY_MODE", "crash-loop"), &[], ["before it was healthy", "fake Jelly crashed"]),
        (never, &["--start-timeout", "1"], ["not healthy after 1.0s"; 2]),
        (("FAKE_RUN_FAILS", "1"), &[], ["could not start", "port is already allocated"]),
    ] {
        let state = rig.reset();
        rig.add_container("other");
        let (code, error) = finish(start(&state, extra, &[more]));
        assert!(code == 1 && messages.iter().all(|message| error.contains(message)), "{error}");
        assert_eq!(rig.containers(), ["foreign"], "{error}");
    }
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        let state = rig.reset();
        rig.add_container("other");
        let running = start(&state, &[], &[never]);
        wait_until(secs(20), "the container", || rig.containers().len() == 2);
        running.signal(signal);
        let (code, error) = finish(running);
        assert_eq!(code, 128 + signal, "{error}");
        assert_eq!(rig.containers(), ["foreign"], "{error}");
    }
    let state = rig.reset();
    rig.add_container("jelly");
    let (code, error) = finish(start(&state, &[], &[]));
    assert!(code == 1 && error.contains("already exists"), "{error}");
    assert_eq!(rig.containers(), ["foreign"]);
    rig.logged([]);

    // A container that Docker did not remove is reported, because its restart policy still applies.
    let state = rig.reset();
    let (code, error) = finish(start(&state, &[], &[("FAKE_JELLY_MODE", "crash"), ("FAKE_RM_FAILS", "1")]));
    assert!(code == 1 && error.contains("could not confirm"), "{error}");
    assert_eq!(rig.containers().len(), 1);

    // A trial outside a container does not share the database either.
    let state = rig.reset();
    let (code, error) = finish(start(&state, &[], &[]));
    assert!(code == 0 && rig.containers().len() == 1, "{error}");
    let log = load(&rig.services)["log"].clone();
    let bind = format!("127.0.0.1:{}", free_port());
    let import = ["--import-from", "/data", "/config"];
    for unsure in [[("FAKE_RM_FAILS", "1")], [("FAKE_DOCKER_DENIED", "1")]] {
        for (code, error) in [finish(rig.beside(&state, &bind, &import, &unsure)), rig.trial(&state, &[GO], &unsure)] {
            assert!(code == 1 && error.contains("could not confirm that no Jelly container"), "{error}");
        }
    }
    assert_eq!(load(&rig.services)["log"], log);
    let (code, error) = rig.trial(&state, &[GO, "--duration", "1"], &[]);
    assert_eq!(code, 0, "{error}");
    assert!(rig.containers().is_empty());

    // A packaged install runs under an account that cannot use Docker.
    let state = rig.reset();
    let (code, error) = rig.trial(&state, &[GO, "--duration", "1"], &[("FAKE_DOCKER_DENIED", "1")]);
    assert_eq!(code, 0, "{error}");

    // Outside a container, Jelly takes over the same state instead of sharing its database.
    let state = rig.reset();
    let (code, error) = finish(start(&state, &[], &[]));
    assert!(code == 0 && rig.containers().len() == 1, "{error}");
    remove(&rig.seen);
    let native = rig.beside(&state, &format!("127.0.0.1:{}", free_port()), &["--import-from", "/data", "/config"], &[]);
    check_beside(rig, &state, native);
    assert!(rig.containers().is_empty());
}

/// Installs into a fake root. Every refusal must leave it empty.
fn install(rig: &Rig) {
    let (root, calls) = (rig.root.join("host"), rig.root.join("calls"));
    for tool in ["id", "useradd", "runuser"] {
        let script = format!("#!/bin/sh\necho {tool} \"$@\" >> {}\n[ \"$FAKE_FAILS\" != {tool} ]\n", calls.display());
        write_executable(rig.root.join("bin").join(tool), script);
    }
    let media = rig.root.join("media").to_str().unwrap().to_string();
    let jelly = rig.jelly.to_str().unwrap();
    let install = |media: &str, jelly: &str, env: Env| {
        let root = root.to_str().unwrap();
        let options = ["install", "--media", media, "--jelly", jelly, "--root", root, "--yes-replace-jellyfin"];
        let (code, _, error) = rig.run(&options, env);
        (code, error)
    };
    let refused = |message: &str, media: &str, jelly: &str, env: Env| {
        let (code, error) = install(media, jelly, env);
        assert!(code != 0 && error.contains(message), "{error}");
        rig.logged([]);
        assert!(!root.join("opt").exists() && !root.join("etc/systemd").exists(), "{error}");
    };

    rig.reset();
    refused("packaged Jellyfin layout", &media, jelly, &[]);
    for name in ["var/lib/jellyfin/data/jellyfin.db", "etc/jellyfin/system.xml"] {
        mkdir(root.join(name).parent().unwrap());
        write(root.join(name), "");
    }
    refused("Build it first", &media, rig.root.join("missing").to_str().unwrap(), &[]);
    for (message, media) in [
        ("--media must be", format!("{media}/%h").as_str()),
        ("--media must be", "media"),
        ("holds only your media", "/var/lib"),
        ("--media must be", "/"),
    ] {
        refused(message, media, jelly, &[]);
    }
    refused("cannot read", &media, jelly, &[("FAKE_FAILS", "runuser")]);
    rig.reset_to("inactive", "running");
    refused("running jellyfin.service", &media, jelly, &[]);

    rig.reset();
    let (code, error) = install(&media, jelly, &[("FAKE_FAILS", "id")]);
    assert_eq!(code, 0, "{error}");
    assert!(read_text(calls).contains("useradd --system"));
    let nightly = "enable --now jelly-update.timer";
    rig.logged(["daemon-reload", "enable --now --no-block jelly", "daemon-reload", nightly]);
    let service = read_text(root.join("etc/systemd/system/jelly-update.service"));
    assert!(service.contains("\nExecStart=/opt/jelly/jellyup update --from releases --unless-in-use\n"), "{service}");
    let unit = root.join("etc/systemd/system/jelly.service");
    let text = read_text(&unit);
    assert!(text.contains(&format!("JFRS_MEDIA={media}\n")) && text.contains(&format!("RequiresMountsFor={media}\n")));
    assert!(!text.contains("/srv/media") && text.contains("ProtectHome=yes"));
    assert!(read(root.join("opt/jelly/jelly")) == read(&rig.jelly));
    for name in [
        "opt/jelly/jellyup",
        "etc/polkit-1/rules.d/49-jelly.rules",
        "etc/systemd/system/jellyfin.service.d/90-jelly.conf",
    ] {
        assert!(root.join(name).is_file(), "{name}");
    }
    remove(&unit);
    let (code, error) = install("/home", jelly, &[]);
    assert!(code == 0 && read_text(&unit).contains("ProtectHome=read-only"), "{error}");
    // A second run must not overwrite a unit that its owner edited.
    write(&unit, "edited");
    let (code, error) = install(&media, jelly, &[]);
    assert!(code != 0 && error.contains("exists") && read_text(&unit) == "edited", "{error}");
}

/// The Jelly that `install` left in the fake root, and a Jellyfin that serves its port whenever it runs.
struct Installed<'a> {
    rig: &'a Rig,
    host: PathBuf,
    port: String,
    /// Milliseconds that Jellyfin keeps answering after it was told to stop.
    linger: Arc<AtomicU64>,
    /// Whether Jellyfin answers that it is not healthy.
    sick: Arc<AtomicBool>,
}

impl Drop for Installed<'_> {
    fn drop(&mut self) {
        self.systemctl("stop");
    }
}

impl Installed<'_> {
    fn new(rig: &Rig) -> Installed<'_> {
        let (port, linger) = (free_port(), Arc::<AtomicU64>::default());
        let sick = Arc::<AtomicBool>::default();
        let (services, wait, ill) = (rig.services.clone(), linger.clone(), sick.clone());
        // Ends with the test directory.
        std::thread::spawn(move || {
            let mut jellyfin = None;
            while let Ok(state) = std::fs::read(&services) {
                // A test may be writing the file.
                let status = Json::parse(&state).map(|state| state["systemctl"][UNIT] == "active");
                match status {
                    Ok(true) if jellyfin.is_none() => {
                        let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
                        jellyfin = {
                            let ill = ill.clone();
                            let status = move || if ill.load(Ordering::SeqCst) { 503 } else { 200 };
                            Some(Fake::serve_on(listener, move |_| Reply::new(status(), "", "Healthy")))
                        };
                    }
                    Ok(false) if jellyfin.is_some() => {
                        pause(wait.load(Ordering::SeqCst));
                        jellyfin = None;
                    }
                    _ => {}
                }
                pause(20);
            }
        });
        Installed { rig, host: rig.root.join("host"), port: port.to_string(), linger, sick }
    }

    fn systemctl(&self, action: &str) {
        let like = self.rig.jellyup(&[], &[("FAKE_PORT", &self.port)]);
        let mut command = Command::new(self.rig.root.join("bin/systemctl"));
        command.envs(like.get_envs().filter_map(|(name, value)| Some((name, value?))));
        run(command.args([action, "jelly"]));
    }

    /// Puts the old Jelly and its database back, and starts it unless the test wants it stopped.
    fn reset(&self, start: bool) {
        self.systemctl("stop");
        self.rig.reset();
        let state = self.host.join("var/lib/jelly");
        if state.exists() {
            remove_dir(&state);
        }
        private(&state);
        write(state.join("jelly.db"), "watched");
        write(state.join("jelly.db-wal"), "recent");
        write_executable(self.host.join("opt/jelly/jelly"), self.build("old", "ok"));
        // Versions before `update` did not record the address.
        let script =
            read_text(repository().join("scripts/jellyup")).replace(", 'address': [host, port]", "") + "# old\n";
        write_executable(self.host.join("opt/jelly/jellyup"), script);
        if start {
            self.systemctl("start");
            wait_until(secs(20), "the old Jelly", || self.serving());
        }
    }

    /// A Jelly that behaves as `mode` says. Every one but the old one changes the database it opens.
    fn build(&self, version: &str, mode: &str) -> String {
        let jelly = self.rig.jelly.display();
        let number = if version == "old" { "0.1.0-alpha.2" } else { "0.1.0-alpha.10" };
        let migrate =
            if version == "old" { "" } else { "for end in '' -wal -shm; do echo new >> \"$JFRS_DB$end\"; done" };
        format!(
            "#!/bin/sh\n# {version}\n[ \"$1\" = --version ] && echo {number} && exit\n{migrate}\nexport FAKE_JELLY_MODE={mode}\nexec {jelly} \"$@\"\n"
        )
    }

    fn new_jelly(&self, mode: &str) -> PathBuf {
        let path = self.rig.root.join("new-jelly");
        write_executable(&path, self.build("new", mode));
        path
    }

    fn serving(&self) -> bool {
        let marker = self.host.join("var/lib/jelly/cutover.json");
        std::fs::read(marker).is_ok_and(|text| Json::parse(&text).unwrap().has("jelly_pid"))
    }

    fn command(&self, jelly: &Path, env: Env) -> Command {
        let host = self.host.to_str().unwrap();
        self.jellyup(&["update", "--root", host, "--jelly", jelly.to_str().unwrap()], env)
    }

    fn jellyup(&self, arguments: &[&str], env: Env) -> Command {
        self.rig.jellyup(arguments, &[&[("FAKE_PORT", self.port.as_str())], env].concat())
    }

    fn update(&self, jelly: &Path, env: Env) -> (i32, String) {
        self.output(self.command(jelly, env))
    }

    fn output(&self, mut command: Command) -> (i32, String) {
        let done = command.output().unwrap();
        let text = [done.stdout, done.stderr].concat();
        (done.status.code().unwrap_or(-1), String::from_utf8(text).unwrap())
    }

    /// Every file in the program folder and the version that both belong to.
    #[track_caller]
    fn runs(&self, version: &str) {
        let folder = self.host.join("opt/jelly");
        let mut names = listdir(&folder);
        names.sort();
        assert_eq!(names, ["jelly", "jellyup"]);
        assert!(read_text(folder.join("jelly")).contains(&format!("# {version}\n")));
        assert_eq!(read_text(folder.join("jellyup")).ends_with("# old\n"), version == "old");
    }

    /// The old Jelly serves again, with the database it had.
    #[track_caller]
    fn rolled_back(&self) {
        self.runs("old");
        assert!(self.serving() && self.rig.status() == "inactive", "{}", read_text(self.host.join("journal")));
        let state = self.host.join("var/lib/jelly");
        assert_eq!(read_text(state.join("jelly.db")), "watched");
        assert_eq!(read_text(state.join("jelly.db-wal")), "recent");
        assert!(!state.join("jelly.db-shm").exists() && !state.join("before-update").exists());
    }
}

/// Updates the Jelly in the fake root. The old one must survive everything that can go wrong.
fn update(installed: &Installed) {
    let rig = installed.rig;
    let calls = rig.root.join("calls");
    let script = format!(
        "#!/bin/sh\necho runuser \"$@\" >> {}\n[ \"$FAKE_FAILS\" != runuser ] || exit 1\nshift 3\nexec \"$@\"\n",
        calls.display()
    );
    write_executable(rig.root.join("bin/runuser"), script);
    let (host, state) = (&installed.host, installed.host.join("var/lib/jelly"));
    let unit = host.join("etc/systemd/system/jelly.service");
    let good = installed.new_jelly("ok");

    // Refusals change nothing and leave Jelly running.
    installed.reset(true);
    let log = load(&rig.services)["log"].clone();
    let refused = |message: &str, (code, error): (i32, String)| {
        assert!(code != 0 && error.contains(message), "{error}");
        assert_eq!(load(&rig.services)["log"], log);
        installed.rolled_back();
    };
    refused("Build it first", installed.update(&rig.root.join("missing"), &[]));
    refused("does not run here", installed.update(&good, &[("FAKE_FAILS", "runuser")]));
    let mut own = Command::new("python3");
    own.arg(host.join("opt/jelly/jellyup")).args(["update", "--root"]).arg(host);
    let own = own.output().unwrap();
    refused("installed copy", (own.status.code().unwrap(), String::from_utf8(own.stderr).unwrap()));
    write(&unit, "ExecStart=/opt/jelly/jellyup trial --instance docker:jf --in-container");
    refused("does not run in the image of jf", installed.update(&good, &[("FAKE_FAILS", "version")]));
    remove(&unit);
    refused("jellyup install", installed.update(&good, &[]));

    // An update that was killed before the switch left these behind.
    write(&unit, "edited");
    for name in ["jelly.new", "jelly.previous", "jellyup.previous"] {
        write(host.join("opt/jelly").join(name), "stale");
    }
    write(mkdir(state.join("before-update")).join("jelly.db"), "stale");
    let (code, text) = installed.update(&good, &[]);
    assert!(code == 0 && installed.serving(), "{text}");
    installed.runs("new");
    assert!(read_text(state.join("jelly.db")).starts_with("watchednew") && !state.join("before-update").exists());
    assert_eq!(read_text(&unit), "edited");
    // An update that was killed after the switch left these behind.
    write(host.join("opt/jelly/jelly.previous"), "stale");
    mkdir(state.join("before-update"));
    let log = load(&rig.services)["log"].clone();
    let (code, text) = installed.update(&good, &[]);
    assert!(code == 0 && text.contains("already") && load(&rig.services)["log"] == log, "{text}");
    installed.runs("new");
    assert!(!state.join("before-update").exists());

    // While the new Jelly may still fail, the copies of a killed update are the only way back.
    installed.reset(true);
    let failing = installed.new_jelly("unhealthy");
    let mut update = Process::spawn(&mut installed.command(&failing, &[]));
    let program = host.join("opt/jelly/jelly");
    wait_until(secs(30), "the new Jelly", || read_text(&program).contains("# new\n") && installed.serving());
    update.signal(libc::SIGKILL);
    update.wait(secs(10)).expect("the update ends");
    let (code, text) = installed.update(&failing, &[]);
    assert!(code != 0 && text.contains("before-update") && !installed.serving(), "{text}");
    assert!(read_text(host.join("opt/jelly/jelly.previous")).contains("# old\n"));
    assert_eq!(read_text(state.join("before-update/jelly.db")), "watched");
    let (code, text) = installed.update(&installed.new_jelly("ok"), &[("FAKE_FAILS", "runuser")]);
    assert!(code != 0 && text.contains("does not run here"), "{text}");
    assert!(read_text(host.join("opt/jelly/jelly.previous")).contains("# old\n"));
    let good = installed.new_jelly("ok");
    let (code, text) = installed.update(&good, &[]);
    assert!(code == 0 && read_text(host.join("opt/jelly/jelly.previous")).contains("# old\n"), "{text}");
    for name in ["jelly.previous", "jellyup.previous"] {
        remove(host.join("opt/jelly").join(name));
    }

    // A Jellyfin that was not healthy before the cutover does not hide where Jelly serves.
    installed.sick.store(true, Ordering::SeqCst);
    installed.reset(true);
    let (code, text) = installed.update(&good, &[]);
    installed.sick.store(false, Ordering::SeqCst);
    assert!(code == 0 && installed.serving(), "{text}");

    // A stopped service stays stopped, in Docker too.
    for text in ["edited", "ExecStart=/opt/jelly/jellyup trial --instance docker:jf --in-container"] {
        installed.reset(false);
        write(&unit, text);
        let (code, text) = installed.update(&good, &[]);
        assert!(code == 0 && text.contains("systemctl start jelly"), "{text}");
        installed.runs("new");
        rig.logged([]);
    }
    write(&unit, "edited");

    // Jellyfin keeps answering for a while after the marker names its port. That is not the new Jelly.
    installed.reset(true);
    installed.linger.store(9000, Ordering::SeqCst);
    let done = installed.update(&installed.new_jelly("crash"), &[]);
    installed.linger.store(0, Ordering::SeqCst);
    assert!(done.0 != 0 && done.1.contains("old Jelly is running again"), "{}", done.1);
    installed.rolled_back();

    // Without a copy of the database, the new Jelly must not touch it.
    installed.reset(true);
    let database = state.join("jelly.db");
    let allow = |mode| std::fs::set_permissions(&database, PermissionsExt::from_mode(mode)).unwrap();
    allow(0o000);
    let (code, text) = installed.update(&good, &[]);
    allow(0o600);
    assert!(code != 0 && text.contains("old Jelly is running again"), "{text}");
    installed.rolled_back();

    // A closed terminal, while the new Jelly is still starting.
    installed.reset(true);
    let slow = installed.new_jelly("never-healthy");
    let mut update = Process::spawn(&mut installed.command(&slow, &[]));
    wait_until(secs(30), "the new Jelly", || read_text(&database).contains("new") && installed.serving());
    let (code, text) = installed.update(&good, &[]);
    assert!(code != 0 && text.contains("another jellyup"), "{text}");
    drop((update.child.stdout.take(), update.child.stderr.take()));
    update.signal(libc::SIGHUP);
    assert!(!update.wait(secs(60)).expect("the update ends").success());
    installed.rolled_back();
}

/// Stands in for the releases on GitHub.
struct Published {
    server: Fake,
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    folder: PathBuf,
}

impl Published {
    fn new(rig: &Rig) -> Published {
        let files = Arc::<Mutex<HashMap<String, Vec<u8>>>>::default();
        let shared = files.clone();
        let server = Fake::serve(move |request| match shared.lock().unwrap().get(request.path()) {
            Some(body) => Reply::new(200, "", body.clone()),
            None => Reply::status(404),
        });
        Published { server, files, folder: mkdir(rig.root.join("published")) }
    }

    /// Publishes these tags, all with the same `files`, and nothing else.
    fn replace(&self, tags: &[&str], files: &[(&str, String)]) {
        let inside = self.folder.join("jelly");
        if inside.exists() {
            remove_dir(&inside);
        }
        mkdir(&inside);
        for (name, text) in files {
            write_executable(inside.join(name), text);
        }
        let archive = self.folder.join("archive.tar.gz");
        run(Command::new("tar").arg("-czf").arg(&archive).arg("-C").arg(&self.folder).arg("jelly"));
        let archive = read(archive);
        let digest: String = Sha256::digest(&archive).iter().map(|byte| format!("{byte:02x}")).collect();
        let mut served = self.files.lock().unwrap();
        served.clear();
        let mut releases = Vec::new();
        for tag in tags {
            // The nightly release names the commit in its archives.
            let version = tag.strip_prefix('v').unwrap_or("nightly-abc1234");
            let mut assets = Vec::new();
            for cpu in ["x86_64", "x86_64-v2", "aarch64"] {
                let name = format!("jelly-{version}-linux-{cpu}.tar.gz");
                assets.push(format!("/{tag}/{name}"));
                served.insert(format!("/{tag}/{name}"), archive.clone());
            }
            let mut assets: Vec<_> = assets
                .iter()
                .map(|path| {
                    let url = format!("http://127.0.0.1:{}{path}", self.server.port);
                    json!({"name": path.rsplit('/').next().unwrap(), "browser_download_url": url, "state": "uploaded",
                        "digest": format!("sha256:{digest}"), "created_at": "2026-12-26T00:00:00Z"})
                })
                .collect();
            if *tag == "nightly" {
                // The build before this one is still there.
                for cpu in ["x86_64", "x86_64-v2", "aarch64"] {
                    assets.push(
                        json!({"name": format!("jelly-nightly-0ld0ld0-linux-{cpu}.tar.gz"), "digest": "sha256:0",
                        "browser_download_url": "http://127.0.0.1:1/", "state": "uploaded",
                        "created_at": "2026-12-25T00:00:00Z"}),
                    );
                }
            }
            releases.push(json!({"tag_name": *tag, "draft": false, "prerelease": true, "assets": assets}));
        }
        if let Some(nightly) = releases.iter().find(|release| release["tag_name"] == "nightly") {
            served.insert("/tags/nightly".into(), nightly.to_string().into());
        }
        served.insert("/".into(), Json::from(releases).to_string().into());
    }

    /// Whether an archive of this release was downloaded.
    fn sent(&self, tag: &str) -> bool {
        self.server.log().iter().any(|request| request.path().starts_with(&format!("/{tag}/jelly-")))
    }
}

/// Updates from published builds, and the timer that does it every night.
fn channels(installed: &Installed) {
    let rig = installed.rig;
    let published = Published::new(rig);
    let (host, github) = (installed.host.to_str().unwrap(), published.server.url(""));
    let update = |channel: &str, extra: &[&str]| {
        let arguments = [&["update", "--root", host, "--github", &github, "--from", channel], extra].concat();
        installed.output(installed.jellyup(&arguments, &[]))
    };
    let script = || ("jellyup", read_text(repository().join("scripts/jellyup")));
    let good = || [("jelly", installed.build("new", "ok")), script()];

    // Never the same or an older version, and no download to find that out.
    installed.reset(false);
    published.replace(&["v0.1.0-alpha.2", "v0.1.0-alpha.1", "nightly"], &good());
    let (code, text) = update("releases", &[]);
    assert!(code == 0 && text.contains("Nothing to do") && !published.sent("v0.1.0-alpha.2"), "{text}");
    installed.runs("old");

    // A damaged archive, and one from before releases had jellyup.
    published.replace(&["v0.1.0-alpha.10"], &good());
    for (name, body) in published.files.lock().unwrap().iter_mut() {
        if name.ends_with(".gz") {
            body.push(0);
        }
    }
    let (code, text) = update("releases", &[]);
    assert!(code != 0 && text.contains("checksum"), "{text}");
    published.replace(&["v0.1.0-alpha.10"], &good()[..1]);
    let (code, text) = update("releases", &[]);
    assert!(code != 0 && text.contains("has no jellyup"), "{text}");
    installed.runs("old");

    published.replace(&["nightly", "v0.1.0-alpha.2"], &good());
    let (code, text) = update("nightly", &[]);
    assert!(code == 0 && text.contains("updated"), "{text}");
    installed.runs("new");
    let (code, text) = update("nightly", &[]);
    assert!(code == 0 && text.contains("already"), "{text}");

    // A final version is newer than its prereleases.
    published.replace(&["v0.1.0-alpha.11", "v0.1.0", "v0.0.9"], &good());
    let (code, text) = update("releases", &[]);
    assert!(code == 0 && published.sent("v0.1.0") && !published.sent("v0.1.0-alpha.11"), "{text}");

    // The nightly run leaves a viewer alone.
    installed.reset(true);
    published.replace(&["v0.1.0-alpha.9", "v0.1.0-alpha.10"], &good());
    let database = installed.host.join("var/lib/jelly/jelly.db");
    remove(&database);
    remove(database.with_extension("db-wal"));
    let used = |minutes: i64| {
        let db = rusqlite::Connection::open(&database).unwrap();
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS sessions(id TEXT, last_activity INTEGER); DELETE FROM sessions;
            CREATE TABLE IF NOT EXISTS app_keys(session_id TEXT); INSERT INTO app_keys VALUES ('key');
            INSERT INTO sessions VALUES ('new', NULL), ('key', unixepoch())",
        )
        .unwrap();
        db.execute("INSERT INTO sessions VALUES ('app', unixepoch() - 60 * ?1)", [minutes]).unwrap();
    };
    used(3);
    let (code, text) = update("releases", &["--unless-in-use"]);
    assert!(code == 0 && text.contains("is using"), "{text}");
    installed.runs("old");
    used(30);
    let (code, text) = update("releases", &["--unless-in-use"]);
    assert!(code == 0 && installed.serving() && !published.sent("v0.1.0-alpha.9"), "{text}");
    installed.runs("new");

    // A build that failed once must not interrupt the server every night.
    installed.reset(true);
    published.replace(&["v0.1.0-alpha.10"], &[("jelly", installed.build("new", "crash")), script()]);
    let (code, text) = update("releases", &[]);
    assert!(code != 0 && text.contains("old Jelly is running again"), "{text}");
    let log = load(&rig.services)["log"].clone();
    let (code, text) = update("releases", &[]);
    let rejected = installed.host.join("opt/jelly/rejected");
    assert!(code == 0 && text.contains(&format!("remove {}", rejected.display())), "{text}");
    assert_eq!(load(&rig.services)["log"], log);
    remove(rejected);
    installed.rolled_back();

    // The timer names its channel, and repeating a choice changes nothing.
    installed.reset(false);
    let auto = |channel: &str| {
        rig.reset();
        let (code, text) = installed.output(installed.jellyup(&["auto", channel, "--root", host], &[]));
        assert_eq!(code, 0, "{text}");
    };
    let units = installed.host.join("etc/systemd/system");
    let (service, timer) = (units.join("jelly-update.service"), units.join("jelly-update.timer"));
    for channel in ["nightly", "nightly", "releases"] {
        auto(channel);
        assert!(read_text(&service).contains(&format!("update --from {channel} --unless-in-use\n")));
        assert!(timer.exists());
        rig.logged(["daemon-reload", "enable --now jelly-update.timer"]);
    }
    auto("off");
    rig.logged(["disable --now jelly-update.timer", "systemctl stop jelly-update.service", "daemon-reload"]);
    assert!(!service.exists() && !timer.exists());
    auto("off");
    rig.logged(["daemon-reload"]);
}

/// Loads jellyup, answers its docker calls and prints what it read and the commands it built.
const BRIDGE: &str = r#"
import json, os, subprocess, sys, tempfile
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
from pathlib import Path

sys.dont_write_bytecode = True
loader = SourceFileLoader('jellyup', sys.argv[1])
jellyup = module_from_spec(spec_from_loader('jellyup', loader))
loader.exec_module(jellyup)
done = lambda argv, out='': subprocess.CompletedProcess(argv, 0, out, '')

def read(case):
    jellyup.docker = lambda *argv: done(argv, json.dumps([case['info']]))
    try:
        found = jellyup.Original('jf', case['media'])
    except SystemExit as error:
        return {'refused': str(error)}
    jelly, state = Path('/opt/jelly'), Path('/state')
    return {'media': found.media, 'address': found.address, 'network': found.network,
            'run': found.command(jelly, state, {'JFRS_TMDB_TOKEN': 'hidden', 'HOME': '/x'}),
            'beside': found.command(jelly, state, {}, network=['--publish', '127.0.0.1:8097:8096/tcp'], detach=True),
            'import': found.command(jelly, state, {}, 'import', '/config', '/config/config')}

def hangs(*argv):
    raise subprocess.TimeoutExpired(argv, 150)

cases = [read(case) for case in json.load(sys.stdin)]
removed, started = [], []
jellyup.docker = lambda *argv: removed.append(argv) or done(argv, 'mine\n' if argv[0] == 'ps' else '')
jellyup.remove_container(Path('/state'))
jellyup.docker = hangs
jellyup.is_running = lambda *_: bool(started)
jellyup.run = lambda argv: started.append(argv[-2:]) or done(argv)
with tempfile.TemporaryDirectory() as folder:
    marker = jellyup.marker_path(Path(folder))
    jellyup.write_json(marker, {'kind': 'docker', 'name': 'jf', 'container': 'jelly'})
    restored = jellyup.restore(Path(folder)) and not marker.exists()
    # Relative folders become absolute only on the host. A container reads its own paths.
    folders = []
    jellyup.trial = jellyup.beside = lambda args: folders.append(args.import_from) or 0
    for argv in (['trial', '--instance', 'docker:jf', '--jelly', 'j', '--yes-stop-original', '--in-container'],
                 ['beside', '--jelly', 'j', '--container', 'jf'], ['beside', '--jelly', 'j']):
        sys.argv = ['jellyup', *argv, '--state', folder, '--import-from', 'data', 'config']
        jellyup.main()
print(json.dumps({'folders': folders, 'here': os.getcwd(), 'cases': cases, 'removed': removed, 'started': started, 'restored': restored}))
"#;

/// What jellyup reads from `docker inspect`, and the command it builds from that.
fn container() {
    let script = repository().join("scripts/jellyup");
    let published = json!({"8096/tcp": [{"HostIp": "", "HostPort": "9000"}]});
    // The certificate is the only mount whose source is a file.
    let source = |path: &str| if path == "/ca" { script.to_str().unwrap() } else { "/nowhere" };
    let mut cases = Vec::new();
    let mut case = |network: &str, ports: &Json, mounts: &[&str], media: Option<&str>| {
        let mounts: Vec<_> = ["/config", "/cache"]
            .iter()
            .chain(mounts)
            .map(|path| json!({"Type": "bind", "Source": source(path), "Destination": path}))
            .collect();
        let env = [
            "JELLYFIN_DATA_DIR=/config",
            "JELLYFIN_CONFIG_DIR=/config/config",
            "JELLYFIN_WEB_DIR=/jellyfin/jellyfin-web",
            "TZ=Europe/Madrid",
            "SECRET=x",
        ];
        let info = json!({"Id": "abc123def456", "Image": "sha256:1", "Mounts": mounts, "Config": {"Env": env},
            "HostConfig": {"NetworkMode": network, "PortBindings": ports},
            "NetworkSettings": {"Networks": {network: {"Aliases": ["web", "abc123"]}}}});
        cases.push(json!({"info": info, "media": media}));
        cases.len() - 1
    };
    let films = ["/data/movies", "/data/shows"];
    let usual = case("proxy", &published, &films, None);
    let media = [
        (case("proxy", &published, &["/media"], None), "/media"),
        (case("proxy", &published, &["/data/movies", "/data/tv.hd"], None), "/data"),
        (case("proxy", &published, &["/media", "/ca"], None), "/media"),
        (case("proxy", &published, &["/movies", "/shows"], Some("/movies")), "/movies"),
    ];
    let host = case("host", &published, &films, None);
    let bridge = case("bridge", &published, &films, None);
    let loopback = json!({"8096/tcp": [{"HostIp": "127.0.0.1", "HostPort": "8096"}]});
    let local = case("proxy", &loopback, &films, None);
    let refused = [
        (case("proxy", &published, &["/movies", "/shows"], None), "single folder"),
        (case("proxy", &published, &[], None), "single folder"),
        (case("proxy", &json!({}), &films, None), "does not publish"),
        (case("container:vpn", &published, &films, None), "network mode"),
    ];

    let mut python = Command::new("python3");
    let answer = output(python.args(["-c", BRIDGE]).arg(&script), Json::from(cases).to_string().as_bytes());
    let answer = Json::parse(&answer).unwrap();
    let read = &answer["cases"];
    let words = |list: &Json| list.iter().map(|word| word.str().to_string()).collect::<Vec<_>>();
    let found = &read[usual];
    assert!(found["media"] == "/data" && found["address"] == json!(["127.0.0.1", 9000]), "{found}");
    let text = words(&found["run"]).join(" ");
    for part in [
        "--volumes-from jf:ro",
        "--network name=proxy,alias=jf,alias=web ",
        "--publish 9000:8096/tcp",
        "--env JFRS_MEDIA=/data",
        "--env JFRS_TMDB_TOKEN",
        "--label jellyup.state=/state",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("hidden") && !text.contains("SECRET"), "{text}");
    let beside = words(&found["beside"]).join(" ");
    assert!(beside.contains("--publish 127.0.0.1:8097:8096/tcp"), "{beside}");
    assert!(!beside.contains("--network") && !beside.contains("9000"), "{beside}");
    // A trial needs its container in the foreground, and an import ends by itself.
    assert!(text.contains(" run --rm --init ") && !text.contains("--detach") && !text.contains("--restart"), "{text}");
    let import = words(&found["import"]);
    assert!(import.contains(&"--rm".to_string()) && !import.contains(&"--detach".to_string()), "{import:?}");
    assert!(import.ends_with(&["sha256:1", "import", "/config", "/config/config"].map(String::from)), "{import:?}");
    assert!(!import.contains(&"--publish".to_string()));
    let network = import.iter().position(|word| word == "--network").unwrap();
    assert_eq!(import[network + 1], "none");
    for (index, folder) in media {
        assert_eq!(read[index]["media"], folder);
    }
    assert_eq!(read[host]["address"], json!(["127.0.0.1", 8096]));
    assert!(!words(&read[bridge]["network"]).join(" ").contains("alias"));
    assert!(words(&read[local]["network"]).contains(&"127.0.0.1:8096:8096/tcp".to_string()));
    for (index, message) in refused {
        assert!(read[index]["refused"].str().contains(message), "{}", read[index]);
    }
    let here = answer["here"].str();
    let absolute = json!([format!("{here}/data"), format!("{here}/config")]);
    assert_eq!(answer["folders"], json!([["data", "config"], ["data", "config"], absolute]));
    // Only a container with this trial's label may be removed.
    let removed = &answer["removed"];
    assert_eq!(removed[0].arr().last().unwrap(), &Json::from("label=jellyup.state=/state"));
    assert_eq!(removed.arr()[1..], [json!(["rm", "--force", "mine"])]);
    // Docker hanging on the cleanup must not leave the original stopped.
    assert!(answer["restored"] == true && answer["started"] == json!([["start", "jf"]]), "{answer}");
}
