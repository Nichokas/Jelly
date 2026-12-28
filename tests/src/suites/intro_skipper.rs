//! The native Intro Skipper: package, configuration, detection accuracy on a generated season,
//! persistence, access and lifecycle.

use std::f64::consts::TAU;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::harness::media::ffmpeg;
use crate::harness::*;
use crate::json;
use crate::tools::proc::status;

const ID: &str = "c83d86bba1e04c35a113e2101cf4ee6b";
const VERSION: &str = "12.0.8.0";
const TASK: &str = "eed9a58097ab2f196265820308ec2e1c";
const CACHE_TASK: &str = "b7cabb1a9d27d0f0177c6e370ad35384";
const SEGMENT_SCAN: &str = "f861734dd71b37f9482b52a820e39013";
const RATE: u32 = 44100;
const INTRO_SECONDS: f64 = 18.0;
const CREDITS_SECONDS: f64 = 20.0;

/// Repeats notes (frequency and duration) until the clip is `seconds` long, as a mono WAV file.
fn melody(path: &Path, notes: &[(f64, f64)], seconds: f64) {
    let rate = RATE as f64;
    let mut samples: Vec<i16> = Vec::new();
    let wanted = (seconds * rate) as usize;
    for (frequency, duration) in notes.iter().cycle() {
        let count = (rate * duration) as usize;
        samples.extend((0..count).map(|index| {
            let tone = |factor: f64| (TAU * frequency * factor * index as f64 / rate).sin();
            let envelope = (index as f64 / (rate * 0.03)).min((count - index) as f64 / (rate * 0.05)).min(1.0);
            let value = (tone(1.0) + 0.35 * tone(2.0) + 0.15 * tone(3.0)) * envelope * 0.32;
            (value.clamp(-1.0, 1.0) * 32767.0) as i16
        }));
        if samples.len() >= wanted {
            break;
        }
    }
    let data: Vec<u8> = samples[..wanted].iter().flat_map(|sample| sample.to_le_bytes()).collect();
    let mut file = b"RIFF".to_vec();
    file.extend((36 + data.len() as u32).to_le_bytes());
    file.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0"); // 16 bytes of PCM format with one channel.
    file.extend(RATE.to_le_bytes());
    file.extend((RATE * 2).to_le_bytes());
    file.extend(b"\x02\0\x10\0data"); // Two bytes per sample, 16 bits.
    file.extend((data.len() as u32).to_le_bytes());
    write(path, [file, data].concat());
}

fn chapters(duration: f64, intro: f64, credits: f64) -> String {
    let ends =
        [("Cold Open", intro), ("Opening", intro + INTRO_SECONDS), ("Episode", credits), ("End Credits", duration)];
    let mut text = String::from(";FFMETADATA1\n");
    let mut start = 0;
    for (title, end) in ends {
        let end = (end * 1000.0) as i64;
        text += &format!("[CHAPTER]\nTIMEBASE=1/1000\nSTART={start}\nEND={end}\ntitle={title}\n");
        start = end;
    }
    text
}

struct Episode {
    file: PathBuf,
    intro: f64,
    credits: f64,
}

/// Four episodes that share an intro and black credits. Only the first has chapters.
fn fixture(media: &Path) -> Vec<Episode> {
    let season = mkdir(media.join("Show/Season 01"));
    let (intro_clip, credits_clip) = (media.join("intro.wav"), media.join("credits.wav"));
    let notes = [
        (262.0, 0.45),
        (330.0, 0.45),
        (392.0, 0.45),
        (523.0, 0.7),
        (392.0, 0.45),
        (330.0, 0.45),
        (262.0, 0.7),
        (330.0, 0.5),
        (392.0, 0.5),
        (523.0, 0.8),
    ];
    melody(&intro_clip, &notes, INTRO_SECONDS);
    let notes = [
        (523.0, 0.5),
        (494.0, 0.5),
        (440.0, 0.5),
        (392.0, 0.65),
        (330.0, 0.5),
        (262.0, 0.8),
        (294.0, 0.5),
        (330.0, 0.9),
    ];
    melody(&credits_clip, &notes, CREDITS_SECONDS);
    let metadata = media.join("chapters.txt");
    let mut episodes = Vec::new();
    for (number, duration, intro) in [(1, 100.0, 5.0), (2, 105.0, 8.0), (3, 110.0, 11.0), (4, 115.0, 6.0)] {
        let credits = duration - CREDITS_SECONDS;
        let text = if number == 1 { chapters(duration, intro, credits) } else { ";FFMETADATA1\n".into() };
        write(&metadata, text);
        let file = season.join(format!("Show - S01E{number:02}.mp4"));
        let (low, high) = (80 + number * 17, 130 + number * 23);
        let body = format!("aevalsrc=0.025*sin(2*PI*{low}*t)+0.018*sin(2*PI*{high}*t):s={RATE}:d={duration}");
        let picture = format!("testsrc2=size=320x180:rate=12:duration={duration}");
        let sound = format!(
            "[2:a]adelay={}[intro];[3:a]adelay={}[credits];[1:a][intro][credits]amix=inputs=3:normalize=0[a]",
            intro * 1000.0,
            credits * 1000.0
        );
        let black =
            format!("drawbox=x=0:y=0:w=iw:h=ih:color=black:t=fill:enable='between(t,{credits:.3},{duration:.3})'");
        let mut command = ffmpeg();
        command.args(["-f", "lavfi", "-i", &picture, "-f", "lavfi", "-i", &body]);
        command.arg("-i").arg(&intro_clip).arg("-i").arg(&credits_clip);
        command.args(["-f", "ffmetadata", "-i"]).arg(&metadata);
        command.args("-map 0:v -map [a] -map_metadata 4 -map_chapters 4".split(' '));
        command.args(["-vf", &black, "-filter_complex", &sound]);
        command.args("-c:v libx264 -pix_fmt yuv420p -c:a aac -movflags +faststart -shortest".split(' '));
        crate::harness::run(command.arg(&file));
        episodes.push(Episode { file, intro, credits });
    }
    [intro_clip, credits_clip, metadata].iter().for_each(remove);
    episodes
}

fn has_exactly(value: &Json, keys: &[&str]) {
    let actual = value.obj();
    assert!(actual.len() == keys.len() && keys.iter().all(|key| actual.contains_key(*key)), "{value}");
}

/// The modification time of the file that an episode's segments came from, and their number.
fn evidence(directory: &Path, episode: &str) -> (Option<i64>, i64) {
    let query = "SELECT mtime_ns, count(*) FROM intro_skipper_segments WHERE item_id=?";
    let row = |row: &rusqlite::Row| Ok((row.get(0)?, row.get(1)?));
    database(directory.join("test.db")).query_row(query, [episode], row).unwrap()
}

pub fn run(directory: &Path) {
    let expected = fixture(&directory.join("media"));
    let password = secret();
    let launch = Launch::new(directory, &password).admin();

    let server = launch.start();
    let client = server.login("viewer", &password);
    let base = format!("/Plugins/{ID}");
    let installed = |client: &Client| {
        let plugins = client.get("/Plugins");
        plugins.iter().any(|plugin| plugin["Id"] == ID).then(|| plugins.sole("Id", ID).clone())
    };
    assert_eq!(installed(&client), None);
    let packages = client.get("/Packages");
    let native = packages.sole("guid", ID);
    has_exactly(native, &["category", "description", "guid", "imageUrl", "name", "overview", "owner", "versions"]);
    assert!(native["name"] == "Intro Skipper" && native["category"] == "MoviesAndShows", "{native}");
    has_exactly(
        &native["versions"][0],
        &[
            "version",
            "VersionNumber",
            "changelog",
            "targetAbi",
            "sourceUrl",
            "checksum",
            "timestamp",
            "repositoryName",
            "repositoryUrl",
        ],
    );
    client.call("POST", format!("/Packages/Installed/Intro%20Skipper?assemblyGuid={ID}"), 204);

    let plugin = installed(&client).expect("the plugin is installed");
    has_exactly(
        &plugin,
        &["Id", "Name", "Version", "Description", "CanUninstall", "HasImage", "Status", "ConfigurationFileName"],
    );
    assert!(plugin["Name"] == "Intro Skipper" && plugin["Version"] == VERSION, "{plugin}");
    assert!(plugin["CanUninstall"] == true && plugin["HasImage"] == true, "{plugin}");
    assert!(plugin["Status"] == "Active" && plugin["ConfigurationFileName"] == "IntroSkipper.xml", "{plugin}");
    let image = client.fetch(format!("{base}/{VERSION}/Image"));
    assert_eq!(image.headers.media_type(), "image/png");
    assert!(image.body.starts_with(b"\x89PNG\r\n\x1a\n"));

    assert_eq!(
        *client.get("/web/ConfigurationPages").sole("PluginId", ID),
        json!({"Name": "Intro Skipper", "DisplayName": "Intro Skipper", "PluginId": ID, "EnableInMainMenu": true})
    );
    let page = server.anonymous().fetch("/web/ConfigurationPage?name=Intro%20Skipper");
    assert!(page.headers.media_type() == "text/html" && page.text().contains("AutoDetectIntros"));

    let settings = format!("{base}/Configuration");
    let configuration = client.get(&settings);
    assert_eq!(configuration.len(), 90);
    let defaults = json!({"AnalysisPercent": 25, "AnalysisLengthLimit": 10, "AnalyzeSeasonZero": false,
        "AutoDetectIntros": true, "UpdateMediaSegments": true, "ScanIntroduction": true, "ScanCredits": true,
        "MinimumIntroDuration": 15, "MaximumIntroDuration": 120, "MinimumCreditsDuration": 15,
        "MaximumCreditsDuration": 450, "MaximumFingerprintPointDifferences": 6, "MaximumTimeSkip": 3.5,
        "BlackFrameMinimumPercentage": 85, "BlackFrameThreshold": 28, "EnableMainMenu": true});
    for (key, value) in defaults.obj() {
        assert_eq!(configuration[key], *value, "{key}");
    }
    client.post(&settings, configuration.with("AnalysisPercent", 0), 400);
    client.post(&settings, configuration.with("AnalysisPercent", 30), 204);
    assert_eq!(client.get(&settings)["AnalysisPercent"], 30);

    let tasks = client.get("/ScheduledTasks");
    let task = tasks.sole("Id", TASK);
    assert_eq!(
        task.pick(&["Key", "Name", "Category", "IsHidden", "Triggers"]),
        json!({"Key": "IntroSkipperDetectSegmentsTask", "Name": "Detect and Analyze Media Segments",
            "Category": "Intro Skipper", "IsHidden": false,
            "Triggers": [{"Type": "DailyTrigger", "TimeOfDayTicks": 0}]})
    );
    assert_eq!(
        tasks.sole("Id", CACHE_TASK).pick(&["Key", "Name", "Category", "Triggers", "Description"]),
        json!({"Key": "CPBIntroSkipperCleanCache", "Name": "Clean Intro Skipper Cache", "Category": "Intro Skipper",
            "Triggers": [], "Description": "Clear Intro Skipper cache of unused rows."})
    );
    client.run_task(CACHE_TASK, secs(20));
    let folders = client.get("/Library/VirtualFolders");
    let library = &folders.sole("CollectionType", "tvshows")["ItemId"];
    let disable = |providers: Json| {
        let options = json!({"DisabledMediaSegmentProviders": providers});
        client.post("/Library/VirtualFolders/LibraryOptions", json!({"Id":library,"LibraryOptions":options}), 204);
    };
    disable(json!(["Intro Skipper"]));
    client.run_task(SEGMENT_SCAN, secs(90));
    let first = client.get("/Items?includeItemTypes=Episode")["Items"][0]["Id"].clone();
    assert_eq!(evidence(directory, first.str()).1, 0);
    assert!(client.get(format!("/MediaSegments/{}", first.str())).items().is_empty());
    disable(json!([]));
    let scan = client.run_task(SEGMENT_SCAN, secs(90));
    assert_eq!(scan["LastExecutionResult"]["Key"], "TaskExtractMediaSegments");
    let segments = |episode: &Json| client.get(format!("/MediaSegments/{}", episode["Id"].str()));
    assert!(!segments(&client.get("/Items?includeItemTypes=Episode")["Items"][0]).items().is_empty());
    disable(json!([ID]));
    assert!(client.get(format!("/MediaSegments/{}", first.str())).items().is_empty());
    disable(json!([]));
    assert!(!client.get(format!("/MediaSegments/{}", first.str())).items().is_empty());
    let task = client.run_task(TASK, secs(90));
    assert_eq!(task["LastExecutionResult"]["Key"], "IntroSkipperDetectSegmentsTask");

    let page = client.get("/Items?includeItemTypes=Episode&sortBy=IndexNumber");
    let mut episodes = page.items().clone();
    assert_eq!(episodes.len(), 4);
    episodes.sort_by_key(|episode| episode["IndexNumber"].int());
    for (episode, truth) in episodes.iter().zip(&expected) {
        let result = segments(episode);
        has_exactly(&result, &["Items", "TotalRecordCount", "StartIndex"]);
        assert!(result["TotalRecordCount"] == 2 && result["Items"].len() == 2, "{result}");
        for (kind, start, length) in [("Intro", truth.intro, INTRO_SECONDS), ("Outro", truth.credits, CREDITS_SECONDS)]
        {
            let segment = result["Items"].sole("Type", kind);
            has_exactly(segment, &["Id", "ItemId", "Type", "StartTicks", "EndTicks"]);
            assert!(segment["Id"].len() == 32 && segment["ItemId"] == episode["Id"], "{segment}");
            for (key, second) in [("StartTicks", start), ("EndTicks", start + length)] {
                let error = segment[key].int() as f64 / 1e7 - second;
                assert!(error.abs() <= 1.0, "{} {kind} {key} is off by {error}", truth.file.display());
            }
        }
        let only = client.get(format!("/MediaSegments/{}?includeSegmentTypes=Intro", episode["Id"].str()));
        assert_eq!(only["Items"].only()["Type"], "Intro");
    }

    // A restricted account must not infer segment presence through the native endpoint.
    let kid = client.post("/Users/New", json!({"Name": "kid", "Password": password}), 200).json();
    let user = format!("/Users/{}", kid["Id"].str());
    let policy = client.get(&user)["Policy"].merged(json!({"EnableAllFolders": false, "EnabledFolders": []}));
    client.post(format!("{user}/Policy"), policy, 204);
    let hidden = format!("/MediaSegments/{}", episodes[0]["Id"].str());
    server.login("kid", &password).call("GET", &hidden, 404);

    // Touching one episode changes its file version. The scan and automatic pass replace the
    // persisted fingerprint and segment rows instead of reusing evidence for the old file.
    let changed = episodes[1]["Id"].str();
    let (before, _) = evidence(directory, changed);
    set_modified(&expected[1].file, SystemTime::now() + secs(1));
    client.refresh();
    wait_until(secs(60), "the changed episode to be analyzed again", || {
        let (version, count) = evidence(directory, changed);
        version != before && count == 2
    });

    // A library that goes away and comes back unchanged, such as a disk that was not mounted, gets
    // its segments again.
    let (show, away) = (directory.join("media/Show"), directory.join("away"));
    std::fs::rename(&show, &away).unwrap();
    client.refresh();
    let count = || client.get("/Items?includeItemTypes=Episode")["TotalRecordCount"].int();
    wait_until(secs(30), "the episodes to go away", || count() == 0);
    std::fs::rename(&away, &show).unwrap();
    client.refresh();
    wait_until(secs(60), "the segments to come back", || {
        database(directory.join("test.db"))
            .query_row("SELECT count(*) FROM intro_skipper_segments", [], |row| row.get::<_, i64>(0))
            .unwrap()
            == 8
    });

    // Disabling or uninstalling hides the plugin's tasks and its segments. Reinstalling is the
    // catalog path a dashboard user follows.
    let listed = |id: &str| client.get("/ScheduledTasks").iter().any(|task| task["Id"] == id);
    client.call("POST", format!("{base}/{VERSION}/Disable"), 204);
    assert_eq!(installed(&client).unwrap()["Status"], "Disabled");
    assert!(!listed(TASK) && !listed(CACHE_TASK));
    assert_eq!(client.get(&hidden)["TotalRecordCount"], 0);
    client.call("POST", format!("{base}/{VERSION}/Enable"), 204);
    assert!(listed(TASK) && listed(CACHE_TASK));
    assert_eq!(client.get(&hidden)["TotalRecordCount"], 2);
    client.call("DELETE", &base, 204);
    assert_eq!(installed(&client), None);
    assert!(!listed(TASK) && !listed(CACHE_TASK));
    assert_eq!(client.get(&hidden)["TotalRecordCount"], 0);
    server.stop();

    // Results stay in SQLite, so a reinstall after a restart shows them without a new analysis.
    let server = launch.start();
    let client = server.login("viewer", &password);
    assert_eq!(installed(&client), None);
    assert_eq!(client.get(&hidden)["TotalRecordCount"], 0);
    client.call("POST", format!("/Packages/Installed/Intro%20Skipper?assemblyGuid={ID}"), 204);
    assert_eq!(client.get(&hidden)["TotalRecordCount"], 2);
    server.stop();

    // Marks the stored rows, runs one pass and counts the rows that it left alone.
    let untouched = |change: &str| {
        let mark = format!("UPDATE intro_skipper_segments SET source='earlier'; {change}");
        database(directory.join("test.db")).execute_batch(&mark).unwrap();
        let server = launch.start();
        server.login("viewer", &password).run_task(TASK, secs(90));
        server.stop();
        let query = "SELECT count(*) FROM intro_skipper_segments WHERE source='earlier'";
        database(directory.join("test.db")).query_row(query, [], |row| row.get::<_, i64>(0)).unwrap()
    };
    // A season is decided again only after a change to its files, the settings or the plugin.
    assert_eq!(untouched(""), 8);
    assert_eq!(untouched("DELETE FROM intro_skipper_decided"), 0);
    // A file that cannot be read now is read again in the next pass, not remembered as empty.
    let forget = format!(
        "UPDATE intro_skipper_decided SET signature='of other settings';
         UPDATE intro_skipper_segments SET start_ticks=start_ticks+1;
         DELETE FROM intro_skipper_fingerprints WHERE item_id='{changed}';
         DELETE FROM intro_skipper_evidence WHERE item_id='{changed}'"
    );
    let cached = || {
        let query = "SELECT (SELECT count(*) FROM intro_skipper_fingerprints WHERE item_id=?1)
            + (SELECT count(*) FROM intro_skipper_evidence WHERE item_id=?1)";
        database(directory.join("test.db")).query_row(query, [changed], |row| row.get::<_, i64>(0)).unwrap()
    };
    let permissions = std::fs::metadata(&expected[1].file).unwrap().permissions();
    std::fs::set_permissions(&expected[1].file, PermissionsExt::from_mode(0o000)).unwrap();
    // Its segments stay, and the other episodes get new ones.
    assert_eq!(untouched(&forget), 2);
    let stored = || {
        let query = "SELECT count(*) FROM intro_skipper_segments";
        database(directory.join("test.db")).query_row(query, [], |row| row.get::<_, i64>(0)).unwrap()
    };
    assert_eq!(stored(), 8);
    assert_eq!(cached(), 0);
    // The signature goes with the segments that it was for, or those settings would skip the season.
    let query = "SELECT count(*) FROM intro_skipper_decided";
    let signed = database(directory.join("test.db")).query_row(query, [], |row| row.get::<_, i64>(0)).unwrap();
    assert_eq!(signed, 0);
    // Turning intros off removes all of them at once, and that file keeps its credits.
    let scan_intros = |on: bool| {
        format!(
            "UPDATE settings SET value=json_set(value, '$.ScanIntroduction', json('{on}'))
             WHERE key='dashboard:{ID}:config'"
        )
    };
    assert_eq!(untouched(&scan_intros(false)), 1);
    assert_eq!(stored(), 4);
    std::fs::set_permissions(&expected[1].file, permissions).unwrap();
    assert_eq!(untouched(&scan_intros(true)), 0);
    assert_eq!(cached(), 2);
    // This chapter title does not fit in the plugin's memory. The season keeps its earlier segments.
    let title = "json_array(json_object('start', 1, 'end', 2, 'title', printf('%.*c', 70000000, 'a')))";
    let update = format!(
        "DELETE FROM intro_skipper_decided;
         UPDATE intro_skipper_evidence SET chapters={title} WHERE item_id='{changed}'"
    );
    assert_eq!(untouched(&update), 8);

    // Without a picture there are no black frames to look for, and the chapters still count.
    let metadata = directory.join("chapters.txt");
    write(&metadata, chapters(100.0, 5.0, 80.0));
    let mut command = ffmpeg();
    command.args(["-f", "lavfi", "-i", "sine=duration=100", "-f", "ffmetadata", "-i"]).arg(&metadata);
    command.args("-map 0:a -map_chapters 1 -c:a aac".split(' '));
    crate::harness::run(command.arg(directory.join("media/Silent Screen (2020).mkv")));
    untouched("");
    let query = "SELECT count(*) FROM intro_skipper_segments
        WHERE source='chapter' AND item_id IN (SELECT id FROM items WHERE path LIKE '%Silent Screen%')";
    let found = database(directory.join("test.db")).query_row(query, [], |row| row.get::<_, i64>(0)).unwrap();
    assert_eq!(found, 2);
    // Reading that file again would fail again, so it waits for a change like the other files.
    assert_eq!(untouched(""), 10);

    // FFmpeg repeats every tag of a file. Large ones do not fill the memory, and the titles count.
    let mut text = chapters(100.0, 5.0, 80.0);
    let comment = "x".repeat(64 * 1024);
    for start in 90000..91500 {
        text += &format!("[CHAPTER]\nTIMEBASE=1/1000\nSTART={start}\nEND={}\ncomment={comment}\n", start + 1);
    }
    write(&metadata, text);
    let mut command = ffmpeg();
    command.args(["-f", "lavfi", "-i", "testsrc2=size=64x64:rate=5:duration=100", "-f", "ffmetadata", "-i"]);
    command.arg(&metadata).args("-map 0:v -map_chapters 1 -c:v libx264".split(' '));
    crate::harness::run(command.arg(directory.join("media/Loud Tags (2021).mkv")));
    remove(&metadata);
    let update = format!("UPDATE intro_skipper_evidence SET chapters='[]' WHERE item_id='{changed}'");
    database(directory.join("test.db")).execute_batch(&update).unwrap();
    let server = launch.start();
    let client = server.login("viewer", &password);
    let scanned = || client.get("/Items?includeItemTypes=Movie&searchTerm=Loud")["TotalRecordCount"].int();
    wait_until(secs(60), "the film with large tags", || scanned() == 1);
    client.run_task(TASK, secs(90));
    let peak = status(server.pid(), "VmHWM").unwrap();
    println!("peak {peak} KiB");
    assert!(peak < 160 * 1024, "the server used {peak} KiB");
    server.stop();
    let query = "SELECT count(*) FROM intro_skipper_segments
        WHERE source='chapter' AND item_id IN (SELECT id FROM items WHERE path LIKE '%Loud Tags%')";
    let found = database(directory.join("test.db")).query_row(query, [], |row| row.get::<_, i64>(0)).unwrap();
    assert_eq!(found, 2);

    // All four episodes share audio, but the fourth has no match in its own season.
    for (season, episode) in [(2, 2), (2, 3), (3, 4)] {
        let folder = mkdir(directory.join(format!("media/Show/Season {season:02}")));
        let path = folder.join(format!("Show - S{season:02}E{episode:02}.mp4"));
        std::fs::rename(&expected[episode - 1].file, path).unwrap();
    }
    untouched("DELETE FROM intro_skipper_decided");
    let query = "SELECT group_concat(episode_number, ',') FROM (
        SELECT episode_number FROM entries JOIN intro_skipper_segments ON entries.id=item_id
        WHERE entries.kind='Episode' AND intro_skipper_segments.kind='Intro' ORDER BY episode_number)";
    let intros = database(directory.join("test.db")).query_row(query, [], |row| row.get::<_, String>(0)).unwrap();
    assert_eq!(intros, "1,2,3");
}
