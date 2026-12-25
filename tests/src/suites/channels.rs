//! Plays indexed videos from a local channel, keeping shared watch state.

use std::path::Path;
use std::sync::{Arc, Mutex};

use uuid::Uuid;

use super::livetv::names;
use crate::harness::media::{fixture, link};
use crate::harness::*;
use crate::json;

const LATEST: &str = "/Channels/Items/Latest";

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (film, song) = fixture(&media);
    link(&film, media.join("Films/Zebra.mp4"));
    let feed = mkdir(media.join(".jelly")).join("Channels.json");
    let password = secret();
    let launch = Launch::new(directory, &password).admin();

    let server = launch.start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    let refuse = |path: &str, status| client.call("GET", path, status);
    server.anonymous().call("GET", "/Channels", 401);
    assert!(get("/Channels").items().is_empty() && get("/Channels?startIndex=0").items().is_empty());
    let refused = refuse("/Channels?startIndex=1", 400);
    assert_eq!((refused.headers.media_type().as_str(), refused.text()), ("text/plain", "Error processing request."));
    refuse("/Channels?startIndex=1&limit=0", 400);
    assert_eq!(get("/Channels/Features"), json!([]));
    let unknown = format!("{LATEST}?userId={}", Uuid::new_v4());
    let empty = json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0});
    assert_eq!((get(LATEST), get(&unknown)), (empty.clone(), empty.clone()));

    let song = song.file_name().unwrap().to_str().unwrap();
    let family = json!({"Name": "Family", "Items": ["A film.mp4", "Films/Zebra.mp4", "gone.mp4", song]});
    let short = json!({"Name": "Short films", "Items": ["Films/Zebra.mp4"]});
    write(&feed, json!([family, short]).to_string());
    let channels = get("/Channels?supportsLatestItems=true&supportsMediaDeletion=false");
    assert_eq!(names(&channels), ["Family", "Short films"]);
    assert!(channels.items().iter().all(|c| c["Type"] == "Channel" && c["IsFolder"].truthy()));
    let (first, second) = (&channels["Items"][0], &channels["Items"][1]);
    let page = json!({"Items": [second], "StartIndex": 1, "TotalRecordCount": 2});
    assert_eq!(get("/Channels?limit=1&startIndex=1"), page);
    assert_eq!(get("/Channels?startIndex=2"), json!({"Items": [], "StartIndex": 2, "TotalRecordCount": 2}));
    refuse("/Channels?startIndex=3", 400);
    refuse("/Channels?supportsMediaDeletion=true&startIndex=1", 400);
    assert!(get("/Channels?supportsMediaDeletion=true").items().is_empty());
    assert!(get("/Channels?supportsLatestItems=false").items().is_empty());
    let channel = format!("/Channels/{}", dashed(first["Id"].str()));
    let features = get(&format!("{channel}/Features"));
    assert!(features["SupportsLatestMedia"].truthy() && features["MediaTypes"] == ["Video"]);
    assert_eq!(features, get("/Channels/Features")[0]);
    // Jellyfin 12.4 throws an argument error for an unknown channel.
    refuse(&format!("/Channels/{}/Items", random_id()), 400);

    let items = format!("{channel}/Items");
    let videos = get(&format!("{items}?fields=MediaSources"));
    assert_eq!(names(&videos), ["A film", "Zebra"]);
    assert!(videos.items().iter().all(|v| v["ChannelId"] == first["Id"] && v["ChannelName"] == "Family"));
    let (a, z) = (&videos["Items"][0], videos["Items"][1]["Id"].str());
    assert_eq!(a["MediaSources"][0]["Id"], a["Id"]);
    assert_eq!(client.fetch(format!("/Videos/{}/stream.mp4", a["Id"].str())).body, read(&film));
    let page = get(&format!("{items}?sortBy=Name&sortOrder=Descending&limit=1"));
    assert!(page["TotalRecordCount"] == 2 && page["Items"][0]["Id"] == z);
    assert!(get(&format!("{items}?filters=IsFolder")).items().is_empty());
    client.call("POST", format!("/UserFavoriteItems/{z}"), 200);
    assert_eq!(get(&format!("{items}?filters=IsFavorite"))["Items"].only()["Id"], z);
    assert_eq!(get(LATEST)["TotalRecordCount"], 2);
    assert_eq!(get(&unknown), empty);

    let reader = client.post("/Users/New", json!({"Name": "Reader", "Password": password}), 200).json();
    let of_reader = format!("{LATEST}?userId={}", reader["Id"].str());
    let other = server.login("Reader", &password);
    assert!(!get(&of_reader).items().iter().any(|video| video["UserData"]["IsFavorite"].truthy()));
    other.call("GET", &unknown, 403);
    let own = other.get(&of_reader);
    assert_eq!(own["TotalRecordCount"], 2);
    assert!(own.items().iter().all(|video| !video["UserData"]["IsFavorite"].truthy()));
    let selected = get(&format!("{LATEST}?channelIds={}", second["Id"].str()));
    assert!(selected["Items"].only()["Id"] == z && selected["Items"][0]["ChannelId"] == second["Id"]);
    assert!(get(&format!("{LATEST}?channelIds={}", random_id())).items().is_empty());
    write(&feed, json!([short]).to_string());
    refuse(&items, 400);
    assert_eq!(get("/Channels")["Items"], [second]);
    server.stop();

    // A gateway replaces the local file. A bad snapshot keeps the last good one.
    let snapshot = Arc::new(Mutex::new(json!([family])));
    let served = snapshot.clone();
    let gateway = Fake::serve(move |request| match request.path() {
        "/Channels.json" => Reply::json(served.lock().unwrap().clone()),
        _ => Reply::status(404),
    });
    let launch = launch.set("JFRS_CHANNEL_GATEWAY", gateway.address());
    let server = launch.start();
    let client = server.login("viewer", &password);
    let job = "0c9ee3a88fc15547c6852205480da1fd";
    let path = format!("/ScheduledTasks/{job}");
    assert!(!client.get(&path)["IsHidden"].truthy());
    let listed = || client.get("/Channels")["Items"].clone();
    assert!(listed().arr().is_empty() && gateway.log().is_empty());
    let refresh = |entries: Json, expected: &str| {
        *snapshot.lock().unwrap() = entries;
        let result = || client.get(&path).get("LastExecutionResult").filter(|result| result.truthy()).cloned();
        let previous = result();
        client.call("POST", format!("/ScheduledTasks/Running/{job}"), 204);
        let last = wait_for(secs(5), "the channel refresh", || result().filter(|last| Some(last) != previous.as_ref()));
        assert_eq!(last["Status"], expected, "{last}");
    };
    refresh(json!([family]), "Completed");
    assert_eq!(listed(), [first]);
    assert_eq!(client.get(&items)["Items"].col("Id"), [a["Id"].clone(), z.into()]);
    refresh(json!([family, family]), "Failed");
    assert_eq!(listed(), [first]);
    refresh(json!([short]), "Completed");
    assert_eq!(listed(), [second]);
    assert_eq!(gateway.log().len(), 3);
    server.stop();
    drop(gateway);

    let server = launch.start();
    assert_eq!(server.login("viewer", &password).get("/Channels")["Items"], [second]);
}
