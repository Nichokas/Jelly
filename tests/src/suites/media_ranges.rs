//! Valid byte ranges for direct video playback.

use std::path::Path;

use crate::harness::media::fixture;
use crate::harness::*;

fn ranges(size: usize) -> Vec<(String, usize, usize)> {
    let last = size - 1;
    let (middle, third) = (size / 2, size / 3);
    let prefix_end = last.min(1023);
    let interior_end = last.min(third + 2047);
    let suffix = size.min(4096);
    vec![
        ("0-0".into(), 0, 0),
        (format!("0-{prefix_end}"), 0, prefix_end),
        (format!("{third}-{interior_end}"), third, interior_end),
        (format!("{middle}-"), middle, last),
        (format!("-{suffix}"), size - suffix, last),
        (format!("{last}-{last}"), last, last),
        (format!("0-{last}"), 0, last),
        ("0-".into(), 0, last),
        (format!("{middle}-{}", size + 1024), middle, last), // The end is clipped.
        (format!("-{}", size + 17), 0, last),
    ]
}

/// Checks the headers of a whole file, or of one part of it.
fn file_headers(reply: &Response, size: usize, part: Option<(usize, usize)>) {
    assert_eq!(reply.header("Content-Type"), Some("video/mp4"));
    assert_eq!(reply.header("Accept-Ranges"), Some("bytes"));
    assert_eq!(reply.header("Content-Disposition"), None);
    let range = part.map(|(start, end)| format!("bytes {start}-{end}/{size}"));
    assert_eq!(reply.header("Content-Range"), range.as_deref());
    let length = part.map_or(size, |(start, end)| end - start + 1);
    assert_eq!(reply.header("Content-Length"), Some(length.to_string().as_str()));
}

pub fn run(directory: &Path) {
    let (movie, _) = fixture(directory.join("media"));
    let original = read(&movie);
    let size = original.len();
    assert!(size > 0);
    let password = secret();
    let server = Launch::new(directory, &password).start();
    let client = server.login("viewer", &password);
    let part = |method: &str, path: &str, range: &str| {
        client.request(method, path).header("Range", format!("bytes={range}")).expect(206)
    };
    let films = client.get("/Items?includeItemTypes=Movie");
    let stream = format!("/Videos/{}/stream", films["Items"].only()["Id"].str());
    for target in [".mov?static=true", "?container=mov&static=true"] {
        let reply = part("GET", &format!("{stream}{target}"), "0-63");
        assert_eq!(reply.header("Content-Type"), Some("video/quicktime"));
        assert_eq!(reply.body, original[..64]);
    }
    // A browser must never treat the bytes of a media file as a page.
    for target in [".html?static=true", ".svg?static=true", "?container=html&static=true"] {
        let reply = part("GET", &format!("{stream}{target}"), "0-63");
        assert_eq!(reply.header("Content-Type"), Some("video/mp4"), "{target}");
    }
    for target in ["", ".mp4", ".mp4?static=true"] {
        let path = format!("{stream}{target}");
        let whole = client.fetch(&path);
        assert!(whole.body == original, "{path}");
        file_headers(&whole, size, None);
        let head = client.call("HEAD", &path, 200);
        assert!(head.body.is_empty());
        file_headers(&head, size, None);
        for (range, start, end) in ranges(size) {
            let reply = part("GET", &path, &range);
            file_headers(&reply, size, Some((start, end)));
            assert!(reply.body == original[start..=end], "{path} {range}");
            let reply = part("HEAD", &path, &range);
            file_headers(&reply, size, Some((start, end)));
            assert!(reply.body.is_empty(), "{path} {range}");
        }
    }
}
