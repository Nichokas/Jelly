//! Remote search, apply, remote images, library options and similar items through the core providers.
//!
//! The suite checks Jelly against one loopback fake of every provider. The comparison also starts
//! Jellyfin behind a loopback proxy that answers every provider host with the same fake over TLS,
//! signed by a throwaway CA, and compares both servers' answers to the same requests.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::time::Instant;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

use crate::harness::media::{ffmpeg, make, poster};
use crate::harness::providers::{self, ARTIST, Answer, DELUXE, GROUP, OTHER, RELEASE};
use crate::harness::upstream::{self, Jellyfin};
use crate::harness::*;
use crate::json;

const TMDB: &str = "TheMovieDb";
const OMDB: &str = "The Open Movie Database";
const LOCAL: &str = "Local Genre/Tag";
const HOSTS: [&str; 9] = [
    "api.themoviedb.org",
    "image.tmdb.org",
    "www.omdbapi.com",
    "m.media-amazon.com",
    "www.theaudiodb.com",
    "r2.theaudiodb.com",
    "musicbrainz.org",
    "raw.githubusercontent.com",
    "labs.api.listenbrainz.org",
];
const IMAGE_QUERIES: [&str; 15] = [
    "/RemoteImages/Providers",
    "/RemoteImages",
    "/RemoteImages?type=Primary",
    "/RemoteImages?includeAllLanguages=true&type=Primary&startIndex=1&limit=2",
    "/RemoteImages?providerName=The%20Open%20Movie%20Database",
    "/RemoteImages?type=Backdrop&limit=1",
    "/RemoteImages?type=Disc",
    "/RemoteImages?providerName=x",
    "/RemoteImages?providerName=",
    "/RemoteImages?type=",
    "/RemoteImages?type=primary",
    "/RemoteImages?startIndex=&limit=",
    "/RemoteImages?type=Primary&includeAllLanguages=true&startIndex=-1",
    "/RemoteImages?type=Primary&includeAllLanguages=true&limit=-1",
    "/RemoteImages?type=Primary&includeAllLanguages=True",
];

/// Sends a request to one of the servers: its path, a body to POST and the expected status.
type Call<'a> = &'a dyn Fn(&str, Option<Json>, u16) -> Json;

fn fixture(media: &Path) {
    for title in ["Garden (2024)", "Meadow (2023)"] {
        let film = mkdir(media.join("movies").join(title)).join(format!("{title}.mp4"));
        make("-f lavfi -i testsrc2=size=160x90:rate=12 -t 2 -c:v libx264 -pix_fmt yuv420p", film);
    }
    for (folder, artist, id) in [("Light", "Sam Kit", None), ("Other", "Sam Kitt", Some(OTHER)), ("Zed", "Zed", None)] {
        let mut tags = vec![
            "title=Track".to_string(),
            format!("artist={artist}"),
            format!("album_artist={artist}"),
            format!("album={folder}"),
        ];
        if let Some(id) = id {
            tags.extend([format!("MUSICBRAINZ_ARTISTID={id}"), format!("MUSICBRAINZ_ALBUMARTISTID={id}")]);
        }
        let mut command = ffmpeg();
        command.args(["-f", "lavfi", "-i", "sine=frequency=440", "-t", "1"]);
        command.args(tags.iter().flat_map(|tag| ["-metadata", tag]));
        crate::harness::run(command.arg(mkdir(media.join("music").join(folder)).join("a.flac")));
    }
}

fn launch(directory: &Path, password: &str, gateway: &Fake) -> Launch {
    let offline = Launch::new(directory, password).user("editor").admin();
    ["TMDB", "OMDB", "MUSICBRAINZ", "AUDIODB", "STUDIO_ARTWORK", "LISTENBRAINZ"]
        .iter()
        .fold(offline, |launch, name| launch.set(&format!("JFRS_{name}_GATEWAY"), gateway.address()))
        .set("JFRS_TMDB_AUTO", "0")
}

fn call_jelly(client: &Client, path: &str, body: Option<Json>, status: u16) -> Json {
    let reply = match body {
        Some(body) => client.post(path, body, status),
        None => client.call("GET", path, status),
    };
    if reply.body.is_empty() { Json::Null } else { reply.json() }
}

struct Ids {
    movie: String,
    meadow: String,
    album: String,
    artist: String,
}

/// The fixture's items, or None while the scan has not found all of them.
fn find_items(call: Call) -> Option<Ids> {
    let find = |path: &str, matches: &dyn Fn(&str) -> bool| {
        let page = call(path, None, 200);
        let item = page.items().iter().find(|item| matches(item["Name"].str()))?;
        Some(item["Id"].str().to_string())
    };
    let film = |title: &str| {
        find("/Items?recursive=true&includeItemTypes=Movie", &|name| name.split(" (").next() == Some(title))
    };
    Some(Ids {
        movie: film("Garden")?,
        meadow: film("Meadow")?,
        album: find("/Items?recursive=true&includeItemTypes=MusicAlbum", &|name| name == "Light")?,
        artist: find("/Artists", &|name| name == "Sam Kit")?,
    })
}

/// A search result to apply.
fn choice(provider: &str, name: &str, ids: Json) -> Json {
    json!({"Name": name, "ProviderIds": ids, "SearchProviderName": provider})
}

fn apply(call: Call, item: &str, body: Json) {
    call(&format!("/Items/RemoteSearch/Apply/{item}"), Some(body), 204);
}

fn apply_films(call: Call, ids: &Ids) {
    apply(call, &ids.movie, choice(TMDB, "Garden", json!({"Tmdb": "123"})));
    apply(call, &ids.meadow, choice(TMDB, "Meadow", json!({"Tmdb": "456"})));
}

fn apply_music(call: Call, ids: &Ids) {
    let release = json!({"MusicBrainzAlbum": DELUXE, "MusicBrainzReleaseGroup": GROUP});
    apply(call, &ids.album, choice("MusicBrainz", "Light", release));
    apply(call, &ids.artist, choice("MusicBrainz", "Sam Kit", json!({"MusicBrainzArtist": ARTIST})));
}

fn searches() -> Vec<(&'static str, Json)> {
    let named = |name: &str| json!({"SearchInfo": {"Name": name}});
    let with_ids = |name: &str, ids: Json| json!({"SearchInfo": {"Name": name, "ProviderIds": ids}});
    let only = |name: &str, provider: &str| named(name).with("SearchProviderName", provider);
    vec![
        ("Movie", named("Garden")),
        ("Movie", named("Garden (2024)")),
        ("Movie", with_ids("Garden", json!({"Tmdb": "123"}))),
        ("Movie", with_ids("Garden", json!({"Imdb": "tt12345"}))),
        ("Movie", only("Garden", OMDB)),
        ("Movie", named("Nothing")),
        ("Trailer", named("Garden")),
        ("Person", named("Alex")),
        ("BoxSet", named("Garden")),
        ("MusicArtist", named("Sam Kit")),
        ("MusicArtist", only("Sam Kit", "TheAudioDB")),
        ("MusicArtist", with_ids("x", json!({"MusicBrainzArtist": ARTIST}))),
        ("MusicAlbum", json!({"SearchInfo": {"Name": "Light", "AlbumArtists": ["Sam Kit"]}})),
        ("MusicAlbum", with_ids("Light", json!({"MusicBrainzAlbumArtist": ARTIST}))),
        ("MusicAlbum", with_ids("Light", json!({"MusicBrainzReleaseGroup": GROUP}))),
        ("MusicAlbum", with_ids("Light", json!({"MusicBrainzAlbum": RELEASE}))),
        ("Book", named("Garden")),
        ("MusicVideo", named("Garden")),
    ]
}

/// A server's answers to the searches and image queries, keyed by request.
fn observe(call: Call, ids: &Ids) -> Map {
    let mut seen = Map::new();
    for (kind, body) in searches() {
        let found = call(&format!("/Items/RemoteSearch/{kind}"), Some(body.clone()), 200);
        seen.insert(format!("{kind} {body}"), found);
    }
    for (label, item) in [("movie", &ids.movie), ("album", &ids.album), ("artist", &ids.artist)] {
        for query in IMAGE_QUERIES {
            seen.insert(format!("{label}{query}"), call(&format!("/Items/{item}{query}"), None, 200));
        }
    }
    seen
}

/// Applies a Garden result after switching the film's metadata language.
fn apply_in_language(call: Call, item: &str, language: &str, provider: &str) {
    let detail = format!("/Items/{item}");
    call(&detail, Some(call(&detail, None, 200).with("PreferredMetadataLanguage", language)), 204);
    let ids = if provider == OMDB { json!({"Imdb": "tt12345"}) } else { json!({"Tmdb": "123"}) };
    let path = format!("/Items/RemoteSearch/Apply/{item}?replaceAllImages=false");
    call(&path, Some(choice(provider, "Garden", ids)), 204);
}

fn details(call: Call, item: &str) -> Json {
    let found = call(&format!("/Items/{item}"), None, 200);
    let field = |key: &str| found.get(key);
    json!({"Name": field("Name"), "Overview": field("Overview"), "CommunityRating": field("CommunityRating"),
        "OfficialRating": field("OfficialRating"), "Genres": field("Genres")})
}

/// What Jellyfin 12.4.0 stored after each apply in a language, measured with this fixture.
fn applied() -> [(&'static str, &'static str, Json); 4] {
    let tmdb = json!({"Name": "Garden", "Overview": "Plot", "CommunityRating": 7.1, "OfficialRating": "PG-13",
        "Genres": ["Drama"]});
    let omdb = json!({"Name": "Garden OMDb", "Overview": "OMDb plot", "CommunityRating": 7.9,
        "OfficialRating": "PG-13", "Genres": ["Drama", "Mystery"]});
    let german = tmdb.with("OfficialRating", Json::Null);
    [("en", OMDB, omdb), ("en", TMDB, tmdb), ("de", OMDB, german.with("CommunityRating", 7.9)), ("de", TMDB, german)]
}

/// Enables TMDb and ListenBrainz similar items, TheAudioDB metadata and album discs.
fn configure(call: Call) {
    let options = |kind: &str, metadata: &[&str], images: &[&str], similar: &[&str], image_options: Json| {
        json!({"Type": kind, "MetadataFetchers": metadata, "MetadataFetcherOrder": metadata,
            "ImageFetchers": images, "ImageFetcherOrder": images, "SimilarItemProviders": similar,
            "SimilarItemProviderOrder": [], "ImageOptions": image_options})
    };
    let (film, music, none) = ([TMDB, OMDB], ["MusicBrainz", "TheAudioDB"], json!([]));
    let discs = json!([{"Type": "Disc", "Limit": 1, "MinWidth": 0}]);
    let movies = json!([options("Movie", &film, &film, &[TMDB, LOCAL], none.clone())]);
    let songs = json!([
        options("MusicArtist", &music, &["TheAudioDB"], &["ListenBrainz", LOCAL], none),
        options("MusicAlbum", &music, &["TheAudioDB"], &[], discs),
    ]);
    for folder in &call("/Library/VirtualFolders", None, 200) {
        let types = match &folder["CollectionType"] {
            kind if *kind == "movies" => &movies,
            kind if *kind == "music" => &songs,
            _ => continue,
        };
        let current = folder.get("LibraryOptions").filter(|options| options.truthy()).cloned();
        let options = current.unwrap_or(json!({})).with("TypeOptions", types);
        let body = json!({"Id": folder["ItemId"], "LibraryOptions": options});
        call("/Library/VirtualFolders/LibraryOptions", Some(body), 204);
    }
}

/// The core metadata fetchers and similar item providers each library type offers.
fn available(call: Call) -> Json {
    let known = [TMDB, OMDB, "MusicBrainz", "TheAudioDB", "ListenBrainz", LOCAL];
    let libraries = [
        ("movies", &["Movie"][..]),
        ("tvshows", &["Series", "Season", "Episode"]),
        ("music", &["MusicArtist", "MusicAlbum"]),
    ];
    let mut found = Map::new();
    for new in [false, true] {
        for (collection, kinds) in libraries {
            let path = format!("/Libraries/AvailableOptions?libraryContentType={collection}&isNewLibrary={new}");
            for entry in &call(&path, None, 200)["TypeOptions"] {
                let kind = entry["Type"].str();
                if !kinds.contains(&kind) {
                    continue;
                }
                let offered = |key: &str| -> Vec<Json> {
                    let options = entry.get(key).map(Json::arr).into_iter().flatten();
                    let core = options.filter(|option| known.contains(&option["Name"].str()));
                    core.map(|option| json!([option["Name"], option["DefaultEnabled"]])).collect()
                };
                found.insert(
                    format!("{kind} new={new}"),
                    json!({"MetadataFetchers": offered("MetadataFetchers"),
                           "SimilarItemProviders": offered("SimilarItemProviders")}),
                );
            }
        }
    }
    Json::Obj(found)
}

/// The details a provider refresh sets, without empty values.
fn entity(call: Call, item: &str) -> Json {
    let found = call(&format!("/Items/{item}"), None, 200);
    let filled = |key: &str| found.get(key).filter(|value| value.truthy());
    let mut result = Map::new();
    for key in [
        "Name",
        "Overview",
        "ProductionYear",
        "PremiereDate",
        "EndDate",
        "Genres",
        "Tags",
        "ProductionLocations",
        "ProviderIds",
    ] {
        result.extend(filled(key).map(|value| (key.to_string(), value.clone())));
    }
    result.extend(filled("Studios").map(|studios| ("Studios".to_string(), studios.col("Name").into())));
    let mut images: Vec<_> = filled("ImageTags").map(|tags| tags.obj().keys().cloned().collect()).unwrap_or_default();
    images.sort();
    images.extend(filled("BackdropImageTags").map(|_| "Backdrop".to_string()));
    result.insert("Images".into(), images.into());
    Json::Obj(result)
}

/// Person, album and artist applies, studio images and similar items, before and after the
/// libraries enable more providers. Run it after the films have their TMDb ids. `settle` is how
/// long the server needs to finish an apply, in milliseconds.
fn scenario(call: Call, ids: &Ids, settle: u64) -> Map {
    let mut seen = Map::from([("AvailableOptions".to_string(), available(call))]);
    let mut record = |label: &str, value: Json| {
        seen.insert(label.into(), value);
    };
    let names = |path: String| Json::from(call(&path, None, 200)["Items"].col("Name"));
    let named = |path: &str, name: &str| call(path, None, 200)["Items"].find("Name", name)["Id"].str().to_string();
    record("Similar movie, default options", names(format!("/Movies/{}/Similar", ids.movie)));
    record("Similar artist, default options", names(format!("/Artists/{}/Similar", ids.artist)));
    let studio = format!("/Items/{}/RemoteImages", named("/Studios?searchTerm=Garden", "Garden Works"));
    record("Studio images", call(&studio, None, 200));
    record("Studio image providers", call(&format!("{studio}/Providers"), None, 200));
    let person = named("/Persons?searchTerm=Alex", "Alex Ray");
    apply(call, &person, choice(TMDB, "Alex Ray", json!({"Tmdb": "44"})));
    pause(settle);
    record("Person after apply", entity(call, &person));
    apply(call, &format!("{person}?replaceAllImages=false"), json!({"ProviderIds": {}}));
    pause(settle);
    record("Person after apply without ids", entity(call, &person));
    apply_music(call, ids);
    pause(settle);
    record("Album after apply, default options", entity(call, &ids.album));
    record("Artist after apply, default options", entity(call, &ids.artist));
    configure(call);
    record("Similar movie, TMDb enabled", names(format!("/Movies/{}/Similar", ids.movie)));
    record("Similar item route, TMDb enabled", names(format!("/Items/{}/Similar", ids.movie)));
    record("Similar of a movie without recommendations", names(format!("/Movies/{}/Similar", ids.meadow)));
    apply_music(call, ids);
    pause(settle);
    record("Album after apply, TheAudioDB enabled", entity(call, &ids.album));
    record("Artist after apply, TheAudioDB enabled", entity(call, &ids.artist));
    seen
}

/// What Jellyfin 12.4.0 answered in the scenario with this fixture. The comparison writes its
/// answers to `$JFRS_RECORD`, to update these.
fn expected_scenario() -> Vec<(&'static str, Json)> {
    let options =
        |metadata: Json, similar: Json| json!({"MetadataFetchers": metadata, "SimilarItemProviders": similar});
    let film = |tmdb: bool, omdb: bool| json!([[TMDB, tmdb], [OMDB, omdb]]);
    let music = |audiodb: bool| json!([["MusicBrainz", true], ["TheAudioDB", audiodb]]);
    let like_films = json!([[TMDB, false], [LOCAL, true]]);
    let like_artists = json!([["ListenBrainz", false], [LOCAL, true]]);
    let like_albums = json!([[LOCAL, true]]);
    let available = json!({
        "Movie new=false": options(film(true, true), like_films.clone()),
        "Movie new=true": options(film(true, false), like_films.clone()),
        "Series new=false": options(film(true, true), like_films.clone()),
        "Series new=true": options(film(true, false), like_films),
        "Season new=false": options(json!([[TMDB, true]]), json!([])),
        "Season new=true": options(json!([[TMDB, false]]), json!([])),
        "Episode new=false": options(film(true, true), json!([])),
        "Episode new=true": options(film(false, false), json!([])),
        "MusicArtist new=false": options(music(false), like_artists.clone()),
        "MusicArtist new=true": options(music(true), like_artists),
        "MusicAlbum new=false": options(music(false), like_albums.clone()),
        "MusicAlbum new=true": options(music(true), like_albums)
    });
    let person = json!({"Name": "Alex Ray", "Overview": "Alex grows things.",
        "PremiereDate": "1980-02-03T00:00:00.0000000Z", "ProductionLocations": ["Lisbon, Portugal"],
        "Images": ["Primary"]});
    let album = json!({"Name": "Light", "ProductionYear": 2018, "PremiereDate": "2018-11-30T00:00:00.0000000Z",
        "Genres": ["ambient"], "Tags": ["warm"], "Studios": ["Quiet Label"], "Images": ["Primary"],
        "ProviderIds": {"MusicBrainzAlbum": DELUXE, "MusicBrainzReleaseGroup": GROUP}});
    let artist = json!({"Name": "Sam Kit", "Overview": "Bio", "ProductionYear": 1999,
        "PremiereDate": "1999-05-01T00:00:00.0000000Z", "EndDate": "2021-07-04T00:00:00.0000000Z",
        "Genres": ["indie"], "Tags": ["loud"], "ProductionLocations": ["Leeds"],
        "Images": ["Logo", "Primary", "Backdrop"],
        "ProviderIds": {"AudioDbArtist": "111", "MusicBrainzArtist": ARTIST}});
    let full_album = album.merged(json!({"Overview": "An album.", "Images": ["Disc", "Primary"],
        "ProviderIds": {"AudioDbAlbum": "222", "AudioDbArtist": "111", "MusicBrainzAlbum": DELUXE,
                        "MusicBrainzAlbumArtist": ARTIST, "MusicBrainzReleaseGroup": GROUP}}));
    vec![
        ("AvailableOptions", available),
        ("Similar movie, default options", json!([])),
        ("Similar artist, default options", json!([])),
        ("Studio images", json!({"Images": [], "Providers": ["Artwork Repository"], "TotalRecordCount": 0})),
        ("Studio image providers", json!([{"Name": "Artwork Repository", "SupportedImages": ["Thumb"]}])),
        ("Person after apply", person.with("ProviderIds", json!({"Imdb": "nm0000044", "Tmdb": "44"}))),
        ("Person after apply without ids", person),
        ("Album after apply, default options", album),
        ("Artist after apply, default options", artist.clone()),
        ("Similar movie, TMDb enabled", json!(["Meadow"])),
        ("Similar item route, TMDb enabled", json!(["Meadow"])),
        ("Similar of a movie without recommendations", json!([])),
        ("Album after apply, TheAudioDB enabled", full_album),
        ("Artist after apply, TheAudioDB enabled", artist),
    ]
}

/// Spot checks of the answers that Jellyfin 12.4 gives with this fixture.
fn check_answers(seen: &Map) {
    let search = |kind: &str, info: Json| &seen[&format!("{kind} {}", json!({"SearchInfo": info}))];
    let movie = search("Movie", json!({"Name": "Garden"}));
    assert_eq!(
        Json::from(movie.cols(&["SearchProviderName", "ProviderIds"])),
        json!([[TMDB, {"Tmdb": "123"}], [OMDB, {"Imdb": "tt12345"}], [OMDB, {"Imdb": "tt99999"}]])
    );
    assert_eq!(movie[0]["PremiereDate"], "2024-04-13T00:00:00.0000000Z");
    assert!(movie[0]["Artists"] == json!([]) && !movie[2].has("ImageUrl"), "{movie}");
    // The OMDb title search result shares the IMDb id, so it folds into the TMDb result.
    let by_id = search("Movie", json!({"Name": "Garden", "ProviderIds": {"Tmdb": "123"}}));
    assert_eq!(Json::from(by_id.col("ProviderIds")), json!([{"Tmdb": "123", "Imdb": "tt12345"}, {"Imdb": "tt99999"}]));
    let artist = &search("MusicArtist", json!({"Name": "Sam Kit"}))[0];
    assert_eq!(artist["ProviderIds"], json!({"MusicBrainzArtist": ARTIST, "AudioDbArtist": "111"}));
    assert_eq!(artist["ImageUrl"], "https://r2.theaudiodb.com/images/media/artist/thumb/sam.png");
    assert!(!artist.has("Overview"), "{artist}");
    let album = search("MusicAlbum", json!({"Name": "Light", "AlbumArtists": ["Sam Kit"]})).only();
    assert_eq!(
        album["AlbumArtist"],
        json!({"Name": "Sam Kit", "ProviderIds": {"MusicBrainzArtist": ARTIST}, "Artists": []})
    );
    assert_eq!(Json::from(album["Artists"].col("Name")), ["Sam Kit", "Guest"]);
    assert_eq!(*search("Book", json!({"Name": "Garden"})), json!([]));

    // Checks the file names and the total of one answer about the film's images.
    let listed = |query: &str, names: &[&str], total: usize| {
        let answer = &seen[&format!("movie/RemoteImages{query}")];
        let urls = answer["Images"].iter().map(|image| image["Url"].str());
        let files: Vec<_> = urls.map(|url| url.rsplit('/').next().unwrap()).collect();
        assert!(files == names && answer["TotalRecordCount"] == total, "{query}: {answer}");
        answer
    };
    let images = listed("", &["p1.png", "b1.png", "p3.png", "poster.png"], 4);
    assert_eq!(images["Providers"], [TMDB, OMDB]);
    let backdrop = &images["Images"][1];
    assert!(backdrop["Language"] == "" && backdrop["ThumbnailUrl"].str().ends_with("/w780/b1.png"), "{backdrop}");
    assert_eq!(
        seen["movie/RemoteImages/Providers"],
        json!([{"Name": TMDB, "SupportedImages": ["Primary", "Backdrop", "Logo", "Thumb"]},
               {"Name": OMDB, "SupportedImages": ["Primary"]}])
    );
    let primary = listed("?type=Primary", &["p1.png", "p3.png", "poster.png"], 3);
    listed("?includeAllLanguages=true&type=Primary&startIndex=1&limit=2", &["p3.png", "p2.png"], 4);
    let empty = |providers: &Json| json!({"Images": [], "Providers": providers, "TotalRecordCount": 0});
    assert_eq!(seen["movie/RemoteImages?providerName=x"], empty(&images["Providers"]));
    assert_eq!(seen["movie/RemoteImages?type=Disc"], empty(&json!([])));
    for query in ["?providerName=", "?type=", "?startIndex=&limit="] {
        assert_eq!(seen[&format!("movie/RemoteImages{query}")], images, "{query}");
    }
    assert_eq!(seen["movie/RemoteImages?type=primary"], primary);
    let all = ["p1.png", "p3.png", "p2.png", "poster.png"];
    listed("?type=Primary&includeAllLanguages=true&startIndex=-1", &all, 4);
    listed("?type=Primary&includeAllLanguages=True", &all, 4);
    listed("?type=Primary&includeAllLanguages=true&limit=-1", &[], 4);
    let named = listed("?providerName=The%20Open%20Movie%20Database", &["poster.png"], 1);
    assert_eq!(named["Providers"], images["Providers"]);
    assert_eq!(listed("?type=Backdrop&limit=1", &["b1.png"], 1)["Providers"], [TMDB]);
    let backdrops = seen["artist/RemoteImages"]["Images"].iter().filter(|image| image["Type"] == "Backdrop");
    assert_eq!(backdrops.count(), 3);
}

/// Waits until `read` returns `expected`, because the worker merges some data after an apply.
fn settle(expected: &Json, read: impl Fn() -> Json) {
    let deadline = Instant::now() + secs(10);
    loop {
        let found = read();
        if found == *expected {
            return;
        }
        assert!(Instant::now() < deadline, "{found} is not {expected}");
        pause(50);
    }
}

fn apply_metadata(call: Call, movie: &str) {
    let path = format!("/Items/{movie}");
    assert_eq!(call(&path, None, 200)["ProviderIds"], json!({}));
    apply(call, movie, json!({"Name": "The Meadow", "Overview": "A field in spring.", "ProviderIds": {}}));
    let film = call(&path, None, 200);
    assert_eq!(film["Name"], "The Meadow");
    assert_eq!(film["Overview"], "A field in spring.");
    call(&path, Some(json!({"LockedFields": ["Name"]})), 204);
    apply(call, movie, json!({"Name": "A different title", "Overview": "A field in winter."}));
    let film = call(&path, None, 200);
    assert_eq!(film["Name"], "The Meadow");
    assert_eq!(film["Overview"], "A field in winter.");
    call(&path, Some(json!({"LockedFields": []})), 204);
}

fn apply_facets(call: Call) {
    for (list, name, overview) in [
        ("/Studios", "Garden Works", "Independent film studio."),
        ("/Genres", "Drama", "Stories about human conflict."),
    ] {
        let items = call(list, None, 200);
        let id = items["Items"].find("Name", name)["Id"].str();
        let path = format!("/Items/{id}");
        let result = choice("Film catalog", name, json!({"Catalog": "42"})).with("Overview", overview);
        apply(call, id, result.clone());
        let item = call(&path, None, 200);
        assert_eq!(item["Overview"], overview);
        assert_eq!(item["ProviderIds"]["Catalog"], "42");
        call(&path, Some(json!({"LockedFields": ["Overview"]})), 204);
        apply(call, id, json!({"Overview": "Revised description", "ProductionYear": 1998}));
        let item = call(&path, None, 200);
        assert_eq!(item["Overview"], overview);
        assert_eq!(item["ProductionYear"], 1998);
        assert_eq!(item["ProviderIds"]["Catalog"], "42");
        call(&path, Some(json!({"LockData": true})), 204);
        apply(call, id, result.with("ProductionYear", 2001));
        assert_eq!(call(&path, None, 200)["ProductionYear"], 1998);
    }
}

pub fn run(directory: &Path) {
    fixture(&directory.join("media"));
    let png = poster(directory.join("art.png"));
    let password = secret();
    let outside = "https://example.invalid/image.png";
    let gateway = providers::fake(
        &png,
        vec![
            Answer::json(
                "www.omdbapi.com",
                "/",
                "s=Other",
                json!({"Search": [{"Title": "Other", "imdbID": "tt123", "Poster": outside}]}),
            ),
            Answer::json(
                "*",
                "/api/v1/json/KEY/search.php",
                "s=Other",
                json!({"artists": [{"idArtist": "42", "strArtist": "Other", "strArtistThumb": outside}]}),
            ),
            Answer::json(
                "*",
                "/3/movie/456/recommendations",
                "page=1",
                json!({"total_pages": 2, "results": [{"title": "Other"}]}),
            ),
        ],
    );
    let server = launch(directory, &password, &gateway).set("JFRS_OMDB_CAST", "1").start();
    let client = server.login("editor", &password);
    let get = |path: &str| client.get(path);
    let call: Call = &|path, body, status| call_jelly(&client, path, body, status);
    let ids = find_items(call).expect("the scan found the fixture");
    apply_metadata(call, &ids.meadow);
    apply_films(call, &ids);
    apply_facets(call);
    check_answers(&observe(call, &ids));
    for (kind, provider) in [("Movie", OMDB), ("MusicArtist", "TheAudioDB")] {
        let body = json!({"SearchInfo": {"Name": "Other"}, "SearchProviderName": provider});
        let hits = call(&format!("/Items/RemoteSearch/{kind}"), Some(body), 200);
        assert_eq!(hits.only()["Name"], "Other");
        assert!(!hits.only().has("ImageUrl"), "{hits}");
    }
    let route = format!("/Items/{}", ids.movie);
    // An optional enum reads an unknown name as no filter in Jellyfin 12.4.
    assert!(client.get(format!("{route}/RemoteImages?type=NoSuch"))["Providers"].truthy());
    for (language, provider, expected) in applied() {
        apply_in_language(call, &ids.movie, language, provider);
        settle(&expected, || details(call, &ids.movie));
    }
    // OMDb cast and crew fill an empty cast with JFRS_OMDB_CAST=1.
    let cast = json!([
        ["Ava Ray", "Actor"],
        ["Noor Sun", "Actor"],
        ["Dana Lee", "Director"],
        ["Wes Ink", "Writer"],
        ["Ola Pen", "Writer"]
    ]);
    settle(&cast, || get(&route)["People"].cols(&["Name", "Type"]).into());

    // An artist takes the applied MusicBrainz id over its file tag.
    let artists = get("/Artists");
    let kitt = artists["Items"].find("Name", "Sam Kitt")["Id"].str();
    apply(call, kitt, json!({"ProviderIds": {"MusicBrainzArtist": ARTIST}}));
    assert_eq!(get("/Artists/Sam%20Kitt")["ProviderIds"]["MusicBrainzArtist"], ARTIST);
    apply(call, kitt, json!({"ProviderIds": {"MusicBrainzArtist": OTHER}}));
    // A result with nothing to apply changes nothing, as in Jellyfin.
    apply(call, &ids.movie, json!({"Name": "", "ProviderIds": {}}));
    settle(&ARTIST.into(), || get("/Artists/Sam%20Kit")["ProviderIds"].get("MusicBrainzArtist").cloned().into());

    // Each scenario answer matches what Jellyfin 12.4 gave with this fixture.
    let found = scenario(call, &ids, 2000);
    for (label, expected) in expected_scenario() {
        assert_eq!(found[label], expected, "{label}");
    }

    // With ListenBrainz enabled for artists, library artists with matching MusicBrainz ids come first.
    let similar = get(&format!("/Artists/{}/Similar?limit=5", ids.artist));
    assert_eq!(similar["Items"][0]["Name"], "Sam Kitt");
    let rest = get(&format!("/Artists/{}/Similar?startIndex=1", ids.artist));
    assert_eq!(rest["TotalRecordCount"], similar["TotalRecordCount"]);
    let log = gateway.log();
    let pages: Vec<_> =
        log.iter().filter(|r| r.path() == "/3/movie/456/recommendations").map(|r| r.param("page").unwrap()).collect();
    assert_eq!(pages, ["1"]);
    let asked: Vec<_> = log.iter().filter(|request| request.path() == "/similar-artists/json").collect();
    assert!(asked.len() == 1 && asked[0].query().contains("algorithm=session_based_days_1825"), "{asked:?}");
    let disc = query([("type", "Disc"), ("imageUrl", "https://r2.theaudiodb.com/images/media/album/cdart/light.png")]);
    client.call("POST", format!("/Items/{}/RemoteImages/Download?{disc}", ids.album), 204);
    server.stop();
    let table = providers::table(&png, vec![]);
    for request in gateway.log() {
        let path = providers::path(&request);
        let image = path.starts_with("/images/") || path.starts_with("/t/p/");
        assert!(image || table.iter().any(|answer| answer.path == path), "{path} has no answer");
    }
    drop(gateway);

    let server = Launch::new(directory, &password).user("editor").start();
    let client = server.login("editor", &password);
    let names = [TMDB, OMDB];
    let catalog = client.get(format!("{route}/RemoteImages/Providers"));
    assert_eq!(Json::from(catalog.col("Name")), names);
    for (value, expected) in [("0", &names[..]), ("2", &[TMDB]), ("13", &[]), ("-1", &[])] {
        let result = client.get(format!("{route}/RemoteImages?type={value}"));
        assert_eq!(result["Providers"], *expected, "{value}");
    }
    for query in ["", "?providerName=x"] {
        let offline = client.get(format!("{route}/RemoteImages{query}"));
        assert_eq!(offline, json!({"Providers": names, "Images": [], "TotalRecordCount": 0}));
    }
}

/// Creates a throwaway CA, `ca.pem`, and a certificate for every provider host that it signs.
#[allow(
    deprecated,
    reason = "rustls deprecates ring for lacking post-quantum key exchange, which loopback does not need"
)]
fn certificate(directory: &Path) -> ServerConfig {
    let openssl = |arguments: &str| {
        crate::harness::run(Command::new("openssl").args(arguments.split(' ')).current_dir(directory));
    };
    openssl(
        "req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 2 -subj /CN=Jelly-check-CA \
         -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign",
    );
    openssl("req -newkey rsa:2048 -nodes -keyout leaf.key -out leaf.csr -subj /CN=providers");
    let names = HOSTS.map(|host| format!("DNS:{host}")).join(",");
    write(directory.join("leaf.cnf"), format!("subjectAltName={names}\nextendedKeyUsage=serverAuth\n"));
    openssl("x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out leaf.pem -days 2 -extfile leaf.cnf");
    let chain = vec![CertificateDer::from_pem_file(directory.join("leaf.pem")).unwrap()];
    let key = PrivateKeyDer::from_pem_file(directory.join("leaf.key")).unwrap();
    ServerConfig::builder().with_no_client_auth().with_single_cert(chain, key).unwrap()
}

/// Accepts one tunnel to a provider host and answers the requests inside it.
fn tunnel(mut stream: TcpStream, config: Arc<ServerConfig>, table: &[Answer]) -> io::Result<()> {
    // The client starts TLS after the answer, so nothing may be read past the blank line.
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head);
    let host = head.strip_prefix("CONNECT ").and_then(|rest| rest.split(':').next()).unwrap_or("");
    if !HOSTS.contains(&host) {
        return stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    }
    stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n")?;
    let session = ServerConnection::new(config).map_err(io::Error::other)?;
    converse(StreamOwned::new(session, stream), &|request| providers::reply(table, Some(host), request))
}

/// An HTTPS proxy that answers for every provider. It runs until the program ends.
fn proxy(config: ServerConfig, table: Vec<Answer>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let port = listener.local_addr().unwrap().port();
    let (config, table) = (Arc::new(config), Arc::new(table));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (config, table) = (config.clone(), table.clone());
            std::thread::spawn(move || tunnel(stream, config, &table));
        }
    });
    port
}

/// Starts Jellyfin with the fixture's libraries, behind the proxy.
fn start_jellyfin(binary: &Path, root: &Path, png: &[u8]) -> Jellyfin {
    let config = certificate(root);
    let proxy = format!("http://127.0.0.1:{}", proxy(config, providers::table(png, vec![])));
    let port = free_port();
    let mut command = upstream::command(binary, &root.join("upstream"), port);
    command
        .current_dir(root)
        .env("HTTPS_PROXY", &proxy)
        .env("HTTP_PROXY", &proxy)
        .env("NO_PROXY", "")
        .env("SSL_CERT_FILE", root.join("ca.pem"))
        .env("SSL_CERT_DIR", mkdir(root.join("nocerts")))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let process = Process::spawn(&mut command).grace(secs(30));
    let address = format!("127.0.0.1:{port}");
    let token = upstream::complete_wizard(&address, "viewer", &secret());
    let jellyfin = Jellyfin { address, token, _process: process };
    for name in ["movies", "music"] {
        let paths = root.join("media").join(name);
        let folder = query([("name", name), ("collectionType", name), ("paths", paths.to_str().unwrap())]);
        jellyfin.post(&format!("/Library/VirtualFolders?{folder}"), json!({"LibraryOptions": {}}));
    }
    upstream::request(&jellyfin.address, "POST", "/Library/Refresh", None, Some(&jellyfin.token));
    jellyfin
}

/// Jellyfin's answers, and what it stored for each of [`applied`].
fn observe_jellyfin(binary: &Path, root: &Path, png: &[u8]) -> (Map, Vec<Json>) {
    let jellyfin = start_jellyfin(binary, root, png);
    let call: Call = &|path, body, _| match body {
        Some(body) => jellyfin.post(path, body),
        None => jellyfin.get(path),
    };
    let ids = wait_for(secs(180), "Jellyfin's scan of the fixture", || {
        pause(1000);
        // Artist ids and images come from the providers after the scan.
        find_items(call).filter(|ids| jellyfin.get(&format!("/Items/{}", ids.artist))["ImageTags"].has("Primary"))
    });
    apply_films(call, &ids);
    pause(3000);
    let mut seen = observe(call, &ids);
    let stored = applied().map(|(language, provider, _)| {
        // Jellyfin caches OMDb records on disk, so drop them first.
        let cache = root.join("upstream/cache/omdb");
        if cache.exists() {
            listdir(&cache).iter().filter(|name| name.ends_with(".json")).for_each(|name| remove(cache.join(name)));
        }
        apply_in_language(call, &ids.movie, language, provider);
        pause(3000);
        details(call, &ids.movie)
    });
    seen.extend(scenario(call, &ids, 3000));
    (seen, stored.into())
}

fn observe_jelly(root: &Path, png: &[u8]) -> Map {
    fixture(&root.join("media"));
    let password = secret();
    let gateway = providers::fake(png, vec![]);
    let server = launch(root, &password, &gateway).start();
    let client = server.login("editor", &password);
    let call: Call = &|path, body, status| call_jelly(&client, path, body, status);
    pause(2000);
    let ids = find_items(call).expect("the scan found the fixture");
    apply_films(call, &ids);
    pause(2000);
    let mut seen = observe(call, &ids);
    seen.extend(scenario(call, &ids, 3000));
    seen
}

/// Lists every difference between the answers of Jellyfin 12.4 and Jelly to the same requests.
pub fn compare(_arguments: Vec<String>) -> ExitCode {
    let binary = upstream::binary().expect("set $JFRS_UPSTREAM to the Jellyfin executable");
    let directory = tempfile::tempdir().expect("a temporary directory");
    let root = directory.path();
    fixture(&root.join("media"));
    let png = poster(root.join("art.png"));
    let (theirs, stored) = observe_jellyfin(&binary, root, &png);
    let ours = observe_jelly(&root.join("jelly"), &png);
    if let Some(path) = std::env::var_os("JFRS_RECORD") {
        write(Path::new(&path), Json::Obj(theirs.clone()).pretty());
    }
    let mut differences = 0;
    for ((language, provider, recorded), stored) in applied().iter().zip(&stored) {
        if stored != recorded {
            differences += 1;
            println!("APPLY {language} {provider}\n  Jellyfin 12.4 {stored}\n  recorded      {recorded}");
        }
    }
    for (key, answer) in &theirs {
        if ours[key] != *answer {
            differences += 1;
            println!("DIFF {key}\n  Jellyfin 12.4 {answer}\n  Jelly         {}", ours[key]);
        }
    }
    let total = theirs.len() + stored.len();
    println!("{}/{total} answers matched Jellyfin 12.4", total - differences);
    if differences == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
