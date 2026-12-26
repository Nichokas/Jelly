//! Fonts and notes attached to Matroska files.

use std::path::Path;

use uuid::Uuid;

use super::playback::{requires_session, subtitle_url};
use crate::harness::media::ffmpeg;
use crate::harness::*;
use crate::json;

pub fn run(directory: &Path) {
    let media = mkdir(directory.join("media"));
    let movie = media.join("Embedded.mkv");
    let (font, note) = (directory.join("Outside.ttf"), directory.join("note.txt"));
    let every_byte: Vec<u8> = (0..=255).collect();
    let expected = [every_byte.repeat(512), b"Embedded note\x00\r\n".to_vec()];
    write(&font, &expected[0]);
    write(&note, &expected[1]);
    let mut command = ffmpeg();
    command.args("-f lavfi -i color=s=32x32 -frames:v 1 -c:v libx264".split(' '));
    for (index, (file, name, mime)) in
        [(&font, "../Outside.ttf", "application/x-truetype-font"), (&note, "note.txt", "text/plain")]
            .into_iter()
            .enumerate()
    {
        let stream = format!("-metadata:s:t:{index}");
        command.arg("-attach").arg(file).args([
            &stream,
            &format!("filename={name}"),
            &stream,
            &format!("mimetype={mime}"),
        ]);
    }
    crate::harness::run(command.arg(&movie));
    write(&font, "Never read from this path");
    write(movie.with_extension("srt"), "1\n00:00:00,000 --> 00:00:01,000\nHello\n");
    let password = secret();

    let launch = Launch::new(directory, &password);
    let server = launch.start();
    let guest = server.anonymous();
    let client = server.login("viewer", &password);
    let items = client.get("/Items?includeItemTypes=Movie&fields=MediaSources");
    let item = items["Items"].only();
    let video = item["Id"].str();
    let source = item["MediaSources"].only();
    let tracks = &source["MediaStreams"];
    // The external subtitle precedes video. Attachments keep FFmpeg's original indices in their
    // separate endpoint.
    assert_eq!(tracks.cols(&["Type", "Index"]), [json!(["Subtitle", 0]), json!(["Video", 1])]);
    let subtitle = client.fetch(subtitle_url(video, &tracks[0]));
    assert!(subtitle.text().contains("Hello"));
    let entries = &source["MediaAttachments"];
    assert_eq!(
        entries.cols(&["Index", "FileName", "MimeType"]),
        [json!([1, "Outside.ttf", "application/x-truetype-font"]), json!([2, "note.txt", "text/plain"])]
    );
    assert_eq!(entries[0]["Codec"], "ttf");
    let url = |index: &str| format!("/Videos/{video}/{video}/Attachments/{index}");
    // As in Jellyfin, players fetch attachments without credentials.
    for path in [url("1"), url("1?api_key=wrong")] {
        assert!(guest.fetch(path).body == expected[0]);
    }
    for (index, (entry, contents)) in entries.iter().zip(&expected).enumerate() {
        assert_eq!(entry["DeliveryUrl"], url(&(index + 1).to_string()));
        let reply = client.fetch(entry["DeliveryUrl"].str());
        assert_eq!(reply.headers.media_type(), "application/octet-stream");
        assert_eq!(reply.header("X-Content-Type-Options"), Some("nosniff"));
        assert!(reply.body == *contents, "{entry}");
    }
    let keyed = guest.fetch(url(&format!("2?api_key={}", client.token())));
    assert_eq!(keyed.body, expected[1]);
    let dashed = Uuid::parse_str(video).unwrap().hyphenated();
    let reply = client.fetch(format!("/Videos/{dashed}/{video}/Attachments/1"));
    assert!(reply.body == expected[0]);
    server.stop();

    let server = launch.set("JFRS_PUBLIC_MEDIA", "0").start();
    let client = server.client(client.token());
    requires_session(&client, "GET", &url("1"));
    requires_session(&client, "GET", &subtitle_url(video, &tracks[0]));
    let refused = |path: &str, status| client.call("GET", path, status);
    for index in ["0", "-1", "3", "128"] {
        refused(&url(index), 404);
    }
    for index in ["bad", "2147483648", "1%2F.."] {
        refused(&url(index), 400);
    }
    let other = "0".repeat(32);
    for (item, source, status) in
        [(video, "wrong", 404), (video, &other, 404), (&other, &other, 404), ("bad", video, 400)]
    {
        refused(&format!("/Videos/{item}/{source}/Attachments/1"), status);
    }

    let outside = directory.join("Moved.mkv");
    rename(&movie, &outside);
    for path in [format!("/Items/{video}"), format!("/Items/{video}/PlaybackInfo")] {
        let current = client.get(path);
        assert_eq!(current["MediaSources"][0]["MediaAttachments"], *entries);
    }
    refused(&url("1"), 404);
    symlink(&outside, &movie);
    refused(&url("1"), 404);
    remove(&movie);
    write(&movie, "Changed after scan");
    refused(&url("1"), 404);
}
