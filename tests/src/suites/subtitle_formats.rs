//! Styled ASS and image PGS subtitles, which players draw themselves instead of a converted video.
//!
//! The comparison sends the same requests to Jellyfin 12.4 and compares the playback decisions and
//! the subtitle files.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use regex::Regex;

use crate::harness::media::ffmpeg;
use crate::harness::upstream::{self, Jellyfin};
use crate::harness::*;
use crate::json;

const ASS: &str = r"[Script Info]
ScriptType: v4.00+
PlayResX: 384
PlayResY: 288

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Signs,Arial,20,&H0000FFFF,&H000000FF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,1,0,8,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.50,0:00:01.50,Signs,,0,0,0,,{\pos(100,50)}Shop{\i1} sign{\i0}\Nopen, late
";

/// Time, type and contents of one part of a PGS track.
type Segment = (u32, u8, Vec<u8>);

/// A one-second 8x8 square as a Presentation Graphic Stream, the subtitle format of Blu-ray discs.
fn square() -> Vec<Segment> {
    // Picture size 64x36, frame rate, composition number, state, palette and object count.
    let composition =
        |number: u8, state: u8, objects: &[u8]| [&[0, 64, 0, 36, 16, 0, number, state, 0, 0], objects].concat();
    let object = [1, 0, 0, 0, 0, 0, 10, 0, 10];
    let window = vec![1, 0, 0, 10, 0, 10, 0, 8, 0, 8];
    let palette = vec![0, 0, 1, 235, 128, 128, 255];
    let lines = [0, 0x88, 1, 0, 0].repeat(8);
    let image = [&[0, 0, 0, 0xC0, 0, 0, lines.len() as u8 + 4, 0, 8, 0, 8], lines.as_slice()].concat();
    // FFmpeg shifts a track that starts later to zero when it builds the fixture.
    let (start, end) = (0, 90_000);
    vec![
        (start, 0x16, composition(0, 0x80, &object)),
        (start, 0x17, window.clone()),
        (start, 0x14, palette),
        (start, 0x15, image),
        (start, 0x80, vec![]),
        (end, 0x16, composition(1, 0, &[0])),
        (end, 0x17, window),
        (end, 0x80, vec![]),
    ]
}

fn encode(segments: &[Segment]) -> Vec<u8> {
    let part = |(pts, kind, body): &Segment| {
        let size = (body.len() as u16).to_be_bytes();
        [b"PG", &pts.to_be_bytes()[..], &[0; 4], &[*kind], &size, body].concat()
    };
    segments.iter().flat_map(part).collect()
}

/// Splits a PGS file. The muxer fills in the unused decoding time, so that is left out.
fn segments(mut data: &[u8]) -> Vec<Segment> {
    let mut parts = Vec::new();
    while !data.is_empty() {
        let (head, rest) = data.split_at(13);
        assert_eq!(&head[..2], b"PG");
        let size = u16::from_be_bytes([head[11], head[12]]) as usize;
        parts.push((u32::from_be_bytes(head[2..6].try_into().unwrap()), head[10], rest[..size].to_vec()));
        data = &rest[size..];
    }
    parts
}

/// Jellyfin starts the track at zero, which moves it by the lead-in of the audio. Jelly keeps its times.
fn unshifted(data: &[u8]) -> Vec<Segment> {
    let parts = segments(data);
    let start = parts[0].0;
    parts.into_iter().map(|(pts, kind, body)| (pts - start, kind, body)).collect()
}

/// Two films: one with both formats inside, one with an ASS sidecar. Returns their folder.
fn fixture(directory: &Path) -> PathBuf {
    let movies = mkdir(directory.join("media/movies"));
    let (script, images) = (directory.join("signs.ass"), directory.join("images.sup"));
    write(&script, ASS);
    write(&images, encode(&square()));
    let film = |inputs: &[&Path], options: &str, name: &str| {
        let mut command = ffmpeg();
        command.args("-f lavfi -i testsrc2=s=64x36:r=10 -f lavfi -i sine=frequency=330".split(' '));
        for path in inputs {
            command.arg("-i").arg(path);
        }
        command.args("-t 3 -c:v libx264 -pix_fmt yuv420p -c:a aac".split(' '));
        crate::harness::run(command.args(options.split_whitespace()).arg(movies.join(name)));
    };
    film(
        &[&script, &images],
        "-map 0:v -map 1:a -map 2:s -map 3:s -c:s copy -metadata:s:s:0 language=spa -metadata:s:s:1 language=eng \
         -disposition:s:1 default",
        "Disc.mkv",
    );
    film(&[], "", "Sidecar.mp4");
    write(movies.join("Sidecar.spa.ass"), ASS);
    movies
}

/// What a server decided about one film: direct play, and its subtitle tracks.
struct Decision {
    direct: bool,
    tracks: Json,
}

struct Answers {
    disc: String,
    sidecar: String,
    /// Under the kind of browser and the film.
    decisions: Vec<(&'static str, &'static str, Decision)>,
    /// Media type and contents of the PGS track, the ASS track and the ASS sidecar.
    sup: (String, Vec<u8>),
    ass: [(String, Vec<u8>); 2],
}

/// Sends a GET, or a POST when there is data.
type Ask<'a> = &'a dyn Fn(&str, Option<Json>) -> Json;
type Fetch<'a> = &'a dyn Fn(&str) -> (String, Vec<u8>);

/// The decision for a browser that plays H.264 and AAC and draws the given subtitle formats.
fn playback(ask: Ask, item: &str, formats: &[&str]) -> Decision {
    let external: Vec<_> = formats.iter().map(|format| json!({"Format": format, "Method": "External"})).collect();
    let profile = json!({"MaxStreamingBitrate": 100_000_000,
        "DirectPlayProfiles": [{"Container": "mkv,mp4", "Type": "Video", "VideoCodec": "h264", "AudioCodec": "aac"}],
        "TranscodingProfiles": [{"Container": "ts", "Type": "Video", "VideoCodec": "h264", "AudioCodec": "aac",
            "Protocol": "hls", "Context": "Streaming"}],
        "SubtitleProfiles": external});
    let info = ask(&format!("/Items/{item}/PlaybackInfo"), Some(json!({"DeviceProfile": profile})));
    let source = info["MediaSources"].only();
    let summary = |track: &Json| {
        let keys = ["Codec", "DeliveryMethod", "Index", "DisplayTitle", "IsTextSubtitleStream", "IsExternal"];
        let fields = keys.iter().chain(&["SupportsExternalStream"]);
        let mut summary = json!({});
        fields.for_each(|key| summary.set(key, track.get(key).cloned()));
        let url = track.get("DeliveryUrl").filter(|url| !url.is_null()).map_or("", Json::str);
        summary.with("Url", url.split('?').next().unwrap().rsplit('/').next().unwrap())
    };
    let subtitles = source["MediaStreams"].iter().filter(|track| track["Type"] == "Subtitle");
    let tracks = subtitles.map(summary).collect::<Vec<_>>().into();
    Decision { direct: source["SupportsDirectPlay"].bool(), tracks }
}

fn answers(ask: Ask, fetch: Fetch) -> Answers {
    let movies = ask("/Items?recursive=true&includeItemTypes=Movie", None);
    let [disc, sidecar] = ["Disc", "Sidecar"].map(|name| movies["Items"].find("Name", name)["Id"].str().to_string());
    let mut decisions = Vec::new();
    for (browser, formats) in [("web", &["vtt", "ass", "ssa", "pgssub"][..]), ("images", &["pgssub"]), ("none", &[])] {
        for (movie, id) in [("Disc", &disc), ("Sidecar", &sidecar)] {
            decisions.push((browser, movie, playback(ask, id, formats)));
        }
    }
    let file = |item: &str, resource: &str| fetch(&format!("/Videos/{item}/{item}/Subtitles/{resource}"));
    Answers {
        decisions,
        sup: file(&disc, "3/0/Stream.pgssub"),
        ass: [file(&disc, "2/0/Stream.ass"), file(&sidecar, "0/0/Stream.ass")],
        disc,
        sidecar,
    }
}

fn decoded(ass: &[u8]) -> &str {
    let text = std::str::from_utf8(ass).unwrap();
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

fn verify(answers: &Answers) {
    let web = |name: &str| {
        let (.., decision) = answers.decisions.iter().find(|row| row.0 == "web" && row.1 == name).unwrap();
        assert!(decision.direct, "{name}");
        &decision.tracks
    };
    let tracks = web("Disc");
    assert_eq!(
        Json::from(tracks.cols(&["Codec", "DeliveryMethod", "Url"])),
        json!([["ass", "External", "Stream.ass"], ["PGSSUB", "External", "Stream.pgssub"]])
    );
    assert!(tracks[1]["SupportsExternalStream"] == true && tracks[1]["IsTextSubtitleStream"] == false, "{tracks}");
    assert_eq!(Json::from(web("Sidecar").cols(&["Codec", "IsExternal", "Url"])), json!([["ass", true, "Stream.ass"]]));
    assert_eq!(unshifted(&answers.sup.1), square());
    let style = Regex::new("Style: Signs,Arial( Unicode MS)?,20").unwrap();
    for (_, file) in &answers.ass {
        let text = decoded(file);
        assert!(style.is_match(text), "{text}");
        assert!(text.contains(r"{\pos(100,50)}Shop{\i1} sign{\i0}\Nopen, late"), "{text}");
    }
}

pub fn run(directory: &Path) {
    fixture(directory);
    let password = secret();
    let server = Launch::new(directory, &password).admin().transcode().start();
    let client = server.login("viewer", &password);
    let ask = |path: &str, data: Option<Json>| match data {
        None => client.get(path),
        Some(data) => client.post(path, data, 200).json(),
    };
    let fetch = |path: &str| {
        // Jellyfin sends PGS as binary data, although its OpenAPI document promises text.
        let binary = path.ends_with(".pgssub");
        let reply = if binary { client.request("GET", path).send().unwrap() } else { client.fetch(path) };
        assert_eq!(reply.status, 200, "{path}");
        (reply.headers.media_type(), reply.body)
    };
    let answers = answers(&ask, &fetch);
    verify(&answers);
    assert_eq!(segments(&answers.sup.1), square());
    // Players without ASS support still get the words, in place and in time.
    let Answers { disc, sidecar, .. } = &answers;
    for (item, index) in [(disc, 2), (sidecar, 0)] {
        let reply = client.fetch(format!("/Videos/{item}/{item}/Subtitles/{index}/Stream.vtt"));
        let text = reply.text();
        assert!(text.contains("00:00:00.500 --> 00:00:01.500") && text.contains("open, late"), "{text}");
        assert!(!text.contains(r"\pos"), "{text}");
    }
    // Jellyfin 12.4 answers 400 to a conversion it cannot make.
    for (resource, status) in
        [("2/Stream.pgssub", 400), ("3/Stream.ass", 400), ("3/Stream.vtt", 400), ("9/Stream.ass", 404)]
    {
        client.call("GET", format!("/Videos/{disc}/{disc}/Subtitles/{resource}"), status);
    }
    let folders = client.get("/Library/VirtualFolders");
    let library = &folders.sole("CollectionType", "movies")["ItemId"];
    let tracks = |id: &str| playback(&ask, id, &["ass", "pgssub"]).tracks;
    for (mode, expected) in
        [("AllowImage", json!([3])), ("AllowText", json!([2])), ("AllowNone", json!([])), ("AllowAll", json!([2, 3]))]
    {
        let body = json!({"Id": library, "LibraryOptions":{"AllowEmbeddedSubtitles": mode}});
        client.post("/Library/VirtualFolders/LibraryOptions", body, 204);
        client.refresh();
        assert_eq!(Json::from(tracks(disc).col("Index")), expected, "{mode}");
        assert_eq!(tracks(sidecar).only()["IsExternal"], true);
    }
}

/// Everything that both servers must agree on, by name.
fn observe(address: &str, token: &str) -> Vec<(String, String)> {
    let ask = |path: &str, data: Option<Json>| {
        let method = if data.is_some() { "POST" } else { "GET" };
        upstream::request(address, method, path, data, Some(token))
    };
    wait_until(secs(60), "the scan", || ask("/Items?recursive=true&includeItemTypes=Movie", None)["Items"].len() >= 2);
    let client = Client::new(address, Some(token));
    let fetch = |path: &str| {
        let reply = client.request("GET", path).timeout(secs(60)).send().unwrap();
        assert_eq!(reply.status, 200, "{address} {path}");
        (reply.headers.media_type(), reply.body)
    };
    let answers = answers(&ask, &fetch);
    verify(&answers);
    let mut rows: Vec<_> = answers
        .decisions
        .iter()
        .map(|(browser, movie, found)| (format!("{browser} {movie}"), format!("{} {}", found.direct, found.tracks)))
        .collect();
    let (kind, data) = &answers.sup;
    rows.push(("sup".into(), format!("{kind} {:?}", unshifted(data))));
    // The times of the last line may differ by a few hundredths of a second.
    let hundredths = Regex::new(r"(:00\.|:01\.)5\d").unwrap();
    for (name, (kind, data)) in ["ass", "sidecar"].into_iter().zip(&answers.ass) {
        let text = decoded(data).replace('\r', "");
        let last = text.trim().lines().last().unwrap();
        rows.push((name.into(), format!("{kind} {}", hundredths.replace_all(last, "${1}50"))));
    }
    rows
}

pub fn compare(_arguments: Vec<String>) -> ExitCode {
    let binary = upstream::binary().expect("set $JFRS_UPSTREAM to the Jellyfin executable");
    let directory = tempfile::tempdir().expect("a temporary directory");
    let root = directory.path();
    let movies = fixture(root);
    let password = secret();
    let server = Launch::new(root, &password).admin().transcode().start();
    let jelly = observe(&server.address, server.login("viewer", &password).token());
    let jellyfin = Jellyfin::start(&binary, &mkdir(root.join("server")));
    let token = upstream::setup(&jellyfin.address, &movies, &password);
    let reference = observe(&jellyfin.address, &token);
    let mut different = 0;
    for ((name, ours), (_, theirs)) in jelly.iter().zip(&reference).filter(|(ours, theirs)| ours != theirs) {
        println!("{name}: jelly {ours}\n    jellyfin {theirs}");
        different += 1;
    }
    if different > 0 {
        return ExitCode::FAILURE;
    }
    println!("PASS: {} subtitle decisions and files match Jellyfin 12.4", jelly.len());
    ExitCode::SUCCESS
}
