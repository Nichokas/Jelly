//! Local M3U tuners, HDHomeRun devices, live streams, sharing, tuner limits, looping and resets.

use std::io::{ErrorKind, Read};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};

use jiff::{SignedDuration, Timestamp};

use super::livetv::xmltv_time;
use crate::harness::media::{fixture, link};
use crate::harness::*;
use crate::json;

const HOSTS: &str = "/LiveTv/TunerHosts";
const OPEN: &str = "/LiveStreams/Open";

fn open(client: &Client, channel: &str) -> Json {
    client.call("POST", format!("{OPEN}?itemId={channel}"), 200).json()["MediaSource"].clone()
}

fn close(client: &Client, stream: &Json, status: u16) {
    client.call("POST", format!("/LiveStreams/Close?liveStreamId={}", stream["LiveStreamId"].str()), status);
}

/// The pinned route only declares GET video/*. HEAD and radio are extensions, so they are checked
/// without counting them as contract successes.
fn extra_stream(client: &Client, path: &str) -> Response {
    let response = client.request("GET", path).send().unwrap();
    assert_eq!(response.status, 200);
    response
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, audio) = fixture(&media);
    let folder = mkdir(media.join(".jelly/LiveTv"));
    let news = link(&movie, media.join("Channels/news.mp4"));
    write(media.join("Channels/raw.bin"), "not indexed");
    // Tuners must never contact this address. Nothing accepts, so a connection would stay queued.
    let canary = TcpListener::bind("127.0.0.1:0").unwrap();
    let remote = format!("http://{}/live.ts", canary.local_addr().unwrap());

    let now = Timestamp::now();
    let (start, stop) =
        (xmltv_time(now - SignedDuration::from_mins(10)), xmltv_time(now + SignedDuration::from_hours(1)));
    let channel = |key: &str, name: &str, extra: &str| {
        format!(
            "<channel id=\"{key}.example\"><display-name>{name}</display-name>{extra}</channel>\
             <programme channel=\"{key}.example\" start=\"{start}\" stop=\"{stop}\"><title>{name} live</title></programme>"
        )
    };
    let guide = format!(
        "<tv>{}{}{}</tv>",
        channel("news", "News One", ""),
        channel("kids", "Kids Two", "<lcn>7</lcn>"),
        channel("movies", "Movie Max", "")
    );
    let guide_path = folder.join("guide.xml");
    write(&guide_path, &guide);
    write(
        folder.join("local.m3u"),
        format!(
            "#EXTM3U\n\
             #EXTINF:-1 tvg-id=\"news.example\" group-title=\"A, B\",Newsroom\n../../Channels/news.mp4\n\
             #EXTINF:-1 tvg-chno=\"7\",Kids Feed\n../../Track.flac\n\
             #EXTINF:-1 tvg-id=\"movies.example\",Remote feed\n{remote}\n\
             #EXTINF:-1,Movie Max\n../../Channels/raw.bin\n"
        ),
    );
    write(folder.join("second.m3u8"), format!("#EXTM3U\n#EXTINF:-1,News One\n{}\n", news.display()));
    write(folder.join("remote.m3u"), format!("#EXTM3U\n#EXTINF:-1 tvg-id=\"news.example\",News\n{remote}\n"));
    symlink(folder.join("local.m3u"), folder.join("link.m3u"));
    let password = secret();
    let (raw_movie, raw_audio) = (read(&movie), read(&audio));

    let server = Launch::new(directory, &password).start();
    let client = server.login("viewer", &password);
    assert_eq!(client.get(format!("{HOSTS}/Types")), json!([{"Name": "M3U Tuner", "Id": "m3u"}]));
    client.post(HOSTS, json!({"Type": "m3u", "Url": ".jelly/LiveTv/local.m3u"}), 403);
    client.call("DELETE", format!("{HOSTS}?id=x"), 403);
    client.call("GET", "/LiveTv/Tuners/Discover", 403);
    client.call("POST", "/LiveTv/Tuners/x/Reset", 403);
    server.stop();

    let launch = Launch::new(directory, &password).admin();
    let server = launch.start();
    let client = server.login("viewer", &password);
    let call = |method: &str, path: &str, status| client.call(method, path, status);
    let register = |body: Json| client.post(HOSTS, body, 200).json();
    let channels = client.get("/LiveTv/Channels")["Items"].clone();
    let lineup = |name: &str| channels.find("Name", name)["Id"].str();
    let (news_one, kids_two, movie_max) = (lineup("News One"), lineup("Kids Two"), lineup("Movie Max"));

    let discovered = client.get("/LiveTv/Tuners/Discover");
    assert_eq!(
        Json::from(discovered.cols(&["Url", "Type", "Id"])),
        json!([[".jelly/LiveTv/local.m3u", "m3u", null], [".jelly/LiveTv/second.m3u8", "m3u", null]])
    );
    assert_eq!(client.get("/LiveTv/Tuners/Discvover?newDevicesOnly=false"), discovered);

    let base = json!({"Type": "m3u", "Url": ".jelly/LiveTv/local.m3u", "TunerCount": 1,
        "AllowStreamSharing": false, "FriendlyName": "Local"});
    for invalid in [
        json!({"Type": "hdhomerun"}),
        json!({"Type": null}),
        json!({"Url": remote}),
        json!({"Url": "Channels/news.mp4"}),
        json!({"Url": ".jelly/LiveTv/remote.m3u"}),
        json!({"Url": ".jelly/LiveTv/link.m3u"}),
        json!({"Url": ".jelly/LiveTv/missing.m3u"}),
        json!({"Url": ".jelly/LiveTv/../LiveTv/../../Track.flac"}),
        json!({"ImportFavoritesOnly": true}),
        json!({"TunerCount": -1}),
        json!({"Id": "a/b"}),
    ] {
        client.post(HOSTS, base.merged(invalid), 400);
    }
    // Jellyfin Web sends the tuner count input as a string.
    let local = folder.join("local.m3u");
    let host =
        register(base.merged(json!({"Url": local.to_str().unwrap(), "allowHWTranscoding": false, "TunerCount": "1"})));
    let host_id = host["Id"].str();
    assert!(host["Url"] == ".jelly/LiveTv/local.m3u" && host["Type"] == "m3u" && !host_id.is_empty());
    assert!(host["TunerCount"] == 1 && host["FriendlyName"] == "Local" && host["IgnoreDts"].truthy());
    for off in ["AllowStreamSharing", "AllowHWTranscoding", "EnableStreamLooping"] {
        assert!(!host[off].truthy(), "{off}");
    }

    // A manual refresh must bypass the XMLTV size/mtime cache.
    let task = "bea9b218c97bbf98c5dc1303bdb9a0ca";
    assert!(!client.get(format!("/ScheduledTasks/{task}"))["IsHidden"].truthy());
    let has_channel = |name: &str| client.get("/LiveTv/Channels").items().iter().any(|item| item["Name"] == name);
    let saved = modified(&guide_path);
    write(&guide_path, guide.replace("News One", "News Now"));
    set_modified(&guide_path, saved);
    assert!(has_channel("News One"));
    client.run_task(task, secs(10));
    assert!(has_channel("News Now"));
    write(&guide_path, &guide);
    let new = client.get("/LiveTv/Tuners/Discover?newDevicesOnly=true");
    assert_eq!(new.only()["Url"], ".jelly/LiveTv/second.m3u8");

    // Open by guide channel, read the stream, and close it.
    call("POST", OPEN, 400);
    call("POST", &format!("{OPEN}?itemId={}", "0".repeat(32)), 404);
    call("POST", &format!("{OPEN}?itemId={movie_max}"), 404);
    let source = open(&client, news_one);
    let path = source["Path"].str();
    let token = format!("{host_id}_{news_one}");
    assert!(source["Id"] == token && source["OpenToken"] == token);
    assert_eq!(path, format!("/LiveTv/LiveStreamFiles/{}/stream.mp4", source["LiveStreamId"].str()));
    assert!(source["Protocol"] == "Http" && source["Container"] == "mp4" && source["RequiresClosing"].truthy());
    assert!(source["Name"] == "News One" && !source["IsInfiniteStream"].truthy());
    assert!(source["RunTimeTicks"] == 60_000_000 && source["Size"] == raw_movie.len());
    assert!(source["MediaStreams"][0]["Codec"] == "h264" && source["VideoType"] == "VideoFile");
    assert_eq!(client.fetch(path).body, raw_movie);
    server.anonymous().call("GET", path, 401);
    call("GET", &path.replace(".mp4", ".mkv"), 404);
    call("POST", &format!("{OPEN}?itemId={kids_two}"), 409);
    close(&client, &source, 204);
    close(&client, &source, 404);
    call("GET", path, 404);

    let radio = client.post(OPEN, json!({"ItemId": kids_two}), 200).json()["MediaSource"].clone();
    assert!(radio["Container"] == "flac" && !radio.has("VideoType"));
    assert!(radio["MediaStreams"][0]["Type"] == "Audio" && radio["DefaultAudioStreamIndex"] == 0);
    let sound = extra_stream(&client, radio["Path"].str());
    assert!(sound.headers.media_type() == "audio/flac" && sound.body == raw_audio);
    close(&client, &radio, 204);

    // With sharing, two viewers of one channel hold one tuner slot.
    let base = base.with("Id", host_id);
    register(base.with("AllowStreamSharing", true));
    let by_token = json!({"OpenToken": token});
    let first = client.post(OPEN, &by_token, 200).json()["MediaSource"].clone();
    let second = client.post(OPEN, by_token.with("ItemId", news_one), 200).json()["MediaSource"].clone();
    assert_eq!(first["LiveStreamId"], second["LiveStreamId"]);
    client.post(OPEN, by_token.with("ItemId", kids_two), 400);
    close(&client, &first, 204);
    assert_eq!(client.fetch(first["Path"].str()).body, raw_movie);
    close(&client, &first, 204);
    call("GET", first["Path"].str(), 404);

    let viewer = client.post("/Users/New", json!({"Name": "second", "Password": password}), 200).json();
    let viewer_id = viewer["Id"].str();
    super::users::policy(&client, viewer_id, json!({"EnableLiveTvAccess": true}), 204);
    let other = server.login("second", &password);
    let shared = open(&client, news_one);
    let path = shared["Path"].str();
    assert_eq!(open(&other, news_one)["LiveStreamId"], shared["LiveStreamId"]);
    close(&other, &shared, 204);
    close(&other, &shared, 404);
    other.call("GET", path, 404);
    assert_eq!(client.fetch(path).body, raw_movie);
    open(&other, news_one);
    super::users::policy(&client, viewer_id, json!({"EnableLiveTvAccess": false}), 204);
    other.call("GET", path, 403);
    close(&client, &shared, 204);
    super::users::policy(&client, viewer_id, json!({"EnableLiveTvAccess": true}), 204);
    open(&other, kids_two);
    other.call("POST", "/Sessions/Logout", 204);
    close(&client, &open(&client, news_one), 204);
    open(&server.login("second", &password), kids_two);
    super::users::policy(&client, viewer_id, json!({"IsDisabled": true}), 204);
    close(&client, &open(&client, news_one), 204);
    super::users::policy(&client, viewer_id, json!({"IsDisabled": false}), 204);
    open(&server.login("second", &password), kids_two);
    let reset = format!("/Users/Password?userId={viewer_id}");
    client.post(reset, json!({"NewPw": secret()}), 204);
    close(&client, &open(&client, news_one), 204);

    // A looping stream repeats the file until a reset cuts the response.
    register(base.with("EnableStreamLooping", true).with("AllowStreamSharing", true));
    let looped = open(&client, news_one);
    assert!(looped["IsInfiniteStream"].truthy() && !looped.has("RunTimeTicks") && !looped.has("Size"));
    let path = looped["Path"].str();
    let mut connection = Connection::open(&server.address, secs(20)).unwrap();
    connection.send("GET", path, &[("X-Emby-Token", client.token())], None).unwrap();
    let (status, headers, mut body) = connection.receive("GET").unwrap();
    assert!(status == 200 && headers.get("Content-Length").is_none());
    let mut start = vec![0; raw_movie.len() + 100];
    body.read_exact(&mut start).unwrap();
    assert!(start.starts_with(&raw_movie) && start[raw_movie.len()..] == raw_movie[..100]);
    // Logging out one viewer must leave the other viewer's response open.
    let second = server.login("viewer", &password);
    assert_eq!(open(&second, news_one)["LiveStreamId"], looped["LiveStreamId"]);
    let mut peer = Connection::open(&server.address, secs(20)).unwrap();
    peer.send("GET", path, &[("X-Emby-Token", second.token())], None).unwrap();
    let (status, _, mut stream) = peer.receive("GET").unwrap();
    assert_eq!(status, 200);
    stream.read_exact(&mut start).unwrap();
    second.call("POST", "/Sessions/Logout", 204);
    // Drain bytes already buffered by TCP, with a bound if the stream keeps looping.
    let limit = 16 * 1024 * 1024;
    // The end of the session and the abort of the live stream race, so the body may be cut short.
    match std::io::copy(&mut stream.take(limit), &mut std::io::sink()) {
        Ok(drained) => assert!(drained < limit, "logged-out viewer kept receiving the loop"),
        Err(error) => assert_eq!(error.kind(), ErrorKind::UnexpectedEof, "{error}"),
    }
    body.read_exact(&mut start).unwrap();

    call("POST", &format!("/LiveTv/Tuners/{host_id}/Reset"), 204);
    let cut = std::io::copy(&mut body, &mut std::io::sink());
    assert!(cut.is_err(), "reset must abort the open response");
    call("GET", path, 404);
    close(&client, &looped, 404);
    call("POST", "/LiveTv/Tuners/unknown/Reset", 404);

    // A full host hands the channel to the next host. Deleting a host ends its streams.
    register(base.clone());
    let other = register(json!({"type": "M3U", "url": ".jelly/LiveTv/second.m3u8", "tunerCount": 0}));
    let other_id = other["Id"].str();
    let (held, overflow) = (open(&client, news_one), open(&client, news_one));
    assert!(held["OpenToken"].str().starts_with(&format!("{host_id}_")));
    assert!(overflow["OpenToken"].str().starts_with(&format!("{other_id}_")));
    assert_eq!(client.fetch(overflow["Path"].str()).body, raw_movie);
    call("DELETE", &format!("{HOSTS}?id={other_id}"), 204);
    call("DELETE", &format!("{HOSTS}?id={other_id}"), 204);
    call("DELETE", HOSTS, 400);
    call("GET", overflow["Path"].str(), 404);
    assert_eq!(client.fetch(held["Path"].str()).body, raw_movie);

    // Only indexed files play. A file removed from the library stops streaming.
    remove(&news);
    client.refresh();
    call("GET", held["Path"].str(), 404);
    close(&client, &held, 204);
    call("POST", &format!("{OPEN}?itemId={news_one}"), 404);
    hard_link(&movie, &news);
    client.refresh();
    let kept = open(&client, news_one);
    server.stop();

    // Older databases stored M3U hosts without a Type field.
    let db = database(directory.join("test.db"));
    db.execute("UPDATE livetv_tuner_hosts SET config=json_remove(config,'$.Type')", []).unwrap();
    drop(db);

    let server = launch.start();
    let client = server.login("viewer", &password);
    let new = client.get("/LiveTv/Tuners/Discover?newDevicesOnly=true");
    assert_eq!(new.only()["Url"], ".jelly/LiveTv/second.m3u8");
    client.call("GET", kept["Path"].str(), 404);
    let again = open(&client, news_one);
    assert!(again["OpenToken"] == kept["OpenToken"] && again["LiveStreamId"] != kept["LiveStreamId"]);
    assert_eq!(client.fetch(again["Path"].str()).body, raw_movie);
    client.call("DELETE", format!("{HOSTS}?id={host_id}"), 204);
    client.call("GET", again["Path"].str(), 404);
    client.call("POST", format!("{OPEN}?itemId={news_one}"), 404);
    server.stop();

    hdhomerun(directory, &password, &lineup, &remote);
    canary.set_nonblocking(true).unwrap();
    let contact = canary.accept().map(|(_, address)| address);
    assert!(contact.is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock), "a tuner used the network");
}

/// Manual registration, XMLTV matching, relay boundaries and cache behavior of a network tuner.
fn hdhomerun<'a>(directory: &Path, password: &str, lineup: &dyn Fn(&str) -> &'a str, remote: &str) {
    let packets = [&[0x47][..], &[0; 187]].concat().repeat(8);
    let listing = Arc::new(Mutex::new(None::<String>));
    let (listed, sent, elsewhere) = (listing.clone(), packets.clone(), remote.to_string());
    let device = Fake::serve(move |request| {
        let redirect = || Reply::status(302).header("Location", &elsewhere);
        match request.target.as_str() {
            "/lineup.json" => listed.lock().unwrap().clone().map_or_else(redirect, |body| Reply::new(200, "", body)),
            "/auto/v7" => Reply::new(200, "", sent.clone()),
            "/auto/v8" => redirect(),
            _ => Reply::status(404),
        }
    });
    let requests = || device.log().into_iter().map(|request| request.target).collect::<Vec<_>>();
    let offer = |body: String| *listing.lock().unwrap() = Some(body);
    let base = device.url("");
    let host = json!({"Type": "HDHomeRun", "Url": base, "ImportFavoritesOnly": true, "TunerCount": 1});
    let play = |client: &Client, channel: &str, status| client.post(OPEN, json!({"ItemId": lineup(channel)}), status);
    let source = |client: &Client, channel: &str| play(client, channel, 200).json()["MediaSource"].clone();
    let start = |launch: Launch| {
        let server = launch.start();
        let client = server.login("viewer", password);
        (server, client)
    };
    let plain = Launch::new(directory, password);
    let both = plain.clone().admin().set("JFRS_TUNER_URLS", "1");

    // A network tuner needs the administrator and the opt-in.
    let (server, client) = start(plain.clone().admin());
    client.post(HOSTS, &host, 400);
    server.stop();
    let (server, client) = start(plain.clone().set("JFRS_TUNER_URLS", "1"));
    client.post(HOSTS, &host, 403);
    server.stop();

    let (server, client) = start(both.clone());
    let types = json!([{"Name": "HD Homerun", "Id": "hdhomerun"}, {"Name": "M3U Tuner", "Id": "m3u"}]);
    assert_eq!(client.get(format!("{HOSTS}/Types")), types);
    for invalid in [
        "https://example.invalid",
        "http://192.0.2.3",
        "http://[2001:db8::1]",
        "http://169.254.169.254",
        "http://localhost",
        &format!("{base}/other"),
        &format!("{base}?a"),
        "file:///tmp/file",
        &base.replace("http://", "http://a:b@"),
    ] {
        client.post(HOSTS, host.with("Url", invalid), 400);
    }
    assert!(requests().is_empty());
    client.post(HOSTS, &host, 502);
    offer(" ".repeat(1024 * 1024 + 1));
    client.post(HOSTS, &host, 400);
    offer("{".into());
    client.post(HOSTS, &host, 400);
    let rows = json!([
        {"GuideNumber": "7", "GuideName": "Kids Feed", "Favorite": 1, "URL": format!("{base}/auto/v7")},
        {"GuideNumber": "8", "GuideName": "News One", "Favorite": false, "URL": format!("{base}/auto/v8")},
        {"GuideNumber": "9", "GuideName": "Movie Max", "Favorite": true, "DRM": 1, "URL": format!("{base}/auto/v9")},
        {"GuideNumber": "10", "GuideName": "Movie Max", "Favorite": true, "URL": remote},
        {"GuideNumber": "11", "GuideName": "Movie Max", "Favorite": true, "URL": "http://127.0.0.2:5004/auto/v11"},
    ]);
    offer(rows.to_string());
    let saved = client.post(HOSTS, &host, 200).json();
    assert!(saved["Type"] == "hdhomerun" && saved["Url"] == format!("{base}/"));
    assert!(saved["ImportFavoritesOnly"].truthy());
    let hits = requests().len();
    play(&client, "Movie Max", 404);
    play(&client, "News One", 404);
    let info = client.get(format!("/Items/{}/PlaybackInfo", lineup("Kids Two")));
    let offered = info["MediaSources"].only();
    assert!(offered["IsInfiniteStream"].truthy());
    let stream = source(&client, "Kids Two");
    assert_eq!(stream["OpenToken"], offered["OpenToken"]);
    assert_eq!(requests().len(), hits);
    assert_eq!(client.fetch(stream["Path"].str()).body, packets);
    let saved = client.post(HOSTS, saved.with("ImportFavoritesOnly", false), 200).json();
    client.call("GET", stream["Path"].str(), 404);
    play(&client, "Movie Max", 404);
    let news = source(&client, "News One");
    client.call("GET", news["Path"].str(), 502);
    play(&client, "Kids Two", 409);
    close(&client, &news, 204);
    assert_eq!(requests()[hits..], ["/auto/v7", "/lineup.json", "/auto/v8"]);
    server.stop();

    let hits = requests().len();
    let (server, client) = start(plain.admin());
    play(&client, "Kids Two", 404);
    assert_eq!(requests().len(), hits);
    server.stop();

    let (_server, client) = start(both);
    assert_eq!(client.get("/System/Configuration/livetv")["TunerHosts"], [&saved]);
    assert_eq!(client.fetch(source(&client, "Kids Two")["Path"].str()).body, packets);
    client.call("DELETE", format!("{HOSTS}?id={}", saved["Id"].str()), 204);
    play(&client, "Kids Two", 404);
}
