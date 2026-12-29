//! Imports an official Jellyfin 12.4 server into Jelly and compares what its clients see.
//!
//! The test sets up accounts, permissions, watch history, artwork and an API key through the Jellyfin
//! API. It imports them once beside the running server and again after it stops. Every comparison then
//! uses the tokens Jellyfin issued.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use base64::Engine;
use clap::Parser;

use crate::harness::media::make;
use crate::harness::upstream::{self, wait_healthy};
use crate::harness::*;
use crate::json;

mod art;
mod groups;
mod plugins;

const POLICY: &[&str] = &[
    "IsAdministrator",
    "IsHidden",
    "IsDisabled",
    "EnableRemoteAccess",
    "EnableLiveTvManagement",
    "EnableLiveTvAccess",
    "EnableMediaPlayback",
    "EnableAudioPlaybackTranscoding",
    "EnableVideoPlaybackTranscoding",
    "EnablePlaybackRemuxing",
    "EnableContentDeletion",
    "EnableAllFolders",
    "EnableCollectionManagement",
    "EnableSubtitleManagement",
    "EnableLyricManagement",
    "MaxActiveSessions",
    "MaxParentalRating",
    "MaxParentalSubRating",
    "LoginAttemptsBeforeLockout",
    "SyncPlayAccess",
    "BlockedTags",
    "AllowedTags",
];
const CONFIGURATION: &[&str] = &[
    "AudioLanguagePreference",
    "SubtitleLanguagePreference",
    "PlayDefaultAudioTrack",
    "DisplayMissingEpisodes",
    "DisplayCollectionsView",
    "HidePlayedInLatest",
    "RememberAudioSelections",
    "RememberSubtitleSelections",
    "EnableNextEpisodeAutoPlay",
    "SubtitleMode",
];
const DETAILS: &[&str] = &[
    "Name",
    "OriginalTitle",
    "Overview",
    "OfficialRating",
    "CommunityRating",
    "ProductionYear",
    "Genres",
    "Tags",
    "Taglines",
    "ProviderIds",
];
const STATE: &[&str] = &["Played", "IsFavorite", "PlayCount", "PlaybackPositionTicks", "UnplayedItemCount"];

/// One device signed in to a server. Jellyfin reads the token from the same header.
#[derive(Clone)]
struct Device<'a> {
    address: &'a str,
    name: &'a str,
    token: Option<String>,
}

impl<'a> Device<'a> {
    fn new(address: &'a str, name: &'a str) -> Self {
        Device { address, name, token: None }
    }

    fn with(&self, token: &str) -> Self {
        Device { token: Some(token.into()), ..self.clone() }
    }

    /// The same session on another server.
    fn at<'b>(&'b self, address: &'b str) -> Device<'b> {
        Device { address, name: self.name, token: self.token.clone() }
    }

    fn send(&self, method: &str, path: &str, media_type: &str, body: Option<&[u8]>) -> Response {
        let mut identity =
            format!(r#"MediaBrowser Client="Check", Device="Import", DeviceId="{}", Version="1.0""#, self.name);
        if let Some(token) = &self.token {
            identity += &format!(r#", Token="{token}""#);
        }
        let mut headers =
            vec![("Authorization", identity.as_str()), ("Accept", r#"application/json; profile="PascalCase""#)];
        if body.is_some() {
            headers.push(("Content-Type", media_type));
        }
        fetch(self.address, method, path, &headers, body, secs(60))
            .unwrap_or_else(|error| panic!("{method} {path}: {error}"))
    }

    #[track_caller]
    fn ok(&self, method: &str, path: &str, media_type: &str, body: Option<&[u8]>) -> Json {
        let reply = self.send(method, path, media_type, body);
        assert!(matches!(reply.status, 200 | 204), "{method} {path}: {} {}", reply.status, reply.preview());
        if reply.headers.media_type() == "application/json" && !reply.body.is_empty() {
            reply.json()
        } else {
            Json::Null
        }
    }

    #[track_caller]
    fn get(&self, path: &str) -> Json {
        self.ok("GET", path, "", None)
    }

    #[track_caller]
    fn post(&self, path: &str, data: impl Into<Json>) -> Json {
        self.ok("POST", path, "application/json", Some(data.into().to_string().as_bytes()))
    }

    /// A request without a body.
    #[track_caller]
    fn call(&self, method: &str, path: &str) -> Json {
        self.ok(method, path, "", None)
    }

    /// Images are uploaded as base64.
    #[track_caller]
    fn upload(&self, path: &str, image: &[u8]) {
        let body = base64::engine::general_purpose::STANDARD.encode(image);
        self.ok("POST", path, "image/png", Some(body.as_bytes()));
    }

    fn login(&self, name: &str, password: &str) -> Response {
        let body = json!({"Username": name, "Pw": password}).to_string();
        self.send("POST", "/Users/AuthenticateByName", "application/json", Some(body.as_bytes()))
    }
}

fn make_media(media: &Path) {
    let alpha = media.join("Movies/Alpha (2020)/Alpha (2020).mkv");
    mkdir(alpha.parent().unwrap());
    make(
        "-f lavfi -i color=s=64x36:r=2:d=600 -f lavfi -i anullsrc=d=600 -c:v libx264 -preset ultrafast -c:a aac -b:a 16k",
        &alpha,
    );
    for name in [
        "Movies/Beta (2021)/Beta (2021).mkv",
        "Movies/Secret (2022)/Secret (2022).mkv",
        "TV/Show/Season 1/Show - S01E01.mkv",
        "TV/Show/Season 1/Show - S01E02.mkv",
        "TV/Show/Season 1/Show - S01E03.mkv",
    ] {
        mkdir(media.join(name).parent().unwrap());
        copy(&alpha, media.join(name));
    }
    for disc in ["CD1", "CD2"] {
        let folder = mkdir(media.join("Music/The Band/Record").join(disc));
        let tags = ["title=Tune", "artist=The Band", "album_artist=The Band", "album=Record"];
        let mut command = media::ffmpeg();
        command.args(["-f", "lavfi", "-i", "anullsrc=d=2"]).args(tags.iter().flat_map(|tag| ["-metadata", tag]));
        run(command.arg(folder.join("01 Tune.flac")));
    }
}

/// Actors whose pictures an NFO names. Jellyfin stores each path unchecked, and only the first one is safe to read.
const NAMED_PICTURES: [(&str, bool); 4] =
    [("Inside Actor", true), ("Outside Actor", false), ("Linked Actor", false), ("Huge Actor", false)];

fn name_pictures(media: &Path, root: &Path) {
    let folder = media.join("Movies/Beta (2021)");
    let pictures = mkdir(folder.join(".actors"));
    let (inside, outside) = (pictures.join("inside.png"), root.join("outside.png"));
    let (linked, huge) = (pictures.join("linked.png"), pictures.join("huge.png"));
    picture(inside.clone(), "40x60");
    copy(&inside, &outside);
    std::os::unix::fs::symlink(&outside, &linked).unwrap();
    copy(&inside, &huge);
    std::fs::File::options().write(true).open(&huge).unwrap().set_len(33 << 20).unwrap();
    let actors: String = NAMED_PICTURES
        .iter()
        .zip([inside, outside, linked, huge])
        .map(|((name, _), path)| format!("<actor><name>{name}</name><thumb>{}</thumb></actor>", path.display()))
        .collect();
    write(folder.join("Beta (2021).nfo"), format!("<movie><title>Beta</title><year>2021</year>{actors}</movie>"));
}

fn picture(path: PathBuf, size: &str) -> Vec<u8> {
    make(&format!("-f lavfi -i testsrc=s={size} -frames:v 1"), &path);
    read(path)
}

/// The album and the artist, which both servers build from tags.
fn music(user: &Device) -> [Json; 2] {
    let albums = user.get("/Items?recursive=true&includeItemTypes=MusicAlbum");
    [albums["Items"].only().clone(), user.get("/Artists/The%20Band")]
}

fn titles(user: &Device) -> Vec<Json> {
    let fields = "Path,Overview,OriginalTitle,Genres,Tags,Taglines,ProviderIds,People,DateCreated";
    let kinds = "Movie,Series,Season,Episode";
    user.get(&format!("/Items?{}", query([("recursive", "true"), ("includeItemTypes", kinds), ("fields", fields)])))
        .items()
        .clone()
}

/// Item ids by title, without the year.
fn ids(user: &Device) -> BTreeMap<String, String> {
    let name = |item: &Json| item["Name"].str().split(" (").next().unwrap().to_string();
    titles(user).iter().map(|item| (name(item), item["Id"].str().to_string())).collect()
}

struct State {
    owner: String,
    child: String,
    key: String,
    password: String,
    child_password: &'static str,
    poster: Vec<u8>,
    avatar: Vec<u8>,
    admin: String,
    scheduled: String,
}

const PREFERENCES: &str = "/DisplayPreferences/usersettings?client=emby";

/// Gives Jellyfin the state a real server has.
fn provision(address: &str, media: &Path, root: &Path) -> State {
    let password = secret();
    let guest = Device::new(address, "import");
    guest.post(
        "/Startup/Configuration",
        json!({"UICulture": "en-US", "MetadataCountryCode": "US", "PreferredMetadataLanguage": "en"}),
    );
    guest.get("/Startup/User");
    guest.post("/Startup/User", json!({"Name": "owner", "Password": password}));
    guest.post("/Startup/RemoteAccess", json!({"EnableRemoteAccess": true}));
    guest.call("POST", "/Startup/Complete");
    let session = Device::new(address, "owner-tv").login("owner", &password).json();
    let (token, admin) = (session["AccessToken"].str(), session["User"]["Id"].str());
    let owner = guest.with(token);
    let kinds = ["Movie", "Series", "Season", "Episode", "MusicAlbum", "MusicArtist", "Audio"];
    let offline: Vec<_> =
        kinds.iter().map(|kind| json!({"Type": kind, "MetadataFetchers": [], "ImageFetchers": []})).collect();
    for (name, kind, folder) in [("Films", "movies", "Movies"), ("Shows", "tvshows", "TV"), ("Songs", "music", "Music")]
    {
        let path = media.join(folder);
        let library = query([("name", name), ("collectionType", kind), ("paths", path.to_str().unwrap())]);
        owner.post(
            &format!("/Library/VirtualFolders?{library}"),
            json!({"LibraryOptions": {"EnableInternetProviders": false, "TypeOptions": offline}}),
        );
    }
    owner.call("POST", "/Library/Refresh");
    wait_until(secs(120), "Jellyfin to finish its scan", || {
        titles(&owner).len() >= 8 && owner.get("/ScheduledTasks").iter().all(|task| task["State"] == "Idle")
    });
    let ids = ids(&owner);

    let alpha = format!("/Items/{}", ids["Alpha"]);
    owner.post(&alpha, owner.get(&alpha).merged(json!({
        "Name": "Alpha Prime", "OriginalTitle": "Alfa", "Overview": "First one.", "OfficialRating": "PG-13",
        "CommunityRating": 7.6, "PremiereDate": "2020-02-03T00:00:00.0000000Z", "Genres": ["Drama", "Mystery"],
        "Tags": ["space"], "Taglines": ["Look up."], "ProviderIds": {"Tmdb": "12345", "Imdb": "tt0012345"},
        "People": [{"Name": "Ada Example", "Type": "Actor", "Role": "Pilot"}, {"Name": "Bo Example", "Type": "Director"}],
        "Studios": [{"Name": "Example Works"}]})));
    let hidden = format!("/Items/{}", ids["Secret"]);
    owner.post(&hidden, owner.get(&hidden).with("OfficialRating", "R"));
    let poster = picture(root.join("poster.png"), "200x300");
    let avatar = picture(root.join("avatar.png"), "96x96");
    owner.upload(&format!("{alpha}/Images/Primary"), &poster);
    owner.get("/Persons/Ada%20Example");
    owner.upload(&format!("/UserImage?userId={admin}"), &avatar);

    let child_password = "contraseña con espacios $ y ñ";
    let child = owner.post("/Users/New", json!({"Name": "Niño", "Password": child_password}));
    let child_id = child["Id"].str();
    let films = owner.get("/Library/VirtualFolders").find("Name", "Films")["ItemId"].clone();
    owner.post(
        &format!("/Users/{child_id}/Policy"),
        child["Policy"].merged(json!({
        "EnableAllFolders": false, "EnabledFolders": [films], "MaxParentalRating": 13, "IsHidden": false,
        "EnableContentDownloading": false, "BlockedTags": ["horror"], "SyncPlayAccess": "JoinGroups",
        "LoginAttemptsBeforeLockout": 7})),
    );
    owner.post(
        &format!("/Users/Configuration?userId={child_id}"),
        child["Configuration"].merged(json!({
        "SubtitleMode": "Always", "SubtitleLanguagePreference": "spa", "AudioLanguagePreference": "jpn",
        "EnableNextEpisodeAutoPlay": false})),
    );
    owner.post("/Users/New", json!({"Name": "open"}));
    let scheduled = owner.post("/Users/New", json!({"Name": "evenings", "Password": "later"}));
    let hours = json!([{"DayOfWeek": "Everyday", "StartHour": 18, "EndHour": 20, "UserId": scheduled["Id"]}]);
    owner.post(&format!("/Users/{}/Policy", scheduled["Id"].str()), scheduled["Policy"].with("AccessSchedules", hours));
    let session = Device::new(address, "kid-tablet").login("Niño", child_password).json();
    let tablet = guest.with(session["AccessToken"].str());

    owner.post("/Sessions/Playing", json!({"ItemId": ids["Alpha"], "PositionTicks": 0}));
    owner.post("/Sessions/Playing/Stopped", json!({"ItemId": ids["Alpha"], "PositionTicks": 2_000_000_000}));
    owner.call("POST", &format!("/UserPlayedItems/{}", ids["Show - S01E01"]));
    owner.call("POST", &format!("/UserFavoriteItems/{}", ids["Beta"]));
    owner.call("POST", &format!("/UserFavoriteItems/{}", ids["Show"]));
    tablet.call("POST", &format!("/UserPlayedItems/{}", ids["Beta"]));
    for entity in music(&owner) {
        owner.call("POST", &format!("/UserFavoriteItems/{}", entity["Id"].str()));
    }
    owner.call("POST", "/Auth/Keys?app=guard");
    let key = owner.get("/Auth/Keys")["Items"][0]["AccessToken"].str().to_string();
    let preferences = owner.get(PREFERENCES);
    let custom = preferences["CustomPrefs"]
        .merged(json!({"homesection0": "nextup", "homesection1": "resume", "custom-key": "kept"}));
    owner.post(PREFERENCES, preferences.with("CustomPrefs", custom));
    owner.post(
        "/System/Configuration",
        owner
            .get("/System/Configuration")
            .merged(json!({"ServerName": "Casa", "QuickConnectAvailable": false, "MinResumePct": 3})),
    );
    groups::provision(&owner, admin, child_id, &ids);
    State {
        owner: token.into(),
        child: tablet.token.unwrap(),
        key,
        password,
        child_password,
        poster,
        avatar,
        admin: admin.into(),
        scheduled: scheduled["Id"].str().into(),
    }
}

/// The named fields, with null for a missing one.
fn fields(object: &Json, names: &[&str]) -> Json {
    let field = |name: &&str| (name.to_string(), object.get(name).cloned().unwrap_or_default());
    Json::Obj(names.iter().map(field).collect())
}

/// What the clients of one server see.
fn snapshot(address: &str, state: &State, jellyfin_media: Option<&Path>) -> BTreeMap<String, Json> {
    let guest = Device::new(address, "import");
    let (owner, child) = (guest.with(&state.owner), guest.with(&state.child));
    let mut seen = BTreeMap::new();
    let mut note = |key: String, value: Json| assert!(seen.insert(key, value).is_none());
    let sorted = |mut rows: Vec<Json>| {
        rows.sort_by_key(Json::to_string);
        Json::Arr(rows)
    };
    let text = |object: &Json, key: &str| {
        object.get(key).filter(|value| value.truthy()).map_or(String::new(), |value| value.str().into())
    };
    let seconds = |object: &Json, key: &str| text(object, key).chars().take(19).collect::<String>();

    let info = guest.get("/System/Info/Public");
    note("info".into(), info["Id"].clone());
    note("name".into(), info["ServerName"].clone());
    note("public".into(), sorted(guest.get("/Users/Public").col("Name")));
    for user in &owner.get("/Users") {
        let name = user["Name"].str();
        note(format!("id {name}"), user["Id"].clone());
        if user["Id"] != state.scheduled {
            note(format!("policy {name}"), fields(&user["Policy"], POLICY));
        }
        note(format!("configuration {name}"), fields(&user["Configuration"], CONFIGURATION));
    }
    // Jelly shows only administrators the absolute media path.
    for (name, user, strip_root) in [("owner", &owner, None), ("child", &child, jellyfin_media)] {
        for item in titles(user) {
            let (kind, data) = (item["Type"].str(), &item["UserData"]);
            let file = matches!(kind, "Movie" | "Episode");
            let people = item.get("People").filter(|people| people.truthy()).cloned().unwrap_or(json!([]));
            // Jelly omits an empty role and the fraction of a date.
            let people: Vec<_> =
                people.iter().map(|person| json!([person["Name"], person["Type"], text(person, "Role")])).collect();
            let path = text(&item, "Path");
            let path = match (path.as_str(), strip_root) {
                ("", _) => item["Name"].str(),
                (path, Some(root)) => Path::new(path).strip_prefix(root).unwrap().to_str().unwrap(),
                (path, None) => path,
            };
            let created = item["DateCreated"].str().chars().take(19).collect::<String>();
            note(
                format!("{name} {kind} {path}"),
                json!({
                "Details": if kind == "Season" { Json::Null } else { fields(&item, DETAILS) },
                "People": people, "PremiereDate": seconds(&item, "PremiereDate"),
                "Created": file.then_some(created), "State": fields(data, STATE),
                "LastPlayed": file.then(|| seconds(data, "LastPlayedDate"))}),
            );
        }
        for route in ["/UserItems/Resume?mediaTypes=Video", "/Shows/NextUp"] {
            note(format!("{name} {route}"), user.get(route)["Items"].col("Name").into());
        }
    }
    let favorites = music(&owner).map(|item| json!([item["Name"], item["UserData"]["IsFavorite"]]));
    note("music".into(), favorites.into());
    let devices = owner.get("/Devices");
    let devices = devices.items().iter().filter(|device| device["AppName"] != "guard");
    note("devices".into(), sorted(devices.map(|device| device.pick(&["Id", "LastUserName", "AppName"])).collect()));
    note("keys".into(), owner.get("/Auth/Keys")["Items"].col("AppName").into());
    note(
        "preferences".into(),
        fields(&owner.get(PREFERENCES)["CustomPrefs"], &["homesection0", "homesection1", "custom-key"]),
    );
    note(
        "settings".into(),
        owner.get("/System/Configuration").pick(&[
            "ServerName",
            "QuickConnectAvailable",
            "MinResumePct",
            "EnableLegacyAuthorization",
        ]),
    );
    for route in ["/Startup/FirstUser", "/Startup/User"] {
        note(route.into(), owner.get(route));
    }
    note("network".into(), owner.get("/System/Configuration/network")["EnableRemoteAccess"].clone());
    note("guard".into(), guest.with(&state.key).send("GET", "/Sessions", "", None).status.into());
    note("groups".into(), groups::snapshot(&owner));
    seen
}

fn check(root: &Path, original: &Path, jelly: &Path) {
    let media = mkdir(root.join("media")).canonicalize().unwrap();
    make_media(&media);
    name_pictures(&media, root);
    let port = free_port();
    let address = &format!("127.0.0.1:{port}");
    let folder = root.join("original");
    let mut command = upstream::command(original, &folder, port);
    // The helper turns remote access off. The import has to carry the setting over.
    let network = folder.join("config/network.xml");
    write(&network, read_text(&network).replace("<EnableRemoteAccess>false", "<EnableRemoteAccess>true"));
    let home = mkdir(root.join("jelly"));
    let ours = &format!("127.0.0.1:{}", free_port());
    let configured = |database: &Path| {
        let mut command = Command::new(jelly);
        for (name, _) in std::env::vars().filter(|(name, _)| name.starts_with("JFRS_") || name.starts_with("JELLY_")) {
            command.env_remove(name);
        }
        command.env("JFRS_TMDB_AUTO", "0");
        command.current_dir(&home).env("JFRS_MEDIA", &media).env("JFRS_DB", database).env("JFRS_BIND", ours);
        command
    };
    let (data, config) = (folder.join("data"), folder.join("config"));
    let database_path = home.join("jelly.db");
    // Relative to Jelly's working directory, as someone may type them.
    let typed = ["../original/data", "../original/config"];
    let import = || String::from_utf8(output(configured(&database_path).arg("import").args(typed), b"")).unwrap();
    let replacement = || {
        let process = Process::spawn(configured(&database_path).stdout(Stdio::null()));
        wait_healthy(ours, secs(60));
        process
    };

    let mut server = Process::spawn(command.current_dir(root).stdout(Stdio::null())).grace(secs(30));
    wait_healthy(address, secs(60));
    let state = provision(address, &media, root);
    let guest = Device::new(address, "import");
    let owner = guest.with(&state.owner);
    let source_images = art::provision(&owner, root);
    plugins::provision(&data, &owner);
    let movie = &ids(&owner)["Alpha Prime"];
    assert_eq!(owner.send("GET", &format!("/Items/{movie}/Download"), "", None).status, 200);
    let downloads = "/System/ActivityLog/Entries?type=UserDownloadingContent";
    let database_times = || {
        let files = walkdir::WalkDir::new(&data).into_iter().flatten();
        let files = files
            .filter(|entry| entry.file_type().is_file() && entry.file_name().to_string_lossy().contains("jellyfin.db"));
        files.map(|entry| (entry.path().to_path_buf(), modified(entry.path()))).collect::<BTreeMap<_, _>>()
    };

    // A run that fails after the accounts still brings the settings when it is repeated.
    let damaged = mkdir(root.join("damaged"));
    write(damaged.join("system.xml"), "<ServerConfiguration>");
    let retry = root.join("retry.db");
    let failed = configured(&retry).arg("import").args([&data, &damaged]).output().unwrap();
    let problem = String::from_utf8_lossy(&failed.stderr);
    assert!(failed.status.code() == Some(1) && problem.contains("Invalid system.xml"), "{problem}");
    let xml = data.join("plugins/configurations/IntroSkipper.xml");
    let original_xml = read(&xml);
    write(&xml, "<PluginConfiguration>");
    let report = String::from_utf8(output(configured(&retry).arg("import").args([&data, &config]), b"")).unwrap();
    assert!(
        report.contains("Invalid Intro Skipper settings") && report.contains("Intro Skipper segments: 2"),
        "{report}"
    );
    let name =
        database(&retry).query_row("SELECT value->>'ServerName' FROM settings WHERE key='configuration'", [], |row| {
            row.get::<_, String>(0)
        });
    assert_eq!(name.unwrap(), "Casa");

    // Beside a live Jellyfin, Jelly takes a server id of its own and refuses a database that has Jellyfin's.
    let beside = |database: &Path| {
        let mut command = configured(database);
        command.env("JFRS_IMPORT_OWN_ID", "1");
        command
    };
    let reused = beside(&retry).arg("import").args([&data, &config]).output().unwrap();
    let problem = String::from_utf8_lossy(&reused.stderr);
    assert!(reused.status.code() == Some(1) && problem.contains("Jellyfin's server id"), "{problem}");
    let side = root.join("beside.db");
    let paths: String = (0..257).map(|i| format!("<string>Folder{i}/</string>")).collect();
    write(&xml, format!("<PluginConfiguration><PathExclusions>{paths}</PathExclusions></PluginConfiguration>"));
    let plugin_db = data.join("data/introskipper/introskipper-v2.db");
    database(&plugin_db).execute_batch("ALTER TABLE DisabledItems RENAME TO Unavailable").unwrap();
    let partial = String::from_utf8(output(beside(&side).arg("import").args([&data, &config]), b"")).unwrap();
    database(&plugin_db).execute_batch("ALTER TABLE Unavailable RENAME TO DisabledItems").unwrap();
    assert!(
        partial.contains("Skipped Intro Skipper detections") && !partial.contains("Intro Skipper segments:"),
        "{partial}"
    );
    write(&xml, original_xml);
    let exclusions: i64 = database(&side).query_row(
        "SELECT json_array_length(value,'$.PathExclusions') FROM settings WHERE key LIKE 'dashboard:%:config' AND json_type(value,'$.PathExclusions')='array'",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(exclusions, 256);
    let neighbour = Process::spawn(beside(&side).stdout(Stdio::null()));
    wait_healthy(ours, secs(60));
    let id = |address| Device::new(address, "import").get("/System/Info/Public")["Id"].clone();
    assert_ne!(id(address), id(ours));
    assert_eq!(Device::new(ours, "beside").login("owner", &state.password).status, 200);
    drop(neighbour);

    let music_backdrops = art::first_music_backdrops(&owner);
    // Jellyfin updates the database in the background after creating a collection.
    let source = database(data.join("data/jellyfin.db"));
    source.execute_batch("BEGIN IMMEDIATE").unwrap();
    let before = database_times();
    assert!(!before.is_empty());
    let missing: Vec<_> = source_images
        .iter()
        .take(2)
        .map(|row| PathBuf::from(row["Path"].str()))
        .chain(music_backdrops)
        .enumerate()
        .map(|(index, path)| {
            assert!(path.starts_with(&data), "{path:?}");
            let hidden = root.join(format!("missing{index}.png"));
            rename(&path, &hidden);
            (path, hidden)
        })
        .collect();
    let first = import();
    for (path, hidden) in missing {
        rename(hidden, path);
    }
    let visible: i64 = database(&database_path)
        .query_row("SELECT count(*) FROM item_images WHERE image_type='Backdrop' AND origin=2 AND owner IN (SELECT id FROM entries WHERE kind='Movie')", [], |row| row.get(0))
        .unwrap();
    assert_eq!(visible, 1);
    let after = database_times();
    drop(source);
    assert!(before.iter().all(|(path, time)| after.get(path) == Some(time)), "the import wrote to Jellyfin");
    assert!(first.contains("accounts: 4") && first.contains("evenings is disabled"), "{first}");
    // Something watched between the first copy and the switch.
    let items = titles(&owner);
    let late = items.iter().find(|item| item["Name"].str().ends_with("S01E02")).unwrap();
    pause(1100);
    owner.call("POST", &format!("/UserPlayedItems/{}", late["Id"].str()));
    // So can a favorite without a play date, a cleared one, and a sign-in.
    let ids = ids(&owner);
    owner.call("POST", &format!("/UserFavoriteItems/{}", ids["Secret"]));
    owner.call("DELETE", &format!("/UserFavoriteItems/{}", ids["Beta"]));
    owner.call("DELETE", &format!("/UserPlayedItems/{}", ids["Show - S01E01"]));
    let phone =
        Device::new(address, "owner-phone").login("owner", &state.password).json()["AccessToken"].str().to_string();
    let download = owner.get(downloads)["Items"].only().clone();
    let theirs = snapshot(address, &state, Some(&media));
    server.stop();
    let log = data.join("data/jellyfin.db");
    database(&log)
        .execute_batch(
            "INSERT INTO ActivityLogs(Name,Type,UserId,DateCreated,LogSeverity,RowVersion) VALUES
          ('Repair date','ImportTest','','invalid',2,1),
          ('Repair severity','ImportTest','',datetime('now'),99,1),
          ('Repair type','ImportTest','',datetime('now'),'invalid',1),
          ('Already valid','ImportTest','',datetime('now'),2,1)",
        )
        .unwrap();
    database(data.join("data/introskipper/introskipper-v2.db"))
        .execute_batch(
            "DELETE FROM Segments WHERE Type=1; UPDATE Segments SET EndTicks=330000000 WHERE Type=0 AND State=0",
        )
        .unwrap();
    let stopped = database_times();
    let second = import();
    assert_eq!(stopped, database_times(), "the import wrote to stopped Jellyfin");
    assert!(
        !second.contains("accounts") && second.contains("watch states: 4") && second.contains("sign-ins: 1"),
        "{second}"
    );

    for kind in ["playlists", "collections"] {
        assert!(first.contains(&format!("{kind}: 1")), "{first}");
        assert!(second.contains(&format!("skipped {kind}: 1")), "{second}");
    }
    let mut process = replacement();
    let actual = snapshot(ours, &state, None);
    let keys: BTreeSet<_> = theirs.keys().chain(actual.keys()).collect();
    let show = |value: Option<&Json>| value.map_or("nothing".into(), Json::to_string);
    let problems: Vec<_> = keys
        .into_iter()
        .filter(|key| theirs.get(*key) != actual.get(*key))
        .map(|key| format!("{key}\n  Jellyfin {}\n  Jelly    {}", show(theirs.get(key)), show(actual.get(key))))
        .collect();
    assert!(problems.is_empty(), "{}", problems.join("\n"));

    let owner = owner.at(ours);
    plugins::check(&owner, &first);
    let guest = guest.at(ours);
    let phone = guest.with(&phone);
    let me = || phone.send("GET", "/Users/Me", "", None).status;
    assert_eq!(me(), 200);
    let new_device = Device::new(ours, "new");
    for (name, password, status) in [
        ("owner", state.password.as_str(), 200),
        ("Niño", state.child_password, 200),
        // Jellyfin lets this account in with an empty password. Jelly asks for a new one.
        ("open", "", 401),
        ("owner", "wrong", 401),
        ("Niño", "", 401),
        ("evenings", "later", 401),
    ] {
        assert_eq!(new_device.login(name, password).status, status, "{name}");
    }
    let alpha = Json::Arr(titles(&owner)).find("Name", "Alpha Prime")["Id"].str().to_string();
    let events = owner.get(downloads);
    let event = events["Items"].only();
    let details = ["Name", "Type", "UserId", "Severity", "Overview", "ShortOverview"];
    assert_eq!(fields(event, &details), fields(&download, &details));
    assert_eq!(event["ItemId"], alpha);
    assert!(
        first.contains("activity log entries:") && second.contains("activity log entries skipped:"),
        "{first} {second}"
    );
    art::check(&owner, &source_images, &alpha, root, &first, &second);
    // Artwork loads without a token, as native clients request it.
    assert_eq!(guest.send("GET", &format!("/Items/{alpha}/Images/Primary"), "", None).body, state.poster);
    assert_eq!(guest.send("GET", &format!("/UserImage?userId={}", state.admin), "", None).body, state.avatar);
    for (name, kept) in NAMED_PICTURES {
        let person = owner.get(&format!("/Persons/{}", name.replace(' ', "%20")));
        let status = guest.send("GET", &format!("/Items/{}/Images/Primary", person["Id"].str()), "", None).status;
        assert_eq!(status, if kept { 200 } else { 404 }, "the picture of {name}");
    }
    let visible = titles(&guest.with(&state.child));
    assert!(visible.iter().all(|item| !item.to_string().contains("Secret")), "{visible:?}");
    process.stop();

    // A native analysis can pick a different start for the same episode and segment type.
    database(&database_path)
        .execute_batch("UPDATE intro_skipper_segments SET source='chapter',start_ticks=20000000 WHERE kind='Intro' AND source='Jellyfin'")
        .unwrap();
    import();
    let intros: (i64, i64) = database(&database_path)
        .query_row("SELECT count(*),min(start_ticks) FROM intro_skipper_segments WHERE kind='Intro'", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(intros, (1, 20_000_000));

    // Newer Jelly state survives another import.
    let _process = replacement();
    owner.call("POST", &format!("/UserPlayedItems/{alpha}"));
    let watched = || owner.get(&format!("/Items/{alpha}"))["UserData"].clone();
    let changed = watched();
    phone.call("POST", "/Sessions/Logout");
    database(&log)
        .execute_batch("UPDATE ActivityLogs SET DateCreated=datetime('now'),LogSeverity=2 WHERE Type='ImportTest' AND (LogSeverity<>2 OR DateCreated='invalid')")
        .unwrap();
    std::fs::remove_file(data.join("plugins/Intro Skipper_12.0.8.0")).unwrap();
    let inactive = mkdir(data.join("plugins/Intro Skipper_11.0.0.0"));
    symlink(data.join("plugins/versions/active-intro/meta.json"), inactive.join("meta.json"));
    let unrelated = mkdir(data.join("unrelated"));
    copy(data.join("plugins/versions/active-intro/meta.json"), unrelated.join("meta.json"));
    symlink(unrelated, data.join("plugins/Intro Skipper_10.0.0.0"));
    let third = import();
    assert!(third.contains("Skipped plugin Intro Skipper. No active version was found."), "{third}");
    assert!(!third.contains("accounts") && third.lines().any(|line| line == "activity log entries: 3"), "{third}");
    for severity in ["'invalid'", "2"] {
        database(&log)
            .execute_batch(&format!(
                "UPDATE ActivityLogs SET LogSeverity={severity} WHERE Type='ImportTest' AND Name='Already valid'"
            ))
            .unwrap();
        let retry = import();
        assert!(!retry.contains("activity log entries:"), "{retry}");
    }
    let counts: (i64, i64) = database(&database_path)
        .query_row("SELECT count(*),count(DISTINCT name) FROM activity_log WHERE kind='ImportTest'", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(counts, (4, 4));
    database(&log)
        .execute_batch(
            "DELETE FROM ActivityLogs;
         WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<501)
         INSERT INTO ActivityLogs(Id,Name,Type,UserId,DateCreated,LogSeverity,RowVersion)
         SELECT n,'Restored '||n,'Restored','',datetime('now','+1 day','+'||n||' seconds'),2,1 FROM ids",
        )
        .unwrap();
    let restored = import();
    assert!(
        restored.contains("activity log entries: 500") && restored.contains("activity log entries skipped: 1"),
        "{restored}"
    );
    let repeated = import();
    assert!(
        !repeated.contains("activity log entries:") && repeated.contains("activity log entries skipped: 501"),
        "{repeated}"
    );
    // A restored server can reuse both the primary key and the full creation timestamp.
    database(&log).execute_batch("UPDATE ActivityLogs SET Name='Different event' WHERE Id=501").unwrap();
    let replaced = import();
    assert!(replaced.lines().any(|line| line == "activity log entries: 1"), "{replaced}");
    assert!(!import().contains("activity log entries:"));
    let count: i64 = database(&database_path)
        .query_row("SELECT count(*) FROM activity_log WHERE name='Different event'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(watched(), changed);
    assert_eq!(me(), 401, "the import revived a session that signed out");
    println!("{} client views match Jellyfin after the import, with the same tokens and passwords", theirs.len());
}

/// Import a Jellyfin server into Jelly and compare what its clients see.
#[derive(Parser)]
#[command(name = "import")]
struct Options {
    /// The Jellyfin 12.4 executable
    jellyfin: PathBuf,
    /// The Jelly executable
    jelly: PathBuf,
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let options = Options::parse_from(arguments);
    let directory = tempfile::tempdir().unwrap();
    check(directory.path(), &options.jellyfin.canonicalize().unwrap(), &options.jelly.canonicalize().unwrap());
    ExitCode::SUCCESS
}
