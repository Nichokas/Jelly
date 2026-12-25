//! Negotiates multiple sources for one XMLTV channel before allocating a tuner.

use std::path::Path;

use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, _) = fixture(&media);
    let folder = mkdir(media.join(".jelly/LiveTv"));
    write(folder.join("guide.xml"), "<tv><channel id=\"demo\"><display-name>Demo</display-name></channel></tv>");
    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    let post = |path: &str, body: Json| client.post(path, body, 200).json();
    let hosts = || get("/System/Configuration/livetv")["TunerHosts"].col("Id");

    let channel = get("/LiveTv/Channels")["Items"].only()["Id"].clone();
    let info = format!("/Items/{}/PlaybackInfo", channel.str());
    assert_eq!(get(&info)["ErrorCode"], "NoCompatibleStream");
    assert!(get("/LiveTv/TunerHosts/Types").iter().any(|entry| entry["Id"] == "m3u"));
    for name in ["first-feed", "second-feed"] {
        let playlist = "#EXTM3U\n#EXTINF:-1 tvg-id=\"demo\",Demo\n../../A film.mp4\n";
        write(folder.join(format!("{name}.m3u")), playlist);
        let found = get("/LiveTv/Tuners/Discover?newDevicesOnly=true").only().clone();
        assert_eq!(found["FriendlyName"], name);
        let host = found.merged(json!({"Id": name, "TunerCount": 1, "AllowStreamSharing": false}));
        assert_eq!(post("/LiveTv/TunerHosts", host)["Url"], found["Url"]);
    }
    assert_eq!(get("/LiveTv/Tuners/Discvover?newDevicesOnly=true"), json!([]));
    let live = get("/LiveTv/Info");
    // A service's Tuners list is separate from the configured tuner hosts.
    assert_eq!(live["Services"][0]["Tuners"], json!([]));
    let mut registered: Vec<_> = hosts().iter().map(|id| id.str().to_string()).collect();
    registered.sort();
    registered.dedup();
    assert_eq!(registered, ["first-feed", "second-feed"]);
    assert_eq!(live["EnabledUsers"], [&get("/Users/Me")["Id"]]);
    let sources = get(&info)["MediaSources"].clone();
    assert!(sources.len() == 2 && sources[0]["Id"] != sources[1]["Id"], "{sources}");
    assert_eq!(post(&info, json!({"EnableDirectPlay": false}))["ErrorCode"], "NoCompatibleStream");
    for source in &sources {
        assert!(source["RequiresOpening"].truthy() && !source.has("LiveStreamId"));
        let selected = post(&info, json!({"MediaSourceId": source["Id"]}));
        assert_eq!(selected["MediaSources"], [source]);
        let body = json!({"OpenToken": source["OpenToken"], "PlaySessionId": selected["PlaySessionId"]});
        let live = post("/LiveStreams/Open", body.clone())["MediaSource"].clone();
        assert!(live["Id"] == source["Id"] && !live["RequiresOpening"].truthy());
        assert_eq!(client.fetch(live["Path"].str()).body, read(&movie));
        client.post("/LiveStreams/Open", body, 409);
        client.call("POST", format!("/LiveStreams/Close?liveStreamId={}", live["LiveStreamId"].str()), 204);
        client.call("GET", live["Path"].str(), 404);
    }
    let live = post("/LiveStreams/Open", json!({"ItemId": channel}))["MediaSource"].clone();
    let host_of = |source: &Json| source["Id"].str().rsplit_once('_').expect("host_channel").0.to_string();
    let host = host_of(&live);
    client.call("POST", format!("/LiveTv/Tuners/{host}/Reset"), 204);
    client.call("GET", live["Path"].str(), 404);
    client.call("DELETE", format!("/LiveTv/TunerHosts?id={host}"), 204);
    let info = get(&info);
    let remaining = info["MediaSources"].only();
    assert_ne!(remaining["Id"], live["Id"]);
    assert_eq!(Json::from(hosts()), [host_of(remaining)]);
}
