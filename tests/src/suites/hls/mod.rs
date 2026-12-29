//! Converted video over HLS and progressive HTTP, and the same decisions compared with Jellyfin 12.4.
//!
//! The HLS routes are not in the pinned OpenAPI document, so this suite requests them directly.

mod compare;
mod keyframes;
mod sidecars;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::Command;

pub use compare::compare;
pub use keyframes::mtime_ns;
use keyframes::{cached_keyframes, forget_keyframes, set_keyframes};

use crate::harness::media::ffmpeg;
use crate::harness::*;
use crate::json;

const RUNTIME: f64 = 20.0;
/// Jellyfin 12.4 MPEG-TS presentation origin, in seconds.
const TS_OFFSET: f64 = 10.0;

/// A 20 s H.264 and AAC Matroska file with keyframes every 3 s, two tones and a subtitle.
fn fixture(media: &Path) {
    let cue = mkdir(media).with_file_name("cue.srt");
    write(&cue, "1\n00:00:00,000 --> 00:00:20,000\nBURNED SUBTITLE TEXT\n");
    let mut command = ffmpeg();
    command.args("-f lavfi -i testsrc2=size=320x180:rate=24".split(' '));
    command.args("-f lavfi -i sine=frequency=440:sample_rate=48000".split(' '));
    command.args("-f lavfi -i sine=frequency=1760:sample_rate=48000 -i".split(' ')).arg(&cue);
    command.args("-map 0 -map 1 -map 2 -map 3 -t 20 -c:v libx264 -g 72 -keyint_min 72 -sc_threshold 0".split(' '));
    command.args("-c:a aac -c:s srt -metadata:s:a:0 language=eng -metadata:s:a:1 language=spa".split(' '));
    crate::harness::run(command.arg(media.join("Movie.mkv")));
}

const HEVC: [&str; 3] = ["mp4", "hevc", "aac"];

/// A device that plays one container, video and audio codec, and converts everything else.
fn profile(direct: [&str; 3], container: &str, protocol: &str) -> Json {
    let [direct_container, video, audio] = direct;
    json!({
        "DirectPlayProfiles": [
            {"Type": "Video", "Container": direct_container, "VideoCodec": video, "AudioCodec": audio}],
        "TranscodingProfiles": [{"Type": "Video", "Container": container, "Protocol": protocol, "VideoCodec": "h264",
            "AudioCodec": "aac", "Context": "Streaming", "MaxAudioChannels": "2", "MinSegments": 1,
            "BreakOnNonKeyFrames": true}],
        "SubtitleProfiles": [{"Format": "vtt", "Method": "External"}],
    })
}

const CASES: [&str; 10] =
    ["remux", "transcode", "fmp4", "bitrate", "size", "audio", "burn", "embed", "progressive", "direct"];

/// The PlaybackInfo body of a named case, for the 20 s movie with media source `source`.
fn case(name: &str, source: &str) -> Json {
    let hls = |direct| profile(direct, "ts", "hls");
    let embedded = json!([{"Format": "pgssub", "Method": "Embed"}]);
    let body = |device: Json| json!({"DeviceProfile": device});
    match name {
        "remux" => body(hls(["mp4", "h264", "aac"])),
        "transcode" => body(hls(HEVC)),
        "fmp4" => body(profile(HEVC, "mp4", "hls")),
        "bitrate" => body(hls(HEVC)).with("MaxStreamingBitrate", 300_000),
        "size" => {
            let limit = |property: &str, value: &str| json!({"Property": property, "Condition": "LessThanEqual", "Value": value, "IsRequired": false});
            let conditions = [limit("Height", "90"), limit("Width", "160")];
            let small = json!([{"Type": "Video", "Codec": "h264", "Conditions": conditions}]);
            body(hls(HEVC).with("CodecProfiles", small))
        }
        "audio" => body(hls(HEVC)).merged(json!({"MediaSourceId": source, "AudioStreamIndex": 2})),
        "burn" => body(hls(HEVC).with("SubtitleProfiles", embedded))
            .merged(json!({"MediaSourceId": source, "SubtitleStreamIndex": 3})),
        "embed" => body(hls(["mkv", "h264", "aac"]).with("SubtitleProfiles", embedded))
            .merged(json!({"MediaSourceId": source, "SubtitleStreamIndex": 3})),
        "progressive" => body(profile(HEVC, "ts", "http")),
        "direct" => body(hls(["mkv", "h264", "aac"])),
        _ => panic!("no case {name}"),
    }
}

/// The decoded query of a URL.
fn query_of(url: &str) -> BTreeMap<String, String> {
    parse_query(url.split_once('?').map_or("", |(_, query)| query)).into_iter().collect()
}

/// The audio rate of a conversion whose streams share this limit.
fn rates(query: &BTreeMap<String, String>, limit: i64) -> i64 {
    let [video, audio] = ["VideoBitrate", "AudioBitrate"].map(|key| query[key].parse::<i64>().unwrap());
    assert_eq!(video + audio, limit, "{query:?}");
    audio
}

fn path_of(url: &str) -> &str {
    url.split('?').next().unwrap()
}

/// Any request, outside the contract and with time for an encoder to start.
fn call(client: &Client, method: &str, path: &str, status: u16) -> Response {
    let reply = client.request(method, path).timeout(secs(120)).send();
    let reply = reply.unwrap_or_else(|error| panic!("{method} {path}: {error}"));
    assert_eq!(reply.status, status, "{method} {path}: {}", reply.preview());
    reply
}

/// GET without credentials. The URLs that a server hands to players carry an access key.
fn fetch(client: &Client, path: &str) -> Vec<u8> {
    call(&client.anonymous(), "GET", path, 200).body
}

fn fetch_text(client: &Client, path: &str) -> String {
    String::from_utf8(fetch(client, path)).expect("the body is UTF-8")
}

/// The streams and format of a segment.
fn probe(data: &[u8]) -> Json {
    // A file, not a pipe, so FFprobe can read the end of the segment for its duration.
    let mut segment = tempfile::NamedTempFile::new().unwrap();
    segment.write_all(data).unwrap();
    let mut command = Command::new("ffprobe");
    command.args("-v error -of json -show_streams -show_format -i".split(' ')).arg(segment.path());
    Json::parse(&output(&mut command, b"")).expect("ffprobe prints JSON")
}

/// A format field in seconds, which FFprobe prints as a string.
fn seconds(probed: &Json, field: &str) -> f64 {
    probed["format"][field].str().parse().unwrap()
}

fn start_time(data: &[u8]) -> f64 {
    seconds(&probe(data), "start_time")
}

fn codecs(probed: &Json) -> Vec<&str> {
    let mut names: Vec<_> = probed["streams"].iter().map(|track| track["codec_name"].str()).collect();
    names.sort();
    names
}

fn near(actual: f64, expected: f64, tolerance: f64) {
    assert!((actual - expected).abs() < tolerance, "{actual} is not within {tolerance} of {expected}");
}

/// The dominant tone of the first audio track, from zero crossings of mono PCM.
fn frequency(data: &[u8]) -> f64 {
    let mut decoder = Command::new("ffmpeg");
    decoder.args("-v error -i pipe:0 -map 0:a:0 -ac 1 -ar 48000 -f s16le pipe:1".split(' '));
    let pcm = output(&mut decoder, data);
    let negative: Vec<_> = pcm.as_chunks().0.iter().map(|pair| i16::from_le_bytes(*pair) < 0).collect();
    let crossings = negative.windows(2).filter(|pair| pair[0] != pair[1]).count();
    crossings as f64 / 2.0 / (negative.len() as f64 / 48000.0)
}

/// Grey pixels of one decoded frame `at` seconds into a segment.
fn frame(data: &[u8], at: f64) -> Vec<u8> {
    let mut decoder = Command::new("ffmpeg");
    decoder.args(["-v", "error", "-i", "pipe:0", "-ss", &at.to_string()]);
    let pixels = output(decoder.args("-frames:v 1 -f rawvideo -pix_fmt gray pipe:1".split(' ')), data);
    assert!(!pixels.is_empty(), "no frame at {at}");
    pixels
}

struct Playlist {
    master: String,
    main: String,
    /// The initialization segment of fragmented MP4.
    init: Option<String>,
    urls: Vec<String>,
}

impl Playlist {
    /// Follows a master playlist, like hls.js in Jellyfin Web.
    fn open(client: &Client, url: &str) -> Playlist {
        let links = |text: &str| -> Vec<String> {
            text.lines().filter(|line| !line.is_empty() && !line.starts_with('#')).map(String::from).collect()
        };
        let master = fetch_text(client, url);
        let [variant] = links(&master).try_into().expect("one variant");
        let main_url = join_url(url, &variant);
        let main = fetch_text(client, &main_url);
        let mut maps = main.lines().filter(|line| line.starts_with("#EXT-X-MAP"));
        let init = maps.next().map(|line| join_url(&main_url, line.split('"').nth(1).unwrap()));
        assert_eq!(maps.next(), None);
        let urls = links(&main).iter().map(|link| join_url(&main_url, link)).collect();
        Playlist { master, main, init, urls }
    }

    fn lengths(&self) -> Vec<f64> {
        let lengths = self.main.lines().filter_map(|line| line.strip_prefix("#EXTINF:"));
        lengths.map(|line| line.split(',').next().unwrap().parse().unwrap()).collect()
    }
}

/// The state letters of FFmpeg processes started by `pid`. A killed one may linger as a zombie, `Z`.
pub fn encoders(pid: u32) -> Vec<char> {
    let state = |name: &String| {
        name.parse::<u32>().ok()?;
        // The name is in parentheses and may contain spaces. State and parent follow it.
        let stat = std::fs::read_to_string(format!("/proc/{name}/stat")).ok()?;
        let (head, rest) = stat.rsplit_once(')')?;
        let mut fields = rest.split_whitespace();
        let (state, parent) = (fields.next()?, fields.next()?);
        (head.split_once('(')?.1 == "ffmpeg" && parent == pid.to_string()).then(|| state.chars().next())?
    };
    listdir("/proc").iter().filter_map(state).collect()
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    fixture(&media);
    // A longer, larger file keeps the encoder busy while the lifecycle checks look at it.
    media::make(
        "-f lavfi -i testsrc2=size=1280x720:rate=24 -f lavfi -i sine=frequency=440 -t 120 -c:v libx264 \
         -preset ultrafast -c:a aac",
        media.join("Long.mkv"),
    );
    let password = secret();
    keyframes::task(directory, &password);
    let server = Launch::new(directory, &password)
        .admin()
        .transcode()
        .set("JFRS_TRANSCODE_LIMIT", "1")
        .set("JFRS_TRANSCODE_IDLE_SECONDS", "3")
        .start();
    let client = server.login("viewer", &password);
    let items = client.get("/Items?recursive=true&includeItemTypes=Movie")["Items"].clone();
    let [movie, long] = ["Movie", "Long"].map(|name| items.find("Name", name)["Id"].str());
    let original = read(media.join("Movie.mkv"));

    let runtime = decisions(&client, movie, original.len());
    copies(&client, movie, directory, &original, runtime);
    conversions(&client, movie);
    selections(&client, movie);
    crowd(&client, movie, 8);
    // The server keeps this many jobs, so each one gets its turn in the only slot.
    let statuses = crowd(&client, movie, 4);
    assert_eq!(statuses, [200; 4]);
    let converted = lifecycle(&client, server.pid(), long, directory);
    rights(&client, movie, &converted, directory);
    let pid = server.pid();
    server.stop();
    assert!(encoders(pid).is_empty());
    // A converter can exit successfully without delivering the requested segment.
    let tools = mkdir(directory.join("empty-encoder"));
    write_executable(tools.join("ffmpeg"), "#!/bin/sh\nexit 0\n");
    let path = format!("{}:{}", tools.display(), std::env::var("PATH").unwrap());
    let server = Launch::new(directory, &password).admin().transcode().set("PATH", path).start();
    let client = server.login("viewer", &password);
    let (_, url) = convert(&client, movie, "transcode");
    let playlist = Playlist::open(&client, &url);
    call(&client, "GET", &playlist.urls[0], 503);
    server.stop();

    sidecars::run(directory, &password);
    hdr(&directory.join("hdr"));
}

/// A copied HDR picture comes with an SDR entry, and playlists repeat what the client wrote.
fn hdr(directory: &Path) {
    media::make(
        "-f lavfi -i testsrc2=size=320x180:rate=24 -t 4 -c:v libx265 -preset ultrafast -pix_fmt yuv420p10le \
         -x265-params log-level=none:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:range=limited \
         -color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc",
        mkdir(directory.join("media")).join("Bright.mkv"),
    );
    let password = secret();
    let server = Launch::new(directory, &password).transcode().start();
    let client = server.login("viewer", &password);
    let films = client.get("/Items?recursive=true&includeItemTypes=Movie");
    let bright = films["Items"].only()["Id"].str();
    let query = format!(
        "MediaSourceId={bright}&VideoCodec=hevc,h264&SegmentContainer=mp4&hevc-Level=153&Unknown=Kept&ApiKey={}",
        client.token()
    );
    let master = fetch_text(&client, &format!("/videos/{bright}/master.m3u8?{query}"));
    let lines = |start: &str| -> [&str; 2] {
        let found: Vec<_> = master.lines().filter(|line| line.starts_with(start)).collect();
        found.try_into().unwrap_or_else(|_| panic!("two lines with {start}: {master}"))
    };
    let [first, second] = lines("#EXT-X-STREAM-INF");
    assert!(first.contains("VIDEO-RANGE=PQ") && first.contains(r#"CODECS="hvc1.2.4.L"#), "{master}");
    assert!(second.contains("VIDEO-RANGE=SDR") && second.contains(r#"CODECS="avc1."#), "{master}");
    let [copied, converted] = lines("main.m3u8");
    assert_eq!(copied, format!("main.m3u8?{query}"));
    assert!(converted.contains("VideoCodec=h264&AllowVideoStreamCopy=false"), "{converted}");
    assert!(converted.contains("Unknown=Kept"), "{converted}");
}

/// Play sessions of one device, all asking for their first segment at once.
/// Each answer is a segment or 429, never an error: one HTTP 500 hands a jellyup trial back.
fn crowd(client: &Client, movie: &str, sessions: u32) -> Vec<u16> {
    let statuses: Vec<u16> = std::thread::scope(|scope| {
        let requests: Vec<_> = (0..sessions)
            .map(|session| {
                scope.spawn(move || {
                    let path = format!(
                        "/Videos/{movie}/hls1/main/0.ts?MediaSourceId={movie}&VideoCodec=h264&AudioCodec=aac\
                         &VideoBitrate=2000000&SegmentContainer=ts&PlaySessionId=crowd-{sessions}-{session}\
                         &runtimeTicks=0&actualSegmentLengthTicks=60000000"
                    );
                    client.request("GET", path).send().unwrap().status
                })
            })
            .collect();
        requests.into_iter().map(|request| request.join().unwrap()).collect()
    });
    assert!(statuses.iter().all(|status| matches!(status, 200 | 429)), "{statuses:?}");
    assert!(statuses.contains(&200), "{statuses:?}");
    statuses
}

fn play(client: &Client, item: &str, name: &str) -> Json {
    client.post(format!("/Items/{item}/PlaybackInfo"), case(name, item), 200).json()
}

/// The media source of a case, which must be converted, and its URL.
fn convert(client: &Client, item: &str, name: &str) -> (Json, String) {
    let source = play(client, item, name)["MediaSources"][0].clone();
    let url = source["TranscodingUrl"].str().to_string();
    (source, url)
}

/// Decisions, URLs, both playlists and every segment. Returns the exact runtime.
fn decisions(client: &Client, movie: &str, size: usize) -> f64 {
    let guest = client.anonymous();
    let response = play(client, movie, "transcode");
    let source = &response["MediaSources"][0];
    let url = source["TranscodingUrl"].str();
    assert!(source["SupportsDirectPlay"] == false && source["SupportsTranscoding"] == true, "{source}");
    assert!(source["TranscodingSubProtocol"] == "hls" && source["TranscodingContainer"] == "ts", "{source}");
    assert_eq!(path_of(url), format!("/videos/{}/master.m3u8", dashed(movie)));
    let query = query_of(url);
    for (key, value) in [
        ("PlaySessionId", response["PlaySessionId"].str()),
        ("ApiKey", client.token()),
        ("TranscodeReasons", "ContainerNotSupported,VideoCodecNotSupported"),
        ("EnableAudioVbrEncoding", "true"),
        ("MaxFramerate", "24"),
        ("MinSegments", "1"),
        ("h264-profile", "high"),
    ] {
        assert_eq!(query[key], value, "{key}");
    }
    // The audio keeps the rate of the original track, and the video gets the rest of the limit.
    let audio_rate = rates(&query, 8_000_000);
    let runtime = source["RunTimeTicks"].float() / 1e7;
    near(runtime, RUNTIME, 0.1);
    assert_eq!(play(client, movie, "direct")["MediaSources"][0]["SupportsDirectPlay"], true);

    let playlist = Playlist::open(client, url);
    let master = &playlist.master;
    assert!(master.starts_with("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH="), "{master}");
    // 12.4 estimates both AAC tracks before scaling the remaining video budget. Only the selected
    // mono stream contributes to output audio, at most 128 kbit/s for each channel.
    let container_rate = (size as f64 * 8.0 / runtime) as i64;
    let picture = container_rate - 2 * 192_000;
    let bandwidth = if picture > 0 {
        (picture as f64 * 2.5).round_ties_even() as i64 * 4 + audio_rate.min(128_000)
    } else {
        container_rate
    };
    assert!(master.contains(&format!("BANDWIDTH={bandwidth},AVERAGE-BANDWIDTH={bandwidth},")), "{bandwidth} {master}");
    for attribute in ["RESOLUTION=320x180", r#"CODECS="avc1.64"#, "FRAME-RATE=24"] {
        assert!(master.contains(attribute), "{attribute} {master}");
    }
    let lines: Vec<_> = playlist.main.lines().collect();
    let head = [
        "#EXTM3U",
        "#EXT-X-PLAYLIST-TYPE:VOD",
        "#EXT-X-VERSION:3",
        "#EXT-X-TARGETDURATION:6",
        "#EXT-X-MEDIA-SEQUENCE:0",
    ];
    assert!(lines[..5] == head && lines.last() == Some(&"#EXT-X-ENDLIST"), "{lines:?}");
    let lengths = playlist.lengths();
    assert!(lengths.len() == 4 && playlist.urls.len() == 4 && lengths[..3] == [6.0; 3], "{lengths:?}");
    near(lengths.iter().sum(), runtime, 0.001);
    call(&guest, "GET", path_of(&playlist.urls[0]), 401);

    // Every segment decodes, starts where the playlist says and the total covers the runtime.
    let (mut total, mut end, mut expected) = (Vec::new(), 0.0, TS_OFFSET);
    for (url, length) in playlist.urls.iter().zip(&lengths) {
        let data = fetch(client, url);
        let probed = probe(&data);
        assert_eq!(codecs(&probed), ["aac", "h264"]);
        let start = seconds(&probed, "start_time");
        near(start, expected, 0.1);
        expected += length;
        end = start + seconds(&probed, "duration");
        total.extend(data);
    }
    near(end, TS_OFFSET + runtime, 0.1);
    let partial = guest.request("GET", &playlist.urls[0]).header("Range", "bytes=0-187").timeout(secs(120));
    let partial = partial.send().unwrap();
    assert!(partial.status == 206 && partial.header("Accept-Ranges") == Some("bytes"));
    assert_eq!(partial.body, total[..188]);
    near(frequency(&total), 440.0, 30.0);
    runtime
}

/// Remuxing copies the original video, so the decoded pixels match the source exactly.
fn copies(client: &Client, movie: &str, directory: &Path, original: &[u8], runtime: f64) {
    let shows = |url: &str, second: f64| {
        assert!(frame(&fetch(client, url), 0.0) == frame(original, second), "{url} does not start at {second}")
    };
    let (_, url) = convert(client, movie, "remux");
    assert!(url.contains("ContainerNotSupported"), "{url}");
    shows(&Playlist::open(client, &url).urls[1], 6.0);
    // Reusing a session with a different segment length must not reuse the data previously served
    // for the same index.
    let shorter = Playlist::open(client, &format!("{url}&SegmentLength=3")).urls;
    assert_eq!(shorter.len(), 7);
    shows(&shorter[1], 3.0);
    let uneven = Playlist::open(client, &format!("{url}&SegmentLength=4")).urls;
    assert_eq!(uneven.len(), 5);
    for (index, second) in [(1, 6.0), (2, 9.0), (3, 12.0), (4, 18.0)] {
        shows(&uneven[index], second);
    }
    call(&client.anonymous(), "GET", &format!("{url}&SegmentLength=NaN"), 400);

    // Remuxed playlists follow the persistent keyframe cache instead of probing again.
    set_keyframes(directory, "Movie", &[0.0, 10.0]);
    let cached = Playlist::open(client, &convert(client, movie, "remux").1).lengths();
    assert!(cached.len() == 2 && cached[0] == 10.0, "{cached:?}");
    near(cached.iter().sum(), runtime, 0.001);
    forget_keyframes(directory);
    let probed = Playlist::open(client, &convert(client, movie, "remux").1);
    assert_eq!(probed.urls.len(), 4);
    assert_eq!(cached_keyframes(directory, "Movie").unwrap().times.len(), 7);
}

/// Seeking, fragmented MP4, and caps on bitrate and picture size.
fn conversions(client: &Client, movie: &str) {
    // A far segment restarts the encoder there, and a decoded frame shows that time.
    let (_, url) = convert(client, movie, "transcode");
    let fresh = Playlist::open(client, &format!("{url}&EnableAutoStreamCopy=false&SegmentLength=3")).urls;
    let late = fetch(client, &fresh[5]);
    near(start_time(&late), TS_OFFSET + 15.0, 0.1);
    assert_eq!(frame(&late, 0.0).len(), 320 * 180);
    near(start_time(&fetch(client, &fresh[1])), TS_OFFSET + 3.0, 0.1);

    // Fragmented MP4: an initialization segment plus media segments.
    let (source, url) = convert(client, movie, "fmp4");
    assert_eq!(source["TranscodingContainer"], "mp4");
    let playlist = Playlist::open(client, &url);
    assert!(playlist.main.contains("#EXT-X-VERSION:7"), "{}", playlist.main);
    assert!(path_of(&playlist.urls[0]).ends_with("/0.mp4"));
    let init = fetch(client, playlist.init.as_ref().expect("an initialization segment"));
    let joined = [init, fetch(client, &playlist.urls[3])].concat();
    assert_eq!(codecs(&probe(&joined)), ["aac", "h264"]);
    near(start_time(&joined), 18.0, 0.1);
    frame(&joined, 0.0);

    let (_, url) = convert(client, movie, "bitrate");
    let query = query_of(&url);
    rates(&query, 300_000);
    assert_eq!(query["TranscodeReasons"], "ContainerBitrateExceedsLimit");
    let size: usize = Playlist::open(client, &url).urls.iter().map(|url| fetch(client, url).len()).sum();
    let rate = size as f64 * 8.0 / RUNTIME;
    assert!(rate < 300_000.0 * 1.5, "{rate}");

    // libx264 records the effective rate-control settings in its SEI message.
    let quality = |crf: i64| client.post("/System/Configuration/encoding", json!({"H264Crf": crf}), 204);
    let records = |data: &[u8], crf: &str| data.windows(crf.len()).any(|part| part == crf.as_bytes());
    quality(19);
    let (_, url) = convert(client, movie, "size");
    assert!(url.contains("&MaxWidth=160&MaxHeight=90"), "{url}");
    let playlist = Playlist::open(client, &url);
    assert!(playlist.master.contains("RESOLUTION=160x90") && playlist.urls.len() == 7, "{}", playlist.master);
    let reply = call(&client.anonymous(), "GET", &playlist.urls[0], 200);
    assert_eq!(reply.header("Cache-Control"), Some("no-store"));
    let segment = reply.body;
    assert!(records(&segment, "crf=19.0"));
    let probed = probe(&segment);
    let video = probed["streams"].find("codec_type", "video");
    assert!(video["width"] == 160 && video["height"] == 90 && video["level"] == 12, "{video}");
    assert!(playlist.master.contains("avc1.64000C"), "{}", playlist.master);

    // Progressive conversion over HTTP.
    quality(21);
    let (source, url) = convert(client, movie, "progressive");
    assert!(source["TranscodingSubProtocol"] == "http" && url.contains("/stream.ts?"), "{source}");
    let data = client.fetch(format!("{url}&MaxWidth=160")).body;
    assert!(records(&data, "crf=21.0"));
    assert_eq!(codecs(&probe(&data)), ["aac", "h264"]);
}

/// The selected audio track and a burned subtitle.
fn selections(client: &Client, movie: &str) {
    let (source, url) = convert(client, movie, "audio");
    assert!(source["DefaultAudioStreamIndex"] == 2 && url.contains("&AudioStreamIndex=2"), "{source}");
    near(frequency(&fetch(client, &Playlist::open(client, &url).urls[1])), 1760.0, 60.0);

    assert_eq!(play(client, movie, "embed")["MediaSources"][0]["SupportsDirectPlay"], true);
    let (source, url) = convert(client, movie, "burn");
    assert!(source["SupportsDirectPlay"] == false && url.contains("SubtitleMethod=Encode"), "{source}");
    let track = source["MediaStreams"].find("Index", 3);
    assert_eq!(track["DeliveryMethod"], "Encode");
    assert!(!track.has("DeliveryUrl") && !track.has("IsExternalUrl"), "{track}");
    let external = url.replace("SubtitleMethod=Encode", "SubtitleMethod=External");
    let [drawn, plain] = [&url, &external].map(|url| frame(&fetch(client, &Playlist::open(client, url).urls[2]), 0.5));
    assert_eq!(drawn.len(), plain.len());
    let bottom = plain.len() * 3 / 4..;
    let changed = drawn[bottom.clone()].iter().zip(&plain[bottom]).filter(|(a, b)| a.abs_diff(**b) > 40).count();
    assert!(changed > 200, "{changed}");
}

/// One encoder per session, stopped by DELETE, by a stop report, or when idle.
/// Returns the URL of a segment of a job that still runs.
fn lifecycle(client: &Client, pid: u32, long: &str, directory: &Path) -> String {
    let start = || {
        let response = play(client, long, "transcode");
        let url = response["MediaSources"][0]["TranscodingUrl"].str();
        let urls = Playlist::open(client, &format!("{url}&EnableAutoStreamCopy=false&SegmentLength=3")).urls;
        fetch(client, &urls[0]);
        (response["PlaySessionId"].str().to_string(), urls)
    };
    let stopped = |limit| wait_until(limit, "the encoder to stop", || encoders(pid).is_empty());

    let (session, _) = start();
    assert_eq!(encoders(pid).len(), 1);
    call(client, "DELETE", &format!("/Videos/ActiveEncodings?deviceId=x&playSessionId={session}"), 204);
    assert!(encoders(pid).is_empty());
    call(client, "DELETE", "/Videos/ActiveEncodings?deviceId=x", 400);
    let (session, urls) = start();
    fetch(client, &urls[30]);
    assert_eq!(encoders(pid).len(), 1, "a seek replaces the running encoder");
    let report = json!({"ItemId": long, "PlaySessionId": session, "PositionTicks": 0});
    client.post("/Sessions/Playing/Stopped", report, 204);
    stopped(secs(10));
    let (_, urls) = start();
    stopped(secs(15));
    let cache = directory.join("test.db.transcodes");
    wait_until(secs(15), "the idle job to be deleted", || !listdir(&cache).iter().any(|name| name.starts_with("job-")));
    fetch(client, &urls[1]);
    assert_eq!(encoders(pid).len(), 1, "an expired job restarts on request");

    // A second session cannot take the only slot from one that is playing.
    let (_, url) = convert(client, long, "transcode");
    let second = Playlist::open(client, &format!("{url}&DeviceId=another&EnableAutoStreamCopy=false")).urls;
    call(&client.anonymous(), "GET", &second[0], 429);
    urls[2].clone()
}

fn policy(client: &Client, convert: bool, remux: bool) {
    let user = client.get("/Users/Me");
    let rights = json!({"EnableVideoPlaybackTranscoding": convert, "EnableAudioPlaybackTranscoding": convert,
        "EnablePlaybackRemuxing": remux});
    client.post(format!("/Users/{}/Policy", user["Id"].str()), user["Policy"].merged(rights), 204);
}

/// A remux-only viewer can play the original tracks but cannot force an encode.
fn rights(client: &Client, movie: &str, converted: &str, directory: &Path) {
    let guest = client.anonymous();
    policy(client, false, true);
    call(&guest, "GET", converted, 403);
    call(&guest, "GET", &convert(client, movie, "size").1, 403);
    let (_, master) = convert(client, movie, "fmp4");
    let playlist = Playlist::open(client, &master);
    for option in ["AllowVideoStreamCopy=false", "AllowAudioStreamCopy=false"] {
        call(&guest, "GET", &format!("{}&{option}", playlist.urls[0]), 403);
    }
    let times = cached_keyframes(directory, "Movie").unwrap().times;
    set_keyframes(directory, "Movie", &[0.0]);
    call(&guest, "GET", &master, 403);
    set_keyframes(directory, "Movie", &times);
    policy(client, false, false);
    call(&guest, "GET", playlist.init.as_ref().expect("an initialization segment"), 403);
    let denied = play(client, movie, "fmp4")["MediaSources"].only().clone();
    assert!(denied["SupportsTranscoding"] == false && !denied.has("TranscodingUrl"), "{denied}");
    policy(client, true, true);
}
