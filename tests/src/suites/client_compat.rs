//! Requests that real Jellyfin clients send, as recorded in findings/clients.md.
//!
//! Each block names the finding it guards. Requests that Jellyfin 12.4 accepts but leaves out of
//! its OpenAPI document (lower-case paths, legacy user routes) go through [`raw`], which skips the
//! contract check.

use std::collections::BTreeSet;
use std::path::Path;

use crate::harness::media::{ffmpeg, fixture, link};
use crate::harness::*;
use crate::json;

const TV: &str = "ec1ead8482a75a4496be39c1a4cbed9f";

fn authorization(token: &str) -> String {
    let token = if token.is_empty() { String::new() } else { format!(r#", Token="{token}""#) };
    format!(r#"MediaBrowser Client="compat", Device="check", DeviceId="compat", Version="1.0"{token}"#)
}

/// The status and the body, or null when the answer is not JSON. An empty token sends none.
fn raw(address: &str, method: &str, path: &str, token: &str) -> (u16, Json) {
    let client = Client::new(address, None);
    let reply = client
        .request(method, path)
        .header("Authorization", authorization(token))
        .send()
        .unwrap_or_else(|error| panic!("{method} {path}: {error}"));
    let is_json = reply.headers.media_type() == "application/json" && !reply.body.is_empty();
    (reply.status, if is_json { reply.json() } else { Json::Null })
}

fn ids(rows: &Json) -> BTreeSet<String> {
    rows.iter().map(|row| row["Id"].str().to_string()).collect()
}

/// Fields the Kotlin SDK requires to decode a sign-in (B1) and a media source (B2).
fn kotlin(client: &Client, film: &Json, password: &str) {
    let get = |path: &str| client.get(path);
    let signed_in = client
        .anonymous()
        .request("POST", "/Users/AuthenticateByName")
        .header(
            "Authorization",
            r#"MediaBrowser Client="Android%20TV", Device="TV", DeviceId="compat-tv", Version="0.19.4""#,
        )
        .json(json!({"Username": "viewer", "Pw": password}))
        .expect(200)
        .json();
    let session = &signed_in["SessionInfo"];
    for key in [
        "HasCustomDeviceName",
        "LastPlaybackCheckIn",
        "SupportsMediaControl",
        "SupportsRemoteControl",
        "PlayState",
        "Capabilities",
        "NowPlayingQueue",
    ] {
        assert!(session.has(key), "{key} {session}");
    }
    assert!(session["DeviceId"] == "compat-tv" && session["UserId"] == signed_in["User"]["Id"]);
    assert_eq!(session["Client"], "Android TV");
    assert_eq!(ids(&get("/Sessions?deviceId=compat-tv")), BTreeSet::from([session["Id"].str().to_string()]));
    for policy in [&signed_in["User"]["Policy"], &get("/Users/Me")["Policy"]] {
        assert!(policy["EnableRemoteControlOfOtherUsers"] == false && policy["RemoteClientBitrateLimit"] == 0);
        for key in
            ["EnableSharedDeviceControl", "EnablePublicSharing", "EnableMediaConversion", "EnableSyncTranscoding"]
        {
            assert!(policy[key].truthy(), "{key}");
        }
        assert_eq!(policy["ForceRemoteSourceTranscoding"], false);
    }

    let playback = format!("/Items/{}/PlaybackInfo", film["Id"].str());
    let played = |container: &str| {
        let profile = json!({"DirectPlayProfiles": [{"Container": container, "Type": "Video"}]});
        client.post(&playback, json!({"DeviceProfile": profile}), 200).json()["MediaSources"][0].clone()
    };
    let (listed, mp4) = (&film["MediaSources"][0], played("mp4"));
    assert_eq!(film["Container"], "mov,mp4,m4a,3gp,3g2,mj2");
    assert_eq!(mp4["Container"], "mp4");
    for unprofiled in [get(&playback), client.post(&playback, json!({}), 200).json()] {
        assert_eq!(unprofiled["MediaSources"].only()["Container"], film["Container"]);
    }
    // Finamp names JSON on a GET without a body.
    let named = client.request("GET", &playback).header("Content-Type", "application/json").expect(200).json();
    assert_eq!(named["MediaSources"][0]["Id"], film["Id"]);
    assert_eq!(played("mp4,mov")["Container"], "mov");
    for source in [listed, &mp4] {
        for key in [
            "ReadAtNativeFramerate",
            "IgnoreDts",
            "IgnoreIndex",
            "GenPtsInput",
            "IsInfiniteStream",
            "RequiresOpening",
            "RequiresClosing",
            "RequiresLooping",
            "HasSegments",
        ] {
            assert_eq!(source[key], false, "{key}");
        }
        assert!(source["SupportsProbing"].truthy() && source["TranscodingSubProtocol"] == "http");
        assert!(source["SupportsDirectPlay"].truthy() && source["SupportsDirectStream"].truthy(), "{source}");
        for stream in &source["MediaStreams"] {
            for key in ["IsOriginal", "IsTextSubtitleStream", "SupportsExternalStream"] {
                assert_eq!(stream[key], false, "{key}");
            }
        }
        let video = source["MediaStreams"].find("Type", "Video");
        assert_eq!(video["BitDepth"], 8, "{video}");
        assert!(video["TimeBase"].str().starts_with("1/") && video["ReferenceFrameRate"] == 12);
        assert!(video["AspectRatio"] == "16:9" && video["NalLengthSize"] == "4");
        assert!(!video.has("Channels") && !video.has("Title"));
    }
}

/// B4, B5, B6, B7 and D3: Kodi and Infuse use lower-case paths, Python's booleans and legacy user routes.
fn legacy_routes(client: &Client, movie: &Path, film: &str, series: &str, user: &str) {
    let get = |path: &str| client.get(path);
    let raw = |method: &str, path: &str| raw(&client.address, method, path, client.token());
    let old = |path: &str| raw("GET", path).1;
    // B4: Kodi probes and validates the server with lower-case paths.
    let (status, info) = self::raw(&client.address, "GET", "/system/info/public", "");
    assert!(status == 200 && info["Id"].truthy(), "{status} {info}");
    assert_eq!(raw("GET", "/system/info").0, 200);
    assert_eq!(self::raw(&client.address, "GET", "/SYSTEM/INFO", "").0, 401);

    // B6: Python requests sends True and False.
    let legacy = format!("/Users/{user}");
    for path in [
        format!(
            "{legacy}/Items?Recursive=True&IsMissing=False&EnableTotalRecordCount=True&EnableImages=True\
             &EnableUserData=True&IncludeItemTypes=Episode"
        ),
        format!("/Shows/{series}/Seasons?IsMissing=False&EnableUserData=True"),
        format!("/Shows/{series}/Episodes?IsMissing=False&EnableImages=False"),
    ] {
        let (status, page) = raw("GET", &path);
        assert!(status == 200 && page["Items"].truthy(), "{path} {status} {page}");
    }
    let episodes = old(&format!("{legacy}/Items?Recursive=TRUE&IncludeItemTypes=Episode"));
    assert_eq!(episodes["TotalRecordCount"], 2);

    // B5, D3: Kodi and Infuse call the legacy user routes Jellyfin 12.4 still serves.
    let (status, views) = raw("GET", &format!("{legacy}/Views"));
    assert_eq!((status, &views), (200, &get("/UserViews")));
    assert_eq!(old(&format!("/users/{user}/views")), views);
    assert_eq!(raw("GET", "/Users/00000000000000000000000000000001/Views").0, 403);
    assert_eq!(old(&format!("{legacy}/GroupingOptions")), get("/UserViews/GroupingOptions"));
    assert_eq!(old(&format!("{legacy}/Items/Root")), get("/Items/Root"));
    // The empty id is the root folder too.
    assert_eq!(old(&format!("{legacy}/Items/{}", "0".repeat(32))), get("/Items/Root"));
    assert_eq!(old(&format!("{legacy}/Items/Latest?limit=5")), get("/Items/Latest?limit=5"));
    // Each request reshuffles the candidates. Compare the complete sets on this small library.
    let suggested = old(&format!("{legacy}/Suggestions"));
    let current = get(&format!("/Items/Suggestions?userId={user}"));
    assert_eq!(suggested["TotalRecordCount"], current["TotalRecordCount"]);
    assert!(current["TotalRecordCount"].int() > 0);
    assert_eq!(ids(&suggested["Items"]), ids(&current["Items"]));
    let (status, marked) = raw("POST", &format!("{legacy}/PlayedItems/{film}"));
    assert!(status == 200 && marked["Played"].truthy(), "{status} {marked}");
    assert!(old(&format!("{legacy}/Items/{film}/UserData"))["Played"].truthy());
    assert_eq!(raw("DELETE", &format!("{legacy}/PlayedItems/{film}")).0, 200);
    assert!(!get(&format!("/UserItems/{film}/UserData"))["Played"].truthy());
    assert!(raw("POST", &format!("{legacy}/FavoriteItems/{film}")).1["IsFavorite"].truthy());
    assert_eq!(old(&format!("{legacy}/Items/Resume")), get("/UserItems/Resume"));

    // B7: Kodi reads Path and Etag without checking for them, and requested lists come back empty, not absent.
    let wanted = "Path,DateCreated,Etag,SortName,ProviderIds,Genres,People,Studios,Tags,Taglines,\
                  ProductionLocations,RemoteTrailers,MediaSources,LocalTrailerCount";
    let page = old(&format!("{legacy}/Items?Ids={film}&Fields={wanted}"));
    let row = page["Items"].only();
    assert_eq!(row["Path"], movie.file_name().unwrap().to_str().unwrap());
    assert_eq!(row["MediaSources"][0]["Path"], row["Path"]);
    assert!(row["DateCreated"].str().ends_with('Z') && row["SortName"] == "film", "{row}");
    assert!(row["Etag"].len() == 32 && row["ProviderIds"] == json!({}) && row["LocalTrailerCount"] == 0);
    for key in ["Genres", "People", "Studios", "Tags", "Taglines", "ProductionLocations", "RemoteTrailers"] {
        assert_eq!(row[key], json!([]), "{key}");
    }
    assert_eq!(old(&format!("{legacy}/Items?Ids={film}&Fields=Etag"))["Items"][0]["Etag"], row["Etag"]);
    assert!(!get(&format!("/Items?ids={film}"))["Items"][0].has("Path"));
}

/// D9: Infuse signs in several times at once with one device id. Only the last session stays.
fn concurrent_sign_ins(client: &Client, password: &str) {
    let guest = client.anonymous();
    let sign_in = || {
        guest
            .request("POST", "/Users/AuthenticateByName")
            .header(
                "Authorization",
                r#"MediaBrowser Client="Infuse", Device="iPhone", DeviceId="infuse-1", Version="8.5""#,
            )
            .json(json!({"Username": "viewer", "Pw": password}))
            .timeout(secs(60))
            .send()
            .unwrap()
    };
    let replies: Vec<_> = std::thread::scope(|scope| {
        let workers = [(); 5].map(|()| scope.spawn(sign_in));
        workers.into_iter().map(|worker| worker.join().unwrap()).collect()
    });
    assert!(replies.iter().all(|reply| reply.status == 200), "{replies:?}");
    let sessions = Json::Arr(replies.iter().map(Response::json).collect());
    assert_eq!(ids(&sessions.col("SessionInfo").into()).len(), 5);
    assert!(sessions.iter().all(|session| session["SessionInfo"]["DeviceId"] == "infuse-1"));
    let works = |session: &&Json| raw(&client.address, "GET", "/Users/Me", session["AccessToken"].str()).0 == 200;
    assert_eq!(sessions.iter().filter(works).count(), 1);
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, audio) = fixture(&media);
    remove(audio);
    let season = media.join("Test Show (2019)/Season 01");
    for (number, title) in [(1, "Pilot"), (2, "Second")] {
        link(&movie, season.join(format!("Test Show - S01E{number:02} - {title}.mp4")));
    }
    let cues = directory.join("cues.srt");
    write(&cues, "1\n00:00:01,000 --> 00:00:02,000\nHello\n");
    crate::harness::run(
        ffmpeg()
            .arg("-i")
            .arg(&movie)
            .arg("-i")
            .arg(&cues)
            .args(["-map", "0", "-map", "1", "-c", "copy", "-c:s", "srt", "-metadata:s:s:0", "language=eng"])
            .arg(media.join("Subtitled (2021).mkv")),
    );
    let password = secret();
    let server = Launch::new(directory, &password).start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    let call = |method: &str, path: String| client.call(method, path, 200);
    let raw = |path: &str| raw(&server.address, "GET", path, client.token());
    let user = get("/Users/Me")["Id"].str().to_string();
    let films = get("/Items?recursive=true&includeItemTypes=Movie&fields=MediaSources");
    let film = &films["Items"][0];
    let shows = get("/Items?recursive=true&includeItemTypes=Series");
    let series = shows["Items"][0]["Id"].str();

    kotlin(&client, film, &password);
    let film = film["Id"].str();
    legacy_routes(&client, &movie, film, series, &user);

    // D1: Kodi and Android TV learn about watched state from UserDataChanged.
    let authorization = authorization(client.token());
    let listen = || Listener::open(&server.address, "/socket", &[("Authorization", &authorization)]);
    let socket = listen();
    assert_eq!(socket.status, 101);
    call("POST", format!("/UserPlayedItems/{film}"));
    let changed =
        wait_for(secs(5), "UserDataChanged", || socket.of_type("UserDataChanged").into_iter().next())["Data"].clone();
    let parent = get(&format!("/Items?ids={film}&fields=ParentId"))["Items"][0]["ParentId"].clone();
    let list = &changed["UserDataList"];
    assert!(changed["UserId"] == user && list[0]["ItemId"] == film, "{changed}");
    assert!(list[0]["Played"].truthy());
    assert!(list[1]["ItemId"] == parent && list[1]["UnplayedItemCount"] == 1, "{changed}");
    call("DELETE", format!("/UserPlayedItems/{film}"));
    // The coalescing check below would count this message if it came late.
    wait_for(secs(5), "the second UserDataChanged", || (socket.of_type("UserDataChanged").len() == 2).then_some(()));
    socket.close();

    // D2: in the default subtitle mode a track that is neither default nor forced stays off,
    // and a device that reads SRT from the container gets it embedded.
    let found = get("/Items?recursive=true&searchTerm=Subtitled");
    let subtitled = found["Items"].only()["Id"].str();
    let profile = json!({"DirectPlayProfiles": [{"Container": "mkv", "Type": "Video"}],
        "SubtitleProfiles": [{"Format": "srt", "Method": "Embed"}, {"Format": "srt", "Method": "External"}]});
    let playback = format!("/Items/{subtitled}/PlaybackInfo");
    let offered = client.post(playback, json!({"DeviceProfile": profile}), 200).json();
    let source = &offered["MediaSources"][0];
    assert!(!source.has("DefaultSubtitleStreamIndex"), "{source}");
    let track = source["MediaStreams"].sole("Type", "Subtitle");
    assert!(track["DeliveryMethod"] == "Embed" && !track.has("DeliveryUrl"), "{track}");

    // D6, D8: series, seasons and library views carry counts, and an empty Music library stays hidden.
    assert_eq!(
        Json::from(get("/UserViews")["Items"].cols(&["Name", "ChildCount"])),
        json!([["Movies", 2], ["TV Shows", 1]])
    );
    let unplayed = |row: &Json| row["UserData"]["UnplayedItemCount"].clone();
    let show = get(&format!("/Items/{series}"));
    assert!(show["RecursiveItemCount"] == 2 && unplayed(&show) == 2, "{show}");
    let episodes = get(&format!("/Shows/{series}/Episodes"));
    let episode = episodes["Items"][0]["Id"].str();
    call("POST", format!("/UserPlayedItems/{episode}"));
    let progress = get(&format!("/UserItems/{series}/UserData"));
    assert!(progress["PlayedPercentage"] == 50 && progress["UnplayedItemCount"] == 1);
    let resumable = get(&format!("/Items?parentId={TV}&recursive=true&filters=IsResumable"));
    let mut kinds = resumable["Items"].col("Type");
    kinds.sort_by_key(Json::to_string);
    assert_eq!(Json::from(kinds), ["Season", "Series"], "{resumable}");
    assert_eq!(unplayed(&get(&format!("/Items/{series}"))), 1);
    assert_eq!(unplayed(&get(&format!("/Shows/{series}/Seasons"))["Items"][0]), 1);
    call("DELETE", format!("/UserPlayedItems/{episode}"));

    // D4: Kodi's media folder list is the user's root folders, until a filter asks for items.
    let root = raw(&format!("/Users/{user}/Items")).1;
    assert_eq!(Json::from(root["Items"].col("Name")), ["Movies", "TV Shows", "Playlists"]);
    let filtered = get("/Items?includeItemTypes=Movie");
    assert!(filtered["Items"].truthy() && filtered["Items"].iter().all(|item| item["Type"] == "Movie"));

    // A root folder carries the requested fields like any other item, and an ID finds it in a list.
    let folder = &root["Items"][0];
    assert!(["ChildCount", "PlayAccess", "ParentId"].iter().all(|key| !folder.has(key)), "{folder}");
    let asked = get("/Items?fields=ChildCount,PlayAccess")["Items"][0].clone();
    assert!(asked["ChildCount"] == 2 && asked["PlayAccess"] == "Full", "{asked}");
    let folder = asked["Id"].str();
    let found = get(&format!("/Items?ids={film},{folder}"));
    assert_eq!(Json::from(found["Items"].col("Id")), [film, folder]);

    // D7: the year moves from the series folder name to ProductionYear, as for movies.
    let show = get(&format!("/Items/{series}"));
    assert!(show["Name"] == "Test Show" && show["ProductionYear"] == 2019, "{show}");
    let detailed = get(&format!("/Shows/{series}/Episodes?fields=Chapters,DisplayPreferencesId"))["Items"][0].clone();
    assert!(detailed["SeriesName"] == "Test Show" && detailed["Name"] == "Test Show - S01E01 - Pilot");
    assert!(detailed["Chapters"] == json!([]) && detailed["DisplayPreferencesId"].truthy());
    assert_eq!(get(&format!("/Items/{subtitled}"))["ProductionYear"], 2021);
    let detail = get(&format!("/Items/{film}"));
    assert!(!detail.has("ProductionYear"));

    // D5: the latest row shows a series once when several of its episodes are new.
    let latest = get(&format!("/Items/Latest?parentId={TV}&groupItems=true"));
    assert_eq!(Json::from(latest.cols(&["Type", "Id"])), json!([["Series", series]]));
    // Jellyfin counts the new episodes only on the home page, not inside a library.
    assert!(!latest[0].has("ChildCount"));
    assert_eq!(get("/Items/Latest").sole("Id", series)["ChildCount"], 2);
    assert_eq!(unplayed(&latest[0]), 2);
    let bare = "groupItems=true&limit=1&enableUserData=false&enableImages=false";
    let cards = get(&format!("/Items/Latest?parentId={TV}&{bare}"));
    let card = cards.only();
    assert!(card["Id"] == series && !card.has("UserData"), "{card}");
    assert!(!card.get("ImageTags").is_some_and(Json::truthy), "{card}");
    assert_eq!(get(&format!("/Items/Latest?parentId={TV}&groupItems=false")).len(), 2);

    concurrent_sign_ins(&client, &password);

    // D10: the Kotlin SDK requires these display preference fields.
    let preferences = "/DisplayPreferences/usersettings?client=emby";
    let shown = get(preferences);
    assert!(shown["PrimaryImageHeight"] == 250 && shown["ScrollDirection"] == "Horizontal", "{shown}");
    assert_eq!(shown["ShowBackdrop"], true);
    assert_eq!(
        shown["CustomPrefs"],
        json!({"chromecastVersion": "stable", "skipForwardLength": "30000", "skipBackLength": "10000",
            "enableNextVideoInfoOverlay": "False", "tvhome": null, "dashboardTheme": null})
    );
    client.post(preferences, json!({"CustomPrefs": {"homesection0": "resume"}, "ShowSidebar": true}), 204);
    client.post(preferences, json!({"CustomPrefs": {"theme": "a".repeat(65536)}}), 413);
    let saved = get(preferences);
    assert!(saved["CustomPrefs"] == json!({"homesection0": "resume"}) && saved["ShowSidebar"] == true);
    assert!(saved["RememberSorting"] == false && saved["PrimaryImageWidth"] == 250);

    database(directory.join("test.db"))
        .execute(
            "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<255)
         INSERT INTO preferences SELECT ?, 'tv', n, '{}' FROM ids",
            [&user],
        )
        .unwrap();
    client.post("/DisplayPreferences/new?client=phone", json!({}), 409);
    client.post(preferences, json!({"ShowSidebar": false}), 204);
    assert_eq!(get(preferences)["ShowSidebar"], false);

    // D1, coalescing: changes within half a second go out as one UserDataChanged with the latest state.
    let socket = listen();
    call("POST", format!("/UserPlayedItems/{film}"));
    call("POST", format!("/UserFavoriteItems/{film}"));
    pause(2000);
    let changed: Vec<_> = socket
        .of_type("UserDataChanged")
        .iter()
        .flat_map(|message| message["Data"]["UserDataList"].arr().clone())
        .filter(|entry| entry["ItemId"] == film)
        .collect();
    socket.close();
    let [entry] = changed.as_slice() else { panic!("expected one change, got {changed:?}") };
    assert!(entry["Played"].truthy() && entry["IsFavorite"].truthy(), "{entry}");
    call("DELETE", format!("/UserPlayedItems/{film}"));
    call("DELETE", format!("/UserFavoriteItems/{film}"));

    // C2, B7: video items carry their frame size, and folders report their directory as Path.
    assert!(detail["Width"] == 160 && detail["Height"] == 90, "{detail}");
    let summary = get(&format!("/Items?ids={film}"));
    assert!(!summary["Items"].only().has("Width") && !summary["Items"][0].has("Height"));
    let folders = raw(&format!("/Users/{user}/Items?IncludeItemTypes=Series,Season&Recursive=true&Fields=Path")).1;
    let season = season.strip_prefix(&media).unwrap();
    assert_eq!(folders["Items"].len(), 2);
    for (kind, path) in [("Series", season.parent().unwrap()), ("Season", season)] {
        assert_eq!(folders["Items"].sole("Type", kind)["Path"], path.to_str().unwrap());
    }

    // Kodi lists items by id and expects them in that order. Jellyfin keeps the order of Ids.
    let ordered = get(&format!("/Items?ids={subtitled},{film}"));
    assert_eq!(Json::from(ordered["Items"].col("Id")), [subtitled, film]);

    // C4: Jellyfin reports the count even when the client turns it off.
    let uncounted = get("/Items?recursive=true&includeItemTypes=Movie&enableTotalRecordCount=false");
    assert_eq!(uncounted["TotalRecordCount"], 2);

    // Tsukimi leaves the value empty when no version or subtitle is chosen. Jellyfin binds an
    // empty query value as an absent one, but still requires the parameters it cannot default.
    let playback = format!(
        "/Items/{film}/PlaybackInfo?StartTimeTicks=0&UserId={user}&AutoOpenLiveStream=true&IsPlayback=false\
         &MediaSourceId=&SubtitleStreamIndex="
    );
    let profile = json!({"DeviceProfile": {"DirectPlayProfiles": [{"Type": "Video"}]}});
    let played = client.post(playback, profile, 200).json();
    let source = played["MediaSources"].only();
    assert!(source["Id"] == film && source["SupportsDirectPlay"].truthy(), "{source}");
    let total = |path: &str| get(path)["TotalRecordCount"].int();
    let everything = total("/Items?recursive=true");
    assert!(everything > 0);
    assert_eq!(total("/Items?recursive=true&userId=&limit=&isPlayed=&minPremiereDate=&fields="), everything);
    assert_eq!(raw("/DisplayPreferences/usersettings?client=").0, 400);
    assert_eq!(raw("/Items?enableTotalRecordCount=").0, 400);
}
