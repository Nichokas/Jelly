//! The Audio Normalization task: enabled libraries, measured gains, ReplayGain tags, rescans and
//! removals.
//!
//! The expected gains for the first fixture are the values Jellyfin 12.4 reported for the same
//! files. Later values are measured the way Jellyfin does, with FFmpeg's concat demuxer.

use std::path::Path;
use std::process::Command;

use crate::harness::media::ffmpeg;
use crate::harness::*;
use crate::json;

const TASK: &str = "ec2f221fd8e7706b3d3afd2c4591b4d7";
const MUSIC: &str = "e4154292798a47a1ac722fa43491b0c9";

struct Tone<'a> {
    album: &'a str,
    title: &'a str,
    track: u32,
    frequency: u32,
    volume: &'a str,
}

impl Tone<'_> {
    fn write(&self, path: &Path, seconds: u32, tags: &[&str]) {
        mkdir(path.parent().unwrap());
        let Tone { album, title, track, frequency, volume } = self;
        let mut command = ffmpeg();
        command.args(["-f", "lavfi", "-i", &format!("sine=frequency={frequency}:duration={seconds}")]);
        command.args(["-af", &format!("volume={volume}")]);
        for tag in [
            &format!("album={album}"),
            "artist=Band",
            "album_artist=Band",
            &format!("title={title}"),
            &format!("track={track}"),
        ] {
            command.args(["-metadata", tag]);
        }
        crate::harness::run(command.args(tags.iter().flat_map(|tag| ["-metadata", tag])).arg(path));
    }
}

fn rounded(value: f64) -> f64 {
    (value * 1e4).round() / 1e4
}

/// Jellyfin's measurement: -18 minus the integrated loudness of the files played in order.
fn reference_gain(directory: &Path, paths: &[&Path]) -> f64 {
    let listing = directory.join("reference.concat");
    let line = |path: &&Path| format!("file '{}'\n", path.to_str().unwrap().replace('\'', r"'\''"));
    write(&listing, paths.iter().map(line).collect::<String>());
    let mut command = Command::new("ffmpeg");
    command.args(["-hide_banner", "-nostdin", "-f", "concat", "-safe", "0", "-i"]).arg(&listing);
    let done = command.args(["-af", "ebur128=framelog=verbose", "-f", "null", "-"]).output().unwrap();
    let report = String::from_utf8_lossy(&done.stderr);
    assert!(done.status.success(), "{report}");
    let mut lines = report.lines().filter(|line| line.starts_with(char::is_whitespace));
    let loudness = lines.find_map(|line| line.trim_start().strip_prefix("I:")?.trim().strip_suffix("LUFS"));
    rounded(-18.0 - loudness.expect("an integrated loudness").trim().parse::<f64>().unwrap())
}

/// The gain fields of an item, rounded to four decimals.
fn gain_fields(item: &Json) -> Json {
    let fields = item.obj().iter().filter(|(key, _)| key.ends_with("NormalizationGain"));
    Json::Obj(fields.map(|(key, value)| (key.clone(), rounded(value.float()).into())).collect())
}

/// The gain fields of every track and album, under its type and name.
fn gains(client: &Client, user: &str) -> Json {
    let mut found = json!({});
    for row in client.get("/Items?recursive=true&includeItemTypes=Audio,MusicAlbum").items() {
        let fields = gain_fields(row);
        // Item details carry the same fields as lists.
        assert_eq!(gain_fields(&client.get(format!("/Items/{}?userId={user}", row["Id"].str()))), fields);
        found.set(&format!("{} {}", row["Type"].str(), row["Name"].str()), fields);
    }
    found
}

pub fn run(directory: &Path) {
    let band = directory.join("media/Band");
    let (loud, single, tagged) = (band.join("Loud"), band.join("Single"), band.join("Tagged"));
    let one = Tone { album: "Loud", title: "One", track: 1, frequency: 440, volume: "1.0" };
    one.write(&loud.join("01.flac"), 4, &[]);
    Tone { album: "Loud", title: "Two", track: 2, frequency: 660, volume: "0.25" }.write(&loud.join("02.flac"), 4, &[]);
    Tone { album: "Single", title: "Solo", track: 1, frequency: 550, volume: "0.5" }.write(
        &single.join("01.flac"),
        4,
        &[],
    );
    let password = secret();
    let launch = Launch::new(directory, &password).admin();
    let database = || database(directory.join("test.db"));
    let count = |table: &str| -> i64 {
        database().query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get(0)).unwrap()
    };
    let stored = || count("loudness");
    let reference = |paths: &[&Path]| reference_gain(directory, paths);

    let server = launch.start();
    let client = server.login("viewer", &password);
    let user = client.get("/Users/Me")["Id"].str().to_string();
    let gains = || gains(&client, &user);
    let normalize = || client.run_task(TASK, secs(60));
    let scan_loudness = |library: &str, enabled: bool| {
        let folders = client.get("/Library/VirtualFolders");
        let options = folders.sole("ItemId", library)["LibraryOptions"].with("EnableLUFSScan", enabled);
        let body = json!({"Id": library, "LibraryOptions": options});
        client.post("/Library/VirtualFolders/LibraryOptions", body, 204);
    };

    // Jellyfin 12.4 lists the task in every filter, with a daily schedule.
    let tasks = client.get("/ScheduledTasks");
    let listed = tasks.find("Key", "AudioNormalization");
    assert_eq!(
        listed.pick(&["Id", "Name", "Description", "Category", "IsHidden", "Triggers", "State"]),
        json!({"Id": TASK, "Name": "Audio Normalization",
            "Description": "Scans files for audio normalization data.", "Category": "Library", "IsHidden": false,
            "Triggers": [{"Type": "IntervalTrigger", "IntervalTicks": 864000000000_i64}], "State": "Idle"})
    );
    assert_eq!(tasks[0]["Key"], "AudioNormalization");
    for query in ["isHidden=true", "isHidden=false", "isEnabled=true", "isEnabled=false"] {
        client.get(format!("/ScheduledTasks?{query}")).find("Key", "AudioNormalization");
    }
    assert_eq!(client.get(format!("/ScheduledTasks/{TASK}")), *listed);

    // Loudness scanning is off by default, so nothing is measured.
    let none =
        json!({"Audio One": {}, "Audio Two": {}, "Audio Solo": {}, "MusicAlbum Loud": {}, "MusicAlbum Single": {}});
    normalize();
    assert_eq!(gains(), none);
    assert_eq!(stored(), 0);

    // A music library added over one album scans only its tracks.
    let path = single.canonicalize().unwrap();
    let folder = query([("name", "Singles"), ("collectionType", "music"), ("paths", path.to_str().unwrap())]);
    let options = json!({"LibraryOptions": {"EnableLUFSScan": true}});
    client.post(format!("/Library/VirtualFolders?{folder}"), options, 204);
    let singles = client.get("/Library/VirtualFolders").sole("Name", "Singles")["ItemId"].str().to_string();
    normalize();
    // A one-track album gets no album gain.
    assert_eq!(gains(), none.with("Audio Solo", json!({"NormalizationGain": 9.7})));

    // The built-in music library holds every track. Values match Jellyfin 12.4's.
    scan_loudness(MUSIC, true);
    normalize();
    let measured = json!({
        "Audio One": {"NormalizationGain": 3.8, "AlbumNormalizationGain": 6.5},
        "Audio Two": {"NormalizationGain": 15.6, "AlbumNormalizationGain": 6.5},
        "Audio Solo": {"NormalizationGain": 9.7},
        "MusicAlbum Loud": {"NormalizationGain": 6.5},
        "MusicAlbum Single": {},
    });
    assert_eq!(gains(), measured);
    let rows = client.get("/Items?recursive=true&includeItemTypes=Audio&searchTerm=One");
    assert_eq!(rows["Items"][0]["NormalizationGain"], 3.7999992);
    assert_eq!(stored(), 3);

    // An unchanged rescan keeps every measurement, and a rerun has nothing to measure.
    client.refresh();
    normalize();
    assert_eq!(gains(), measured);
    assert_eq!(stored(), 3);

    // Measurements stay when scanning is turned off, as in Jellyfin, but a replaced file
    // and an album whose tracks changed lose theirs until they are measured again.
    scan_loudness(MUSIC, false);
    scan_loudness(&singles, false);
    let duo = Tone { album: "Single", title: "Duo", track: 2, frequency: 330, volume: "0.1" };
    duo.write(&single.join("02.flac"), 4, &[]);
    Tone { volume: "0.1", ..one }.write(&loud.join("01.flac"), 5, &[]);
    let three = Tone { album: "Loud", title: "Three", track: 3, frequency: 220, volume: "0.05" };
    three.write(&loud.join("03.flac"), 4, &[]);
    client.refresh();
    normalize();
    assert_eq!(
        gains(),
        json!({
            "Audio One": {}, "Audio Two": {"NormalizationGain": 15.6}, "Audio Three": {},
            "Audio Solo": {"NormalizationGain": 9.7}, "Audio Duo": {},
            "MusicAlbum Loud": {}, "MusicAlbum Single": {},
        })
    );

    scan_loudness(MUSIC, true);
    normalize();
    let [first, second, third] = ["01.flac", "02.flac", "03.flac"].map(|name| loud.join(name));
    let [solo, duo] = ["01.flac", "02.flac"].map(|name| single.join(name));
    let album = reference(&[&first, &second, &third]);
    let pair = reference(&[&solo, &duo]);
    assert_eq!(pair, 9.9);
    assert_eq!(reference(&[&first]), 23.8);
    let remeasured = json!({
        "Audio One": {"NormalizationGain": 23.8, "AlbumNormalizationGain": album},
        "Audio Two": {"NormalizationGain": 15.6, "AlbumNormalizationGain": album},
        "Audio Three": {"NormalizationGain": reference(&[&third]), "AlbumNormalizationGain": album},
        "Audio Solo": {"NormalizationGain": 9.7, "AlbumNormalizationGain": pair},
        "Audio Duo": {"NormalizationGain": reference(&[&duo]), "AlbumNormalizationGain": pair},
        "MusicAlbum Loud": {"NormalizationGain": album},
        "MusicAlbum Single": {"NormalizationGain": pair},
    });
    assert_eq!(gains(), remeasured);

    // Removing a track drops its measurement, and an album left with one track keeps none.
    remove(&duo);
    client.refresh();
    normalize();
    let after = json!({"Audio Solo": {"NormalizationGain": 9.7}, "MusicAlbum Single": {}});
    assert_eq!(gains(), remeasured.without("Audio Duo").merged(after));
    assert_eq!(stored(), 4);
    assert_eq!(count("album_loudness"), 2);

    // Jellyfin 12.4 reports tagged track gains before its task runs. Its file scanner
    // does not persist the album tag, so the album still receives a measured gain.
    let (first, second) = (tagged.join("01.flac"), tagged.join("02.flac"));
    let song = Tone { album: "Tagged", title: "Tagged song", track: 1, frequency: 440, volume: "1.0" };
    song.write(&first, 4, &["REPLAYGAIN_TRACK_GAIN=-7.13 dB", "REPLAYGAIN_ALBUM_GAIN=+2.35 DB"]);
    let invalid = Tone { album: "Tagged", title: "Invalid gain", track: 2, frequency: 660, volume: "0.25" };
    invalid.write(&second, 4, &["replaygain_track_gain=NaN dB"]);
    client.refresh();
    let before = gains();
    assert_eq!(before["Audio Tagged song"], json!({"NormalizationGain": -7.13}));
    assert_eq!(before["Audio Invalid gain"], json!({}));
    assert_eq!(before["MusicAlbum Tagged"], json!({}));
    normalize();
    let album = reference(&[&first, &second]);
    let normalized = gains();
    assert_eq!(normalized["Audio Tagged song"], json!({"NormalizationGain": -7.13, "AlbumNormalizationGain": album}));
    assert_eq!(
        normalized["Audio Invalid gain"],
        json!({"NormalizationGain": reference(&[&second]), "AlbumNormalizationGain": album})
    );
    assert_eq!(normalized["MusicAlbum Tagged"], json!({"NormalizationGain": album}));
    assert_eq!(stored(), 5);
    // Replacing the file removes the old tag. Keep the new measured value separate.
    song.write(&first, 3, &[]);
    client.refresh();
    assert_eq!(gains()["Audio Tagged song"], json!({}));
    normalize();
    assert_eq!(gains()["Audio Tagged song"]["NormalizationGain"], reference(&[&first]));
    assert_eq!(stored(), 6);
    song.write(&first, 4, &["replaygain_track_gain=+2.25DB"]);
    client.refresh();
    assert_eq!(gains()["Audio Tagged song"], json!({"NormalizationGain": 2.25}));
    server.stop();

    // Simulate upgrading a previously scanned library. The one-time reprobe also fills
    // ReplayGain tags on tracks whose files have not changed.
    let db = database();
    db.execute("DELETE FROM settings WHERE key='replay_gain'", []).unwrap();
    db.execute("DROP TABLE replay_gain", []).unwrap();
    drop(db);

    // Opus stores the Vorbis comment on the stream instead of the container.
    let opus = Tone { album: "Other", title: "Opus", track: 1, frequency: 550, volume: "0.5" };
    opus.write(&directory.join("media/Opus.opus"), 4, &["REPLAYGAIN_TRACK_GAIN=0 dB"]);
    // A corrupt track fails alone; the run completes and the rest keep their values.
    write(&third, [&b"fLaC"[..], &[0; 64]].concat());
    let server = launch.start();
    let client = server.login("viewer", &password);
    client.run_task(TASK, secs(60));
    let rows = client.get("/Items?recursive=true&includeItemTypes=Audio")["Items"].clone();
    let gain = |name: &str| rows.find("Name", name)["NormalizationGain"].float();
    assert_eq!([gain("Tagged song"), gain("Opus")], [2.25, 0.0]);
    assert_eq!([rounded(gain("One")), rounded(gain("Two"))], [23.8, 15.6]);
}
