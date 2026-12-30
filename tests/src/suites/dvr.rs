//! Records live TV from a loopback M3U channel: padding, conflicts, series rules, retention,
//! cancellation, restarts, settings and deletion rights.
//!
//! A local HTTP server plays a generated MPEG-TS clip in real time on two channels. The XMLTV
//! guide holds programs a few seconds in the future, so every recording runs for real.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use jiff::{SignedDuration, Timestamp};

use super::livetv::{missing_timer, names, xmltv_time};
use crate::harness::media::{fixture, make};
use crate::harness::*;
use crate::json;

const OPTIONS: &str = "/System/Configuration/livetv";

fn seconds(count: i64) -> SignedDuration {
    SignedDuration::from_secs(count)
}

/// Serves `/<channel>.ts` as an endless real-time MPEG-TS stream.
fn broadcaster(clip: PathBuf) -> Fake {
    Fake::serve(move |request| {
        if !request.target.ends_with(".ts") {
            return Reply::status(404);
        }
        let mut ffmpeg = Command::new("ffmpeg");
        ffmpeg.args(["-nostdin", "-v", "error", "-re", "-stream_loop", "-1", "-i"]).arg(&clip);
        ffmpeg.args(["-c", "copy", "-f", "mpegts", "pipe:1"]).stdout(Stdio::piped());
        Reply::stream("video/mp2t", move |out| {
            let mut child = ffmpeg.spawn()?;
            let copied = std::io::copy(child.stdout.as_mut().unwrap(), out);
            child.kill()?;
            child.wait()?;
            copied.map(|_| ())
        })
    })
}

fn programme(channel: &str, start: Timestamp, length: i64, title: &str, body: &str) -> String {
    let (start, stop) = (xmltv_time(start), xmltv_time(start + seconds(length)));
    format!(
        "<programme start=\"{start}\" stop=\"{stop}\" channel=\"{channel}\"><title>{title}</title>{body}</programme>"
    )
}

fn write_guide(path: &Path, programmes: &[String]) {
    write(
        path,
        format!(
            "<tv><channel id=\"one\"><display-name>DVR One</display-name></channel>\
             <channel id=\"two\"><display-name>DVR Two</display-name></channel>{}</tv>",
            programmes.concat()
        ),
    );
}

fn length(path: &Path) -> f64 {
    let mut ffprobe = Command::new("ffprobe");
    ffprobe.args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"]).arg(path);
    String::from_utf8(output(&mut ffprobe, b"")).unwrap().trim().parse().expect("a duration")
}

/// A whole second at least `lead` seconds away, since XMLTV times have no fractions.
fn soon(lead: i64) -> Timestamp {
    Timestamp::from_second(Timestamp::now().as_second() + lead + 1).unwrap()
}

/// The finished transport streams in a folder, which may not exist yet.
fn streams(folder: &Path) -> Vec<PathBuf> {
    let names = if folder.exists() { listdir(folder) } else { vec![] };
    names.iter().filter(|name| name.ends_with(".ts")).map(|name| folder.join(name)).collect()
}

fn sole_stream(folder: &Path) -> PathBuf {
    let [file] = &streams(folder)[..] else { panic!("one recording in {folder:?}, not {:?}", streams(folder)) };
    file.clone()
}

fn size(path: &Path) -> u64 {
    path.metadata().unwrap().len()
}

struct Dvr(Client);

impl Dvr {
    fn timer(&self, id: &str) -> Option<Json> {
        self.0.get("/LiveTv/Timers").items().iter().find(|timer| timer["Id"] == id).cloned()
    }

    fn status(&self, id: &str) -> Option<String> {
        self.timer(id).map(|timer| timer["Status"].str().into())
    }

    fn program(&self, name: &str) -> Json {
        self.0.get("/LiveTv/Programs")["Items"].find("Name", name).clone()
    }

    fn schedule(&self, name: &str, settings: Json) -> String {
        let program = self.program(name);
        self.0.post("/LiveTv/Timers", settings.with("ProgramId", &program["Id"]), 204);
        self.0.get("/LiveTv/Timers")["Items"].find("Name", name)["Id"].str().into()
    }

    fn recordings(&self, timer: &str) -> Vec<Json> {
        let all = self.0.get("/LiveTv/Recordings");
        all.items().iter().filter(|row| row.get("TimerId").is_some_and(|id| *id == timer)).cloned().collect()
    }

    fn recording(&self, timer: &str) -> Option<Json> {
        let mut found = self.recordings(timer);
        assert!(found.len() <= 1, "{found:?}");
        found.pop()
    }

    fn completed(&self, timer: &str) -> Option<Json> {
        self.recording(timer).filter(|recording| recording["Status"] == "Completed")
    }

    /// Every status each timer goes through until a moment. A timer that is no longer listed is `Hidden`.
    fn watch<const N: usize>(&self, timers: [&str; N], until: Timestamp) -> [Vec<String>; N] {
        let mut seen = timers.map(|_| Vec::new());
        while Timestamp::now() < until {
            let listed = self.0.get("/LiveTv/Timers");
            for (id, history) in timers.iter().zip(&mut seen) {
                let timer = listed.items().iter().find(|timer| timer["Id"] == *id);
                let status = timer.map_or("Hidden", |timer| timer["Status"].str()).to_string();
                if history.last() != Some(&status) {
                    history.push(status);
                }
            }
            pause(200);
        }
        seen
    }
}

struct Paths {
    media: PathBuf,
    guide: PathBuf,
    recordings: PathBuf,
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    fixture(&media);
    let folder = mkdir(media.join(".jelly/LiveTv"));
    // A library episode that SkipEpisodesInLibrary must skip.
    let season = mkdir(media.join("TV/Night Shift/Season 01"));
    copy(media.join("A film.mp4"), season.join("Night Shift - S01E03.mp4"));
    let clip = directory.join("clip.ts");
    make(
        "-f lavfi -i testsrc2=size=160x90:rate=12 -f lavfi -i sine=frequency=440 -t 4 -c:v libx264 -g 12 \
         -pix_fmt yuv420p -c:a aac -f mpegts",
        &clip,
    );
    let tuner = broadcaster(clip);
    write(
        folder.join("dvr.m3u"),
        format!(
            "#EXTM3U\n#EXTINF:-1 tvg-id=\"one\",DVR One\n{}\n#EXTINF:-1 tvg-id=\"two\",DVR Two\n{}\n",
            tuner.url("/one.ts"),
            tuner.url("/two.ts")
        ),
    );
    let paths = Paths { media, guide: folder.join("guide.xml"), recordings: folder.join("Recordings") };
    write_guide(&paths.guide, &[]);
    let password = secret();
    let launch = Launch::new(directory, &password).admin();

    // Without the opt-in, HTTP entries are skipped like any network address.
    let server = launch.start();
    let client = server.login("viewer", &password);
    client.post("/LiveTv/TunerHosts", json!({"Type": "m3u", "Url": "dvr.m3u"}), 400);
    server.stop();
    assert!(tuner.log().is_empty());

    // A host that the operator did not name is skipped too.
    let server = launch.clone().set("JFRS_TUNER_URLS", "tv.example").start();
    let client = server.login("viewer", &password);
    client.post("/LiveTv/TunerHosts", json!({"Type": "m3u", "Url": "dvr.m3u"}), 400);
    server.stop();
    assert!(tuner.log().is_empty());

    let launch = launch.set("JFRS_TUNER_URLS", "127.0.0.1");
    let server = launch.start();
    let dvr = Dvr(server.login("viewer", &password));
    settings(&dvr.0);
    padding(&dvr, &paths);
    series_rules(&dvr, &paths, &server);

    // A recording that is running when the server dies is not recorded twice.
    dvr.0.post(OPTIONS, json!({"SaveRecordingNFO": false}), 204);
    let start = soon(3);
    write_guide(
        &paths.guide,
        &[programme("one", start, 40, "Marathon", ""), programme("two", start + seconds(14), 3, "Epilogue", "")],
    );
    let marathon = dvr.schedule("Marathon", json!({}));
    let epilogue = dvr.schedule("Epilogue", json!({}));
    let folder = paths.recordings.join("Marathon");
    wait_until(secs(15), "the marathon", || dvr.status(&marathon).as_deref() == Some("InProgress"));
    wait_until(secs(15), "recorded bytes", || streams(&folder).iter().any(|file| size(file) > 0));
    server.stop();
    let file = sole_stream(&folder);
    let written = size(&file);
    pause(2000);
    assert_eq!(size(&file), written, "FFmpeg outlived the server");
    assert!(written > 0 && !listdir(&folder).iter().any(|name| name.ends_with(".nfo")));

    let server = launch.start();
    let dvr = Dvr(server.login("viewer", &password));
    assert_eq!(dvr.status(&marathon).as_deref(), Some("Error"));
    let interrupted = dvr.recording(&marathon).expect("the interrupted recording is listed");
    assert!(interrupted["Status"] == "Error" && interrupted["RunTimeTicks"].int() > 0);
    assert_eq!(dvr.status(&epilogue).as_deref(), Some("New"));
    wait_for(secs(30), "the epilogue", || dvr.completed(&epilogue));
    assert_eq!(streams(&folder).len(), 1, "the interrupted timer recorded again");
    assert_eq!(dvr.status(&marathon).as_deref(), Some("Error"));
    assert_eq!(dvr.recordings(&marathon).len(), 1);
}

fn settings(client: &Client) {
    // Jellyfin 12.4 reports exactly these keys before anything is configured.
    let options = client.get(OPTIONS);
    let mut keys: Vec<_> = options.obj().keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "EnableOriginalAudioWithEncodedRecordings",
            "EnableRecordingSubfolders",
            "ListingProviders",
            "MediaLocationsCreated",
            "PostPaddingSeconds",
            "PrePaddingSeconds",
            "RecordingPostProcessorArguments",
            "SaveRecordingImages",
            "SaveRecordingNFO",
            "TunerHosts",
        ]
    );
    let expected = json!({"PrePaddingSeconds": 0, "PostPaddingSeconds": 0, "SaveRecordingNFO": true,
        "SaveRecordingImages": true, "EnableRecordingSubfolders": false, "TunerHosts": [],
        "RecordingPostProcessorArguments": "\"{path}\""});
    for (key, value) in expected.obj() {
        assert_eq!(options[key], value, "{key}");
    }
    let host = json!({"Type": "m3u", "Url": "dvr.m3u", "TunerCount": 1});
    let host = client.post("/LiveTv/TunerHosts", host, 200).json();
    assert_eq!(client.get(OPTIONS)["TunerHosts"].only()["Id"], host["Id"]);
    for bad in [
        json!({"RecordingPath": "/etc"}),
        json!({"SeriesRecordingPath": "../outside"}),
        json!({"RecordingPostProcessor": "/bin/sh"}),
        json!({"PrePaddingSeconds": -1}),
        json!({"GuideDays": 99}),
        json!({"SaveRecordingNFO": "yes"}),
    ] {
        client.post(OPTIONS, bad, 400);
    }
    let changes =
        json!({"PrePaddingSeconds": 2, "PostPaddingSeconds": 2, "TunerHosts": [], "RecordingPostProcessor": ""});
    client.post(OPTIONS, options.merged(changes), 204);
    let defaults = client.get("/LiveTv/Timers/Defaults");
    assert!(defaults["PrePaddingSeconds"] == 2 && defaults["PostPaddingSeconds"] == 2);
    // Posting the options did not remove the tuner host.
    assert_eq!(client.get(OPTIONS)["TunerHosts"].len(), 1);
}

/// A program records from start minus pre-padding to end plus post-padding. A second program that
/// needs the only tuner meanwhile is a conflict. A third whose optional pre-padding is blocked
/// waits as New and records once the tuner frees.
fn padding(dvr: &Dvr, paths: &Paths) {
    let client = &dvr.0;
    let t0 = soon(6);
    write_guide(
        &paths.guide,
        &[
            programme("one", t0, 6, "Morning News", "<category>News</category><desc>Top stories.</desc>"),
            programme("two", t0 + seconds(2), 3, "Clash", ""),
            programme("two", t0 + seconds(9), 4, "Late Film", "<category>Movie</category><date>2001</date>"),
            programme("one", t0 + seconds(15), 30, "Long Show", ""),
        ],
    );
    let pad = |before: i64, after: i64| json!({"PrePaddingSeconds": before, "PostPaddingSeconds": after});
    let news = dvr.schedule("Morning News", pad(2, 2).with("IsPostPaddingRequired", true));
    let clash = dvr.schedule("Clash", pad(0, 0));
    let film = dvr.schedule("Late Film", pad(3, 0));
    let long_show = dvr.schedule("Long Show", pad(0, 0));
    let timer = dvr.timer(&news).expect("the timer is listed");
    assert!(timer["Status"] == "New" && timer["IsPostPaddingRequired"].truthy());
    assert_eq!(dvr.program("Morning News")["TimerId"], news);

    let live = wait_for(secs(15), "a recording in progress", || {
        client.get("/LiveTv/Recordings?isInProgress=true").items().first().cloned()
    });
    assert!(live["TimerId"] == news && live["Status"] == "InProgress", "{live}");
    assert!((0.0..=100.0).contains(&live["CompletionPercentage"].float()));
    assert_eq!(client.get("/LiveTv/Timers?isActive=true")["Items"].only()["Id"], news);
    // A recording in progress streams what it has written so far.
    let partial = wait_for(secs(5), "recorded bytes", || {
        Some(client.fetch(live["MediaSources"][0]["Path"].str()).body).filter(|body| !body.is_empty())
    });
    assert_eq!(partial[0], b'G', "{:?}", &partial[..8]);
    let histories = dvr.watch([&news, &clash, &film], t0 + seconds(14));
    let [of_news, of_clash, of_film] = &histories;
    let has = |history: &[String], status: &str| history.iter().any(|seen| seen == status);
    assert!(of_news.starts_with(&["InProgress".into(), "Hidden".into()]), "{histories:?}");
    // Jellyfin 12.4 reports a tuner clash as New.
    assert!(of_clash.last().unwrap() == "New" && !has(of_clash, "InProgress"), "{histories:?}");
    assert!(!has(of_film, "ConflictedNotOk") && has(of_film, "InProgress"), "{histories:?}");
    assert_eq!(dvr.status(&clash).as_deref(), Some("New"));
    assert!(dvr.recording(&clash).is_none());
    // A completed timer is hidden, as in Jellyfin. Its recording carries the guide data.
    missing_timer(client, &news);
    let done = dvr.recording(&news).expect("the news were recorded");
    let expected = json!({"Status": "Completed", "Name": "Morning News", "Overview": "Top stories.",
        "Genres": ["News"], "ChannelName": "DVR One", "IsNews": true, "Type": "Recording"});
    for (key, value) in expected.obj() {
        assert_eq!(done[key], value, "{key}");
    }
    let file = sole_stream(&paths.recordings.join("Morning News"));
    assert!(stem(&file).starts_with("Morning News "), "{file:?}");
    let measured = length(&file);
    assert!((8.5..=11.5).contains(&measured), "{measured}");
    assert!((done["RunTimeTicks"].float() / 1e7 - measured).abs() < 0.5);
    let nfo = read_text(file.with_extension("nfo"));
    assert_eq!(nfo.matches("<title>Morning News</title>").count(), 1);
    // Finished recordings play with byte ranges, so clients can seek.
    let path = done["MediaSources"][0]["Path"].str();
    let total = size(&file);
    assert_eq!(done["MediaSources"][0]["Size"], total);
    let tail = client.request("GET", path).header("Range", format!("bytes={}-", total - 188)).expect(206);
    let range = format!("bytes {}-{}/{total}", total - 188, total - 1);
    assert!(tail.header("Content-Range") == Some(&range) && tail.body.len() == 188);
    let id = done["Id"].str();
    assert_eq!(client.get(format!("/Items/{id}/PlaybackInfo"))["MediaSources"][0]["Path"], path);
    assert_eq!(client.get(format!("/LiveTv/Recordings/{id}")), done);

    // The film waited out its optional pre-padding and lands in its movie folder.
    wait_for(secs(15), "the film", || dvr.completed(&film));
    let file = sole_stream(&paths.recordings.join("Late Film (2001)"));
    assert_eq!(stem(&file), "Late Film (2001)");
    assert!((2.5..=5.5).contains(&length(&file)), "{}", length(&file));

    // Cancelling a timer in progress stops the recording and keeps what it captured.
    wait_until(secs(15), "the long show", || dvr.status(&long_show).as_deref() == Some("InProgress"));
    pause(3000);
    client.call("DELETE", format!("/LiveTv/Timers/{long_show}"), 204);
    let stopped = wait_for(secs(10), "the cancelled recording", || dvr.completed(&long_show));
    missing_timer(client, &long_show);
    let file = sole_stream(&paths.recordings.join("Long Show"));
    assert!((2.0..=7.0).contains(&length(&file)), "{}", length(&file));
    let written = size(&file);
    pause(1500);
    assert_eq!(size(&file), written, "a cancelled recording kept growing");
    assert!(stopped["RunTimeTicks"].int() < 80_000_000);
}

/// Series timers: new episodes only, skipping one the library has, keeping the newest two, and
/// picking up an airing a guide refresh adds.
fn series_rules(dvr: &Dvr, paths: &Paths, server: &Server) {
    let client = &dvr.0;
    let paddings = json!({"SeriesRecordingPath": "DVR/Shows", "PrePaddingSeconds": 0, "PostPaddingSeconds": 0});
    client.post(OPTIONS, paddings, 204);
    let t0 = soon(5);
    let episode = |start: i64, number: i64, extra: &str| {
        let body = format!(
            "<sub-title>Part {number}</sub-title><category>Drama</category>\
             <episode-num system=\"xmltv_ns\">0.{}.</episode-num>{extra}",
            number - 1
        );
        programme("one", t0 + seconds(start), 3, "Night Shift", &body)
    };
    let mut airings =
        vec![episode(0, 1, ""), episode(4, 2, "<previously-shown/>"), episode(8, 3, ""), episode(12, 4, "")];
    write_guide(&paths.guide, &airings);
    let night = dvr.program("Night Shift");
    let defaults = client.get(format!("/LiveTv/Timers/Defaults?programId={}", night["Id"].str()));
    assert!(defaults["RecordNewOnly"].truthy() && defaults["SkipEpisodesInLibrary"].truthy());
    client.post("/LiveTv/SeriesTimers", defaults.with("KeepUpTo", 2), 204);
    let series = client.get("/LiveTv/SeriesTimers")["Items"].only()["Id"].clone();
    let series = series.str();
    let scheduled = client.get(format!("/LiveTv/Timers?seriesTimerId={series}"));
    let numbers: Vec<_> = scheduled.items().iter().map(|t| t["ProgramInfo"]["IndexNumber"].int()).collect();
    assert_eq!(numbers, [1, 4], "{scheduled}");
    assert!(scheduled.items().iter().all(|t| t["Status"] == "New"));
    // The guide gains a fifth episode. The scheduler notices without any client asking.
    pause(2000);
    airings.push(episode(16, 5, ""));
    write_guide(&paths.guide, &airings);
    let shows = paths.media.join("DVR/Shows/Night Shift/Season 1");
    let recorded = || streams(&shows).iter().map(stem).collect::<Vec<_>>();
    wait_until(secs(30), "the fifth episode", || recorded().iter().any(|name| name.contains("S01E05")));
    let of_series = |more: &str| client.get(format!("/LiveTv/Recordings?seriesTimerId={series}{more}"));
    // Episodes 1 and 4 can both still be listed while the recorder opens episode 5.
    wait_until(secs(15), "the fifth episode to finish", || {
        of_series("")
            .items()
            .iter()
            .any(|recording| recording["IndexNumber"] == 5 && recording["Status"] == "Completed")
    });
    assert_eq!(recorded(), ["Night Shift S01E04 Part 4", "Night Shift S01E05 Part 5"]);
    let kept = of_series("&isSeries=true")["Items"].clone();
    assert!(kept.iter().all(|recording| recording["Status"] == "Completed"));
    assert_eq!(
        Json::from(kept.cols(&["Name", "SeriesName", "IndexNumber", "ParentIndexNumber"])),
        json!([["Part 5", "Night Shift", 5, 1], ["Part 4", "Night Shift", 4, 1]])
    );
    assert!(of_series("&isSeries=false").items().is_empty());
    assert!(shows.with_file_name("tvshow.nfo").exists());
    assert!(!listdir(&shows).iter().any(|name| name.contains("E01")));
    assert!(read_text(shows.join("Night Shift S01E05 Part 5.nfo")).contains("<episode>5</episode>"));
    let folders = client.get("/LiveTv/Recordings/Folders");
    assert_eq!(names(&folders), ["Recorded Shows", "Recordings"]);
    let shows_folder = &folders["Items"][0]["Id"];
    assert!(kept.iter().all(|recording| recording["ParentId"] == shows_folder));
    // Jellyfin 12.4 hides this obsolete operation from its contract and returns no items.
    let obsolete = client.request("GET", "/LiveTv/Recordings/Series").send().unwrap().json();
    assert_eq!(obsolete, json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0}));

    // An account that manages Live TV without deletion rights cannot delete recordings.
    let password = secret();
    let other = client.post("/Users/New", json!({"Name": "dvr", "Password": password}), 200).json();
    let user = format!("/Users/{}", other["Id"].str());
    let policy = client.get(&user)["Policy"].clone();
    let allow = |changes: Json| client.post(format!("{user}/Policy"), policy.merged(changes), 204);
    allow(json!({"EnableLiveTvManagement": true}));
    let manager = server.login("dvr", &password);
    // The options name tuner addresses and folders, which only administrators may see.
    manager.call("GET", OPTIONS, 403);
    let victim = format!("/LiveTv/Recordings/{}", kept[1]["Id"].str());
    assert!(!manager.get(&victim)["CanDelete"].truthy());
    manager.call("DELETE", &victim, 403);
    allow(json!({"EnableLiveTvManagement": false, "EnableContentDeletion": true}));
    manager.call("DELETE", &victim, 403);
    allow(json!({"EnableLiveTvManagement": true, "EnableContentDeletionFromFolders": [shows_folder]}));
    assert!(manager.get(&victim)["CanDelete"].truthy());
    manager.call("DELETE", &victim, 204);
    client.call("GET", &victim, 404);
    assert_eq!(recorded(), ["Night Shift S01E05 Part 5"]);
    assert!(!shows.join("Night Shift S01E04 Part 4.nfo").exists());
    client.call("DELETE", format!("/LiveTv/SeriesTimers/{series}"), 204);
}
