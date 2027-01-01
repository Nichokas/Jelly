//! Library access, parental controls and account permissions, by the rules of Jellyfin 12.4.
//!
//! `compare` replays the same fixture and policy changes on Jellyfin and checks every answer.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::ExitCode;

use uuid::Uuid;

use crate::harness::media::{ffmpeg, make};
use crate::harness::upstream::{self, Jellyfin};
use crate::harness::*;
use crate::json;

/// Name, rating and tags. A title with neither gets no NFO.
type Title = (&'static str, Option<&'static str>, &'static [&'static str]);

const MOVIES: [Title; 8] = [
    ("Cartoon", Some("G"), &["family"]),
    ("Thriller", Some("R"), &[]),
    ("Plain", None, &[]),
    ("Weird", Some("Weird"), &[]),
    ("Gory", Some("PG"), &["gore"]),
    ("Teen", Some("PG-13"), &[]),
    ("Prefixed", Some("US-PG-13"), &[]),
    ("Seven", Some("TV-Y7-FV"), &[]),
];
const SHOWS: [Title; 3] =
    [("Grown Up", Some("TV-MA"), &["adult"]), ("Little", Some("TV-Y"), &["family"]), ("Bare", None, &[])];
const EVERYTHING: &str =
    "/Items?recursive=true&includeItemTypes=Movie,Series,Season,Episode,Audio,MusicAlbum,MusicArtist";
const ALL: [&str; 23] = [
    "Album",
    "Band",
    "Bare",
    "Bare S01E01",
    "Bare S01E02",
    "Bare/Season 1",
    "Cartoon",
    "Gory",
    "Grown Up",
    "Grown Up S01E01",
    "Grown Up S01E02",
    "Grown Up/Season 1",
    "Little",
    "Little S01E01",
    "Little S01E02",
    "Little/Season 1",
    "Plain",
    "Prefixed",
    "Seven",
    "Song",
    "Teen",
    "Thriller",
    "Weird",
];
const ADULT: [&str; 4] = ["Grown Up", "Grown Up S01E01", "Grown Up S01E02", "Grown Up/Season 1"];
/// Lookups of a hidden item, which must all answer 404.
const HIDDEN: [&str; 7] = [
    "/Items/{item}",
    "/Users/{user}/Items/{item}",
    "/Items/{item}/Similar",
    "/Items/{item}/Ancestors",
    "/Items/{item}/ThemeMedia",
    "/UserItems/{item}/UserData",
    "/Items/{item}/PlaybackInfo?userId={user}",
];

/// The policy fields of an ordinary account without any restriction.
pub fn open() -> Json {
    json!({"MaxParentalRating": null, "MaxParentalSubRating": null, "BlockUnratedItems": [], "BlockedTags": [],
        "AllowedTags": [], "IsAdministrator": false, "EnableAllFolders": true, "EnabledFolders": [],
        "EnableMediaPlayback": true, "EnableLiveTvAccess": true, "EnableCollectionManagement": false,
        "EnableContentDeletion": false, "EnableSubtitleManagement": false, "SyncPlayAccess": "CreateAndJoinGroups",
        "LoginAttemptsBeforeLockout": -1, "IsDisabled": false})
}

/// Observed on Jellyfin 12.4.0. An item without a rating takes its season's, then its series'
/// rating, and its tags add to theirs. Unknown rating names count as unrated, and administrators
/// are not exempt.
fn expected() -> Json {
    let without = |hidden: &[&str]| -> Vec<&str> { ALL.into_iter().filter(|name| !hidden.contains(name)).collect() };
    let without_adult = |hidden: &[&str]| without(&[&ADULT, hidden].concat());
    let rating_10 = without_adult(&["Thriller", "Teen", "Prefixed", "Little S01E02"]);
    json!({
        "open": ALL.to_vec(),
        "rating 10": rating_10,
        "rating 13": without_adult(&["Thriller", "Little S01E02"]),
        "rating 7": without_adult(&["Thriller", "Teen", "Prefixed", "Little S01E02", "Gory", "Seven"]),
        "rating 7.1": without_adult(&["Thriller", "Teen", "Prefixed", "Little S01E02", "Gory"]),
        "unrated movies": without(&["Plain", "Weird"]),
        "unrated series": without(&["Bare", "Bare S01E01", "Bare/Season 1"]),
        "unrated music": without(&["Album", "Band", "Song"]),
        "rating 10 unrated all": ["Bare S01E02", "Cartoon", "Gory", "Little", "Little S01E01", "Little/Season 1",
                                  "Seven"],
        "blocked gore": without(&["Gory"]),
        "blocked FAMILY": without(&["Cartoon", "Little", "Little S01E01", "Little S01E02", "Little/Season 1"]),
        "blocked adult": without(&ADULT),
        "allowed family": ["Cartoon", "Little", "Little S01E01", "Little S01E02", "Little/Season 1"],
        "allowed and blocked family": [],
        "admin rating 10": rating_10,
        "folders movies": ["Cartoon", "Gory", "Plain", "Prefixed", "Seven", "Teen", "Thriller", "Weird"],
        "folders none": [],
        "hidden status": HIDDEN.map(|_| 404),
        "hidden writes": [404, 404],
        "hidden series": [404, 404, 404],
        "hidden episode": 404,
        "shown status": 200,
        "resume": [],
        "leaks": [[], []],
        "music hidden": [404, [], []],
        "next up": [],
        "hints": [[], [], ["Cartoon"]],
        "counts": {"MovieCount": 5, "SeriesCount": 2, "EpisodeCount": 3, "SongCount": 1},
        "tv episodes": ["Bare S01E01", "Bare S01E02", "Little S01E01"],
        "views": ["Movies"],
        "folder status": [404, 404],
        "folder view": [200, 404],
        "folder artists": [],
        "folder playlists": [200, ["Mine"], true, true],
        "stored folders": true,
        "play access": "None",
        "live tv off": 403,
        "live tv on": 200,
        "collections off": 403,
        "collections on": 200,
        "delete off": 401,
        "delete on": 401,
        "syncplay None": [403, 403],
        "syncplay JoinGroups": [200, 403],
        "syncplay CreateAndJoinGroups": [200, 200],
        "lockout stored": 3,
        "lockout": [[true, true], false, true],
        "unlocked": true,
    })
}

fn label(item: &Json) -> String {
    let name = item["Name"].str();
    if item["Type"] == "Episode" {
        let (season, episode) = (item["ParentIndexNumber"].int(), item["IndexNumber"].int());
        return format!("{} S{season:02}E{episode:02}", item["SeriesName"].str());
    }
    if item["Type"] == "Season" {
        return format!("{}/{name}", item["SeriesName"].str());
    }
    name.into()
}

fn nfo(path: &Path, root: &str, fields: &[(&str, &str)]) {
    let body: String = fields.iter().map(|(key, value)| format!("<{key}>{value}</{key}>")).collect();
    write(path, format!("<?xml version=\"1.0\"?><{root}>{body}</{root}>"));
}

fn title_nfo(path: &Path, root: &str, (name, rating, tags): Title) {
    if rating.is_some() || !tags.is_empty() {
        let mut fields = vec![("title", name)];
        fields.extend(rating.map(|rating| ("mpaa", rating)));
        fields.extend(tags.iter().map(|tag| ("tag", *tag)));
        nfo(path, root, &fields);
    }
}

fn fixture(media: &Path) {
    mkdir(media);
    let source = media.with_file_name("source.mp4");
    make(
        "-f lavfi -i testsrc2=s=160x90:r=12 -f lavfi -i sine=frequency=440 -t 3 -c:v libx264 -c:a aac \
         -pix_fmt yuv420p -shortest",
        &source,
    );
    for title in MOVIES {
        let folder = mkdir(media.join("movies").join(title.0));
        hard_link(&source, folder.join(format!("{}.mp4", title.0)));
        title_nfo(&folder.join(format!("{}.nfo", title.0)), "movie", title);
    }
    for title in SHOWS {
        let series = media.join("shows").join(title.0);
        let season = mkdir(series.join("Season 01"));
        for number in [1, 2] {
            hard_link(&source, season.join(format!("{} S01E{number:02}.mp4", title.0)));
        }
        title_nfo(&series.join("tvshow.nfo"), "tvshow", title);
    }
    // An episode's own rating wins over its series' rating.
    for (series, title, rating) in [("Little", "Scary", "TV-14"), ("Bare", "Kiddy", "TV-Y")] {
        nfo(
            &media.join(format!("shows/{series}/Season 01/{series} S01E02.nfo")),
            "episodedetails",
            &[("title", title), ("mpaa", rating), ("season", "1"), ("episode", "2")],
        );
    }
    let album = mkdir(media.join("music/Band/Album"));
    let tags = ["title=Song", "artist=Band", "album=Album", "album_artist=Band"];
    crate::harness::run(
        ffmpeg()
            .args(["-f", "lavfi", "-i", "sine=frequency=440", "-t", "2"])
            .args(tags.iter().flat_map(|tag| ["-metadata", tag]))
            .arg(album.join("Song.flac")),
    );
    remove(source);
}

/// Raw access to one server. Calls answer the status and the body, or null when it is not JSON,
/// and never check either.
struct Api {
    address: String,
    admin: String,
    password: String,
}

impl Api {
    fn call(&self, token: Option<&str>, method: &str, path: &str, data: Option<Json>) -> (u16, Json) {
        let mut authorization = format!(
            r#"MediaBrowser Client="Access", Device="Check", DeviceId="{:08x}", Version="1.0""#,
            rand::random::<u32>()
        );
        if let Some(token) = token {
            authorization += &format!(r#", Token="{token}""#);
        }
        let client = Client::new(&self.address, None);
        let mut request = client
            .request(method, path)
            .header("Accept", "application/json")
            .header("Authorization", authorization)
            .timeout(secs(60));
        if let Some(data) = data {
            request = request.json(data);
        }
        let reply = request.send().unwrap_or_else(|error| panic!("{method} {path}: {error}"));
        (reply.status, Json::parse(&reply.body).unwrap_or_default())
    }

    fn get(&self, token: &str, path: &str) -> (u16, Json) {
        self.call(Some(token), "GET", path, None)
    }

    fn status(&self, token: &str, method: &str, path: &str) -> u16 {
        self.call(Some(token), method, path, None).0
    }

    fn login(&self, name: &str, password: &str) -> (u16, Json) {
        let data = json!({"Username": name, "Pw": password});
        self.call(None, "POST", "/Users/AuthenticateByName", Some(data))
    }

    fn token(&self, name: &str) -> String {
        self.login(name, &self.password).1["AccessToken"].str().into()
    }

    fn user(&self, id: &str) -> Json {
        self.get(&self.admin, &format!("/Users/{id}")).1
    }

    /// Lifts every restriction, sets `changes` and answers the stored policy.
    fn policy(&self, id: &str, changes: Json) -> Json {
        let policy = self.user(id)["Policy"].merged(open()).merged(&changes);
        let path = format!("/Users/{id}/Policy");
        let (status, _) = self.call(Some(&self.admin), "POST", &path, Some(policy));
        assert_eq!(status, 204, "{changes}");
        self.user(id)["Policy"].clone()
    }

    /// The labels of every item an administrator sees, with their ids.
    fn everything(&self) -> Json {
        let rows = self.get(&self.admin, EVERYTHING).1;
        let entry = |row: &Json| (label(row), row["Id"].clone());
        Json::Obj(rows.items().iter().map(entry).collect())
    }
}

/// Replays every policy change and answers what the restricted account sees.
fn scenario(api: &Api) -> Json {
    let account = json!({"Name": "kid", "Password": api.password});
    let (status, kid) = api.call(Some(&api.admin), "POST", "/Users/New", Some(account));
    assert_eq!(status, 200);
    let kid = kid["Id"].str();
    let policy = |changes: Json| api.policy(kid, changes);
    let token = api.token("kid");
    let get = |path: &str| api.get(&token, path);
    let status = |method: &str, path: &str| api.status(&token, method, path);
    let names = |path: &str| -> Json {
        let (status, body) = get(path);
        if status != 200 {
            return status.into();
        }
        let rows = match &body {
            Json::Obj(map) => map.get("Items").unwrap_or_else(|| &body["SearchHints"]),
            rows => rows,
        };
        let mut labels: Vec<_> = rows.iter().map(label).collect();
        labels.sort();
        labels.into()
    };

    let everything = api.everything();
    let item = |name: &str| everything[name].str();
    let folders = api.get(&api.admin, "/UserViews").1;
    let view = |name: &str| folders["Items"].find("Name", name)["Id"].str();
    let movies = view("Movies");
    let mut answers = json!({"open": names(EVERYTHING)});
    // History recorded before any restriction, to look for leaks afterwards.
    for (name, data) in [
        ("Thriller", json!({"PlaybackPositionTicks": 10_000_000, "LastPlayedDate": "2026-01-01T00:00:00Z"})),
        ("Grown Up S01E01", json!({"Played": true, "LastPlayedDate": "2026-01-02T00:00:00Z"})),
    ] {
        let path = format!("/UserItems/{}/UserData", item(name));
        assert_eq!(api.call(Some(&token), "POST", &path, Some(data)).0, 200);
    }
    for (key, changes) in [
        ("rating 10", json!({"MaxParentalRating": 10})),
        ("rating 13", json!({"MaxParentalRating": 13})),
        ("rating 7", json!({"MaxParentalRating": 7, "MaxParentalSubRating": 0})),
        ("rating 7.1", json!({"MaxParentalRating": 7, "MaxParentalSubRating": 1})),
        ("unrated movies", json!({"BlockUnratedItems": ["Movie"]})),
        ("unrated series", json!({"BlockUnratedItems": ["Series"]})),
        ("unrated music", json!({"BlockUnratedItems": ["Music"]})),
        ("rating 10 unrated all", json!({"MaxParentalRating": 10, "BlockUnratedItems": ["Movie", "Series", "Music"]})),
        ("blocked gore", json!({"BlockedTags": ["gore"]})),
        ("blocked FAMILY", json!({"BlockedTags": ["FAMILY"]})),
        ("blocked adult", json!({"BlockedTags": ["adult"]})),
        ("allowed family", json!({"AllowedTags": ["family"]})),
        ("allowed and blocked family", json!({"AllowedTags": ["family"], "BlockedTags": ["family"]})),
        ("admin rating 10", json!({"MaxParentalRating": 10, "IsAdministrator": true})),
        ("folders movies", json!({"EnableAllFolders": false, "EnabledFolders": [movies]})),
        ("folders none", json!({"EnableAllFolders": false, "EnabledFolders": []})),
    ] {
        policy(changes);
        answers.set(key, names(EVERYTHING));
    }

    // Every listing and lookup under one rating limit.
    policy(json!({"MaxParentalRating": 10}));
    let (hidden, shown) = (item("Thriller"), item("Cartoon"));
    let lookup = |path: &str| status("GET", &path.replace("{item}", hidden).replace("{user}", kid));
    answers.set("hidden status", HIDDEN.map(lookup));
    answers.set(
        "hidden writes",
        ["UserFavoriteItems", "UserPlayedItems"].map(|kind| status("POST", &format!("/{kind}/{hidden}"))),
    );
    let series = item("Grown Up");
    answers.set(
        "hidden series",
        [format!("/Shows/{series}/Episodes"), format!("/Shows/{series}/Seasons"), format!("/Items/{series}")]
            .map(|path| status("GET", &path)),
    );
    let item_status = |id: &str| status("GET", &format!("/Items/{id}"));
    answers.set("hidden episode", item_status(item("Grown Up S01E01")));
    answers.set("shown status", item_status(shown));
    answers.set("resume", names("/UserItems/Resume"));
    answers.set("next up", names("/Shows/NextUp"));
    let rated = [&ADULT[..], &["Thriller", "Teen", "Prefixed", "Little S01E02"]].concat();
    let leaks = |path: &str| -> Json {
        let found: BTreeSet<_> = names(path).iter().map(|name| name.str().to_string()).collect();
        found.into_iter().filter(|name| rated.contains(&name.as_str())).collect::<Vec<_>>().into()
    };
    answers.set(
        "leaks",
        [leaks("/Items/Latest?limit=100&groupItems=false"), leaks(&format!("/Items/{shown}/Similar?limit=100"))],
    );
    answers
        .set("hints", ["Thriller", "Grown", "Cartoon"].map(|term| names(&format!("/Search/Hints?searchTerm={term}"))));
    let counts = get("/Items/Counts").1;
    answers.set("counts", counts.pick(&["MovieCount", "SeriesCount", "EpisodeCount", "SongCount"]));
    answers.set(
        "tv episodes",
        names(&format!("/Items?recursive=true&includeItemTypes=Episode&parentId={}", view("TV Shows"))),
    );

    policy(json!({"BlockUnratedItems": ["Music"]}));
    let mix = status("GET", &format!("/Items/{}/InstantMix", item("Song")));
    answers.set("music hidden", json!([mix, names("/Artists"), names("/Search/Hints?searchTerm=Band")]));

    // Folder access: views, lookups and the stored id format.
    policy(json!({"EnableAllFolders": false, "EnabledFolders": [movies],
        "BlockedChannels": null, "BlockedMediaFolders": null}));
    answers.set("views", names("/UserViews"));
    answers.set("folder status", ["Song", "Bare S01E01"].map(|name| item_status(item(name))));
    answers.set("folder view", ["Movies", "Music"].map(|name| item_status(view(name))));
    answers.set("folder artists", names("/Artists"));
    // Folder limits never apply to playlists.
    let playlist = json!({"Name": "Mine", "Ids": [item("Cartoon")], "UserId": kid});
    let (created, playlist) = api.call(Some(&token), "POST", "/Playlists", Some(playlist));
    let listed = |path: &str| names(path).iter().any(|name| *name == "Playlists");
    answers.set(
        "folder playlists",
        json!([
            created,
            names("/Items?recursive=true&includeItemTypes=Playlist"),
            listed("/UserViews"),
            listed("/Items")
        ]),
    );
    status("DELETE", &format!("/Items/{}", playlist["Id"].str()));
    let id = Uuid::parse_str(movies).unwrap();
    let dashed = id.hyphenated().to_string().to_uppercase();
    let stored = policy(json!({"EnableAllFolders": false, "EnabledFolders": [dashed]}));
    answers.set("stored folders", stored["EnabledFolders"] == [id.simple().to_string()]);

    // Permissions.
    policy(json!({"EnableMediaPlayback": false}));
    answers.set("play access", &get(&format!("/Items/{shown}")).1["PlayAccess"]);
    policy(json!({"EnableLiveTvAccess": false}));
    answers.set("live tv off", status("GET", "/LiveTv/Channels"));
    policy(json!({}));
    answers.set("live tv on", status("GET", "/LiveTv/Channels"));
    let collection = format!("/Collections?name=Kid&ids={shown}");
    answers.set("collections off", status("POST", &collection));
    policy(json!({"EnableCollectionManagement": true}));
    let (created, collection) = api.call(Some(&token), "POST", &collection, None);
    answers.set("collections on", created);
    let collection = format!("/Items/{}", collection["Id"].str());
    policy(json!({}));
    answers.set("delete off", status("DELETE", &collection));
    policy(json!({"EnableContentDeletion": true}));
    answers.set("delete on", status("DELETE", &collection));
    for access in ["None", "JoinGroups", "CreateAndJoinGroups"] {
        policy(json!({"SyncPlayAccess": access}));
        let group = Some(json!({"GroupName": "g"}));
        answers.set(
            &format!("syncplay {access}"),
            [status("GET", "/SyncPlay/List"), api.call(Some(&token), "POST", "/SyncPlay/New", group).0],
        );
        status("POST", "/SyncPlay/Leave");
    }
    let stored = policy(json!({"LoginAttemptsBeforeLockout": 0}));
    answers.set("lockout stored", &stored["LoginAttemptsBeforeLockout"]);
    policy(json!({"LoginAttemptsBeforeLockout": 2}));
    let refused = [(); 2].map(|()| matches!(api.login("kid", "wrong").0, 401 | 403));
    let locked_in = api.login("kid", &api.password).0 == 200;
    answers.set("lockout", json!([refused, locked_in, api.user(kid)["Policy"]["IsDisabled"]]));
    policy(json!({"LoginAttemptsBeforeLockout": -1}));
    answers.set("unlocked", api.login("kid", &api.password).0 == 200);
    answers
}

fn verify(answers: &Json) {
    for (key, expected) in expected().obj() {
        assert_eq!(answers[key], *expected, "{key}");
    }
}

pub fn run(directory: &Path) {
    fixture(&directory.join("media"));
    let password = secret();
    let launch = Launch::new(directory, &password).admin();
    let start = || {
        let server = launch.start();
        let api = Api {
            address: server.address.clone(),
            admin: server.login("viewer", &password).token().into(),
            password: password.clone(),
        };
        (server, api)
    };

    let (server, api) = start();
    verify(&scenario(&api));
    let kid = api.token("kid");
    let user = api.get(&kid, "/Users/Me").1;
    let policy = |changes: Json| api.policy(user["Id"].str(), changes);
    let everything = api.everything();
    let (thriller, cartoon) = (everything["Thriller"].str(), everything["Cartoon"].str());
    // Jelly also withholds the files of hidden items, which Jellyfin 12.4 still streams.
    policy(json!({"MaxParentalRating": 10}));
    for path in [
        format!("/Videos/{thriller}/stream?static=true"),
        format!("/Items/{thriller}/Download"),
        format!("/Items/{thriller}/Images/Primary"),
        format!("/MediaSegments/{thriller}"),
    ] {
        assert_eq!(api.get(&kid, &path).0, 404, "{path}");
    }
    // An escaped ID names the same item.
    let escaped = format!("%{:02x}{}", thriller.as_bytes()[0], &thriller[1..]);
    for path in [
        format!("/Videos/{escaped}/master.m3u8?mediaSourceId={thriller}"),
        format!("/Videos/{escaped}/main.m3u8"),
        format!("/Videos/{escaped}/hls1/main/0.ts"),
        format!("/Users/{}/Items/{escaped}/SpecialFeatures", user["Id"].str()),
    ] {
        let status = api.get(&kid, &path).0;
        assert!(matches!(status, 400 | 404), "{path}: {status}");
    }
    let stream = format!("/Videos/{cartoon}/stream?static=true");
    assert_eq!(api.get(&kid, &stream).0, 200);
    policy(json!({"EnableMediaPlayback": false}));
    let playback = format!("/Items/{cartoon}/PlaybackInfo");
    let (status, info) = api.call(Some(&kid), "POST", &playback, Some(json!({})));
    assert!(status == 200 && info["ErrorCode"] == "NotAllowed" && !info["MediaSources"].truthy(), "{info}");
    assert_eq!(api.get(&kid, &stream).0, 403);
    policy(json!({"BlockedTags": ["family"]}));
    server.stop();

    // Restrictions survive a restart.
    let (_server, api) = start();
    let kid = api.token("kid");
    assert_eq!(api.get(&kid, "/Users/Me").1["Policy"]["BlockedTags"], ["family"]);
    assert_eq!(api.get(&kid, &format!("/Items/{cartoon}")).0, 404);
    edited_titles(&directory.join("edited"));
}

/// An edit of a rating or a tag counts from the next request on, also when it is the first of its
/// kind on the server, and both before and after the server has collected query statistics.
fn edited_titles(directory: &Path) {
    fixture(&directory.join("media"));
    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let admin = server.login("viewer", &password);
    let account = admin.post("/Users/New", json!({"Name":"kid","Password":password}), 200).json();
    let kid = server.login("kid", &password);
    let titles = admin.get(EVERYTHING);
    let film = format!("/Items/{}", titles["Items"].find("Name", "Seven")["Id"].str());
    let films = "/Items?recursive=true&includeItemTypes=Movie";
    let latest = "/Items/Latest?includeItemTypes=Movie&limit=50";
    for statistics in [false, true] {
        if statistics {
            let task = "/ScheduledTasks/31de9ce83b9223d338c77b1a635e144b";
            admin.call("POST", task.replace("Tasks/", "Tasks/Running/"), 204);
            wait_until(secs(30), "the statistics", || admin.get(task).has("LastExecutionResult"));
        }
        for (limits, edit) in [
            (json!({"MaxParentalRating":10}), json!({"CustomRating":"R"})),
            (json!({"MaxParentalRating":10}), json!({"OfficialRating":"R"})),
            (json!({"BlockUnratedItems":["Movie"]}), json!({"CustomRating":"Odd"})),
            (json!({"BlockedTags":["new"]}), json!({"Tags":["new"]})),
        ] {
            let policy = account["Policy"].merged(open()).merged(limits);
            admin.post(format!("/Users/{}/Policy", account["Id"].str()), policy, 204);
            // An edit without a field keeps its value, so clearing the rating takes an empty one.
            let before = admin.get(&film).with("CustomRating", "");
            let shown = |shown: bool| {
                kid.call("GET", &film, if shown { 200 } else { 404 });
                for rows in [&kid.get(films)["Items"], &kid.get(latest)] {
                    assert_eq!(rows.iter().any(|row| row["Name"] == "Seven"), shown, "{edit}");
                }
            };
            shown(true);
            admin.post(&film, before.merged(edit.clone()), 204);
            shown(false);
            admin.post(&film, before, 204);
            shown(true);
        }
    }
}

fn upstream_answers(binary: &Path, directory: &Path) -> Json {
    let media = directory.join("media");
    fixture(&media);
    let server = Jellyfin::start(binary, &directory.join("jf"));
    let password = secret();
    let api = Api {
        address: server.address.clone(),
        admin: upstream::complete_wizard(&server.address, "viewer", &password),
        password,
    };
    for (name, kind, folder, types) in [
        ("Movies", "movies", "movies", &["Movie"][..]),
        ("TV Shows", "tvshows", "shows", &["Series", "Season", "Episode"]),
        ("Music", "music", "music", &["Audio", "MusicAlbum", "MusicArtist"]),
    ] {
        let path = media.join(folder).canonicalize().unwrap();
        let library = query([
            ("name", name),
            ("collectionType", kind),
            ("refreshLibrary", "false"),
            ("paths", path.to_str().unwrap()),
        ]);
        let types: Vec<_> =
            types.iter().map(|kind| json!({"Type": kind, "MetadataFetchers": [], "ImageFetchers": []})).collect();
        let options = json!({"LibraryOptions": {"EnableInternetProviders": false, "TypeOptions": types}});
        let path = format!("/Library/VirtualFolders?{library}");
        assert_eq!(api.call(Some(&api.admin), "POST", &path, Some(options)).0, 204);
    }
    api.status(&api.admin, "POST", "/Library/Refresh");
    wait_until(secs(180), "Jellyfin's scan", || {
        let page = api.get(&api.admin, EVERYTHING).1;
        // Jellyfin lists an episode before it has read its numbers.
        let numbered = |row: &Json| ["ParentIndexNumber", "IndexNumber"].iter().all(|key| row.has(key));
        if !page.items().iter().all(|row| row["Type"] != "Episode" || numbered(row)) {
            return false;
        }
        let mut labels: Vec<_> = page.items().iter().map(label).collect();
        labels.sort();
        labels == ALL
    });
    pause(3000);
    scenario(&api)
}

pub fn compare(_arguments: Vec<String>) -> ExitCode {
    if let Some(binary) = upstream::binary() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let theirs = upstream_answers(&binary, directory.path());
        let expected = expected();
        for (key, answer) in expected.obj() {
            if theirs[key] != *answer {
                println!("UPSTREAM {key}: {}, expected {answer}", theirs[key]);
            }
        }
        verify(&theirs);
        println!("Jellyfin 12.4 gave all {} expected answers", expected.len());
    }
    let directory = tempfile::tempdir().expect("a temporary directory");
    run(directory.path());
    println!("Jelly gave the expected answers");
    ExitCode::SUCCESS
}

pub fn visibility(directory: &Path) {
    let media = directory.join("media");
    fixture(&media);
    let film = media.join("movies/Plain/Plain.mp4");
    hard_link(&film, film.with_file_name("Plain-trailer.mp4"));
    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let login = sign_in(&server.address, "viewer", &password);
    let admin = server.client(login["AccessToken"].str());
    let session = login["SessionInfo"]["Id"].str();
    let account = admin.post("/Users/New", json!({"Name":"kid","Password":password}), 200).json();
    let id = account["Id"].str();
    let policy = |changes: Json| {
        admin.post(format!("/Users/{id}/Policy"), account["Policy"].merged(open()).merged(changes), 204);
    };
    policy(json!({"MaxParentalRating":10,"BlockUnratedItems":["Trailer"]}));
    let kid = server.login("kid", &password);
    let titles = admin.get(EVERYTHING);
    let item = |name: &str| titles.items().iter().find(|row| label(row) == name).unwrap()["Id"].str();
    let (film, other) = (item("Plain"), item("Thriller"));
    let (show, season) = (item("Little"), item("Little/Season 1"));
    assert_eq!(kid.get(format!("/Items/{season}"))["ChildCount"], 1);
    assert_eq!(kid.get(format!("/Items/Latest?parentId={show}")).only()["Type"], "Series");
    let episodes = |season: &str| format!("/Shows/{show}/Episodes?seasonId={season}");
    assert_eq!(kid.get(episodes(season))["TotalRecordCount"], 1);
    kid.call("GET", episodes(item("Grown Up/Season 1")), 404);
    let detail = format!("/Items/{film}");
    assert_eq!(admin.get(&detail)["LocalTrailerCount"], 1);
    assert_eq!(kid.get(&detail)["LocalTrailerCount"], 0);

    let list = admin.post("/Playlists", json!({"Name":"Family","Ids":[film,other,film]}), 200).json();
    let list = list["Id"].str();
    admin.post(format!("/Playlists/{list}/Users/{id}"), json!({"CanEdit":false}), 204);
    let header = kid.get(format!("/Playlists/{list}"));
    assert_eq!(header["ItemIds"], [film, film]);
    assert_eq!(header["Shares"], json!([]));
    let summary = kid.get(format!("/Items/{list}"));
    assert_eq!(summary["ChildCount"], 2);
    assert_eq!(summary["RunTimeTicks"].int(), 2 * kid.get(&detail)["RunTimeTicks"].int());

    let lists = kid.get("/Items?includeItemTypes=Playlist&fields=ChildCount");
    assert_eq!(lists["Items"].only()["ChildCount"], 2);
    admin.post("/Playlists", json!({"Name":"Another","Ids":[film,other],"IsPublic":true}), 200);
    let related = kid.get(format!("/Items/{list}/Similar?fields=ChildCount"));
    assert_eq!(related["Items"].only()["ChildCount"], 1);

    let create = |name: &str, ids: &str| admin.call("POST", format!("/Collections?name={name}&ids={ids}"), 200).json();
    let set = create("Both", &format!("{film},{other}"));
    let hidden = create("Another", other);
    let empty = admin.call("POST", "/Collections?name=Empty", 200).json();
    let catalog = "/Items?includeItemTypes=BoxSet&recursive=true";
    assert_eq!(admin.get(catalog)["TotalRecordCount"], 3);
    assert_eq!(admin.get("/Items/Counts")["BoxSetCount"], 3);
    assert_eq!(kid.get(catalog)["Items"].col("Id"), [set["Id"].str()]);
    assert_eq!(kid.get("/Items/Counts")["BoxSetCount"], 1);
    assert_eq!(kid.get(format!("/Items/{}", set["Id"].str()))["ChildCount"], 1);
    for collection in [&hidden, &empty] {
        let path = format!("/Items/{}", collection["Id"].str());
        admin.call("GET", &path, 200);
        kid.call("GET", &path, 404);
        kid.call("GET", format!("{path}/Similar"), 404);
    }
    let similar = format!("/Items/{}/Similar", set["Id"].str());
    assert_eq!(admin.get(&similar)["TotalRecordCount"], 1);
    assert_eq!(kid.get(&similar)["TotalRecordCount"], 0);
    let views = admin.get("/UserViews");
    let folder = views["Items"].sole("CollectionType", "boxsets")["Id"].str();
    policy(json!({"EnableAllFolders":false,"EnabledFolders":[folder]}));
    let listed = kid.get(format!("/Items?parentId={folder}"))["TotalRecordCount"].int();
    assert_eq!(listed, 0);
    assert_eq!(kid.get("/UserViews")["Items"].sole("CollectionType", "boxsets")["ChildCount"], listed);
    assert_eq!(kid.get("/Items/Counts")["BoxSetCount"], listed);

    policy(json!({"MaxParentalRating":10}));
    admin.call("POST", format!("/Sessions/{session}/User/{id}"), 204);
    let alternate = item("Teen");
    admin.call("POST", format!("/Videos/MergeVersions?ids={film},{alternate}"), 204);
    for title in [film, other] {
        admin.post("/Sessions/Playing/Stopped", json!({"ItemId":title}), 204);
    }
    admin.call("DELETE", format!("/Videos/{film}/AlternateSources"), 204);
    policy(json!({}));
    assert_eq!(admin.get(format!("/Items/{alternate}"))["UserData"]["Played"], true);
    assert_eq!(kid.get(format!("/Items/{alternate}"))["UserData"]["Played"], false);
    assert_eq!(kid.get(&detail)["UserData"]["Played"], true);
    assert_eq!(kid.get(format!("/Items/{other}"))["UserData"]["Played"], false);
}
