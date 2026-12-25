//! Video streams without an extension, against containers measured on Jellyfin 12.4.

use std::path::Path;

use uuid::Uuid;

use crate::harness::media::{probe, video};
use crate::harness::*;

pub fn run(directory: &Path) {
    let movie = directory.join("media/Progressive.mp4");
    video(&movie, None);
    let password = secret();
    let server = Launch::new(directory, &password).transcode().start();
    let client = server.login("viewer", &password);
    let films = client.get("/Items?includeItemTypes=Movie");
    let item = films["Items"].only()["Id"].str();
    let stream = |query: &str| format!("/Videos/{item}/stream?{query}");
    assert!(client.fetch(stream("static=true&videoCodec=h264&maxWidth=64")).body == read(&movie));
    let (mov, mp4, ts) = ("video/quicktime", "video/mp4", "video/mp2t");
    for (query, mime, brand) in [
        ("", mov, "qt  "),
        ("static=false", mov, "qt  "),
        ("subtitleStreamIndex=1", mov, "qt  "),
        ("AudioCodec=aac", mov, "qt  "),
        ("videoCodec=h264", ts, ""),
        ("container=mp4", mp4, "isom"),
        ("container=mov&maxWidth=64&videoCodec=h264", mov, "qt  "),
    ] {
        let head = client.call("HEAD", stream(query), 200);
        assert!(head.body.is_empty() && head.headers.media_type() == mime, "{query} {:?}", head.headers);
        let reply = client.fetch(stream(query));
        let body = &reply.body;
        assert!(reply.headers.media_type() == mime && !body.is_empty(), "{query} {:?}", reply.headers);
        if mime == ts {
            assert!(body[0] == 0x47 && body[188] == 0x47, "{query}");
        } else {
            assert_eq!(body[4..12], *format!("ftyp{brand}").as_bytes(), "{query}");
        }
        let tracks = probe(body, &[])["streams"].clone();
        assert_eq!(tracks.col("codec_name"), ["h264", "aac"].map(Json::from), "{query}");
        assert_eq!(tracks[0]["width"], if query.contains("maxWidth") { 64 } else { 160 }, "{query}");
    }

    // A sidecar shifts the only audio track from index 1 to 2. Both the current index and the
    // cached one must still play audio.
    write(movie.with_extension("eng.srt"), "1\n00:00:00,000 --> 00:00:02,000\nHello\n");
    client.refresh();
    let info = client.get(format!("/Items/{item}/PlaybackInfo"));
    let source = info["MediaSources"].only();
    assert_eq!(source["DefaultAudioStreamIndex"], 2);
    assert_eq!(source["MediaStreams"][0]["LocalizedForced"], "Forced");
    for index in [1, 2] {
        let body = client.fetch(stream(&format!("audioStreamIndex={index}"))).body;
        let tracks = probe(&body, &["-select_streams", "a"]);
        assert_eq!(tracks["streams"].only()["codec_name"], "aac");
    }
    client.call("GET", stream("audioStreamIndex=99"), 400);
    client.call("GET", stream("level=x"), 400);
    client.call("GET", stream(&format!("liveStreamId={}", Uuid::new_v4().simple())), 404);
}
