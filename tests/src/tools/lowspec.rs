//! Compares Jelly builds on a small server: slow hard disk, little memory and half a CPU core.
//!
//!     cargo e2e lowspec up
//!     cargo e2e lowspec seed /path/to/jelly
//!     cargo e2e lowspec run --rounds 5 base=/path/to/jelly new=/path/to/jelly
//!     cargo e2e lowspec down
//!
//! Linux only, with passwordless sudo and FFmpeg. Each build runs at the same time on its own
//! simulated disk (see `slow_disk.rs`) and in its own cgroup, and the builds swap disks every round.
//! `seed` scans the library once with the older build, so every run starts from its database.
//! A run starts with nothing cached. Nothing outside the folder and the two devices is written.

use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use clap::{Parser, Subcommand};
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::{RngCore, SeedableRng};

use super::{proc, stress};
use crate::harness::*;
use crate::json;

/// Microseconds of processor time in each period, as `cpu.max` takes them.
const CPU: &str = "50000 100000";
const PLAYED: usize = 40 << 20;
const PASSWORD: &str = "lowspec-pass-1";
const MOVIES: usize = 800;
const SHOWS: usize = 40;
const EPISODES: usize = 30;
const TRACKS: usize = 800;
const NEW: usize = 60;

/// Compare two Jelly builds on a slow disk with little memory.
#[derive(Parser)]
#[command(name = "lowspec")]
struct Options {
    /// Where to keep the disk images and results
    #[arg(long, global = true, env = "JFRS_LOWSPEC", default_value = "/scratch/cache/jelly-lowspec")]
    folder: PathBuf,
    /// Two unused block devices of the nbd driver
    #[arg(long, global = true, env = "JFRS_LOWSPEC_DEVICES", default_value = "/dev/nbd14,/dev/nbd15")]
    devices: String,
    /// The memory limit of each server
    #[arg(long, global = true, env = "JFRS_LOWSPEC_MEMORY", default_value = "256M")]
    memory: String,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Create the library and attach both disks
    Up,
    /// Detach both disks and keep their contents
    Down,
    /// Scan the library once with the older build
    Seed { binary: PathBuf },
    /// Measure two builds
    Run {
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..100))]
        rounds: u32,
        /// Where to write the results [default: report.json in the folder]
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(num_args = 2, required = true, value_name = "NAME=BINARY")]
        builds: Vec<String>,
    },
}

fn sudo(arguments: &[&str]) -> Command {
    let mut command = Command::new("sudo");
    command.arg("-n").args(arguments);
    command
}

fn text(path: &Path) -> &str {
    path.to_str().expect("a UTF-8 path")
}

/// One simulated disk with its mount point, cgroup and port.
struct Slot {
    folder: PathBuf,
    device: PathBuf,
    image: PathBuf,
    socket: PathBuf,
    mount: PathBuf,
    group: PathBuf,
    port: u16,
    cpus: String,
}

impl Slot {
    fn new(options: &Options, index: usize) -> Slot {
        let folder = std::path::absolute(&options.folder).unwrap();
        Slot {
            device: options.devices.split(',').nth(index).expect("two devices").into(),
            image: folder.join(format!("disk{index}.img")),
            socket: folder.join(format!("disk{index}.sock")),
            mount: folder.join(format!("mnt{index}")),
            group: format!("/sys/fs/cgroup/jelly-lowspec-{index}").into(),
            port: 18147 + index as u16,
            cpus: format!("{}-{}", 2 * index, 2 * index + 1),
            folder,
        }
    }

    /// Sends a command to the disk and returns its counters.
    fn disk(&self, command: &str) -> std::io::Result<Json> {
        let mut peer = UnixStream::connect(&self.socket)?;
        peer.write_all(command.as_bytes())?;
        let mut answer = Vec::new();
        peer.read_to_end(&mut answer)?;
        Ok(Json::parse(&answer)?)
    }

    #[track_caller]
    fn ask(&self, command: &str) -> Json {
        self.disk(command).unwrap_or_else(|error| panic!("{}: {error}", self.socket.display()))
    }

    fn attach(&self) {
        let log = self.folder.join("disk.log");
        let file = File::options().create(true).append(true).open(&log).expect("the log can be written");
        let program = std::env::current_exe().expect("this program has a path");
        // The disk outlives this command and its terminal.
        let mut command = Command::new("setsid");
        command.args(["--fork", "sudo", "-n", "nice", "-n", "-10"]).arg(program).arg("slow-disk");
        command.args([&self.image, &self.device, &self.socket]).stdin(Stdio::null());
        let status = command.stdout(file.try_clone().unwrap()).stderr(file).status().expect("setsid runs");
        assert!(status.success(), "setsid: {status}");
        let state = Path::new("/sys/block").join(self.device.file_name().expect("a device"));
        wait_until(secs(5), &format!("{}, see {}", self.device.display(), log.display()), || {
            // The kernel publishes the size last, and a mount before that finds an empty device.
            self.socket.exists() && state.join("pid").exists() && read_text(state.join("size")).trim() != "0"
        });
    }

    fn mounted(&self) -> bool {
        let device = |path: &Path| std::fs::metadata(path).map(|data| data.dev()).ok();
        device(&self.mount).is_some_and(|own| Some(own) != device(&self.folder))
    }

    /// Forgets every cached inode, directory and page of this disk, and of no other.
    fn remount(&self) {
        self.unmount();
        run(&mut sudo(&["mount", "-o", "noatime", text(&self.device), text(&self.mount)]));
    }

    fn unmount(&self) {
        // The kernel can still be closing the files of a server that has just ended.
        let mut error = String::new();
        for _ in 0..50 {
            if !self.mounted() {
                return;
            }
            let done = sudo(&["umount", text(&self.mount)]).output().expect("sudo runs");
            error = String::from_utf8_lossy(&done.stderr).into_owned();
            pause(100);
        }
        assert!(!self.mounted(), "{error}");
    }

    fn limit(&self, name: &str, value: &str) {
        output(&mut sudo(&["tee", text(&self.group.join(name))]), value.as_bytes());
    }

    fn cpu_seconds(&self) -> f64 {
        let stat = read_text(self.group.join("cpu.stat"));
        stat.split_whitespace().nth(1).unwrap().parse::<f64>().unwrap() / 1e6
    }

    /// Jelly on this disk. Its database and log are in `work`.
    fn launch(&self, media: &str, work: &Path, database: &str) -> Launch {
        let launch = Launch::new(work, PASSWORD).admin().set("JFRS_MEDIA", self.mount.join(media));
        let launch = launch.set("JFRS_DB", work.join(database)).set("JFRS_BIND", self.address());
        launch.log(work.join("server.log"))
    }

    /// The same inside the cgroup, as the user who runs this command.
    fn contained(&self, binary: &Path, media: &str, work: &Path, database: &str) -> Launch {
        let launcher = self.folder.join(format!("jelly{}.sh", self.port));
        let (group, binary) = (self.group.display(), binary.display());
        write_executable(
            &launcher,
            format!("#!/bin/sh\necho $$ | sudo -n tee {group}/cgroup.procs >/dev/null\nexec '{binary}'\n"),
        );
        self.launch(media, work, database).binary(launcher)
    }

    fn address(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }
}

/// Ends what a server leaves in its cgroup. SIGTERM ends Jelly at once and leaves its FFmpeg children
/// behind. Declare it before the server, so that it drops later.
struct Emptied<'a>(&'a Slot);

impl Drop for Emptied<'_> {
    fn drop(&mut self) {
        self.0.limit("cgroup.kill", "1");
        while !read_text(self.0.group.join("cgroup.procs")).is_empty() {
            pause(50);
        }
    }
}

/// Every file has its own blocks, unlike hard links, so each one costs disk reads.
fn write_fixture(folder: &Path, root: &Path) {
    let kit = mkdir(folder.join("kit"));
    let mut jobs = Vec::new();
    for (name, seconds, rate) in [("short.mkv", 4, "1M"), ("full.mkv", 12, "6M"), ("full.mp4", 12, "6M")] {
        jobs.push((
            name.to_string(),
            format!(
                "-f lavfi -i testsrc2=size=640x360:rate=24:duration={seconds} \
                 -f lavfi -i sine=frequency=440:duration={seconds} -c:v libx264 -preset ultrafast -b:v {rate} \
                 -c:a aac -metadata:s:a:0 language=eng"
            ),
        ));
    }
    for n in 0..8 {
        let scale = 3.0 / f64::from(n + 1);
        let source = format!("mandelbrot=size=1000x1500:start_scale={scale}");
        jobs.push((format!("poster{n}.jpg"), format!("-f lavfi -i {source} -frames:v 1 -q:v 3")));
    }
    let song = "-f lavfi -i sine=frequency=440:duration=20 -metadata title=Song -metadata artist=Artist \
                -metadata album=Album";
    jobs.push(("song.mp3".into(), song.into()));
    let next = AtomicUsize::new(0);
    stress::parallel(4, |_| {
        while let Some((name, arguments)) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
            media::make(arguments, kit.join(name));
        }
    });

    let data = |name: &str| read(kit.join(name));
    let (short, song) = (data("short.mkv"), data("song.mp3"));
    let full = [("mkv", data("full.mkv")), ("mp4", data("full.mp4"))];
    let posters: Vec<_> = (0..8).map(|n| data(&format!("poster{n}.jpg"))).collect();
    // Each file is shared bytes and then its own.
    let mut files: Vec<(PathBuf, &[u8], String)> = Vec::new();
    let nfo = |tag: &str, title: &str, n: usize| {
        let (plot, year) = (format!("{title} has a plot. ").repeat(60), 1970 + n % 50);
        format!(
            "<{tag}><title>{title}</title><year>{year}</year><plot>{plot}</plot><genre>Genre {}</genre>\
             <rating>{}.5</rating><actor><name>Actor {}</name><role>Role</role></actor></{tag}>",
            n % 12,
            n % 10,
            n % 200
        )
    };
    let library = root.join("library");
    let film = |n: usize| {
        let name = format!("Film {n:04} ({})", 1970 + n % 50);
        (library.join("Movies").join(&name), name)
    };
    for n in 0..MOVIES {
        let (folder, name) = film(n);
        files.push((folder.join(format!("{name}.mkv")), &short, String::new()));
        files.push((folder.join(format!("{name}.nfo")), b"", nfo("movie", &name, n)));
        files.push((folder.join("poster.jpg"), &posters[n % 8], n.to_string()));
        let subtitles = "1\n00:00:00,000 --> 00:00:01,000\nhi\n";
        files.push((folder.join(format!("{name}.en.srt")), b"", subtitles.into()));
    }
    for show in 0..SHOWS {
        let name = format!("Show {show:02}");
        let folder = library.join("Shows").join(&name);
        files.push((folder.join("tvshow.nfo"), b"", nfo("tvshow", &name, show)));
        files.push((folder.join("poster.jpg"), &posters[show % 8], show.to_string()));
        for n in 0..EPISODES {
            let season = 1 + n / 10;
            let title = format!("{name} S{season:02}E{:02}", 1 + n % 10);
            let folder = folder.join(format!("Season {season:02}"));
            files.push((folder.join(format!("{title}.mkv")), &short, String::new()));
            files.push((folder.join(format!("{title}.nfo")), b"", nfo("episodedetails", &title, n)));
        }
    }
    for n in 0..TRACKS {
        let album = library.join(format!("Music/Artist {}/Album {}", n / 40, n / 10 % 4));
        files.push((album.join(format!("{:02} Song {n}.mp3", n % 10)), &song, String::new()));
    }
    for n in 0..NEW {
        let (name, (kind, film)) = (format!("New {n:03} (2001)"), &full[n % 2]);
        files.push((root.join("new/Movies").join(&name).join(format!("{name}.{kind}")), film, String::new()));
    }
    // A library grows over years, so neighbours in a folder are not neighbours on the disk.
    files.shuffle(&mut StdRng::seed_from_u64(7));
    for (path, shared, own) in files {
        mkdir(path.parent().unwrap());
        write(path, [shared, own.as_bytes()].concat());
    }
    // Four films that are long enough to stream.
    for n in 0..4 {
        let mut noise = vec![0; 1 << 20];
        rand::thread_rng().fill_bytes(&mut noise);
        let (folder, name) = film(n);
        write(folder.join(format!("{name}.mkv")), [full[0].1.as_slice(), &noise.repeat(95)].concat());
    }
}

fn up(options: &Options, slots: &[Slot; 2]) {
    assert!(!slots.iter().any(|slot| slot.socket.exists()), "already up, run `down` first");
    let [first, second] = slots;
    mkdir(&first.folder);
    if !first.image.exists() {
        let partial = first.image.with_extension("partial");
        let image = File::create(&partial).expect("the image can be written");
        image.set_len(24 << 30).expect("the image can grow");
        let tables = "lazy_itable_init=0,lazy_journal_init=0";
        run(Command::new("mkfs.ext4").args(["-q", "-F", "-m", "0", "-E", tables]).arg(&partial));
        mkdir(&first.mount);
        run(&mut sudo(&["mount", "-o", "loop,noatime", text(&partial), text(&first.mount)]));
        // SAFETY: both calls only return a number.
        let owner = unsafe { format!("{}:{}", libc::getuid(), libc::getgid()) };
        let written = std::panic::catch_unwind(|| {
            run(&mut sudo(&["chown", &owner, text(&first.mount)]));
            write_fixture(&first.folder, &first.mount);
        });
        run(&mut sudo(&["umount", text(&first.mount)]));
        if let Err(panic) = written {
            std::panic::resume_unwind(panic);
        }
        run(Command::new("cp").arg("--sparse=always").args([&partial, &second.image]));
        rename(partial, &first.image);
    }
    for slot in slots {
        mkdir(&slot.mount);
        slot.attach();
        slot.remount();
        run(&mut sudo(&["mkdir", "-p", text(&slot.group)]));
        slot.limit("memory.max", &options.memory);
        slot.limit("memory.swap.max", "0");
        slot.limit("cpu.max", CPU);
        slot.limit("cpuset.cpus", &slot.cpus);
        // The weight lets Jelly use its half core even while the rest of the machine is busy.
        slot.limit("cpu.weight", "10000");
    }
    println!("up: {}", options.devices);
}

fn down(slots: &[Slot; 2]) {
    for slot in slots {
        slot.unmount();
        // A socket that nobody listens on is left from a disk that died.
        if slot.socket.exists() && slot.disk("quit").is_err() {
            remove(&slot.socket);
        }
        if slot.group.exists() {
            run(&mut sudo(&["rmdir", text(&slot.group)]));
        }
    }
}

/// A database that already knows the library, stored on both slow disks like the media.
fn seed(slots: &[Slot; 2], binary: &Path) {
    for slot in slots {
        slot.ask("fast");
        let _ = std::fs::remove_dir_all(slot.mount.join("seed"));
        mkdir(slot.mount.join("seed"));
    }
    let [first, second] = slots.each_ref().map(|slot| slot.mount.join("seed"));
    slots[0].launch("library", &first, "jelly.db").binary(binary).start().stop();
    let db = database(first.join("jelly.db"));
    db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())).unwrap();
    db.close().unwrap();
    // The disks are copies of each other, so only the path of the library differs.
    copy(first.join("jelly.db"), second.join("jelly.db"));
    let library = slots[1].mount.join("library");
    let changed = database(second.join("jelly.db"))
        .execute("UPDATE settings SET value=? WHERE key='root'", [text(&library)])
        .unwrap();
    assert_eq!(changed, 1, "the database names its library");
}

/// The results so far. A run that fails prints them.
struct Results<'a> {
    binary: &'a Path,
    rows: Json,
}

impl Results<'_> {
    fn set(&mut self, key: &str, value: impl Into<Json>) {
        self.rows.set(key, value);
    }
}

impl Drop for Results<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("{} stopped after {}", self.binary.display(), self.rows);
        }
    }
}

fn median(values: &[f64]) -> f64 {
    let mut values = values.to_vec();
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    if values.len() % 2 == 1 { values[middle] } else { (values[middle - 1] + values[middle]) / 2.0 }
}

fn mib(kib: Option<i64>) -> f64 {
    kib.expect("the server runs") as f64 / 1024.0
}

fn measure(slot: &Slot, binary: &Path) -> Json {
    let (began, errors) = (Instant::now(), slot.ask("stats")["errors"].int());
    let mut out = Results { binary, rows: json!({}) };
    let failed = AtomicUsize::new(0);
    let work = slot.mount.join("run");
    let _ = std::fs::remove_dir_all(&work);
    mkdir(&work);
    copy(slot.mount.join("seed/jelly.db"), work.join("jelly.db"));
    let begin = || {
        slot.remount();
        slot.ask("slow");
        slot.ask("reset");
    };
    let note = |answer: stress::Answer| {
        if !matches!(answer.status, Some(200..300)) {
            failed.fetch_add(1, Ordering::Relaxed);
        }
        answer
    };
    let worker = |token: &str| stress::Worker::new(&slot.address(), token).timeout(secs(120));

    let known = slot.contained(binary, "library", &work, "jelly.db");
    {
        // The build under test has run before, so its upgrade work is done.
        let _emptied = Emptied(slot);
        known.start().stop();
    }
    {
        // 1. A restart. Nothing changed on the disk since the last scan.
        begin();
        let _emptied = Emptied(slot);
        let started = Instant::now();
        let starting = known.spawn();
        let ended = AtomicBool::new(false);
        // Someone opens the home page as soon as the server answers.
        let home = || {
            let healthy = || {
                let answer = fetch(&slot.address(), "GET", "/health", &[], None, secs(20));
                answer.is_ok_and(|answer| answer.status == 200 && answer.body == b"Healthy")
            };
            while !healthy() {
                if ended.load(Ordering::Relaxed) {
                    return None;
                }
                pause(50);
            }
            let serving = started.elapsed().as_secs_f64();
            let login = stress::login(&slot.address(), "viewer", PASSWORD, "visitor");
            let token = login["AccessToken"].str().to_string();
            let mut visitor = worker(&token);
            let views = note(visitor.get("/UserViews")).json();
            for path in ["/Users/Me", "/UserItems/Resume?limit=12", "/Shows/NextUp?limit=24"] {
                note(visitor.get(path));
            }
            for view in views["Items"].iter() {
                let id = view["Id"].str();
                note(visitor.get(&format!("/Items/Latest?parentId={id}&limit=16&fields=PrimaryImageAspectRatio")));
            }
            Some((token, serving, started.elapsed().as_secs_f64()))
        };
        // Jelly prints its address once the scan is done.
        let (server, visit) = std::thread::scope(|scope| {
            let visit = scope.spawn(home);
            let ready = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| starting.ready()));
            let scanned = started.elapsed().as_secs_f64();
            ended.store(ready.is_err(), Ordering::Relaxed);
            let server = ready.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            out.set("scanned_s", scanned);
            out.set("scan_seeks", slot.ask("stats")["seeks"].clone());
            (server, visit.join().expect("the home page loads"))
        });
        let (token, serving, shown) = visit.expect("the server answers");
        out.set("serving_s", serving);
        out.set("home_shown_s", shown);

        // 2. Two pages nobody has opened yet, and the first one again.
        let mut client = worker(&token);
        let mut get = |path: &str| note(client.get(path));
        let page = "/Items?includeItemTypes=Movie&recursive=true&sortBy=SortName&limit=50\
                    &fields=PrimaryImageAspectRatio&startIndex=";
        let first = [100, 150].map(|start| get(&format!("{page}{start}")));
        out.set("new_page_s", (first[0].elapsed_ms + first[1].elapsed_ms) / 2000.0);
        let movies: Vec<String> =
            first.iter().flat_map(|answer| answer.json()["Items"].col("Id")).map(|id| id.str().into()).collect();
        let mut timed = |paths: Vec<String>| median(&paths.iter().map(|path| get(path).elapsed_ms).collect::<Vec<_>>());
        out.set("same_page_ms", timed(vec![format!("{page}100"); 5]));
        out.set("detail_ms", timed(movies.iter().step_by(10).map(|id| format!("/Items/{id}")).collect()));
        let search = ["film%2001", "show", "song%207"];
        let search = search.map(|term| format!("/Items?searchTerm={term}&recursive=true&limit=20"));
        out.set("search_ms", timed(search.into()));

        // 3. Twenty-four posters, six at a time as a browser asks for them.
        let (cpu, posters) = (slot.cpu_seconds(), Instant::now());
        let bytes = stress::parallel(6, |n| {
            let mut peer = worker(&token);
            let size = "fillWidth=300&fillHeight=450&quality=90";
            let ids = movies[..24].iter().skip(n).step_by(6);
            ids.map(|id| note(peer.get(&format!("/Items/{id}/Images/Primary?{size}"))).body.len()).sum::<usize>()
        });
        out.set("poster_bytes", bytes.iter().sum::<usize>());
        out.set("posters_s", posters.elapsed().as_secs_f64());
        out.set("posters_cpu_s", slot.cpu_seconds() - cpu);

        // 4. Four people play four films from the disk.
        let films = get(&format!("{page}0")).json()["Items"].col("Id");
        slot.ask("reset");
        let (cpu, playing) = (slot.cpu_seconds(), Instant::now());
        let sent = stress::parallel(4, |n| {
            let path = format!("/Videos/{}/stream?static=true", films[n].str());
            let range = format!("bytes=0-{}", PLAYED - 1);
            note(worker(&token).send_with("GET", &path, &[("Range", &range)], None)).body.len()
        });
        let sent = sent.iter().sum::<usize>() as f64 / 1e6;
        out.set("stream_mb", sent);
        out.set("stream_mb_per_s", sent / playing.elapsed().as_secs_f64());
        out.set("stream_cpu_ms_per_mb", (sent > 0.0).then(|| (slot.cpu_seconds() - cpu) * 1000.0 / sent));
        // Jelly has no swap here, so anonymous memory is what it cannot give back.
        out.set("anonymous_mib", mib(proc::anonymous(server.pid())));
        out.set("peak_rss_mib", mib(proc::status(server.pid(), "VmHWM")));
        out.set("api_disk_writes", slot.ask("stats")["writes"].clone());
        server.stop();
    }
    {
        // 5. New files. Jelly has to probe each one.
        begin();
        let _emptied = Emptied(slot);
        let started = Instant::now();
        let server = slot.contained(binary, "new", &work, "new.db").start();
        out.set("new_files_s", started.elapsed().as_secs_f64());
        let found = "SELECT count(*) FROM items WHERE video_streams=1";
        let found = database(work.join("new.db")).query_row(found, [], |row| row.get::<_, i64>(0));
        out.set("new_files_found", found.unwrap());
        server.stop();
    }
    out.set("failed_requests", failed.into_inner());
    out.set("disk_errors", slot.ask("stats")["errors"].int() - errors);
    out.set("round_s", began.elapsed().as_secs_f64());
    slot.ask("fast");
    out.rows.clone()
}

fn compare(options: &Options, slots: &[Slot; 2], rounds: usize, builds: &[(String, PathBuf); 2], output: &Path) {
    assert!(slots.iter().all(|slot| slot.mount.join("seed/jelly.db").exists()), "run `seed` first");
    let mut results = [Vec::new(), Vec::new()];
    for round in 0..rounds {
        // The builds swap disks every round.
        let slot = |build: usize| &slots[(build + round) % 2];
        let measured = stress::parallel(2, |build| measure(slot(build), &builds[build].1));
        for (rows, result) in results.iter_mut().zip(measured) {
            rows.push(result);
        }
        let named = builds.iter().zip(&results).map(|((name, _), rows)| (name.clone(), rows.clone().into()));
        let report = json!({"machine": stress::machine(), "memory": options.memory, "cpu": CPU,
            "results": Json::Obj(named.collect())});
        let partial = output.with_extension("partial");
        write(&partial, report.pretty() + "\n");
        rename(partial, output);
        println!("round {}/{rounds}", round + 1);
    }
    println!("{:22}{:>36}{:>36}", "median [range]", builds[0].0, builds[1].0);
    for key in results[0][0].obj().keys() {
        let cells = results.each_ref().map(|rows| {
            let values: Vec<_> = rows.iter().map(|row| &row[key]).filter(|value| !value.is_null()).collect();
            let values: Vec<_> = values.into_iter().map(Json::float).collect();
            if values.is_empty() {
                return "none".into();
            }
            let (low, high) =
                (values.iter().copied().fold(f64::MAX, f64::min), values.iter().copied().fold(0.0, f64::max));
            format!("{:.2} [{low:.2}-{high:.2}]", median(&values))
        });
        println!("{key:22}{:>36}{:>36}", cells[0], cells[1]);
    }
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let options = Options::parse_from(arguments);
    let slots = [Slot::new(&options, 0), Slot::new(&options, 1)];
    let binary = |path: &Path| path.canonicalize().unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    match &options.command {
        Action::Up => up(&options, &slots),
        Action::Down => down(&slots),
        Action::Seed { binary: path } => seed(&slots, &binary(path)),
        Action::Run { rounds, output, builds } => {
            let build = |text: &String| {
                let (name, path) = text.split_once('=').expect("NAME=BINARY");
                (name.to_string(), binary(Path::new(path)))
            };
            let builds = [build(&builds[0]), build(&builds[1])];
            assert_ne!(builds[0].0, builds[1].0, "name two builds");
            let output = output.clone().unwrap_or_else(|| slots[0].folder.join("report.json"));
            compare(&options, &slots, *rounds as usize, &builds, &output);
        }
    }
    ExitCode::SUCCESS
}
