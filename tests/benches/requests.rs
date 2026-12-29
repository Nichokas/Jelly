//! Benchmarks of the requests that clients send most, answered by a whole Jelly in this process.
//! CodSpeed runs them on each pull request. It sees no time spent in the kernel, such as disk reads.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, SystemTime};
use std::{fs, thread};

use divan::Bencher;
use serde_json::{Value, json};

const MOVIES: usize = 500;
const SHOWS: usize = 10;
const SEASONS: usize = 2;
const EPISODES: usize = 25;
const PASSWORD: &str = "benchmark";

fn main() {
    divan::main();
}

struct Client {
    stream: BufReader<TcpStream>,
    token: String,
    // Reuse the warmup buffer so client allocations do not inflate Jelly's peak.
    answer: Vec<u8>,
}

impl Client {
    fn connect() -> Client {
        let stream = TcpStream::connect(SERVER.address.as_str()).unwrap();
        stream.set_nodelay(true).unwrap();
        Client { stream: BufReader::new(stream), token: SERVER.token.clone(), answer: Vec::new() }
    }

    /// Sends a request on the open connection and returns the body as it arrived.
    fn send(&mut self, method: &str, path: &str, headers: &str, body: &str) -> &[u8] {
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nX-Emby-Token: {}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n{headers}\r\n{body}",
            self.token,
            body.len()
        );
        self.stream.get_mut().write_all(head.as_bytes()).unwrap();
        let line = |stream: &mut BufReader<TcpStream>| {
            let mut line = String::new();
            stream.read_line(&mut line).unwrap();
            line.trim_end().to_ascii_lowercase()
        };
        let status = line(&mut self.stream);
        assert!(status.starts_with("http/1.1 2"), "{method} {path}: {status}");
        let (mut length, mut chunked) = (0, false);
        loop {
            let header = line(&mut self.stream);
            match header.split_once(": ") {
                Some(("content-length", value)) => length = value.parse().unwrap(),
                Some(("transfer-encoding", value)) => chunked = value == "chunked",
                Some(_) => {}
                None => break,
            }
        }
        let answer = &mut self.answer;
        answer.clear();
        loop {
            if chunked {
                length = usize::from_str_radix(&line(&mut self.stream), 16).unwrap();
            }
            let start = answer.len();
            answer.resize(start + length, 0);
            self.stream.read_exact(&mut answer[start..]).unwrap();
            if chunked {
                line(&mut self.stream);
            }
            if !chunked || length == 0 {
                return answer;
            }
        }
    }

    /// Asks like a browser, which takes compressed answers.
    fn get(&mut self, path: &str) {
        self.send("GET", path, "Accept-Encoding: gzip\r\n", "");
    }

    fn json(&mut self, path: &str) -> Value {
        serde_json::from_slice(self.send("GET", path, "", "")).unwrap()
    }

    /// The first item that a query finds.
    fn first(&mut self, query: &str) -> Value {
        self.json(&format!("/Items?Recursive=true&SortBy=SortName&Limit=1&{query}"))["Items"][0].clone()
    }
}

struct Server {
    address: String,
    token: String,
    media: PathBuf,
}

static SERVER: LazyLock<Server> = LazyLock::new(|| {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join("requests");
    let media = folder.join("media");
    // CodSpeed starts a process for each benchmark. They share the library that the first one made.
    let build = fs::metadata(std::env::current_exe().unwrap()).unwrap().modified().unwrap();
    let marker = folder.join("ready");
    let ready = fs::read_to_string(&marker).is_ok_and(|made| made == format!("{build:?}"));
    if !ready {
        let _ = fs::remove_dir_all(&folder);
        library(&media);
    }
    let address = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("JFRS_") {
            // SAFETY: the server starts below, and nothing else reads the environment yet.
            unsafe { std::env::remove_var(name) };
        }
    }
    for (name, value) in [
        ("JFRS_MEDIA", media.to_str().unwrap()),
        ("JFRS_DB", folder.join("jelly.db").to_str().unwrap()),
        ("JFRS_BIND", &address),
        ("JFRS_USER", "viewer"),
        ("JFRS_PASSWORD", PASSWORD),
        ("JFRS_ADMIN", "1"),
        // Work that moves between threads would differ from run to run.
        ("TOKIO_WORKER_THREADS", "1"),
    ] {
        // SAFETY: as above.
        unsafe { std::env::set_var(name, value) };
    }
    thread::spawn(|| jelly::start(Vec::new()).unwrap());
    let start = std::time::Instant::now();
    let stream = loop {
        match TcpStream::connect(&address) {
            Ok(stream) => break BufReader::new(stream),
            Err(error)
                if error.kind() == std::io::ErrorKind::ConnectionRefused
                    && start.elapsed() < Duration::from_secs(30) =>
            {
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("Cannot connect to Jelly at {address}: {error}"),
        }
    };
    let mut client = Client { stream, token: String::new(), answer: Vec::new() };
    let login = json!({"Username": "viewer", "Pw": PASSWORD}).to_string();
    let session = client.send("POST", "/Users/AuthenticateByName", "", &login);
    client.token = serde_json::from_slice::<Value>(session).unwrap()["AccessToken"].as_str().unwrap().to_owned();
    settle(&mut client);
    if !ready {
        history(&mut client);
        fs::write(marker, format!("{build:?}")).unwrap();
    }
    settle(&mut client);
    Server { address, token: client.token, media }
});

/// Waits for the scan of the start and what follows it, which would run beside the measurement.
fn settle(client: &mut Client) {
    // The CPU time of this process and of each FFmpeg that ended, in hundredths of a second.
    let worked = || {
        let stat = fs::read_to_string("/proc/self/stat").unwrap();
        let fields = stat.rsplit(')').next().unwrap().split_whitespace();
        fields.skip(11).take(4).map(|ticks| ticks.parse::<u64>().unwrap()).sum::<u64>()
    };
    // While FFmpeg takes a frame out of an episode, this process only waits.
    let waiting = || {
        let mut threads = fs::read_dir("/proc/self/task").unwrap().flatten();
        threads.any(|thread| fs::read_to_string(thread.path().join("children")).is_ok_and(|ids| !ids.is_empty()))
    };
    loop {
        // Asked each time, because the server closes a connection that is idle for 30 seconds.
        let idle = client.json("/ScheduledTasks").as_array().unwrap().iter().all(|task| task["State"] == "Idle");
        let before = worked();
        thread::sleep(Duration::from_millis(500));
        if idle && !waiting() && worked() - before <= 1 {
            return;
        }
    }
}

fn ffmpeg(arguments: &str, output: &Path) {
    let mut command = Command::new("ffmpeg");
    command.args(["-nostdin", "-v", "error", "-y"]).args(arguments.split_whitespace()).arg(output);
    assert!(command.status().expect("the benchmarks need FFmpeg").success());
}

/// Films and episodes that are all the same short video.
fn library(media: &Path) {
    let sources = media.parent().unwrap();
    fs::create_dir_all(media).unwrap();
    let (video, poster) = (sources.join("video.mp4"), sources.join("poster.jpg"));
    ffmpeg(
        "-f lavfi -i testsrc2=size=320x180:rate=24 -f lavfi -i sine=frequency=440 -t 6 -c:v libx264 -threads 1 \
         -pix_fmt yuv420p -c:a aac -movflags +faststart",
        &video,
    );
    ffmpeg("-f lavfi -i testsrc2=size=1000x1500 -vf noise=alls=20 -frames:v 1 -threads 1", &poster);
    let words = ["River", "Garden", "Moon", "Ocean", "Desert", "Forest", "Winter", "Harbor"];
    let genres = ["Drama", "Comedy", "Action", "Mystery", "Family"];
    for n in 0..MOVIES {
        let name = format!("{} {} {n:03} ({})", words[n % 8], words[n / 8 % 8], 1960 + n % 60);
        let folder = media.join("Movies").join(&name);
        fs::create_dir_all(&folder).unwrap();
        fs::hard_link(&video, folder.join(format!("{name}.mp4"))).unwrap();
        fs::hard_link(&poster, folder.join("poster.jpg")).unwrap();
        let mut nfo = format!(
            "<movie><plot>{}</plot><rating>{}.5</rating><mpaa>PG</mpaa><genre>{}</genre><genre>{}</genre>\
             <studio>Studio {}</studio><uniqueid type=\"imdb\">tt{:07}</uniqueid>",
            "A long story. ".repeat(20),
            n % 10,
            genres[n % 5],
            genres[(n / 5) % 5],
            n % 20,
            n + 1
        );
        for actor in 0..15 {
            write!(nfo, "<actor><name>Actor {}</name><role>Role {actor}</role></actor>", (n * 7 + actor) % 400)
                .unwrap();
        }
        fs::write(folder.join("movie.nfo"), nfo + "</movie>").unwrap();
    }
    for show in 0..SHOWS {
        for season in 1..=SEASONS {
            let folder = media
                .join(format!("Shows/The {} Files (2020)/Season {season:02}", words[show % 8].repeat(1 + show / 8)));
            fs::create_dir_all(&folder).unwrap();
            for episode in 1..=EPISODES {
                fs::hard_link(&video, folder.join(format!("The Files S{season:02}E{episode:02} Part.mp4"))).unwrap();
            }
        }
    }
    let mut subtitles = String::new();
    for n in 0..1_500 {
        let (hour, minute, second) = (n * 4 / 3600, n * 4 / 60 % 60, n * 4 % 60);
        let time = format!("{hour:02}:{minute:02}:{second:02}");
        write!(subtitles, "{}\n{time},250 --> {time},900\n<i>Line {n}</i>\nand & more\n\n", n + 1).unwrap();
    }
    let folder = media.join("Movies/Subtitled (2024)");
    fs::create_dir_all(&folder).unwrap();
    fs::hard_link(&video, folder.join("Subtitled (2024).mp4")).unwrap();
    fs::write(folder.join("Subtitled (2024).en.srt"), subtitles).unwrap();
    guide(media, 0);
}

/// A week of 50 channels.
fn guide(media: &Path, revision: usize) {
    let mut xml = String::from("<tv>");
    for channel in 0..50 {
        write!(xml, "<channel id=\"c{channel}\"><display-name>Channel {channel}</display-name></channel>").unwrap();
    }
    for channel in 0..50 {
        for hour in 0..7 * 24 {
            write!(
                xml,
                "<programme start=\"209901{:02}{:02}0000 +0000\" channel=\"c{channel}\"><title>Show {hour}</title>\
                 <desc>{}</desc><category>Series</category><episode-num system=\"xmltv_ns\">1.{hour}.</episode-num>\
                 </programme>",
                hour / 24 + 1,
                hour % 24,
                "What happens in it. ".repeat(8)
            )
            .unwrap();
        }
    }
    write!(xml, "</tv><!--{revision:09}-->").unwrap();
    let folder = media.join(".jelly/LiveTv");
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join("guide.xml");
    fs::write(&path, xml).unwrap();
    // Jelly reads the file again when its time changes.
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + revision as u64);
    fs::File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
}

/// Someone is in the middle of ten films and has seen the start of every show.
fn history(client: &mut Client) {
    let films = client.json("/Items?Recursive=true&IncludeItemTypes=Movie&SortBy=SortName&Limit=10");
    for film in films["Items"].as_array().unwrap() {
        let path = format!("/UserItems/{}/UserData", film["Id"].as_str().unwrap());
        client.send("POST", &path, "", r#"{"PlaybackPositionTicks": 20000000}"#);
    }
    let first = "/Items?Recursive=true&IncludeItemTypes=Episode&ParentIndexNumber=1&IndexNumber=1";
    for episode in client.json(first)["Items"].as_array().unwrap() {
        client.send("POST", &format!("/UserPlayedItems/{}", episode["Id"].as_str().unwrap()), "", "");
    }
}

fn id(item: &Value) -> &str {
    item["Id"].as_str().unwrap()
}

/// Measures `times` requests in a row, since what the threads do to hand one over differs from run to run.
fn measure(bencher: Bencher, times: usize, request: impl Fn(&mut Client) + Sync) {
    // Each of Jelly's database connections compiles a statement when it first runs it. A server that has been up
    // for a while is past that. Clients that overlap reach the connections in no fixed order, so none is left out.
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let mut client = Client::connect();
                (0..times * 2).for_each(|_| request(&mut client));
            });
        }
    });
    let mut client = Client::connect();
    request(&mut client);
    // Finish the warmup response on this connection before counting live buffers.
    client.get("/health");
    bencher.bench_local(|| (0..times).for_each(|_| request(&mut client)));
}

const FIELDS: &str = "Fields=PrimaryImageAspectRatio,MediaSourceCount&ImageTypeLimit=1\
                      &EnableImageTypes=Primary,Backdrop,Banner,Thumb";

/// The five requests behind the first screen.
#[divan::bench]
fn home_screen(bencher: Bencher) {
    let mut client = Client::connect();
    let views = client.json("/UserViews");
    let view =
        |kind: &str| id(views["Items"].as_array().unwrap().iter().find(|v| v["CollectionType"] == kind).unwrap());
    let paths = [
        "/UserViews".to_owned(),
        format!("/UserItems/Resume?Limit=12&MediaTypes=Video&{FIELDS}"),
        format!("/Shows/NextUp?Limit=24&{FIELDS}"),
        format!("/Items/Latest?Limit=16&ParentId={}&{FIELDS}", view("movies")),
        format!("/Items/Latest?Limit=16&ParentId={}&{FIELDS}", view("tvshows")),
    ];
    assert_eq!(client.json(&paths[1])["TotalRecordCount"], 10);
    assert_eq!(client.json(&paths[2])["TotalRecordCount"], SHOWS);
    measure(bencher, 5, |client| {
        for path in &paths {
            client.get(path);
        }
    });
}

#[divan::bench]
fn library_page(bencher: Bencher) {
    let mut client = Client::connect();
    let path = format!(
        "/Items?IncludeItemTypes=Movie&Recursive=true&SortBy=SortName,ProductionYear&SortOrder=Ascending\
         &StartIndex=0&Limit=100&{FIELDS}"
    );
    let page = client.json(&path);
    assert_eq!((page["Items"].as_array().unwrap().len(), &page["TotalRecordCount"]), (100, &json!(MOVIES + 1)));
    measure(bencher, 5, |client| client.get(&path));
}

#[divan::bench]
fn episodes_of_a_season(bencher: Bencher) {
    let mut client = Client::connect();
    let season = client.first("IncludeItemTypes=Season");
    let path = format!("/Shows/{}/Episodes?SeasonId={}&{FIELDS}", season["SeriesId"].as_str().unwrap(), id(&season));
    assert_eq!(client.json(&path)["TotalRecordCount"], EPISODES);
    measure(bencher, 20, |client| client.get(&path));
}

#[divan::bench]
fn film_details(bencher: Bencher) {
    let mut client = Client::connect();
    let path = format!("/Items/{}", id(&client.first("IncludeItemTypes=Movie")));
    assert_eq!(client.json(&path)["People"].as_array().unwrap().len(), 15);
    measure(bencher, 20, |client| client.get(&path));
}

#[divan::bench]
fn search(bencher: Bencher) {
    let mut client = Client::connect();
    let path = format!("/Items?SearchTerm=harb&Recursive=true&IncludeItemTypes=Movie&Limit=24&{FIELDS}");
    assert_eq!(client.json(&path)["Items"].as_array().unwrap().len(), 24);
    measure(bencher, 20, |client| client.get(&path));
}

#[divan::bench]
fn playback_info(bencher: Bencher) {
    let mut client = Client::connect();
    let path = format!("/Items/{}/PlaybackInfo", id(&client.first("IncludeItemTypes=Movie")));
    let profile = json!({"DeviceProfile": {"MaxStreamingBitrate": 120_000_000, "DirectPlayProfiles": [
        {"Container": "mp4,m4v", "Type": "Video", "VideoCodec": "h264,hevc", "AudioCodec": "aac,mp3"}]}})
    .to_string();
    measure(bencher, 20, |client| {
        client.send("POST", &path, "Accept-Encoding: gzip\r\n", &profile);
    });
}

/// Every client that plays something sends this every few seconds.
#[divan::bench]
fn playback_progress(bencher: Bencher) {
    let mut client = Client::connect();
    // Not one of the films that `home_screen` expects to find half seen.
    let film = client.first("IncludeItemTypes=Movie&SearchTerm=Subtitled");
    let ticks = AtomicUsize::new(0);
    measure(bencher, 100, |client| {
        let event = json!({"ItemId": id(&film), "MediaSourceId": id(&film), "PlayMethod": "DirectPlay",
            "PlaySessionId": "benchmark", "CanSeek": true, "PositionTicks": ticks.fetch_add(10_000, Relaxed)});
        client.send("POST", "/Sessions/Playing/Progress", "", &event.to_string());
    });
}

#[divan::bench]
fn video_range(bencher: Bencher) {
    let mut client = Client::connect();
    let path = format!("/Videos/{}/stream?static=true", id(&client.first("IncludeItemTypes=Movie")));
    measure(bencher, 100, |client| {
        let bytes = client.send("GET", &path, "Range: bytes=0-65535\r\n", "");
        assert_eq!(bytes.len(), 65_536);
    });
}

#[divan::bench]
fn subtitles_as_vtt(bencher: Bencher) {
    let mut client = Client::connect();
    let film = client.first("IncludeItemTypes=Movie&SearchTerm=Subtitled&Fields=MediaStreams");
    let track = film["MediaStreams"].as_array().unwrap().iter().find(|stream| stream["Type"] == "Subtitle").unwrap();
    let path = format!("/Videos/{0}/{0}/Subtitles/{1}/0/Stream.vtt", id(&film), track["Index"]);
    let text = std::str::from_utf8(client.send("GET", &path, "", "")).unwrap();
    assert_eq!(text.matches(" --> ").count(), 1_500);
    measure(bencher, 5, |client| client.get(&path));
}

/// A poster that Jelly has already resized, as a library page asks for by the dozen.
#[divan::bench]
fn cached_poster(bencher: Bencher) {
    let mut client = Client::connect();
    let path =
        format!("/Items/{}/Images/Primary?fillWidth=300&quality=90", id(&client.first("IncludeItemTypes=Movie")));
    measure(bencher, 100, |client| client.get(&path));
}

#[divan::bench]
fn resized_poster(bencher: Bencher) {
    let mut client = Client::connect();
    let path = format!("/Items/{}/Images/Primary?quality=90&fillWidth=", id(&client.first("IncludeItemTypes=Movie")));
    let count = AtomicUsize::new(0);
    measure(bencher, 1, |client| {
        // Jelly keeps the last 128 pictures, so each of these sizes is gone when its turn comes again.
        client.get(&format!("{path}{}", 300 + count.fetch_add(1, Relaxed) % 200));
    });
}

/// The first request after the guide file changed.
#[divan::bench]
fn new_tv_guide(bencher: Bencher) {
    let mut client = Client::connect();
    let programs = client.json("/LiveTv/Programs?Limit=1");
    // The last program of each channel has no end, so Jelly leaves it out.
    assert_eq!(programs["TotalRecordCount"], 50 * 7 * 24 - 50);
    let mut revision = 0;
    let mut change = || {
        revision += 1;
        guide(&SERVER.media, revision);
    };
    change();
    client.get("/LiveTv/Programs?Limit=1");
    bencher.with_inputs(change).bench_local_values(|()| client.get("/LiveTv/Programs?Limit=1"));
}

/// The nightly scan of a library without changes.
#[divan::bench]
fn unchanged_scan(bencher: Bencher) {
    // Without `measure`, because Jelly refuses a second scan at the same time.
    let mut client = Client::connect();
    client.send("POST", "/Library/Refresh", "", "");
    // Refresh wakes background workers even when no file changed.
    settle(&mut client);
    bencher.bench_local(|| {
        client.send("POST", "/Library/Refresh", "", "");
    });
}
