//! Discovery, login, browsing, direct play, ranges, conversion, resume, user isolation, sidecar
//! subtitles, refresh, logout and password rotation.

use std::path::Path;
use std::process::Command;

use jiff::Timestamp;

use super::television::sdk;
use crate::harness::media::{fixture, probe};
use crate::harness::*;
use crate::json;

/// The delivery URL clients build. Jellyfin sends it only when a device profile asks for it.
pub fn subtitle_url(item: &str, track: &Json) -> String {
    assert!(["DeliveryMethod", "DeliveryUrl", "IsExternalUrl"].iter().all(|key| !track.has(key)), "{track}");
    format!("/Videos/{item}/{item}/Subtitles/{}/Stream.vtt", track["Index"])
}

pub fn requires_session(client: &Client, method: &str, path: &str) {
    let guest = client.anonymous();
    guest.call(method, path, 401);
    guest.call(method, format!("{path}?api_key=wrong"), 401);
    client.call(method, path, 200);
}

fn contains(body: &[u8], text: &str) -> bool {
    String::from_utf8_lossy(body).contains(text)
}

fn subtitles(client: &Client, movie: &Path, item: &str, password: &str) {
    let guest = client.anonymous();
    let get = |path: &str| client.get(path);
    let srt = movie.with_extension("spa.forced.srt");
    write(&srt, "1\r\n00:00:01,500 --> 00:00:03,000\r\nHola\r\n\r\n2\r\n00:00:04,000 --> 00:00:05,000\r\nAdios\r\n");
    let vtt = movie.with_extension("eng.vtt");
    write(&vtt, "WEBVTT\n\n00:01.000 --> 00:02.000\nHello\n");
    client.refresh();
    let playback = format!("/Items/{item}/PlaybackInfo");
    let source = get(&playback)["MediaSources"][0].clone();
    // Jellyfin 12.4 prefers the full external subtitle, even without audio.
    assert_eq!(source["DefaultSubtitleStreamIndex"], 0);
    // A chosen track needs a device profile and the media source it belongs to.
    let choose = json!({"MediaSourceId": item, "DeviceProfile": {}});
    for (index, query, body) in [
        (1, "?subtitleStreamIndex=1", choose.clone()),
        (-1, "", choose.with("SubtitleStreamIndex", -1)),
        (0, "", choose.with("SubtitleStreamIndex", "0")),
    ] {
        let chosen = client.post(format!("{playback}{query}"), body, 200).json();
        assert_eq!(chosen["MediaSources"].only()["DefaultSubtitleStreamIndex"], index);
    }
    let tracks = &source["MediaStreams"];
    assert_eq!(*tracks, get(&format!("/Items/{item}"))["MediaStreams"]);
    assert_eq!(tracks.col("Index"), [0, 1, 2].map(Json::from));
    assert_eq!(tracks.col("Codec"), ["webvtt", "subrip", "h264"].map(Json::from));
    assert!(tracks[1]["IsForced"] == true && tracks[1]["Language"] == "spa");
    assert!(tracks[0]["Path"] == vtt.canonicalize().unwrap().to_str().unwrap() && !tracks[2].has("Path"));
    assert_eq!(client.fetch(subtitle_url(item, &tracks[0])).body, read(&vtt));
    let url = subtitle_url(item, &tracks[1]);
    assert!(guest.fetch(&url).body.starts_with(b"WEBVTT"));
    let session = guest.post("/Users/AuthenticateByName", json!({"Username": "viewer", "Pw": password}), 200);
    let cookie = session.header("set-cookie").unwrap().split(';').next().unwrap();
    let events = guest.request("GET", url.replace(".vtt", ".js")).header("Cookie", cookie).expect(200);
    assert_eq!(
        Json::parse(&events.body).unwrap()["TrackEvents"][0],
        json!({"Id": "1", "Text": "Hola", "StartPositionTicks": 15000000, "EndPositionTicks": 30000000})
    );
    Client::new(&client.address, Some(session.json()["AccessToken"].str())).call("POST", "/Sessions/Logout", 204);
    let reply = guest.fetch(format!("{url}?ApiKey={}", client.token()));
    assert!(reply.header("Content-Type").unwrap().starts_with("text/vtt") && reply.body.starts_with(b"WEBVTT\n"));
    assert!(contains(&reply.body, "00:00:01.500 --> 00:00:03.000\nHola"));
    assert_eq!(client.fetch(url.replace(".vtt", ".srt")).body, read(&srt));
    let clipped = client.fetch(url.replace("/Stream", "/20000000/Stream") + "?endPositionTicks=35000000").body;
    assert!(contains(&clipped, "00:00:00.000 --> 00:00:01.000\nHola") && !contains(&clipped, "Adios"));
    client.call("GET", url.replace(&format!("/{item}/Subtitles"), "/wrong/Subtitles"), 404);
    assert_eq!(get("/Items?hasSubtitles=true")["TotalRecordCount"], 1);
    assert_eq!(get("/Items?subtitleLanguages=fre&subtitleLanguages=SPA&limit=0")["TotalRecordCount"], 1);
    assert_eq!(get("/Items?subtitleLanguages=fra")["TotalRecordCount"], 0);
    let languages = get("/Items/Filters2?includeItemTypes=Movie")["SubtitleLanguages"].col("Value");
    assert_eq!(languages, ["eng", "spa"].map(Json::from));
    assert_eq!(get("/Items/Filters2?includeItemTypes=Audio")["SubtitleLanguages"], json!([]));
    remove(&srt);
    symlink(movie, &srt);
    client.call("GET", &url, 404);
    remove(&vtt);
    client.refresh();
    assert!(get("/Items?hasSubtitles=true").items().is_empty());
    client.call("GET", &url, 404);
    remove(&srt);
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, audio) = fixture(&media);
    symlink(&movie, media.join("ignore.mp4"));
    let password = secret();

    let launch = Launch::new(directory, &password);
    for value in ["", "false", "2"] {
        let log = directory.join("invalid.log");
        let mut invalid = launch.clone().set("JFRS_PUBLIC_MEDIA", value).log(&log).spawn();
        let status = invalid.process.wait(secs(10)).expect("Jelly rejects an invalid setting");
        assert!(!status.success() && contains(&read(log), "JFRS_PUBLIC_MEDIA"));
    }
    let server = launch.clone().set("JFRS_MIN_RESUME_SECONDS", "0").start();
    let guest = server.anonymous();
    let before = Timestamp::now();
    let times = guest.get("/GetUtcTime");
    let [received, sent] = ["RequestReceptionTime", "ResponseTransmissionTime"].map(|key| parse_time(times[key].str()));
    // The server sends whole milliseconds or finer, so compare with the same precision it has.
    assert!(before <= received && received <= sent && sent <= Timestamp::now(), "{before} {times}");
    let info = guest.get("/System/Info/Public");
    assert!(info["StartupWizardCompleted"] == true && info["Id"].truthy());
    assert!(info["ProductName"] == "Jelly" && info["ServerName"] == "Jelly");
    guest.call("GET", "/web/", 404);
    guest.call("GET", "/System/Endpoint", 401);
    assert_eq!(guest.get("/Users/Public"), json!([]));
    assert_eq!(guest.get("/QuickConnect/Enabled"), false);
    assert_eq!(guest.get("/Branding/Configuration"), json!({"SplashscreenEnabled": false}));
    for route in ["/Branding/Css", "/Branding/Css.css"] {
        assert!(guest.fetch(route).body.is_empty());
    }
    for method in ["GET", "POST"] {
        assert_eq!(guest.call(method, "/System/Ping", 200).json(), "Jellyfin Server");
    }
    guest.call("GET", "/Items", 401);
    guest.post("/Users/AuthenticateByName", json!({"Username": "viewer", "Pw": "bad"}), 401);
    let client = server.login("viewer", &password);
    let token = client.token();
    let get = |path: &str| client.get(path);
    assert_eq!(get("/System/Info")["Id"], info["Id"]);
    guest.call("GET", "/Playback/BitrateTest", 401);
    assert_eq!(client.fetch("/Playback/BitrateTest").body.len(), 102400);
    assert_eq!(client.fetch("/Playback/BitrateTest?Size=500000").body.len(), 500000);
    for size in [0, 100000001] {
        client.call("GET", format!("/Playback/BitrateTest?size={size}"), 400);
    }
    assert_eq!(get("/System/Endpoint"), json!({"IsLocal": true, "IsInNetwork": true}));
    let user = get("/Users/Me");
    let user_id = user["Id"].str();
    assert_eq!(get(&format!("/Users/{user_id}")), user);
    client.post("/Sessions/Capabilities/Full", json!({"PlayableMediaTypes": ["Video"]}), 204);
    assert_eq!(get("/Items/Filters")["Years"], json!([]));
    assert_eq!(get("/Items/Latest").len(), 2);
    let page = get("/Items?recursive=true&limit=1");
    assert!(page["TotalRecordCount"] == 2 && page["Items"].len() == 1);
    assert_eq!(get("/Items?recursive=true&limit=0")["TotalRecordCount"], 2);
    assert_eq!(get("/Items?searchTerm=%25")["TotalRecordCount"], 2);
    assert!(get("/Items?includeItemTypes=Series").items().is_empty());
    // Jellyfin 12.4 takes the token from the URL on every route.
    guest.call("GET", format!("/Items?api_key={token}"), 200);
    guest.call("GET", format!("/Items?ApiKey={token}"), 200);
    guest.call("GET", "/Items?api_key=wrong", 401);
    assert_eq!(get("/Items?recursive=true&startIndex=2")["Items"], json!([]));
    let views = get("/UserViews")["Items"].clone();
    let root = get(&format!("/Items/Root?userId={user_id}"));
    assert!(root["IsFolder"] == true && root["ChildCount"] == views.len());
    assert_eq!(get(&format!("/Items/{}", root["Id"].str())), root);
    // The root also holds the playlists folder, which views list only once it has a playlist.
    let children = get(&format!("/Items?parentId={}", root["Id"].str()));
    let visible: Vec<_> = children.items().iter().filter(|item| item["Type"] != "ManualPlaylistsFolder").collect();
    assert_eq!(views.len(), visible.len());
    for (view, row) in views.iter().zip(visible) {
        for (key, value) in row.obj() {
            assert_eq!(view[key], *value, "{key}");
        }
    }
    let suggested = get("/Items/Suggestions?type=Movie&type=Audio&mediaType=Video&enableTotalRecordCount=true");
    assert!(suggested["TotalRecordCount"] == 1 && suggested["Items"][0]["Type"] == "Movie");
    assert!(get("/Items/Suggestions?type=Movie&startIndex=1").items().is_empty());
    client.call("GET", "/Library/MediaFolders", 403); // Administrators only, as in Jellyfin 12.4.
    let grouping: Vec<_> = views
        .iter()
        .filter(|view| view["CollectionType"] == "movies" || view["CollectionType"] == "tvshows")
        .map(|view| view.pick(&["Name", "Id"]))
        .collect();
    assert_eq!(get("/UserViews/GroupingOptions"), grouping);
    let folder = views.find("CollectionType", "movies")["Id"].str();
    let result = get(&format!("/Items?parentId={folder}&searchTerm=FILM"));
    assert_eq!(result["TotalRecordCount"], 1);
    let item = result["Items"][0]["Id"].str();
    subtitles(&client, &movie, item, &password);

    let rating = format!("/UserItems/{item}/Rating");
    let data = format!("/UserItems/{item}/UserData");
    assert_eq!(client.call("POST", format!("{rating}?likes=true"), 200).json()["Rating"], 10);
    assert_eq!(client.call("POST", format!("{rating}?likes=false"), 200).json()["Rating"], 1);
    assert!(client.call("DELETE", &rating, 200).json().get("Likes").is_none_or(Json::is_null));
    client.post(&data, json!({"Rating": 6.1, "IsFavorite": true}), 200);
    assert_eq!(get(&data)["Likes"], false);
    let updated = client.post(&data, json!({"Rating": 6.5, "PlaybackPositionTicks": 1000}), 200).json();
    assert!(updated["Likes"] == true && updated["IsFavorite"] == true && updated["PlaybackPositionTicks"] == 1000);
    // Jellyfin 12.4 stores any count it is given.
    assert_eq!(client.post(&data, json!({"PlayCount": -1}), 200).json()["PlayCount"], -1);
    assert_eq!(client.post(&data, json!({"PlayCount": 0}), 200).json(), updated);
    // The empty GUID means the caller, and another account needs an administrator.
    assert_eq!(get(&format!("{data}?userId={}", "0".repeat(32))), updated);
    client.post(format!("{data}?userId={}", "f".repeat(32)), json!({"Played": true}), 403);
    assert_eq!(get(&data), updated);

    let songs = get("/Items?includeItemTypes=Audio");
    let track = songs["Items"][0]["Id"].str();
    for path in [format!("/Audio/{track}/stream"), format!("/Audio/{track}/stream.flac")] {
        assert_eq!(guest.fetch(&path).body, read(&audio));
        assert_eq!(client.fetch(&path).body, read(&audio));
        assert!(client.call("HEAD", &path, 200).body.is_empty());
    }
    assert!(client.call("HEAD", format!("/Videos/{item}/stream"), 200).body.is_empty());
    let playback = format!("/Items/{item}/PlaybackInfo");
    let source = client.post(&playback, json!({}), 200).json()["MediaSources"][0].clone();
    assert!(source["SupportsDirectPlay"] == true && source["SupportsTranscoding"] == false, "{source}");
    assert!(source["MediaStreams"][0]["Codec"] == "h264" && source["RunTimeTicks"] == 60_000_000, "{source}");
    let refused = client.post(&playback, json!({"MediaSourceId": "x"}), 200).json();
    assert_eq!(refused["ErrorCode"], "NoCompatibleStream");
    let profile = json!({"DirectPlayProfiles": [{"Type": "Video", "Container": "mp4", "VideoCodec": "hevc"}]});
    let other = client.post(&playback, json!({"DeviceProfile": profile}), 200).json();
    for way in ["SupportsDirectPlay", "SupportsDirectStream", "SupportsTranscoding"] {
        assert_eq!(other["MediaSources"].only()[way], false, "{way}");
    }
    client.call("GET", format!("/Videos/{item}/stream.ts?static=false"), 403);

    let url = format!("/Videos/{item}/stream.mp4");
    let raw = read(&movie);
    assert_eq!(guest.fetch(&url).body, raw);
    let head = client.call("HEAD", &url, 200);
    assert!(head.body.is_empty() && head.header("Content-Length") == Some(&raw.len().to_string()));
    assert_eq!(guest.fetch(format!("{url}?api_key={token}")).body, raw);
    assert_eq!(guest.fetch(format!("{url}?Static=true&ApiKey={token}")).body, raw);
    let range = |value: &str, status| client.request("GET", &url).header("Range", value).expect(status);
    let part = range("bytes=12-36", 206);
    assert_eq!(part.header("Content-Range"), Some(format!("bytes 12-36/{}", raw.len()).as_str()));
    assert_eq!(part.body, raw[12..37]);
    assert_eq!(range("bytes=-9", 206).body, raw[raw.len() - 9..]);
    range(&format!("bytes={}-", raw.len()), 416);
    // ASP.NET ignores a range it cannot read and does not split a file into several.
    for ignored in ["bytes=10-1", "bytes=1-2,4-5"] {
        assert_eq!(range(ignored, 200).body, raw);
    }
    client.call("GET", format!("/Audio/{item}/stream"), 404);
    let mut player = Command::new("ffmpeg");
    player.args(["-nostdin", "-v", "error", "-xerror", "-headers", &format!("X-Emby-Token: {token}\r\n")]);
    crate::harness::run(player.args(["-i", &format!("http://{}{url}", server.address), "-f", "null", "-"]));
    for suffix in ["", "/Progress", "/Stopped"] {
        client.post(format!("/Sessions/Playing{suffix}"), json!({"ItemId": item, "PositionTicks": 20_000_000}), 204);
    }
    client.call("POST", "/Sessions/Playing/Ping", 400);
    client.call("POST", "/Sessions/Playing/Ping?playSessionId=x", 204);
    assert_eq!(client.call("DELETE", format!("/UserFavoriteItems/{item}"), 200).json()["IsFavorite"], false);
    client.call("POST", format!("/UserFavoriteItems/{item}"), 200);
    sdk(&server.address, &password, "movies");
    server.stop();

    let server = launch.user("other").transcode().set("JFRS_PUBLIC_MEDIA", "0").start();
    let client = server.client(token);
    for path in [
        format!("/Videos/{item}/stream"),
        url.clone(),
        format!("/Audio/{track}/stream"),
        format!("/Audio/{track}/stream.flac"),
    ] {
        requires_session(&client, "GET", &path);
        requires_session(&client, "HEAD", &path);
    }
    let get = |path: &str| client.get(path);
    assert_eq!(server.anonymous().get("/System/Info/Public")["Id"], info["Id"]);
    let other = server.login("other", &password);
    assert!(other.get(&data).get("Rating").is_none_or(Json::is_null));
    assert_eq!(get(&data)["Rating"], 6.5);
    let target = json!({"Type": "Video", "Container": "ts", "VideoCodec": "h264", "AudioCodec": "aac"});
    let converts = json!({"EnableDirectPlay": false, "DeviceProfile": {"TranscodingProfiles": [target]}});
    let fallback = other.post(&playback, converts, 200).json()["MediaSources"][0].clone();
    assert!(fallback["SupportsDirectPlay"] == false && fallback["SupportsTranscoding"] == true, "{fallback}");
    let converted = other.fetch(format!("{}&maxHeight=64", fallback["TranscodingUrl"].str())).body;
    let video = probe(&converted, &[])["streams"][0].clone();
    assert!(video["codec_name"] == "h264" && video["height"] == 64, "{video}");
    assert!(other.get("/UserItems/Resume").items().is_empty());
    let resumed = get("/UserItems/Resume")["Items"][0].clone();
    assert!(resumed["Id"] == item && resumed["UserData"]["PlaybackPositionTicks"] == 20_000_000);
    assert_eq!(resumed["UserData"]["IsFavorite"], true);
    client.call("POST", format!("/UserPlayedItems/{item}"), 200);
    assert!(get("/UserItems/Resume").items().is_empty());
    assert_eq!(get("/Items?isPlayed=true&isFavorite=true")["TotalRecordCount"], 1);
    client.call("DELETE", format!("/UserPlayedItems/{item}"), 200);
    for _ in 0..2 {
        client.post("/Sessions/Playing/Stopped", json!({"ItemId": item, "PositionTicks": 59_000_000}), 204);
    }
    let state = get(&data);
    // Jellyfin 12.4 counts plays when they start.
    assert!(state["Played"] == true && state["PlayCount"] == 0 && state["PlaybackPositionTicks"] == 0, "{state}");
    remove(&audio);
    client.call("POST", "/Library/Refresh", 403);
    other.refresh();
    assert_eq!(get("/Items?recursive=true")["TotalRecordCount"], 1);
    let saved = directory.join("outside.mp4");
    rename(&movie, &saved);
    symlink(&saved, &movie);
    client.call("GET", &url, 404);
    remove(&movie);
    rename(&saved, &movie);
    client.call("POST", "/Sessions/Logout", 204);
    client.call("GET", "/Items", 401);
    client.call("GET", &url, 401);
    server.stop();

    // A new password ends the sessions that the old one opened.
    let server = Launch::new(directory, &secret()).user("other").set("JFRS_PUBLIC_MEDIA", "1").start();
    server.client(other.token()).call("GET", "/Items", 401);
    assert_eq!(server.client(other.token()).fetch(&url).body, raw);
    assert_eq!(server.anonymous().fetch(&url).body, raw);
}
