//! TV hierarchy, episode playback, next up, artwork access, preferences and the title index.

use std::path::Path;
use std::process::Command;

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use crate::harness::media::{decode, fixture, link, make, poster};
use crate::harness::*;
use crate::json;

/// A library's picture is a red backdrop, darkened, with the library's name in the middle.
fn library_card(image: &[u8]) {
    let (width, height, rgb) = decode(image);
    assert_eq!((width, height), (960, 540));
    assert!((121..150).contains(&rgb[0]) && rgb[1] < 20 && rgb[2] < 20, "{:?}", &rgb[..3]);
    let white = rgb.chunks(3).enumerate().filter(|(_, pixel)| pixel.iter().all(|channel| *channel > 230));
    let (mut left, mut right, mut top, mut bottom) = (width, 0, height, 0);
    for (index, _) in white {
        let (x, y) = (index % width, index / width);
        (left, right, top, bottom) = (left.min(x), right.max(x), top.min(y), bottom.max(y));
    }
    assert!((left + right).abs_diff(width) < 20 && right - left > 400, "{left} {right}");
    assert!((top + bottom).abs_diff(height) < 60 && (61..130).contains(&(bottom - top)), "{top} {bottom}");
}

fn normalize(text: &str) -> String {
    let plain = text.to_lowercase().nfd().filter(|char| !is_combining_mark(*char)).collect::<String>();
    let words = plain.replace(|char: char| !char.is_alphanumeric(), " ");
    words.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Compares paginated searches with a scan of every title.
fn search(client: &Client, tv: &str) {
    // A bare non-recursive /Items lists the root folder's views, as in Jellyfin 12.4.
    for filters in [
        "&recursive=true",
        "&includeItemTypes=Movie&includeItemTypes=Episode",
        &format!("&parentId={tv}&recursive=true&mediaTypes=Video&sortOrder=Descending"),
    ] {
        let catalog = client.get(format!("/Items?limit=500{filters}"));
        for term in [
            "a",
            "il",
            "piL",
            "lot",
            "100%",
            "%_",
            "_\"A",
            "\"",
            "\" OR *",
            "éù.",
            "ÉÙ.",
            "星の海",
            "***",
            "sea",
            "film",
            "a+b",
        ] {
            let key = normalize(term);
            let mut matching: Vec<_> = catalog
                .items()
                .iter()
                .map(|item| (normalize(item["Name"].str()), item["Id"].str()))
                .filter(|(name, _)| name.contains(&key))
                .collect();
            matching.sort_by_key(|(name, _)| !name.starts_with(&key));
            let matching: Vec<_> = matching.into_iter().map(|(_, id)| id).collect();
            for offset in [0, 1] {
                let pairs = [("searchTerm", term), ("startIndex", &offset.to_string()), ("limit", "2")];
                let page = client.get(format!("/Items?{}{filters}", query(pairs)));
                assert_eq!(page["TotalRecordCount"], matching.len(), "{term} {filters}");
                let expected: Vec<_> = matching.iter().skip(offset).take(2).copied().collect();
                assert_eq!(Json::from(page["Items"].col("Id")), expected, "{term} {filters}");
            }
        }
    }
}

/// An item carries the optional fields a request names and no others, in Jellyfin 12.4's forms.
fn item_fields(client: &Client, show: &Json, season: &Json, episodes: &Json) {
    let item =
        |row: &Json, query: &str| client.get(format!("/Items?ids={}{query}", row["Id"].str()))["Items"].only().clone();
    let added = |asked: &Json, plain: &Json| -> Vec<String> {
        asked.obj().keys().filter(|key| !plain.has(key)).cloned().collect()
    };
    let (first, second) = (&episodes[0], &episodes[1]);
    let counts = client.fetch("/Items/Counts");
    assert_eq!(counts.header("Content-Type"), Some("application/json; charset=utf-8"));
    let optional = [
        "CanDelete",
        "CanDownload",
        "EnableMediaSourceDisplay",
        "LocalTrailerCount",
        "PlayAccess",
        "SpecialFeatureCount",
        "Tags",
        "Taglines",
        "People",
        "Studios",
    ];
    let detail = client.get(format!("/Items/{}", first["Id"].str()));
    let pilot = item(first, "");
    let unasked = ["ParentId", "Etag", "Width", "LockData", "LockedFields", "DateCreated"];
    assert!(optional.iter().chain(&unasked).all(|key| !pilot.has(key)), "{pilot}");
    for name in optional {
        let asked = item(first, &format!("&fields={name}"));
        assert_eq!(asked[name], detail[name], "{name}");
        assert_eq!(added(&asked, &pilot), [name]);
    }
    let settings = item(first, "&fields=Settings");
    assert!(settings["LockData"] == false && settings["LockedFields"] == json!([]), "{settings}");
    let created = item(show, "&fields=DateCreated")["DateCreated"].clone();
    let exact = regex::Regex::new(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{7}Z$").unwrap();
    assert!(exact.is_match(created.str()), "{created}");
    // The keys of a season and an episode are the series' key and their numbers.
    let series_key = dashed(show["Id"].str());
    assert_eq!(item(show, "")["UserData"]["Key"], series_key);
    assert_eq!(item(season, "")["UserData"]["Key"], format!("{series_key}001"));
    for row in episodes.iter() {
        assert_eq!(row["UserData"]["Key"], format!("{series_key}001{:03}", row["IndexNumber"].int()));
    }
    // Artwork comes from the season and the series, as far as the request wants images.
    let row = item(second, "");
    assert!(row["ParentBackdropItemId"] == show["Id"] && row["ParentPrimaryImageItemId"] == season["Id"], "{row}");
    assert_eq!(row["ParentBackdropImageTags"], show["BackdropImageTags"]);
    let hashes = row["ImageBlurHashes"]["Backdrop"].obj();
    let tags = show["BackdropImageTags"].arr();
    assert!(hashes.len() == tags.len() && tags.iter().all(|tag| hashes.contains_key(tag.str())), "{row}");
    for query in ["&enableImageTypes=Primary", "&imageTypeLimit=0", "&enableImages=false"] {
        let bare = item(second, query);
        assert!(!bare.has("ParentBackdropItemId") && !bare.has("BackdropImageTags"), "{query} {bare}");
    }
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, _) = fixture(&media);
    let series = media.join("The Pilots (2026)");
    let season = series.join("Season 01");
    let episode =
        |number: u32, title: &str| link(&movie, season.join(format!("The Pilots - S01E{number:02} - {title}.mp4")));
    let paths = [
        episode(10, "The Pilot Returns"),
        episode(2, "Second Pilot"),
        episode(1, "Pilot"),
        link(&movie, series.join("S00E01 - Behind the scenes.mp4")),
    ];
    let pilot_name = stem(&paths[2]);
    let punctuation = link(&movie, media.join("100%_\"A éù.Z 星の海 a+b.mp4"));
    let art = series.join("poster.png");
    let image = poster(&art);
    let backdrop = series.join("backdrop.PNG");
    make("-f lavfi -i color=red:s=160x90 -frames:v 1 -threads 1", &backdrop);
    write(season.join("poster.png"), &image);
    write(season.join(format!("{pilot_name}-thumb.png")), &image);
    let password = secret();

    let server = Launch::new(directory, &password).set("JFRS_MIN_RESUME_SECONDS", "0").start();
    let client = server.login("viewer", &password);
    let guest = server.anonymous();
    let get = |path: &str| client.get(path);
    let views = get("/UserViews");
    let view = views["Items"].find("CollectionType", "tvshows");
    let tv = view["Id"].str();
    let page = get(&format!("/Items?parentId={tv}&fields=Path&fields=MediaSourceCount"));
    assert!(!page["Items"].only().has("PrimaryImageAspectRatio"), "Jellyfin sends it only on request");
    let show = get(&format!("/Items?parentId={tv}&fields=PrimaryImageAspectRatio"))["Items"].only().clone();
    let show_id = show["Id"].str();
    assert_eq!(show["Type"], "Series");
    assert!((show["PrimaryImageAspectRatio"].float() - 2.0 / 3.0).abs() < 0.001);
    assert!(show["BackdropImageTags"].iter().all(|tag| *tag != view["ImageTags"]["Primary"]));
    assert!((view["PrimaryImageAspectRatio"].float() - 16.0 / 9.0).abs() < 0.001);
    library_card(&client.fetch(format!("/Items/{tv}/Images/Primary")).body);
    assert_eq!(&client.fetch(format!("/Items/{tv}/Images/Primary?maxWidth=480&format=Webp")).body[8..12], b"WEBP");
    assert_eq!(get(&format!("/Items/{show_id}"))["ChildCount"], 2);
    assert_eq!(get("/Items/Counts")["EpisodeCount"], 4);
    assert_eq!(get("/Items/Counts")["MovieCount"], 2);
    assert_eq!(get("/Search/Hints?searchTerm=Pilot&includeItemTypes=Series")["SearchHints"][0]["ItemId"], show_id);
    search(&client, tv);

    let seasons = get(&format!("/Shows/{show_id}/Seasons"));
    assert_eq!(seasons["Items"].col("IndexNumber"), [0, 1].map(Json::from));
    let season_id = seasons["Items"][1]["Id"].str();
    let episodes = get(&format!("/Shows/{show_id}/Episodes?seasonId={season_id}"))["Items"].clone();
    assert_eq!(episodes.col("IndexNumber"), [1, 2, 10].map(Json::from));
    assert_eq!(get(&format!("/Shows/{show_id}/Episodes?season=1&limit=1&startIndex=1"))["Items"], episodes.arr()[1..2]);
    item_fields(&client, &show, &seasons["Items"][1], &episodes);
    let (pilot, second) = (episodes[0]["Id"].str(), episodes[1]["Id"].str());
    let detail = get(&format!("/Items/{pilot}"));
    // Jellyfin 12.4 ends every library ancestor chain at the user's root folder.
    let root = get("/Items/Root");
    let ancestors = get(&format!("/Items/{pilot}/Ancestors"));
    assert_eq!(Json::from(ancestors.col("Id")), [season_id, show_id, tv, root["Id"].str()]);
    assert!(detail["SeriesId"] == show_id && detail["SeasonId"] == season_id);
    assert!(detail["Name"] == pilot_name && detail["MediaStreams"][0]["Codec"] == "h264");
    assert_eq!(detail["SeriesPrimaryImageTag"], show["ImageTags"]["Primary"]);
    assert!(detail["ParentBackdropItemId"] == show_id && detail["ImageTags"]["Primary"].truthy());
    assert_eq!(client.fetch(format!("/Videos/{pilot}/stream")).body, read(&movie));
    client.call("GET", format!("/Items/{show_id}/PlaybackInfo"), 400);
    assert_eq!(get(&format!("/Items/{season_id}/Images"))[0]["ImageTag"], seasons["Items"][1]["ImageTags"]["Primary"]);

    // Jellyfin serves artwork and original files without credentials. Native players need it.
    let url = format!("/Items/{show_id}/Images/Primary");
    assert_eq!(guest.fetch(&url).body, image);
    let browser = guest.post("/Users/AuthenticateByName", json!({"Username": "viewer", "Pw": password}), 200);
    let cookie = browser.header("set-cookie").unwrap().split(';').next().unwrap();
    assert_eq!(guest.request("GET", &url).header("Cookie", cookie).expect(200).body, image);
    guest.request("GET", format!("/Items/{show_id}")).header("Cookie", cookie).expect(401);
    assert_eq!(guest.fetch(format!("/Videos/{pilot}/stream?static=true")).body, read(&movie));
    guest.call("GET", format!("/Videos/{pilot}/stream.ts?static=false"), 403);
    guest.call("GET", format!("/Items/{pilot}/Download"), 401);
    let browser = server.client(browser.json()["AccessToken"].str());
    browser.call("POST", "/Sessions/Logout", 204);
    assert_eq!(browser.fetch(&url).body, image);
    guest.call("GET", format!("/Items/{show_id}/Images?api_key={}", client.token()), 200);
    let reply = guest.fetch(format!("{url}?api_key={}", client.token()));
    assert!(reply.body == image && reply.header("Content-Type") == Some("image/png"));
    assert_eq!(client.fetch(format!("/Items/{show_id}/Images/Backdrop/0")).body, read(&backdrop));
    assert_eq!(detail["ImageTags"]["Thumb"], detail["ImageTags"]["Primary"]);
    assert_eq!(client.fetch(format!("/Items/{pilot}/Images/Thumb")).body, image);
    assert!(client.call("HEAD", format!("/Items/{show_id}/Images/Backdrop/0"), 200).body.is_empty());
    assert!(client.call("HEAD", &url, 200).body.is_empty());
    client.request("GET", &url).header("If-None-Match", reply.header("ETag").unwrap()).expect(304);
    client.call("GET", format!("{url}/1"), 404);

    let preferences = "/DisplayPreferences/usersettings?client=emby";
    client.post(preferences, json!({"CustomPrefs": {"theme": "dark"}}), 204);
    sdk(&server.address, &password, "tv");
    client.call("POST", format!("/UserPlayedItems/{pilot}"), 200);
    assert_eq!(get("/Shows/NextUp")["Items"][0]["Id"], second);
    client.post("/Sessions/Playing/Progress", json!({"ItemId": second, "PositionTicks": 20_000_000}), 204);
    remove(&art);
    client.refresh();
    client.call("GET", &url, 404);
    assert!(!get(&format!("/Items/{show_id}"))["ImageTags"].has("Primary"));
    server.stop();

    // Simulate an index that took an unusual episode name for a movie. The watched state survives.
    let db = database(directory.join("test.db"));
    db.execute("UPDATE settings SET value='legacy' WHERE key='artwork'", []).unwrap();
    db.execute(
        "UPDATE entries SET kind='Movie', series_id=NULL, season_number=NULL, episode_number=NULL,
        parent_id='7a0c5a42c34541b1b27f3dc265cad5f5' WHERE id=?",
        [pilot],
    )
    .unwrap();
    drop(db);

    let server = Launch::new(directory, &password).set("JFRS_PUBLIC_MEDIA", "0").start();
    let client = server.client(client.token());
    let thumb = format!("/Items/{pilot}/Images/Thumb");
    assert_eq!(server.anonymous().fetch(&thumb).body, image);
    assert_eq!(server.client("wrong").fetch(&thumb).body, image);
    server.anonymous().call("GET", format!("/Videos/{pilot}/stream?static=true"), 401);
    let get = |path: &str| client.get(path);
    let moved = get(&format!("/Items/{pilot}"));
    assert!(moved["Type"] == "Episode" && moved["SeasonId"] == season_id && moved["IndexNumber"] == 1, "{moved}");
    assert!(moved["Name"] == pilot_name && get("/Items/Counts")["MovieCount"] == 2);
    assert_eq!(get(preferences)["CustomPrefs"]["theme"], "dark");
    assert_eq!(get("/UserItems/Resume")["Items"][0]["Id"], second);
    for filter in ["mediaTypes=Video", "includeItemTypes=Movie,Episode"] {
        let resumed = get(&format!("/UserItems/Resume?{filter}"));
        assert_eq!(resumed["Items"].only()["Id"], second, "{filter}");
    }
    // A show with one episode seen and one left can be resumed as a whole.
    for (kind, owner) in [("Season", season_id), ("Series", show_id)] {
        let resumed = get(&format!("/UserItems/Resume?includeItemTypes={kind}"));
        assert_eq!(resumed["Items"].only()["Id"], owner, "{kind}");
    }
    assert_eq!(get(&format!("/Items/{pilot}"))["UserData"]["Played"], true);
    paths.iter().for_each(remove);
    rename(&punctuation, media.join("Replacement.mp4"));
    client.refresh();
    assert!(get("/Items?searchTerm=pilot").items().is_empty());
    assert!(get("/Items?searchTerm=100%25").items().is_empty());
    assert_eq!(get("/Items?searchTerm=placement")["TotalRecordCount"], 1);
    assert_eq!(get("/UserViews")["TotalRecordCount"], 2);
    assert!(get("/UserItems/Resume").items().is_empty());
    client.call("GET", format!("/Items/{season_id}"), 404);
}

/// Drives the server with the official TypeScript SDK when `$JFRS_SDK_CHECK` is set.
pub fn sdk(address: &str, password: &str, library: &str) {
    if std::env::var_os("JFRS_SDK_CHECK").is_some_and(|flag| !flag.is_empty()) {
        let script = repository().join("tests/sdk.mjs");
        crate::harness::run(Command::new("node").arg(script).args([address, library]).env("JFRS_PASSWORD", password));
    }
}
