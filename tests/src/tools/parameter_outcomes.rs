//! Checks on the diff-params fixture what a comparison of single answers cannot: random
//! suggestions, favorites, sign-in from a TV, task and dashboard settings, and provider results.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;

use super::diff_params::provision;
use super::diff_params::servers::{self, ORIGINS, POSTER, Pair, Server};
use crate::harness::*;
use crate::json;

/// Compare stateful outcomes with Jellyfin 12.4.
#[derive(Parser)]
#[command(name = "parameter-outcomes")]
struct Options {
    /// The scratch directory of diff-params, with its Jelly build
    #[arg(long, default_value = servers::SCRATCH)]
    scratch: PathBuf,
}

const CONFIGURATION: &str = "/System/Configuration";
const FOLDERS: &str = "/Library/VirtualFolders";

/// The same request to both servers.
#[track_caller]
fn both(servers: &Pair, path: &str) -> [Json; 2] {
    servers.each_ref().map(|server| server.get(path))
}

#[track_caller]
fn same(servers: &Pair, path: &str) -> Json {
    let [expected, actual] = both(servers, path);
    assert_eq!(expected, actual, "{path}");
    expected
}

fn quick_connect(servers: &Pair) {
    for server in servers {
        assert_eq!(server.get("/QuickConnect/Enabled"), true);
        assert_eq!(server.get(CONFIGURATION)["QuickConnectAvailable"], true);
        let tv = |method: &str, path: &str, data: Option<Json>| {
            server.request_as("diff-tv", "", method, path, data.as_ref()).unwrap()
        };
        let state = |secret: &str| tv("GET", &format!("/QuickConnect/Connect?secret={}", quote(secret)), None);
        for secret in ["000000", "invalid-secret"] {
            let denied = state(secret);
            assert!(denied.status == 404 && denied.json() == "Unknown secret", "{}", server.name);
        }
        let created = tv("POST", "/QuickConnect/Initiate", None);
        assert_eq!(created.status, 200, "{}", server.name);
        let pending = created.json();
        let (code, secret) = (pending["Code"].str(), pending["Secret"].str());
        assert!(pending["Authenticated"] == false && code.len() == 6);
        let waiting = state(secret).json();
        assert!(waiting["Code"] == code && waiting["Authenticated"] == false);
        let approved = server.expect(200, "POST", &format!("/QuickConnect/Authorize?code={code}"), None);
        assert_eq!(approved.json(), true);
        let ready = state(secret).json();
        assert!(ready["Authenticated"] == true && !ready.has("AccessToken"));
        let session = tv("POST", "/Users/AuthenticateWithQuickConnect", Some(json!({"Secret": secret})));
        assert_eq!(session.status, 200);
        let session = session.json();
        assert_eq!(session["User"]["Id"], server.tokens["user"]);
        assert!(session["AccessToken"].truthy() && session["AccessToken"] != server.token);
        assert_eq!(server.get("/Users/Me")["Id"], server.tokens["user"]);
    }
}

fn entity_favorites(servers: &Pair) {
    let counts = "/Items/Counts?isFavorite=true";
    let baseline = same(servers, counts);
    let counted = ["Series", "Season", "MusicArtist", "MusicAlbum", "Playlist", "BoxSet"];
    for kind in counted.into_iter().chain(["MusicGenre", "Genre", "Studio", "Person"]) {
        let results = servers.each_ref().map(|server| {
            let context = format!("{} {kind}", server.name);
            let list = format!("/Items?recursive=true&includeItemTypes={kind}");
            let favorites = format!("{list}&isFavorite=true");
            let ids = |path: &str| server.get(path)["Items"].col("Id");
            let item = server.get(&list)["Items"][0]["Id"].clone();
            let id = item.str();
            let path = format!("/UserFavoriteItems/{id}");
            assert!(server.expect(200, "POST", &path, None).json()["IsFavorite"].truthy(), "{context}");
            assert!(server.get(&format!("/UserItems/{id}/UserData"))["IsFavorite"].truthy(), "{context}");
            assert!(server.get(&format!("/Items/{id}"))["UserData"]["IsFavorite"].truthy(), "{context}");
            assert_eq!(ids(&favorites), [id], "{context}");
            if ["Genre", "Studio", "Person"].contains(&kind) {
                assert_eq!(ids(&format!("/{kind}s?isFavorite=true")), [id], "{context}");
            }
            let result = server.get(counts);
            assert!(!server.expect(200, "DELETE", &path, None).json()["IsFavorite"].truthy(), "{context}");
            if kind == "Person" {
                assert_eq!(ids("/Persons?isFavorite=false"), [id], "{context}");
            }
            assert_eq!(server.get(counts), baseline, "{context}");
            assert!(server.get(&favorites).items().is_empty(), "{context}");
            result
        });
        assert_eq!(results[0], results[1], "{kind}");
        let added = counted.contains(&kind) as i64;
        assert_eq!(results[0]["ItemCount"].int(), baseline["ItemCount"].int() + added, "{kind}: {}", results[0]);
    }
    println!("PASS: ten entity types in favorite lists, details and counts");
}

/// Fields whose values must match, not only their presence.
const PLAIN: [&str; 22] = [
    "ChildCount",
    "RecursiveItemCount",
    "MovieCount",
    "SeriesCount",
    "EpisodeCount",
    "SongCount",
    "AlbumCount",
    "RunTimeTicks",
    "CumulativeRunTimeTicks",
    "SortName",
    "LocationType",
    "MediaType",
    "IsFolder",
    "CanDelete",
    "CanDownload",
    "PlayAccess",
    "OfficialRating",
    "ProductionYear",
    "DisplayOrder",
    "Genres",
    "IndexNumber",
    "ParentIndexNumber",
];

/// Every field path in an answer. Maps keyed by image or provider name count as one field.
fn fields_of(value: &Json, path: &str, found: &mut BTreeSet<String>) {
    match value {
        Json::Obj(map) => {
            for (key, child) in map {
                found.insert(format!("{path}{key}"));
                if !["ImageTags", "ImageBlurHashes", "ProviderIds", "Trickplay"].contains(&key.as_str()) {
                    fields_of(child, &format!("{path}{key}."), found);
                }
            }
        }
        Json::Arr(values) => values.iter().for_each(|child| fields_of(child, &format!("{path}[]."), found)),
        _ => {}
    }
}

/// Compares the detail page of every kind of item, and suggestions with their full fields.
fn details(servers: &Pair) {
    let pages = servers.each_ref().map(|server| {
        let mut rows = BTreeMap::new();
        for path in ["/Items/Suggestions", "/UserViews", "/Years"] {
            for item in server.get(path).items() {
                let key = (item["Type"].str().to_string(), item["Name"].str().to_string());
                rows.entry(key).or_insert_with(|| item.clone());
            }
        }
        rows
    });
    assert!(pages[0].keys().eq(pages[1].keys()), "{:?} {:?}", pages[0].keys(), pages[1].keys());
    let mut problems = Vec::new();
    for (key, item) in &pages[0] {
        let listed = [item, &pages[1][key]];
        let opened = [0, 1].map(|index| servers[index].get(&format!("/Items/{}", listed[index]["Id"].str())));
        // Jellyfin asks TMDb for people on its own, so their links depend on the network.
        // It also drops a collection's last addition date when a refresh finishes.
        let varies = match key.0.as_str() {
            "Person" => Some("ExternalUrls"),
            "BoxSet" => Some("DateLastMediaAdded"),
            _ => None,
        };
        // Scanned items and their groups are read-only, including folders, albums and artists.
        let media = matches!(
            key.0.as_str(),
            "Audio"
                | "Episode"
                | "Folder"
                | "Movie"
                | "MusicAlbum"
                | "MusicArtist"
                | "Season"
                | "Series"
                | "Trailer"
                | "Video"
        );
        for (view, items) in [("list", listed), ("detail", opened.each_ref())] {
            let [a, b] = items.map(|item| {
                let mut found = BTreeSet::new();
                fields_of(item, "", &mut found);
                found
            });
            let steady = |field: &&String| varies.is_none_or(|name| !field.contains(name));
            let missing: Vec<_> = a.symmetric_difference(&b).filter(steady).collect();
            let [a, b] = items;
            let values: Vec<_> = PLAIN
                .iter()
                .map(|&field| {
                    let expected = if media && field == "CanDelete" { Some(&Json::Bool(false)) } else { a.get(field) };
                    (field, expected, b.get(field))
                })
                .filter(|(_, a, b)| a.unwrap_or(&Json::Null) != b.unwrap_or(&Json::Null))
                .collect();
            // Whole seconds, because the servers send different fractions.
            let dates = items
                .map(|item| item.get("PremiereDate").map(|date| date.to_string().chars().take(20).collect::<String>()));
            if !missing.is_empty() || !values.is_empty() || dates[0] != dates[1] {
                problems.push(format!("{view} {key:?} {missing:?} {values:?} {dates:?}"));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    let types: BTreeSet<_> = pages[0].keys().map(|(kind, _)| kind).collect();
    println!("PASS: fields, counts and sort names of {} items of {} types", pages[0].len(), types.len());
}

/// Compares latest media per library and page size, including how many new items a card counts.
fn latest(servers: &Pair) {
    for scope in ["", "movies_view", "tv_view", "music_view", "series", "season", "album"] {
        for limit in ["", "0", "1", "2", "3", "4", "5", "6", "7"] {
            let rows = servers.each_ref().map(|server| {
                let mut options = Vec::new();
                if !limit.is_empty() {
                    options.push(("limit", limit));
                }
                if !scope.is_empty() {
                    options.push(("parentId", &server.tokens[scope]));
                }
                let row = |item: &Json| (item["Type"].clone(), item["Name"].clone(), item.get("ChildCount").cloned());
                server.get(&format!("/Items/Latest?{}", query(options))).iter().map(row).collect::<Vec<_>>()
            });
            assert_eq!(rows[0], rows[1], "{scope:?} {limit:?}");
        }
    }
    println!("PASS: latest media in seven scopes and nine page sizes");
}

/// Opening a watched video and immediately backing out must not reorder history.
fn brief_replay(servers: &Pair) {
    for server in servers {
        let movie = &server.tokens["movie"];
        let played = format!("/UserPlayedItems/{movie}");
        let date = "2025-01-02T12:00:00";
        let marked = server.expect(200, "POST", &format!("{played}?datePlayed={}", quote(&format!("{date}Z"))), None);
        let marked = marked.json()["LastPlayedDate"].clone();
        assert!(marked.str().starts_with(date), "{marked}");
        let event = json!({"ItemId": movie, "MediaSourceId": movie, "PositionTicks": 0, "PlayMethod": "DirectPlay"});
        for suffix in ["", "/Progress", "/Stopped"] {
            server.expect(204, "POST", &format!("/Sessions/Playing{suffix}"), Some(&event));
            let state = server.get(&format!("/UserItems/{movie}/UserData"));
            assert!(state["Played"].truthy() && state["LastPlayedDate"] == marked, "{} {suffix} {state}", server.name);
        }
        server.expect(200, "DELETE", &played, None);
    }
    println!("PASS: opening and immediately closing a watched video preserves its history date");
}

fn tasks(servers: &Pair) {
    let fields = ["Key", "Id", "Category", "Name", "Triggers", "Description", "IsHidden"];
    let [expected, actual] = both(servers, "/ScheduledTasks");
    assert_eq!(expected.len(), 20);
    assert_eq!(actual.col("Key"), expected.col("Key"));
    for (expected, actual) in expected.iter().zip(&actual) {
        assert_eq!(actual.pick(&fields), expected.pick(&fields));
    }
    for field in ["isEnabled", "isHidden"] {
        for flag in ["true", "false"] {
            let [expected, actual] = both(servers, &format!("/ScheduledTasks?{field}={flag}"));
            assert_eq!(actual.col("Key"), expected.col("Key"), "{field}={flag}");
        }
    }
    println!("PASS: all 20 task definitions, order and filters");
}

fn socket_authorization(servers: &Pair) {
    for server in servers {
        let initial = server.get(CONFIGURATION);
        for enabled in [false, true] {
            let form = initial.with("EnableLegacyAuthorization", enabled);
            server.expect(204, "POST", CONFIGURATION, Some(&form));
            assert_eq!(server.get(CONFIGURATION)["EnableLegacyAuthorization"], enabled);
            for key in ["api_key", "ApiKey", "apiKey"] {
                let socket = Socket::open(&server.address, &format!("/socket?{key}={}", server.token), &[]);
                let expected = if key == "api_key" && !enabled { 403 } else { 101 };
                assert_eq!(socket.status, expected, "{} {enabled} {key}", server.name);
            }
        }
        server.expect(204, "POST", CONFIGURATION, Some(&initial));
    }
    println!("PASS: strict and legacy WebSocket authorization on both servers");
}

fn dashboard(servers: &Pair) {
    let fields = [
        "QuickConnectAvailable",
        "DisplaySpecialsWithinSeasons",
        "EnableExternalContentInSuggestions",
        "EnableFolderView",
        "EnableGroupingMoviesIntoCollections",
        "EnableGroupingShowsIntoCollections",
        "RemoteClientBitrateLimit",
        "SlowResponseThresholdMs",
        "EnableSlowResponseWarning",
        "DummyChapterDuration",
        "ChapterImageResolution",
        "LogFileRetentionDays",
    ];
    let forms = both(servers, CONFIGURATION);
    assert_eq!(forms[0].pick(&fields), forms[1].pick(&fields));
    let edits = json!({"DisplaySpecialsWithinSeasons": false, "EnableExternalContentInSuggestions": false,
        "EnableSlowResponseWarning": false, "SlowResponseThresholdMs": 1500, "RemoteClientBitrateLimit": 1500000,
        "DummyChapterDuration": 120, "ChapterImageResolution": "P720"});
    let edited: Vec<_> = edits.obj().keys().map(String::as_str).collect();
    for (server, form) in servers.iter().zip(&forms) {
        server.expect(204, "POST", CONFIGURATION, Some(&form.merged(&edits)));
        assert_eq!(server.get(CONFIGURATION).pick(&edited), edits, "{}", server.name);
        server.expect(204, "POST", CONFIGURATION, Some(form));
    }
}

fn library_options(servers: &Pair) {
    // Collections and playlists live in SQLite in Jelly and use server-managed
    // directories in Jellyfin. Verify every reported path, including the extra two.
    let names = ["Music", "Movies", "TV Shows"];
    let folders = both(servers, FOLDERS);
    let listed = both(servers, "/Library/PhysicalPaths");
    let [reference, candidate] =
        listed.each_ref().map(|paths| paths.iter().map(|path| Path::new(path.str())).collect::<BTreeSet<_>>());
    let expected: BTreeSet<_> = names
        .iter()
        .flat_map(|name| folders[0].find("Name", *name)["Locations"].iter())
        .map(|path| Path::new(path.str()))
        .collect();
    assert!(expected.len() == 3 && candidate == expected && listed[1].len() == 3, "{candidate:?}");
    assert!(expected.is_subset(&reference) && listed[0].len() == 5, "{reference:?}");
    let extra: BTreeSet<_> = reference.difference(&expected).map(|path| path.file_name().unwrap()).collect();
    assert!(extra.into_iter().eq(["collections", "playlists"]));
    servers::copy_library_options(servers);
    let actual = servers[1].get(FOLDERS);
    for name in names {
        let options = |folders: &Json| folders.find("Name", name)["LibraryOptions"].clone();
        let (actual, reference, before) = (options(&actual), options(&folders[0]), options(&folders[1]));
        assert_eq!(actual, reference, "{name}");
        assert_eq!(actual["PathInfos"], before["PathInfos"], "{name}");
    }
}

/// The tracks that seven item and playback requests return, after fetching the subtitle.
fn tracks(server: &Server) -> Vec<Json> {
    let (movie, user) = (&server.tokens["movie"], &server.tokens["user"]);
    let item = format!("/Items/{movie}");
    let playback = format!("{item}/PlaybackInfo");
    let direct =
        json!({"UserId": user, "EnableDirectPlay": true, "EnableDirectStream": true, "EnableTranscoding": false});
    let requests = [
        ("GET", item.clone(), None),
        ("GET", format!("{item}?userId={user}"), None),
        ("GET", playback.clone(), None),
        ("GET", format!("{playback}?userId={user}"), None),
        ("GET", format!("{playback}?userId={}", "f".repeat(32)), None),
        ("POST", playback.clone(), Some(json!({}))),
        ("POST", playback, Some(direct)),
    ];
    let kept = ["Path", "Index", "Type", "Codec", "Language", "IsExternal", "IsDefault", "IsForced", "DisplayTitle"];
    let answers = requests.map(|(method, path, data)| {
        let sources = server.expect(200, method, &path, data.as_ref()).json()["MediaSources"].clone();
        let source = sources.only();
        let streams = &source["MediaStreams"];
        for stream in streams {
            assert!(["DeliveryMethod", "DeliveryUrl", "IsExternalUrl"].iter().all(|key| !stream.has(key)), "{stream}");
        }
        let subtitle = streams.sole("Type", "Subtitle");
        assert!(subtitle["Index"] == 0 && subtitle["IsExternal"].truthy());
        let url = format!("/Videos/{movie}/{}/Subtitles/0/Stream.vtt", source["Id"].str());
        let reply = server.expect(200, "GET", &url, None);
        let text = reply.text();
        assert!(text.contains("00:00:01.000 --> 00:00:02.000") && text.contains("Hello"), "{text}");
        let row = |stream: &Json| kept.map(|key| stream.get(key).cloned().unwrap_or_default());
        streams.iter().map(row).collect::<Vec<_>>().into()
    });
    answers.into()
}

fn posters(servers: &Pair) {
    let compare = |options: &str| {
        let [a, b] = servers
            .each_ref()
            .map(|server| server.get(&format!("/Items/{}/RemoteImages{options}", server.tokens["movie"])));
        assert_eq!(a, b, "{options}");
        a
    };
    for number in ["0", "00", "+0", "1", "2", "4", "5", "12", "13", "-1"] {
        let images = compare(&format!("?type={}", quote(number)));
        let primary = number.parse::<i32>().unwrap() == 0;
        assert_eq!(images["TotalRecordCount"], primary as i32, "{number}");
    }
    for options in
        ["", "?type=Primary", "?startIndex=1", "?limit=2", "?includeAllLanguages=true", "?includeAllLanguages=false"]
    {
        let images = compare(options);
        assert_eq!(images["TotalRecordCount"], 1);
        let expected: &[&str] = if options.contains("startIndex") { &[] } else { &[POSTER] };
        assert_eq!(images["Images"].col("Url"), expected, "{options}");
    }
}

/// How often each item is suggested, by type, name and whether it has user data.
type Pool = BTreeMap<(String, String, bool), usize>;

fn total(pool: &Pool) -> usize {
    pool.values().sum()
}

fn within(page: &Pool, pool: &Pool) -> bool {
    page.iter().all(|(key, count)| pool.get(key).is_some_and(|limit| count <= limit))
}

fn sample(server: &Server, options: &[(&str, &str)]) -> Pool {
    let page = server.get(&format!("/Items/Suggestions?{}", query(options.iter().copied())));
    let items = page.items();
    let ids: BTreeSet<_> = items.iter().map(|item| item["Id"].str()).collect();
    assert_eq!(ids.len(), items.len());
    let start = options.iter().find(|(key, _)| *key == "startIndex").map_or("", |(_, value)| value);
    assert_eq!(page["StartIndex"], if start.is_empty() { 0 } else { start.parse().unwrap() });
    assert_eq!(page["TotalRecordCount"], items.len(), "{} {options:?}", server.name);
    let mut pool = Pool::new();
    for item in items {
        *pool.entry((item["Type"].str().into(), item["Name"].str().into(), item.has("UserData"))).or_default() += 1;
    }
    pool
}

/// `opened` says whether a client has listed the views, which creates the playlists view.
fn suggestions(servers: &Pair, opened: bool) {
    let playlists = ("UserView".to_string(), "Playlists".to_string(), false);
    let mut pool = sample(&servers[0], &[]);
    assert_eq!(pool.contains_key(&playlists), opened);
    let nobody = "f".repeat(32);
    for options in [
        &[][..],
        &[("type", "x")],
        &[("mediaType", "x")],
        &[("enableTotalRecordCount", "true")],
        &[("enableTotalRecordCount", "false")],
        &[("userId", &nobody)],
    ] {
        for server in servers {
            assert_eq!(sample(server, options), pool, "{} {options:?}", server.name);
        }
    }
    for options in [
        &[("type", "13")][..],
        &[("type", "13,999"), ("mediaType", "1")],
        &[("type", "999")],
        &[("type", "Movie"), ("startIndex", ""), ("limit", " ")],
        &[("mediaType", "-1")],
    ] {
        let [a, b] = servers.each_ref().map(|server| sample(server, options));
        assert_eq!(a, b, "{options:?}");
    }
    for (index, server) in servers.iter().enumerate() {
        // The reference can filter an internal folder after sampling. Use movies
        // for exact page lengths and check membership for the unfiltered pool.
        for (option, expected, movies) in [(("limit", "2"), 2, 2), (("startIndex", "1"), total(&pool) - 1, 3)] {
            let page = sample(server, &[option]);
            assert!(within(&page, &pool), "{} {option:?} {page:?}", server.name);
            if index == 0 {
                let most = total(&pool).min(expected + 1);
                assert!((expected.saturating_sub(1)..=most).contains(&total(&page)), "{option:?} {page:?}");
            } else {
                assert_eq!(total(&page), expected, "{option:?}");
            }
            let page = sample(server, &[("type", "Movie"), option]);
            assert!(within(&page, &pool) && total(&page) == movies, "{} {option:?} {page:?}", server.name);
        }
    }
    // Resolving counts materializes the playlist view. Exercise the unopened
    // pool before that request, then compare the side effect on both servers.
    assert_eq!(same(servers, "/Items/Counts")["ItemCount"], 22);
    pool.insert(playlists, 1);
    for server in servers {
        assert_eq!(sample(server, &[]), pool, "{}", server.name);
    }
    let [a, b] = servers.each_ref().map(|server| sample(server, &[("userId", &server.tokens["user"])]));
    assert!(!a.is_empty());
    assert_eq!(a, b);
    for server in servers {
        assert_eq!(sample(server, &[]), pool, "{}", server.name);
    }
}

/// Starts Jelly again with the providers of a default Jellyfin install and an empty library.
fn providers(servers: &mut Pair, root: &Path, jelly: &Path, web: &Path) {
    servers[1].stop();
    let empty = root.join("configured");
    mkdir(empty.join("media"));
    let providers = servers::loopback_providers();
    servers[1] = Server::start_jelly(jelly, &empty, &servers::equal_settings(&providers, web));
    let origins = servers[0].get(CONFIGURATION).with("CorsHosts", ORIGINS);
    servers[0].expect(204, "POST", CONFIGURATION, Some(&origins));
    for configuration in both(servers, CONFIGURATION) {
        assert_eq!(configuration["CorsHosts"], ORIGINS);
    }
    for path in [
        "/LiveTv/TunerHosts/Types",
        "/web/ConfigurationPages",
        "/web/ConfigurationPages?enableInMainMenu=false",
        "/Plugins",
    ] {
        assert!(same(servers, path).truthy(), "{path}");
    }
    let mut forms: Vec<String> = [
        "",
        "?libraryContentType=unknown",
        "?isNewLibrary=true",
        "?isNewLibrary=false",
        "?LIBRARYCONTENTTYPE=+movies+&ISNEWLIBRARY=true",
    ]
    .map(String::from)
    .into();
    for kind in ["movies", "tvshows", "music", "mixed", "playlists"] {
        forms.extend(["true", "false"].map(|flag| format!("?libraryContentType={kind}&isNewLibrary={flag}")));
    }
    for form in &forms {
        assert!(same(servers, &format!("/Libraries/AvailableOptions{form}")).truthy(), "{form}");
    }
    println!("PASS: {} full library option forms with the same providers", forms.len());
    for server in &*servers {
        let storage = server.get("/System/Info/Storage");
        for field in ["CacheFolder", "ImageCacheFolder", "WebFolder"] {
            let folder = &storage[field];
            let known = |key: &str| folder.get(key).is_some_and(Json::truthy);
            assert!(known("DeviceId") && known("StorageType"), "{} {field} {folder}", server.name);
            assert!(folder["FreeSpace"].int() > 0 && folder["UsedSpace"].int() > 0, "{} {field} {folder}", server.name);
        }
    }
    let repositories = json!([{"Name": "Loopback", "Url": providers.url("/manifest.json"), "Enabled": true}]);
    for server in &*servers {
        server.expect(204, "POST", "/Repositories", Some(&repositories));
        assert_eq!(server.get("/Repositories"), repositories, "{}", server.name);
    }
    let packages = both(servers, "/Packages");
    let [expected, actual] = packages.each_ref().map(|packages| packages.sole("name", "Sample"));
    assert_eq!(expected, actual);
    assert!(providers.log().iter().any(|request| request.path() == "/manifest.json"));
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let scratch = Options::parse_from(arguments).scratch.canonicalize().expect("the scratch directory exists");
    let directory = tempfile::tempdir_in(&scratch).unwrap();
    let root = directory.path();
    let upstream = servers::ensure_upstream(&scratch.join("jellyfin"));
    let jelly = servers::build_jelly(&scratch, true);
    media::library(root);
    servers::seed_poster(root);
    let reference = Server::start_upstream(&upstream, root);
    let omdb = servers::loopback_providers();
    let candidate = Server::start_jelly(&jelly, root, &[("JFRS_OMDB_GATEWAY", omdb.address())]);
    let mut servers = [reference, candidate];
    servers.iter_mut().for_each(Server::discover);
    servers::cross_map(&mut servers);
    assert_eq!(same(&servers, "/Items/Counts")["ItemCount"], 18);
    provision(&mut servers);
    let [expected, actual] = servers.each_ref().map(tracks);
    assert_eq!(expected, actual);
    // Jellyfin creates its image-cache directory on the first resize. Until
    // then the storage endpoint can report the path without any disk stats.
    for server in &servers {
        let path = format!("/Items/{}/Images/Primary?width=32&format=Png", server.tokens["movie"]);
        assert!(server.expect(200, "GET", &path, None).body.starts_with(b"\x89PNG"), "{}", server.name);
    }
    tasks(&servers);
    quick_connect(&servers);
    posters(&servers);
    assert!(omdb.log().iter().any(|request| request.query().contains("i=tt1234567")));
    suggestions(&servers, false);
    both(&servers, "/UserViews");
    suggestions(&servers, true);
    details(&servers);
    latest(&servers);
    entity_favorites(&servers);
    brief_replay(&servers);
    socket_authorization(&servers);
    dashboard(&servers);
    library_options(&servers);
    drop(omdb);
    providers(&mut servers, root, &jelly, &upstream.with_file_name("jellyfin-web"));
    println!(
        "PASS: tracks, subtitle delivery, tasks, TV login, posters, suggestions, dashboard, libraries, tuners and plugins"
    );
    ExitCode::SUCCESS
}
