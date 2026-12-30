//! Tagged music: browsing, filters, favorites, search, years, artwork, instant mixes, playback and
//! conversion of songs.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::harness::media::{ffmpeg, fixture, link, picture, probe};
use crate::harness::*;
use crate::json;

/// IDs by name.
type Ids = BTreeMap<String, String>;

/// A complete page of one type, with unique names and IDs.
#[track_caller]
fn items(client: &Client, path: &str, kind: &str) -> Ids {
    let page = client.get(path);
    let rows = page.items();
    assert!(page["StartIndex"] == 0 && page["TotalRecordCount"] == rows.len(), "{path} {page}");
    assert!(rows.iter().all(|row| row["Type"] == kind), "{path} {page}");
    let ids: Ids = rows.iter().map(|row| (row["Name"].str().into(), row["Id"].str().into())).collect();
    let distinct: BTreeSet<_> = ids.values().collect();
    assert!(ids.len() == rows.len() && distinct.len() == rows.len(), "{path} {ids:?}");
    ids
}

fn pick(ids: &Ids, names: &[&str]) -> Ids {
    names.iter().map(|name| (name.to_string(), ids[*name].clone())).collect()
}

fn names(ids: &Ids) -> Vec<&str> {
    ids.keys().map(String::as_str).collect()
}

/// The only stream of a converted song.
fn stream(data: &[u8]) -> Json {
    let stream = probe(data, &[])["streams"].only().clone();
    assert_eq!(stream["codec_type"], "audio");
    stream
}

/// Converts `path`, the universal route of a two-second FLAC file.
fn conversion(client: &Client, path: &str, compatible: &str, original: &[u8]) {
    // Fallback settings never override a compatible original.
    let kept = client.fetch(format!("{compatible}&transcodingContainer=mp3&audioCodec=mp3"));
    assert!(kept.body == original);
    let mp3 = format!(
        "{path}?container=mp3&audioCodec=mp3&audioBitRate=128000&maxStreamingBitrate=64000&maxAudioSampleRate=22050\
         &transcodingAudioChannels=1&startTimeTicks=10000000"
    );
    let head = client.call("HEAD", &mp3, 200);
    assert!(head.body.is_empty() && head.headers.media_type() == "audio/mpeg");
    let reply = client.fetch(&mp3);
    assert_eq!(reply.headers.media_type(), "audio/mpeg");
    assert_eq!(reply.header("Accept-Ranges"), Some("none"));
    let info = stream(&reply.body);
    assert!(info["codec_name"] == "mp3" && info["channels"] == 1 && info["sample_rate"] == "22050", "{info}");
    // audioBitRate wins over maxStreamingBitrate.
    assert_eq!(info["bit_rate"], "128000");
    // A 1 s seek into the 2 s fixture should leave about one second of audio.
    let mut command = std::process::Command::new("ffmpeg");
    command.args(["-v", "error", "-i", "pipe:0", "-f", "s16le", "pipe:1"]);
    let seconds = output(&mut command, &reply.body).len() as f64 / (2.0 * 22050.0);
    assert!(0.95 < seconds && seconds < 1.15, "{seconds}");
    for (container, codec, media_type) in [
        ("aac", "aac", "audio/aac"),
        ("m4a", "aac", "audio/mp4"),
        ("ogg", "opus", "audio/ogg"),
        ("webm", "opus", "audio/webm"),
    ] {
        let url = format!("{path}?container=mp3&transcodingContainer={container}&audioCodec={codec}");
        let reply = client.fetch(&url);
        assert_eq!(reply.headers.media_type(), media_type);
        let info = stream(&reply.body);
        assert_eq!(info["codec_name"], codec);
        if codec == "opus" {
            assert_eq!(info["sample_rate"], "48000");
            client.call("GET", format!("{url}&maxAudioSampleRate=24000"), 406);
        }
    }
    // Home Assistant names no format. The default is MP3 at up to 128 kbit/s per channel.
    let reply = client.fetch(format!("{path}?maxStreamingBitrate=140000000"));
    let info = stream(&reply.body);
    assert!(reply.headers.media_type() == "audio/mpeg" && info["codec_name"] == "mp3", "{info}");
    let bitrate: i64 = info["bit_rate"].str().parse().unwrap();
    assert!(bitrate <= 128_000 * info["channels"].int(), "{info}");
    // Wholphin asks for AC-3 in Matroska when a receiver decodes it.
    let reply = client.fetch(format!("{path}?container=mka&audioCodec=ac3&transcodingContainer=mka"));
    assert_eq!(reply.headers.media_type(), "audio/x-matroska");
    assert_eq!(stream(&reply.body)["codec_name"], "ac3");
    let reply = client.fetch(format!("{path}?container=mp3&transcodingProtocol=hls"));
    assert_eq!(reply.headers.media_type(), "application/vnd.apple.mpegurl");
    for option in [
        "audioCodec=unavailable",
        "maxStreamingBitrate=1000",
        "maxAudioChannels=0",
        "maxAudioSampleRate=1000",
        "startTimeTicks=20000000",
    ] {
        client.call("GET", format!("{path}?container=mp3&{option}"), 406);
    }
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, source) = fixture(&media);
    link(&movie, media.join("Film/Film.mp4"));
    remove(movie);
    write(media.join("Film/Film.nfo"), "<movie><year>2004</year><genre>Drama</genre></movie>");
    for (path, title, artist, album, album_artist, number, year) in [
        ("One/a.flac", "Dawn", "Blue Sky", "Light", "Blue Sky", 1, 2021),
        ("One/b.flac", "Noon", "Guest", "Light", "Blue Sky", 2, 2021),
        ("Two/c.flac", "Dusk", "Cloud", "Shade", "Cloud", 1, 2021),
        ("Film/theme.flac", "Credits", "Composer", "Score", "Composer", 1, 1999),
    ] {
        let path = media.join(path);
        mkdir(path.parent().unwrap());
        let mut command = ffmpeg();
        command.arg("-i").arg(&source).args(["-c", "copy"]);
        for tag in [
            format!("title={title}"),
            format!("artist={artist}"),
            format!("album={album}"),
            format!("album_artist={album_artist}"),
            "genre=Dream Pop".into(),
            format!("date={year}"),
            "disc=1".into(),
            format!("track={number}"),
        ] {
            command.args(["-metadata", &tag]);
        }
        crate::harness::run(command.arg(path));
    }
    remove(source);
    for entity in ["Artists/Blue Sky", "MusicGenres/Dream Pop", "Genres/Drama"] {
        picture(mkdir(media.join(".jelly").join(entity)).join("folder.png"), "red", "64x96");
    }

    let password = secret();
    let server = Launch::new(directory, &password).start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    let items = |path: &str, kind: &str| items(&client, path, kind);
    let films = items("/Items?includeItemTypes=Movie", "Movie");
    assert_eq!(films.len(), 1);
    let film = films.values().next().unwrap();
    let theme = get(&format!("/Items/{film}/ThemeSongs"))["Items"].only().clone();
    assert_eq!(theme["ExtraType"], "ThemeSong");
    for route in ["/Artists", "/Artists/AlbumArtists"] {
        assert_eq!(get(&format!("{route}?minCommunityRating=10")), get(route));
        let page = get(&format!("{route}?enableTotalRecordCount=false"));
        assert!(page["Items"] == get(route)["Items"] && page["TotalRecordCount"] == 0, "{page}");
    }
    let artists = items("/Artists", "MusicArtist");
    assert_eq!(names(&artists), ["Blue Sky", "Cloud", "Guest"]);
    assert_eq!(items("/Artists/AlbumArtists", "MusicArtist"), pick(&artists, &["Blue Sky", "Cloud"]));
    assert_eq!(items("/Items?includeItemTypes=MusicArtist", "MusicArtist"), artists);
    assert!(get("/Items?includeItemTypes=MusicArtist&minCommunityRating=10").items().is_empty());
    // The bare /MusicGenres route is an extension outside the 12.4 contract.
    let genres = |query: &str| {
        let reply = client.request("GET", format!("/MusicGenres{query}")).send().unwrap();
        assert_eq!(reply.status, 200);
        reply.json()["Items"].clone()
    };
    assert_eq!(genres("?minCommunityRating=10"), genres(""));
    let artist = get("/Artists/Blue%20Sky");
    assert!(artist["Type"] == "MusicArtist" && artist["Id"] == artists["Blue Sky"], "{artist}");
    let albums = items("/Items?includeItemTypes=MusicAlbum", "MusicAlbum");
    assert_eq!(names(&albums), ["Light", "Shade"]);
    let songs = items("/Items?includeItemTypes=Audio", "Audio");
    assert_eq!(names(&songs), ["Dawn", "Dusk", "Noon"]);
    let [lead, cloud, guest] = ["Blue Sky", "Cloud", "Guest"].map(|name| artists[name].as_str());
    let (album, dawn, noon) = (albums["Light"].as_str(), &songs["Dawn"], &songs["Noon"]);
    // Jellyfin Web asks for theme media and containing collections on album and artist pages.
    for group in [album, lead] {
        let themes = get(&format!("/Items/{group}/ThemeMedia?inheritFromParent=true"));
        assert!(themes["ThemeSongsResult"].items().is_empty(), "{themes}");
        assert!(get(&format!("/Items/{group}/Collections")).items().is_empty());
    }
    let light = pick(&songs, &["Dawn", "Noon"]);
    assert_eq!(items(&format!("/Items?parentId={album}&includeItemTypes=Audio"), "Audio"), light);
    assert!(songs.values().all(|id| theme["Id"] != id));
    let song = get(&format!("/Items/{noon}"));
    assert!(song["Album"] == "Light" && song["AlbumId"] == album, "{song}");
    assert!(song["Artists"] == ["Guest"] && song["AlbumArtist"] == "Blue Sky", "{song}");
    assert!(song["ArtistItems"][0]["Id"] == guest && song["AlbumArtists"][0]["Id"] == lead, "{song}");
    assert!(song["IndexNumber"] == 2 && song["ParentIndexNumber"] == 1, "{song}");
    assert!(song["ProductionYear"] == 2021 && song["Genres"] == ["Dream Pop"], "{song}");
    assert_eq!(song["UserData"]["Key"], "Blue Sky-Light-0001-0002Noon");
    // An album credits everyone who performs on it, and an undated song is of the year one.
    let light_album = get(&format!("/Items/{album}"));
    assert_eq!(light_album["Artists"], ["Blue Sky", "Guest"]);
    assert_eq!(light_album["AlbumArtist"], "Blue Sky");
    assert_eq!(light_album["ArtistItems"].col("Id"), [lead, guest]);
    assert_eq!(light_album["UserData"]["Key"], "Blue Sky-Light");
    let genre = get("/MusicGenres/Dream%20Pop");
    // The three artists are named only by tags. The genre contains three songs and two albums.
    assert_eq!(genre["ArtistCount"], 0);
    assert_eq!(genre["ChildCount"], 5);
    assert!(genre["Type"] == "MusicGenre" && genre["Name"] == "Dream Pop", "{genre}");

    // Local entity images reach artist, music genre and genre details by name and by ID.
    for (prefix, entity) in [("Artists", &artist), ("MusicGenres", &genre), ("Genres", &get("/Genres/Drama"))] {
        let tag = &entity["ImageTags"]["Primary"];
        assert_eq!(get(&format!("/Items/{}", entity["Id"].str()))["ImageTags"]["Primary"], *tag, "{prefix}");
        let path = format!("/{prefix}/{}/Images/Primary/0?tag={}", quote(entity["Name"].str()), tag.str());
        assert!(client.fetch(path).body.starts_with(b"\x89PNG"), "{prefix}");
    }
    assert_eq!(items("/Artists?enableImages=false", "MusicArtist"), artists);
    assert!(!get("/Artists/Cloud")["ImageTags"].has("Primary"));

    // Playback serves the tagged file unchanged.
    let info = get(&format!("/Items/{noon}/PlaybackInfo"));
    let source = info["MediaSources"][0]["Id"].str();
    assert!(!source.is_empty(), "{info}");
    let original = read(media.join("One/b.flac"));
    assert!(client.fetch(format!("/Audio/{noon}/stream")).body == original);
    let universal = format!("/Audio/{noon}/universal");
    let compatible = format!(
        "{universal}?mediaSourceId={source}&container=mp3,aac&container=FLAC%7Cflac&maxAudioChannels=2\
         &maxAudioSampleRate=44100&maxStreamingBitrate=1000000"
    );
    let anonymous = server.anonymous();
    anonymous.call("GET", &universal, 401);
    // Jellyfin Web puts the token in the audio element's URL.
    assert!(anonymous.fetch(format!("{compatible}&ApiKey={}", client.token())).body == original);
    anonymous.call("GET", format!("{universal}?ApiKey=wrong"), 401);
    let reply = client.fetch(&compatible);
    let media_type = reply.header("Content-Type").unwrap();
    assert!(media_type.starts_with("audio/") && reply.body == original, "{media_type}");
    let head = client.call("HEAD", &universal, 200);
    assert!(head.body.is_empty() && head.header("Content-Length") == Some(&original.len().to_string()));
    assert_eq!(head.header("Content-Type"), Some(media_type));
    let part = client.request("GET", &compatible).header("Range", "bytes=36-52").expect(206);
    assert_eq!(part.body, original[36..53]);
    assert_eq!(part.header("Content-Range").unwrap(), format!("bytes 36-52/{}", original.len()));
    client.call("GET", format!("/Audio/{film}/universal"), 404);
    client.call("GET", format!("{universal}?mediaSourceId={dawn}"), 404);
    for option in [
        "container=mp3",
        "container=flac%7Caac",
        "maxStreamingBitrate=1000",
        "maxAudioSampleRate=22050",
        "maxAudioBitDepth=8",
        "startTimeTicks=10000000",
    ] {
        client.call("GET", format!("{universal}?{option}"), 406);
    }

    // Album and artist filters, by name and by ID.
    let audio = "/Items?recursive=true&includeItemTypes=Audio&";
    let every = ["Dawn", "Dusk", "Noon"];
    let filters: [(String, &[&str]); 12] = [
        (format!("albumIds={album}"), &["Dawn", "Noon"]),
        ("albums=Light".into(), &["Dawn", "Noon"]),
        (format!("artistIds={guest}"), &["Noon"]),
        (format!("contributingArtistIds={guest}"), &["Noon"]),
        (format!("albumArtistIds={lead}"), &["Dawn", "Noon"]),
        ("artists=Cloud".into(), &["Dusk"]),
        (format!("artistIds={lead}|{cloud}"), &every),
        (format!("excludeArtistIds={guest}"), &["Dawn", "Dusk"]),
        ("years=2021".into(), &every),
        ("years=1999".into(), &[]),
        ("genres=Dream%20Pop".into(), &every),
        (format!("genreIds={}", genre["Id"].str()), &every),
    ];
    for (query, expected) in filters {
        assert_eq!(names(&items(&format!("{audio}{query}"), "Audio")), expected, "{query}");
    }
    let by_cloud = items(&format!("/Items?includeItemTypes=MusicAlbum&artistIds={cloud}"), "MusicAlbum");
    assert_eq!(by_cloud, pick(&albums, &["Shade"]));
    let on_album = items(&format!("/Artists?parentId={album}"), "MusicArtist");
    assert_eq!(on_album, pick(&artists, &["Blue Sky", "Guest"]));

    // The two tracks share an album and album artist, each counted once.
    for entity in [lead, album] {
        for _ in 0..2 {
            let marked = client.call("POST", format!("/UserFavoriteItems/{entity}"), 200).json();
            assert_eq!(marked["IsFavorite"], true);
        }
        assert_eq!(get(&format!("/Items/{entity}"))["UserData"]["IsFavorite"], true);
        assert_eq!(get(&format!("/UserItems/{entity}/UserData"))["IsFavorite"], true);
    }
    let me = get("/Users/Me");
    let viewer = me["Id"].str();
    assert_eq!(get(&format!("/Artists/Blue%20Sky?userId={viewer}"))["UserData"]["IsFavorite"], true);
    for route in ["/Artists", "/Artists/AlbumArtists"] {
        assert_eq!(items(&format!("{route}?isFavorite=true"), "MusicArtist"), pick(&artists, &["Blue Sky"]));
    }
    assert_eq!(items("/Artists?isFavorite=false", "MusicArtist"), pick(&artists, &["Cloud", "Guest"]));
    for (flag, name) in [("true", "Light"), ("false", "Shade")] {
        let found = items(&format!("/Items?includeItemTypes=MusicAlbum&isFavorite={flag}"), "MusicAlbum");
        assert_eq!(found, pick(&albums, &[name]));
    }
    assert!(items(&format!("{audio}isFavorite=true"), "Audio").is_empty());
    let counts = get("/Items/Counts?isFavorite=true").pick(&["ArtistCount", "AlbumCount", "ItemCount"]);
    assert_eq!(counts, json!({"ArtistCount": 1, "AlbumCount": 1, "ItemCount": 2}));
    let counts = get("/Items/Counts?isFavorite=false").pick(&["ArtistCount", "AlbumCount", "SongCount"]);
    assert_eq!(counts, json!({"ArtistCount": 2, "AlbumCount": 1, "SongCount": 3}));

    // Search finds songs, albums and artists, never extras.
    for suffix in ["", "?searchTerm=", "?SearchTerm=%20"] {
        let error = client.call("GET", format!("/Search/Hints{suffix}"), 400).json();
        assert_eq!(error["errors"], json!({"searchTerm": ["The searchTerm field is required."]}));
    }
    let hints = get("/Search/Hints?searchTerm=blue%20sky")["SearchHints"].clone();
    assert!(!hints.arr().is_empty());
    assert!(hints.iter().all(|hint| hint["Type"] == "MusicArtist" && hint["Name"] == "Blue Sky"), "{hints}");
    let hint = get("/Search/Hints?searchTerm=noon")["SearchHints"].only().clone();
    assert!(hint["Album"] == "Light" && hint["AlbumArtist"] == "Blue Sky", "{hint}");
    let found = get("/Items?recursive=true&searchTerm=shade")["Items"].clone();
    assert!(!found.arr().is_empty());
    assert!(found.iter().all(|row| row["Type"] == "MusicAlbum" && row["Name"] == "Shade"), "{found}");
    assert_eq!(get("/Search/Hints?searchTerm=credits")["SearchHints"], json!([]));
    assert!(get("/Artists?searchTerm=composer").items().is_empty());

    // Audio tag years join NFO years; the theme song's year stays hidden.
    let years = get("/Years")["Items"].clone();
    assert_eq!(years.col("Name"), ["2004", "2021"]);
    // A request by ID finds years and genres next to titles, in the order it names them.
    let drama = get("/Genres/Drama")["Id"].str().to_string();
    let named = [years[0]["Id"].str(), film, &drama];
    let page = get(&format!("/Items?ids={}", named.join(",")));
    assert!(page["Items"].col("Id") == named && page["TotalRecordCount"] == 3, "{page}");
    assert_eq!(page["Items"].col("Type"), ["Year", "Movie", "Genre"]);
    assert!(get(&format!("/Items?ids={drama}&includeItemTypes=Movie")).items().is_empty());
    // Jellyfin 12.4 details a year with more fields than its list row.
    let year = get("/Years/2021");
    assert!(year["Id"] == years[1]["Id"] && year["Name"] == "2021" && year["Type"] == "Year", "{year}");
    assert_eq!(get("/Years?includeItemTypes=Audio")["Items"], [&years[1]]);
    client.call("GET", "/Years/1999", 404);

    assert_eq!(items(&format!("/Albums/{album}/Similar"), "MusicAlbum"), pick(&albums, &["Shade"]));
    let similar = items(&format!("/Artists/{lead}/Similar"), "MusicArtist");
    assert!(similar["Cloud"] == cloud && similar.values().all(|id| id != lead), "{similar:?}");
    let nothing = json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0});
    for route in ["Items", "Songs", "Artists", "Albums"] {
        assert_eq!(get(&format!("/{route}/{film}/InstantMix")), nothing, "{route}");
    }
    assert_eq!(items(&format!("/Albums/{dawn}/InstantMix"), "Audio"), songs);
    let error = client.call("GET", "/MusicGenres/InstantMix", 400).json();
    assert_eq!(error["errors"], json!({"id": ["The id field is required."]}));
    for path in [
        format!("/Songs/{dawn}/InstantMix"),
        format!("/Albums/{album}/InstantMix"),
        format!("/Artists/{lead}/InstantMix"),
        format!("/Items/{dawn}/InstantMix"),
        "/MusicGenres/Dream%20Pop/InstantMix".into(),
        format!("/MusicGenres/InstantMix?id={}", genre["Id"].str()),
    ] {
        let mix = items(&path, "Audio");
        assert!(!mix.is_empty() && mix.iter().all(|(name, id)| songs.get(name) == Some(id)), "{path} {mix:?}");
    }

    // An artist brings the tracks of their albums to a playlist, whoever performs them.
    let created = client.post("/Playlists", json!({"Name": "Both", "Ids": [lead]}), 200).json();
    let both = get(&format!("/Playlists/{}/Items", created["Id"].str()));
    assert_eq!(Json::from(both["Items"].col("Name")), ["Dawn", "Noon"]);

    // `/Artists` lists who performs a track, `/Artists/AlbumArtists` who an album is filed under.
    let (dusk, retagged) = (media.join("Two/c.flac"), directory.join("retagged.flac"));
    let mut command = ffmpeg();
    command.arg("-i").arg(&dusk).args(["-c", "copy", "-metadata", "album_artist=Ensemble"]);
    crate::harness::run(command.arg(&retagged));
    rename(retagged, &dusk);
    client.refresh();
    assert_eq!(names(&items("/Artists", "MusicArtist")), ["Blue Sky", "Cloud", "Guest"]);
    assert_eq!(names(&items("/Artists/AlbumArtists", "MusicArtist")), ["Blue Sky", "Ensemble"]);

    remove(dusk);
    client.refresh();
    assert_eq!(items("/Items?includeItemTypes=MusicAlbum", "MusicAlbum"), pick(&albums, &["Light"]));
    assert_eq!(names(&items("/Artists", "MusicArtist")), ["Blue Sky", "Guest"]);
    assert_eq!(items("/Items?includeItemTypes=Audio", "Audio"), light);
    server.stop();

    favorites_and_libraries(directory, &password, [lead, album]);

    if cfg!(target_os = "linux") {
        let server = Launch::new(directory, &password).transcode().start();
        conversion(&server.login("viewer", &password), &universal, &compatible, &original);
    }
}

/// Favorites belong to one account. Then the music tabs of a library added from the dashboard.
fn favorites_and_libraries(directory: &Path, password: &str, favorites: [&str; 2]) {
    let server = Launch::new(directory, password).admin().start();
    let client = server.login("viewer", password);
    let listener_password = secret();
    client.post("/Users/New", json!({"Name": "listener", "Password": listener_password}), 200);
    let listener = server.login("listener", &listener_password);
    assert_eq!(listener.get("/Items/Counts?isFavorite=true")["ItemCount"], 0);

    // Opposite changes to the same IDs must reach only the corresponding user's socket.
    let watch = |client: &Client| {
        let socket = Listener::open(&server.address, &format!("/socket?ApiKey={}", client.token()), &[]);
        assert_eq!(socket.status, 101);
        (socket, client.get("/Users/Me")["Id"].clone())
    };
    let changes = |(socket, user): &(Listener, Json)| {
        let mut changes = BTreeMap::new();
        for event in socket.messages() {
            if event.get("MessageType").is_some_and(|kind| *kind == "UserDataChanged") {
                assert_eq!(event["Data"]["UserId"], user, "{event}");
                for row in &event["Data"]["UserDataList"] {
                    changes.insert(row["ItemId"].str().to_string(), row["IsFavorite"].bool());
                }
            }
        }
        changes
    };
    let (owner, other) = (watch(&client), watch(&listener));
    for entity in favorites {
        let state = format!("/UserItems/{entity}/UserData");
        let favorite = format!("/UserFavoriteItems/{entity}");
        assert_eq!(client.get(&state)["IsFavorite"], true);
        assert_eq!(listener.get(&state)["IsFavorite"], false);
        assert_eq!(client.call("DELETE", &favorite, 200).json()["IsFavorite"], false);
        assert_eq!(listener.call("POST", &favorite, 200).json()["IsFavorite"], true);
        assert_eq!(client.get(&state)["IsFavorite"], false);
    }
    wait_until(secs(5), "both users' changes", || changes(&owner).len() == 2 && changes(&other).len() == 2);
    let all = |value: bool| BTreeMap::from(favorites.map(|id| (id.to_string(), value)));
    assert_eq!(changes(&owner), all(false));
    assert_eq!(changes(&other), all(true));
    drop((owner, other));
    assert_eq!(client.get("/Items/Counts?isFavorite=true")["ItemCount"], 0);

    let folder = directory.join("media/One").canonicalize().unwrap();
    let library = query([("name", "Tunes"), ("collectionType", "music"), ("paths", folder.to_str().unwrap())]);
    client.post(format!("/Library/VirtualFolders?{library}"), json!({"LibraryOptions": {}}), 204);
    let libraries = client.get("/Library/VirtualFolders");
    let scope = format!("parentId={}&recursive=true", libraries.sole("Name", "Tunes")["ItemId"].str());
    let names = |path: String| -> BTreeSet<String> {
        client.get(path).items().iter().map(|row| row["Name"].str().into()).collect()
    };
    let set = |names: &[&str]| names.iter().map(|name| name.to_string()).collect::<BTreeSet<_>>();
    assert_eq!(names(format!("/Items?{scope}&includeItemTypes=MusicAlbum")), set(&["Light"]));
    assert_eq!(names(format!("/Artists/AlbumArtists?{scope}")), set(&["Blue Sky"]));
    assert_eq!(names(format!("/Items?{scope}&includeItemTypes=Audio")), set(&["Dawn", "Noon"]));

    let mut command = ffmpeg();
    command.arg("-i").arg(folder.join("a.flac")).args(["-c", "copy"]);
    for tag in [
        "title=Duet",
        "artist=Display / Credit",
        "ARTISTS=Zoe / The ac/dc / Ä/Ö / Ann",
        "album_artist=Zoe / Ann",
        "album=Together",
        "genre=Rock::Pop",
        "composer=June / May",
        "lyrics=Side by side",
    ] {
        command.args(["-metadata", tag]);
    }
    crate::harness::run(command.arg(folder.join("duet.flac")));
    client.refresh();
    let id = items(&client, "/Items?includeItemTypes=Audio", "Audio")["Duet"].clone();
    let song = || client.get(format!("/Items/{id}"));
    assert_eq!(song()["Artists"], json!(["Display / Credit"]));
    let album = song()["AlbumId"].clone();

    let library = &libraries.sole("Name", "Tunes")["ItemId"];
    let options = json!({"Enabled": true, "UseCustomTagDelimiters": true, "CustomTagDelimiters": ["/", "::"],
        "DelimiterWhitelist": ["AC/DC", "ä/ö"], "PreferNonstandardArtistsTag": true});
    client.post("/Library/VirtualFolders/LibraryOptions", json!({"Id": library,"LibraryOptions": options}), 204);
    client.refresh();
    let duet = song();
    assert_eq!(duet["AlbumId"], album);
    assert_eq!(duet["Artists"], json!(["Zoe", "The", "ac/dc", "Ä/Ö", "Ann"]));
    assert_eq!(duet["AlbumArtists"].col("Name"), ["Zoe", "Ann"]);
    assert_eq!(duet["Genres"], json!(["Rock", "Pop"]));
    assert_eq!(duet["People"].sole("Type", "Composer")["Name"], "June / May");
    let album = client.get(format!("/Items/{}", duet["AlbumId"].str()));
    assert_eq!(album["AlbumArtists"], duet["AlbumArtists"]);
    assert_eq!(album["ArtistItems"], duet["ArtistItems"]);
    let listing = client.get(format!("/Items?ids={id}&fields=People"));
    assert_eq!(listing["Items"].only()["People"].sole("Type", "Composer")["Name"], "June / May");
    for (field, route, filter) in [
        ("ArtistItems", "Artists", "artistIds"),
        ("AlbumArtists", "Artists/AlbumArtists", "albumArtistIds"),
        ("GenreItems", "Items", "genreIds"),
    ] {
        let kind = if route == "Items" { "&includeItemTypes=MusicGenre" } else { "" };
        let groups = client.get(format!("/{route}?{scope}{kind}"));
        for credit in &duet[field] {
            let group = credit["Id"].str();
            assert_eq!(groups["Items"].sole("Id", group)["Name"], credit["Name"]);
            let tracks = client.get(format!("/Items?includeItemTypes=Audio&{filter}={group}"));
            assert_eq!(tracks["Items"].only()["Id"], id);
        }
    }

    // A playlist mix and the suggested genres look at every genre of a track, not only the first.
    let mut command = ffmpeg();
    command.arg("-i").arg(folder.join("a.flac")).args(["-map_metadata", "-1", "-c", "copy"]);
    for tag in ["title=Popular", "artist=Blue Sky", "album=Elsewhere", "genre=Pop"] {
        command.args(["-metadata", tag]);
    }
    crate::harness::run(command.arg(folder.join("popular.flac")));
    client.refresh();
    let playlist = client.post("/Playlists", json!({"Name": "Duets", "Ids": [id], "MediaType": "Audio"}), 200).json();
    let mix = client.get(format!("/Playlists/{}/InstantMix", playlist["Id"].str()));
    assert!(mix["Items"].col("Name").iter().any(|name| name == "Popular"), "{mix}");
    let suggested = client.get("/Items/Suggestions?type=Genre&limit=100");
    let suggested = suggested["Items"].col("Name");
    assert!(suggested.iter().any(|name| name == "Pop"), "{suggested:?}");

    // A track that cannot be opened keeps its tags until a later scan can read it.
    let allow = |mode| std::fs::set_permissions(folder.join("duet.flac"), PermissionsExt::from_mode(mode)).unwrap();
    allow(0o000);
    client.post("/Library/VirtualFolders/LibraryOptions", json!({"Id": library,"LibraryOptions": {}}), 204);
    client.refresh();
    assert_eq!(song()["Artists"], duet["Artists"]);
    assert_eq!(client.get(format!("/Audio/{id}/Lyrics"))["Lyrics"].only()["Text"], "Side by side");
    allow(0o644);
    client.refresh();
    assert_eq!(song()["Artists"], json!(["Display / Credit"]));

    // Nor does a failed probe of an unchanged file erase its tags.
    let file = folder.join("duet.flac");
    let (bytes, modified) = (std::fs::read(&file).unwrap(), file.metadata().unwrap().modified().unwrap());
    let fill = |bytes: &[u8]| {
        std::fs::write(&file, bytes).unwrap();
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(modified).unwrap();
    };
    fill(&vec![0; bytes.len()]);
    client.post("/Library/VirtualFolders/LibraryOptions", json!({"Id": library,"LibraryOptions": options}), 204);
    client.refresh();
    assert_eq!(song()["Artists"], json!(["Display / Credit"]));
    fill(&bytes);
    client.refresh();
    assert_eq!(song()["Artists"], duet["Artists"]);
    client.post("/Library/VirtualFolders/LibraryOptions", json!({"Id": library,"LibraryOptions": {}}), 204);
    client.refresh();
    assert_eq!(song()["Artists"], json!(["Display / Credit"]));
    assert_eq!(names(format!("/Artists?{scope}")), set(&["Blue Sky", "Guest", "Display / Credit"]));

    // People set by an edit replace the ones from the tags, in lists too.
    let album_id = song()["AlbumId"].str().to_string();
    let listed = |item: &str| client.get(format!("/Items?ids={item}&fields=People"))["Items"].only()["People"].clone();
    assert_eq!(listed(&id).col("Type"), ["AlbumArtist", "Artist", "Composer"]);
    // The web editor sends back everything it read, so the people of the tags must be accepted.
    for item in [song(), client.get(format!("/Items/{album_id}"))] {
        let route = format!("/Items/{}", item["Id"].str());
        client.post(&route, item.clone(), 204);
        let people = |item: &Json| (item["People"].col("Name"), item["People"].col("Type"));
        assert_eq!(people(&client.get(&route)), people(&item));
    }
    let mut jo_id = String::new();
    for (people, expected) in [(json!([{"Name": "Jo", "Type": "Director"}]), vec!["Jo"]), (json!([]), vec![])] {
        client.post(format!("/Items/{id}"), json!({"Name": "Duet", "People": people}), 204);
        assert_eq!(listed(&id).col("Name"), expected);
        let shown = song()["People"].clone();
        assert_eq!(shown.col("Name"), expected);
        if let Some(first) = shown.arr().first() {
            jo_id = first["Id"].str().to_string();
        }
    }
    let mut dora_id = String::new();
    for (people, expected_names, expected_types) in [
        (json!([{"Name": "Jo", "Type": "Producer", "Role": "Executive"}]), vec!["Jo"], vec!["Producer"]),
        (json!([{"Name": "Dora", "Type": "Producer", "Role": "Executive"}]), vec!["Dora"], vec!["Producer"]),
        (json!([]), vec![], vec![]),
    ] {
        client.post(format!("/Items/{album_id}"), json!({"People": people}), 204);
        let album_listed = listed(&album_id);
        let album_shown = client.get(format!("/Items/{album_id}"))["People"].clone();
        assert_eq!(album_listed.col("Name"), expected_names);
        assert_eq!(album_listed.col("Type"), expected_types);
        assert_eq!(album_shown, album_listed);
        if let Some(first) = album_shown.arr().first() {
            assert_eq!(first["Role"], "Executive");
            if first["Name"] == "Jo" {
                assert_eq!(first["Id"], jo_id);
                assert_eq!(client.get(format!("/Items/{jo_id}"))["Name"], "Jo");
            } else {
                // Replacing Jo removes Jo; album-only Dora resolves across lookup and list routes.
                client.call("GET", format!("/Items/{jo_id}"), 404);
                client.call("GET", "/Persons/Jo", 404);
                dora_id = first["Id"].str().to_string();
                let person = client.get(format!("/Items/{dora_id}"));
                assert_eq!(person["Type"], "Person");
                assert_eq!(person["Name"], "Dora");
                assert_eq!(person["AlbumCount"], 1);
                assert_eq!(person["SongCount"], 0);
                assert_eq!(client.get("/Persons/Dora")["Id"], dora_id);
                assert!(client.get("/Persons")["Items"].col("Name").iter().any(|name| name == "Dora"));
                assert!(
                    client.get("/Persons?personTypes=Producer")["Items"].col("Name").iter().any(|name| name == "Dora")
                );
                assert!(
                    !client.get("/Persons?personTypes=Actor")["Items"].col("Name").iter().any(|name| name == "Dora")
                );
                assert!(
                    client.get("/Items?includeItemTypes=Person")["Items"].col("Name").iter().any(|name| name == "Dora")
                );
                assert_eq!(client.get(format!("/Persons?appearsInItemId={album_id}"))["Items"].col("Name"), ["Dora"]);
                assert!(
                    !client.get(format!("/Persons?appearsInItemId={id}"))["Items"]
                        .col("Name")
                        .iter()
                        .any(|name| name == "Dora")
                );
                assert_eq!(
                    client.get(format!("/Items?personIds={dora_id}&includeItemTypes=MusicAlbum"))["Items"].only()["Id"],
                    album_id
                );
                assert_eq!(
                    client.get("/Items?person=Dora&personTypes=Producer&includeItemTypes=MusicAlbum")["Items"].only()["Id"],
                    album_id
                );
                assert!(client.get(format!("/Items/{dora_id}/Images")).arr().is_empty());
            }
        }
    }
    // Clearing album people removes the album-only person from lookup, lists, and filters.
    client.call("GET", format!("/Items/{dora_id}"), 404);
    client.call("GET", "/Persons/Dora", 404);
    assert!(!client.get("/Persons")["Items"].col("Name").iter().any(|name| name == "Dora"));
    assert!(client.get(format!("/Items?personIds={dora_id}&includeItemTypes=MusicAlbum"))["Items"].arr().is_empty());

    // Albums of one name stay apart when only ARTISTS names who made them.
    for artist in ["Kim", "Lee"] {
        let mut command = ffmpeg();
        command.arg("-i").arg(folder.join("a.flac")).args(["-map_metadata", "-1", "-c", "copy", "-metadata"]);
        command.arg(format!("ARTISTS={artist}")).args(["-metadata", "album=Best of"]);
        crate::harness::run(command.arg(folder.join(format!("{artist}.flac"))));
    }
    client.refresh();
    let albums = client.get(format!("/Items?{scope}&includeItemTypes=MusicAlbum"));
    let best = albums.items().iter().filter(|album| album["Name"] == "Best of");
    let artists: BTreeSet<String> = best.map(|album| album["AlbumArtist"].str().into()).collect();
    assert_eq!(artists, set(&["Kim", "Lee"]));
}
