//! A block device that is as slow as a 5400 rpm hard disk. Linux, run as root by `lowspec`.
//!
//! One head serves the requests in elevator order. A request that continues where the head is costs
//! only its transfer. Any other one pays a seek that grows with the distance, plus the wait for the
//! platter. Send `slow`, `fast`, `reset`, `stats` or `quit` to the control socket.
//!
//! Use it for measurements only. A flush costs its time but does not reach the real disk, so a crash
//! of the machine can damage the image.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, PermissionsExt, chown};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::harness::{Json, read_text, write};
use crate::json;

// The requests of the kernel's nbd driver, from linux/nbd.h.
const SET_SOCK: u32 = 0xAB00;
const SET_BLKSIZE: u32 = 0xAB01;
const DO_IT: u32 = 0xAB03;
const CLEAR_SOCK: u32 = 0xAB04;
const SET_BLOCKS: u32 = 0xAB07;
const DISCONNECT: u32 = 0xAB08;
const SET_FLAGS: u32 = 0xAB0A;
/// The device has flags, and accepts flushes and trims.
const FLAGS: u64 = 1 | 4 | 32;
const REPLY: u32 = 0x6744_6698;

const READ: u16 = 0;
const WRITE: u16 = 1;
const DISCONNECTED: u16 = 2;
const FLUSH: u16 = 3;
const TRIM: u16 = 4;

/// Seconds of one turn of the platter.
const TURN: f64 = 60.0 / 5400.0;
const BYTES_PER_SECOND: f64 = 110e6;
/// The head reads through a gap this short instead of seeking over it.
const GAP: u64 = 512 * 1024;

/// Attach a device that is as slow as a 5400 rpm hard disk. Needs root.
#[derive(Parser)]
#[command(name = "slow-disk")]
struct Options {
    /// The file that holds the disk's contents
    image: PathBuf,
    /// An unused device, such as /dev/nbd15
    device: PathBuf,
    /// Where to create the control socket
    control: PathBuf,
}

struct Request {
    kind: u16,
    handle: [u8; 8],
    length: u32,
    data: Vec<u8>,
}

#[derive(Default)]
struct Stats {
    reads: u64,
    read_bytes: u64,
    writes: u64,
    write_bytes: u64,
    flushes: u64,
    seeks: u64,
    busy_seconds: f64,
    errors: u64,
}

impl Stats {
    fn json(&self) -> Json {
        json!({"reads": self.reads, "read_bytes": self.read_bytes, "writes": self.writes,
            "write_bytes": self.write_bytes, "flushes": self.flushes, "seeks": self.seeks,
            "busy_seconds": self.busy_seconds, "errors": self.errors})
    }
}

struct Head {
    /// The waiting requests by offset, then by arrival.
    queue: BTreeMap<(u64, u64), Request>,
    position: u64,
    free_at: Instant,
    slow: bool,
    closed: bool,
    random: StdRng,
    stats: Stats,
}

impl Head {
    /// The next request in elevator order, with its offset.
    fn next(&mut self) -> Option<(u64, Request)> {
        let ahead = self.queue.range((self.position, 0)..).next().map(|(key, _)| *key);
        let key = ahead.or_else(|| self.queue.keys().next().copied())?;
        self.queue.remove(&key).map(|request| (key.0, request))
    }

    /// Moves the head and returns the seconds that takes.
    fn cost(&mut self, size: u64, offset: u64, request: &Request) -> f64 {
        match request.kind {
            FLUSH => return TURN,
            TRIM => return 0.0,
            _ => {}
        }
        let (from, length) = (self.position, u64::from(request.length));
        self.position = offset + length;
        if (from..=from + GAP).contains(&offset) {
            return (offset - from + length) as f64 / BYTES_PER_SECOND;
        }
        self.stats.seeks += 1;
        let seek = 0.0015 + 0.018 * (offset.abs_diff(from) as f64 / size as f64).sqrt();
        seek + self.random.r#gen::<f64>() * TURN + length as f64 / BYTES_PER_SECOND
    }
}

struct Disk {
    image: File,
    size: u64,
    head: Mutex<Head>,
    ready: Condvar,
}

impl Disk {
    /// Queues what the kernel asks for until it disconnects.
    fn receive(&self, mut link: UnixStream) {
        for serial in 0.. {
            let request = read_request(&mut link).ok().filter(|(_, request)| request.kind != DISCONNECTED);
            let mut head = self.head.lock().unwrap();
            if let Some((offset, request)) = request {
                head.queue.insert((offset, serial), request);
                self.ready.notify_one();
                continue;
            }
            head.queue.clear();
            head.closed = true;
            self.ready.notify_one();
            // The kernel may have closed its end already.
            let _ = link.shutdown(Shutdown::Both);
            return;
        }
    }

    fn serve(&self, mut link: UnixStream) {
        loop {
            let mut head = self.head.lock().unwrap();
            let (offset, mut request) = loop {
                if head.closed {
                    return;
                }
                match head.next() {
                    Some(next) => break next,
                    None => head = self.ready.wait(head).unwrap(),
                }
            };
            let mut until = None;
            if head.slow {
                let cost = head.cost(self.size, offset, &request);
                head.stats.busy_seconds += cost;
                head.free_at = head.free_at.max(Instant::now()) + Duration::from_secs_f64(cost);
                until = Some(head.free_at);
            }
            drop(head);
            if let Some(until) = until {
                std::thread::sleep(until.saturating_duration_since(Instant::now()));
            }
            let result = self.perform(offset, &mut request);
            let mut stats = self.head.lock().unwrap();
            let stats = &mut stats.stats;
            let error = match result {
                Ok(()) => {
                    let length = u64::from(request.length);
                    match request.kind {
                        READ => (stats.reads, stats.read_bytes) = (stats.reads + 1, stats.read_bytes + length),
                        WRITE => (stats.writes, stats.write_bytes) = (stats.writes + 1, stats.write_bytes + length),
                        FLUSH => stats.flushes += 1,
                        _ => {}
                    }
                    0
                }
                Err(error) => {
                    stats.errors += 1;
                    request.data.clear();
                    error.raw_os_error().unwrap_or(libc::EIO) as u32
                }
            };
            let mut reply = [REPLY.to_be_bytes(), error.to_be_bytes()].concat();
            reply.extend(request.handle);
            if request.kind == READ {
                reply.append(&mut request.data);
            }
            if link.write_all(&reply).is_err() {
                return; // The kernel disconnected.
            }
        }
    }

    /// Reads into the request or writes from it.
    fn perform(&self, offset: u64, request: &mut Request) -> io::Result<()> {
        match request.kind {
            READ => {
                request.data = vec![0; request.length as usize];
                self.image.read_exact_at(&mut request.data, offset)
            }
            WRITE => self.image.write_all_at(&request.data, offset),
            _ => Ok(()),
        }
    }

    /// Obeys the control socket until `quit`.
    fn control(&self, listener: &UnixListener) {
        for peer in listener.incoming() {
            let mut peer = peer.expect("the control socket accepts");
            let mut command = [0; 64];
            // Whoever asked may be gone already.
            let length = peer.read(&mut command).unwrap_or(0);
            let command = String::from_utf8_lossy(&command[..length]);
            let command = command.trim();
            let mut head = self.head.lock().unwrap();
            match command {
                "slow" | "fast" => head.slow = command == "slow",
                // Errors stay, so none is lost between two measurements.
                "reset" => head.stats = Stats { errors: head.stats.errors, ..Stats::default() },
                _ => {}
            }
            let _ = peer.write_all(head.stats.json().to_string().as_bytes());
            if command == "quit" {
                return;
            }
        }
    }
}

fn read_request(link: &mut UnixStream) -> io::Result<(u64, Request)> {
    let mut head = [0; 28];
    link.read_exact(&mut head)?;
    // The upper half of the type holds flags.
    let kind = u16::from_be_bytes(head[6..8].try_into().unwrap());
    let offset = u64::from_be_bytes(head[16..24].try_into().unwrap());
    let length = u32::from_be_bytes(head[24..].try_into().unwrap());
    let mut data = vec![0; if kind == WRITE { length as usize } else { 0 }];
    link.read_exact(&mut data)?;
    Ok((offset, Request { kind, handle: head[8..16].try_into().unwrap(), length, data }))
}

fn control(device: &File, request: u32, argument: u64) -> io::Result<()> {
    // SAFETY: these requests of the nbd driver take a number, not a pointer.
    let result = unsafe { libc::ioctl(device.as_raw_fd(), request as _, argument) };
    if result < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let options = Options::parse_from(arguments);
    let state = Path::new("/sys/block").join(options.device.file_name().expect("a device"));
    // An attached device may hold someone's filesystem, even the root one.
    if state.join("pid").exists() || read_text(state.join("size")).trim() != "0" {
        eprintln!("{} is already in use", options.device.display());
        return ExitCode::FAILURE;
    }
    let open = |path: &Path| OpenOptions::new().read(true).write(true).open(path);
    let image = open(&options.image).unwrap_or_else(|error| panic!("{}: {error}", options.image.display()));
    let device = open(&options.device).unwrap_or_else(|error| panic!("{}: {error}", options.device.display()));
    let size = image.metadata().expect("the image has a size").len();
    let head = Head {
        queue: BTreeMap::new(),
        position: 0,
        free_at: Instant::now(),
        slow: false,
        closed: false,
        random: StdRng::seed_from_u64(1),
        stats: Stats::default(),
    };
    let disk = Arc::new(Disk { image, size, head: Mutex::new(head), ready: Condvar::new() });

    if let Err(error) = std::fs::remove_file(&options.control) {
        assert_eq!(error.kind(), ErrorKind::NotFound, "{}: {error}", options.control.display());
    }
    let listener = UnixListener::bind(&options.control).expect("the control socket opens");
    // Only root and the user behind sudo may connect.
    let user = std::env::var("SUDO_UID").ok().and_then(|user| user.parse().ok()).unwrap_or(0);
    chown(&options.control, Some(user), None).expect("the control socket gets its owner");
    std::fs::set_permissions(&options.control, Permissions::from_mode(0o600)).expect("the control socket is private");

    let (ours, theirs) = UnixStream::pair().expect("a pair of sockets");
    let set = |request, argument| control(&device, request, argument).expect("the nbd driver accepts the setup");
    set(SET_BLKSIZE, 512);
    set(SET_BLOCKS, size / 512);
    set(CLEAR_SOCK, 0);
    set(SET_SOCK, theirs.as_raw_fd() as u64);
    set(SET_FLAGS, FLAGS);
    for (name, value) in [("rotational", "1"), ("read_ahead_kb", "128")] {
        write(state.join("queue").join(name), value);
    }
    let (link, peer) = (ours.try_clone().expect("the socket can be shared"), disk.clone());
    std::thread::spawn(move || peer.receive(link));
    let peer = disk.clone();
    std::thread::spawn(move || peer.serve(ours));
    let handle = device.try_clone().expect("the device can be shared");
    std::thread::spawn(move || {
        disk.control(&listener);
        control(&handle, DISCONNECT, 0).expect("the device disconnects");
    });
    // The kernel serves the device inside this call until it disconnects.
    let result = control(&device, DO_IT, 0);
    let _ = control(&device, CLEAR_SOCK, 0);
    let _ = std::fs::remove_file(&options.control);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}: {error}", options.device.display());
            ExitCode::FAILURE
        }
    }
}
