//! `/Items/{id}/Download` and `/Items/{id}/File`, against the real files.

use std::path::Path;

use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;

const ROUTES: [&str; 2] = ["Download", "File"];

/// HEAD is not an official operation, so it bypasses the contract check.
fn head(client: &Client, path: &str, range: Option<&str>) -> Response {
    let mut request = client.request("HEAD", path);
    if let Some(range) = range {
        request = request.header("Range", range);
    }
    let response = request.send().unwrap();
    assert!(response.body.is_empty());
    response
}

fn ranged(client: &Client, path: &str, range: &str, status: u16) -> Response {
    client.request("GET", path).header("Range", range).expect(status)
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, track) = fixture(&media);
    let song = media.join("Ça \"va\".flac");
    rename(track, &song);
    let (password, alice_password) = (secret(), secret());
    let server = Launch::new(directory, &password).user("admin").admin().start();
    let client = server.login("admin", &password);
    client.refresh();
    let video = client.get("/Items?includeItemTypes=Movie")["Items"].only().clone();
    let audio = client.get("/Items?includeItemTypes=Audio")["Items"].only().clone();
    let cases = [
        (video["Id"].str(), &movie, "video/mp4", format!("/Videos/{}/stream", video["Id"].str())),
        (audio["Id"].str(), &song, "audio/flac", format!("/Audio/{}/stream", audio["Id"].str())),
    ];
    let created = client.post("/Users/New", json!({"Name": "alice", "Password": alice_password}), 200).json();
    let alice_id = created["Id"].str();
    let alice = server.login("alice", &alice_password);

    let allowed = || alice.get("/Users/Me")["Policy"]["EnableContentDownloading"].bool();
    let allow = |enabled: bool| {
        let policy = client.get(format!("/Users/{alice_id}"))["Policy"].with("EnableContentDownloading", enabled);
        client.post(format!("/Users/{alice_id}/Policy"), policy, 204);
        assert_eq!(allowed(), enabled);
    };
    let denied = |item: &str| {
        for route in ROUTES {
            let url = format!("/Items/{item}/{route}");
            alice.call("GET", &url, 403);
            ranged(&alice, &url, "bytes=0-9", 403);
            assert_eq!(head(&alice, &url, None).status, 403);
            assert_eq!(head(&alice, &url, Some("bytes=0-9")).status, 403);
            server.anonymous().call("GET", &url, 401);
            assert_eq!(head(&server.client(""), &url, None).status, 401);
        }
    };

    // Accounts start without downloads, and denial comes before any lookup.
    assert!(!allowed());
    for (item, path, _, direct) in &cases {
        denied(item);
        // Direct play needs no download permission.
        let data = read(path);
        assert_eq!(alice.fetch(direct).body, data);
        assert_eq!(ranged(&alice, direct, "bytes=0-9", 206).body, data[..10]);
    }
    denied(&random_id());
    denied("not-a-guid");

    // An administrator opts the account in, and the same session can download at once.
    allow(true);
    for (item, path, _, _) in &cases {
        let data = read(path);
        for route in ROUTES {
            let url = format!("/Items/{item}/{route}");
            assert_eq!(alice.fetch(&url).body, data);
            assert_eq!(ranged(&alice, &url, "bytes=1-4", 206).body, data[1..5]);
            assert_eq!(head(&alice, &url, None).status, 200);
        }
    }
    alice.call("GET", format!("/Items/{}/File", random_id()), 404);

    // Revoking takes effect for the live session.
    allow(false);
    for (item, ..) in &cases {
        denied(item);
    }

    let activity = "/System/ActivityLog/Entries";
    let downloads = client.get(format!("{activity}?type=UserDownloadingContent"));
    assert_eq!(downloads["TotalRecordCount"], 4, "{downloads}");
    for entry in [&video, &audio] {
        let item = entry["Id"].str();
        let rows = client.get(format!("{activity}?itemId={}", dashed(item).to_uppercase()));
        assert_eq!(rows.items().len(), 2, "{rows}");
        for row in rows.items() {
            assert!(row["UserId"] == alice_id && row["ItemId"] == item);
            assert_eq!(row["Name"], format!("alice is downloading {}", entry["Name"].str()));
            assert_eq!(row["ShortOverview"], "App: Unknown, Device: Unknown");
        }
    }
    client.call("GET", format!("{activity}?itemId=bad"), 400);

    for (item, path, mime, direct) in &cases {
        let data = read(path);
        let size = data.len();
        let name = path.file_name().unwrap().to_str().unwrap();
        for route in ROUTES {
            let url = format!("/Items/{item}/{route}");
            let whole = client.fetch(&url);
            assert!(whole.body == data, "{url}: {} bytes, not {size}", whole.body.len());
            assert_eq!(whole.header("Content-Type"), Some(*mime));
            assert_eq!(whole.header("Accept-Ranges"), Some("bytes"));
            assert_eq!(whole.header("Content-Length"), Some(size.to_string().as_str()));
            let fallback = name.replace(['Ç', '"'], "_");
            let attachment = format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{}", quote(name));
            let disposition = (route == "Download").then_some(attachment.as_str());
            assert_eq!(whole.header("Content-Disposition"), disposition);

            let part = ranged(&client, &url, "bytes=10-109", 206);
            assert!(part.body == data[10..110] && part.header("Content-Length") == Some("100"));
            assert_eq!(part.header("Content-Range"), Some(format!("bytes 10-109/{size}").as_str()));
            let part = ranged(&client, &url, "bytes=-50", 206);
            assert_eq!(part.body, data[size - 50..]);
            let range = format!("bytes {}-{}/{size}", size - 50, size - 1);
            assert_eq!(part.header("Content-Range"), Some(range.as_str()));
            assert_eq!(ranged(&client, &url, &format!("bytes={}-", size - 5), 206).body, data[size - 5..]);
            let beyond = ranged(&client, &url, &format!("bytes={size}-"), 416);
            assert!(beyond.body.is_empty());
            assert_eq!(beyond.header("Content-Range"), Some(format!("bytes */{size}").as_str()));
            ranged(&client, &url, "bytes=0-1,4-5", 416);

            let whole = head(&client, &url, None);
            assert!(whole.status == 200 && whole.header("Content-Length") == Some(&size.to_string()));
            assert_eq!(whole.header("Content-Type"), Some(*mime));
            assert_eq!(whole.header("Content-Disposition").is_none(), route == "File");
            let part = head(&client, &url, Some("bytes=10-19"));
            assert!(part.status == 206 && part.header("Content-Length") == Some("10"));
            assert_eq!(part.header("Content-Range"), Some(format!("bytes 10-19/{size}").as_str()));
            assert_eq!(head(&client, &url, Some(&format!("bytes={size}-"))).status, 416);
            assert_eq!(client.fetch(format!("/Items/{}/{route}", dashed(item))).body, data);
        }
        let whole = client.fetch(direct);
        assert!(whole.body == data && whole.header("Content-Disposition").is_none());
        assert_eq!(ranged(&client, direct, "bytes=0-9", 206).body, data[..10]);
    }
    for route in ROUTES {
        client.call("GET", format!("/Items/{}/{route}", random_id()), 404);
        // Jellyfin 12.4's GUID model binding rejects malformed item ids before any lookup.
        for bad in ["not-a-guid", "..%2F..%2Fetc%2Fpasswd", &quote(movie.to_str().unwrap())] {
            client.call("GET", format!("/Items/{bad}/{route}"), 400);
        }
    }
    // Library containers have ids but no media file: Jellyfin throws an argument error.
    let folder = client.get("/UserViews")["Items"][0]["Id"].clone();
    client.call("GET", format!("/Items/{}/Download", folder.str()), 400);
    remove(&movie);
    client.call("GET", format!("/Items/{}/File", video["Id"].str()), 404);
}
