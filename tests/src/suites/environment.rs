//! The folder browser, notices of changed files, and libraries: options, paths, names and types.

use std::collections::BTreeSet;
use std::path::Path;

use crate::harness::media::{fixture, link, poster};
use crate::harness::*;
use crate::json;

const FOLDERS: &str = "/Library/VirtualFolders";
const OPTIONS: &str = "/Library/VirtualFolders/LibraryOptions";
const PATHS: &str = "/Library/VirtualFolders/Paths";

/// What Jellyfin 12.4 returns for a library created without options.
fn library_defaults(path: &str) -> Json {
    json!({"Enabled": true, "EnablePhotos": true, "EnableRealtimeMonitor": false, "EnableLUFSScan": false,
        "EnableChapterImageExtraction": false, "ExtractChapterImagesDuringLibraryScan": false,
        "EnableTrickplayImageExtraction": false, "ExtractTrickplayImagesDuringLibraryScan": false,
        "SaveLocalMetadata": false, "EnableInternetProviders": false, "EnableAutomaticSeriesGrouping": true,
        "EnableEmbeddedTitles": false, "EnableEmbeddedExtrasTitles": false, "EnableEmbeddedEpisodeInfos": false,
        "AutomaticRefreshIntervalDays": 0, "SeasonZeroDisplayName": "Specials", "DisabledLocalMetadataReaders": [],
        "DisabledSubtitleFetchers": [], "SubtitleFetcherOrder": [], "DisabledMediaSegmentProviders": [],
        "MediaSegmentProviderOrder": [], "SkipSubtitlesIfEmbeddedSubtitlesPresent": false,
        "SkipSubtitlesIfAudioTrackMatches": true, "RequirePerfectSubtitleMatch": true,
        "SaveSubtitlesWithMedia": true, "SaveLyricsWithMedia": false, "SaveTrickplayWithMedia": false,
        "DisabledLyricFetchers": [], "LyricFetcherOrder": [], "PreferNonstandardArtistsTag": false,
        "UseCustomTagDelimiters": false, "CustomTagDelimiters": ["/", "|", ";", "\\"], "DelimiterWhitelist": [],
        "AutomaticallyAddToCollection": false, "AllowEmbeddedSubtitles": "AllowAll",
        "PathInfos": [{"Path": path}], "TypeOptions": []})
}

fn type_defaults() -> Json {
    json!({"Type": "Movie", "MetadataFetchers": [], "MetadataFetcherOrder": [], "ImageFetchers": [],
        "ImageFetcherOrder": [], "ImageOptions": [], "SimilarItemProviders": [], "SimilarItemProviderOrder": []})
}

/// Saves a built-in library's options, returns them as Jellyfin stores them, and checks what it refuses.
fn library_options(admin: &Client, movies: &Json) -> Json {
    let id = movies["ItemId"].str();
    let save = |options: Json, status| admin.post(OPTIONS, json!({"Id": id, "LibraryOptions": options}), status);
    let image_options = json!([{"Type": "Backdrop", "Limit": 3, "MinWidth": 1280}]);
    let saved = movies["LibraryOptions"].merged(json!({"PreferredMetadataLanguage": "fr", "MetadataCountryCode": "FR",
        "SeasonZeroDisplayName": "Extras", "Unknown": 1, "MetadataSavers": null,
        "TypeOptions": [{"Type": "Movie", "MetadataFetchers": ["TheMovieDb"], "ImageFetchers": null,
                         "ImageOptions": image_options}]}));
    // Jellyfin reads numbers from strings, strings from numbers and enums by name or number.
    let coerced = json!({"AutomaticRefreshIntervalDays": "30", "AllowEmbeddedSubtitles": 1, "DelimiterWhitelist": [7]});
    save(saved.merged(coerced), 204);
    let movie_type = type_defaults()
        .without("ImageFetchers")
        .merged(json!({"MetadataFetchers": ["TheMovieDb"], "ImageOptions": image_options}));
    let stored = saved.without("Unknown").without("MetadataSavers").merged(json!({"AutomaticRefreshIntervalDays": 30,
        "AllowEmbeddedSubtitles": "AllowText", "DelimiterWhitelist": ["7"], "TypeOptions": [movie_type]}));
    assert_eq!(admin.get(FOLDERS)[1]["LibraryOptions"], stored);
    for invalid in [
        json!({"Enabled": false}),
        json!({"Enabled": null}),
        json!({"Enabled": "true"}),
        json!({"TypeOptions": null}),
        json!({"SeasonZeroDisplayName": null}),
        json!({"AutomaticRefreshIntervalDays": "soon"}),
        json!({"AutomaticRefreshIntervalDays": 1_i64 << 31}),
        json!({"AllowEmbeddedSubtitles": "Bogus"}),
        json!({"PathInfos": [{}]}),
    ] {
        save(saved.merged(invalid), 400);
    }
    assert_eq!(admin.get(FOLDERS)[1]["LibraryOptions"], stored);
    stored
}

fn names(rows: &Json, key: &str) -> BTreeSet<String> {
    rows.iter().map(|row| row[key].str().to_string()).collect()
}

fn set<const N: usize>(names: [&str; N]) -> BTreeSet<String> {
    names.map(String::from).into()
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, _) = fixture(&media);
    poster(media.join("A film-poster.png"));
    let sub = mkdir(media.join("New films"));
    let password = secret();
    let ordinary = Launch::new(directory, &password);
    let managed = ordinary.clone().admin();

    let server = ordinary.start();
    let reader = server.login("viewer", &password);
    for path in ["/Environment/Drives", "/Library/PhysicalPaths", FOLDERS] {
        reader.call("GET", path, 403);
    }
    server.stop();

    let server = managed.start();
    let admin = server.login("viewer", &password);
    let get = |path: &str| admin.get(path);
    let at = |path: &str, pairs: &[(&str, &str)]| format!("{path}?{}", query(pairs.iter().copied()));
    let root = media.canonicalize().unwrap();
    let (root, sub_path) = (root.to_str().unwrap(), sub.to_str().unwrap());
    assert_eq!(get("/Library/PhysicalPaths"), [root]);
    let views = get("/Library/MediaFolders")["Items"].clone();
    let folders = get(FOLDERS);
    assert_eq!(Json::from(folders.col("Name")), ["Music", "Movies"]);
    assert_eq!(names(&folders, "ItemId"), names(&views, "Id"));
    assert!(folders.iter().all(|folder| folder["Locations"] == [root]));
    // A built-in library has Jellyfin 12.4's defaults until the dashboard saves its options.
    let (music, movies) = (&folders[0], &folders[1]);
    assert_eq!(movies["RefreshStatus"], "Idle");
    // As in Jellyfin, a library with a primary image names itself as the image owner.
    assert!(movies["PrimaryImageItemId"] == movies["ItemId"] && !music.has("PrimaryImageItemId"));
    let pictured: Vec<_> = views.iter().filter(|view| view["ImageTags"].has("Primary")).map(|v| &v["Id"]).collect();
    assert_eq!(pictured, [&movies["ItemId"]]);
    assert_eq!(movies["LibraryOptions"], library_defaults(root));
    let movie_options = library_options(&admin, movies);
    assert_eq!(get(FOLDERS)[0], music);

    assert_eq!(get("/Environment/DefaultDirectoryBrowser"), json!({}));
    let drives = get("/Environment/Drives");
    assert!(drives.only()["Path"] == root && drives[0]["Type"] == "Directory");
    let contents = |include: &str| get(&at("/Environment/DirectoryContents", &[("path", root), (include, "true")]));
    let folder = contents("includeDirectories");
    assert!(folder.only()["Path"] == sub_path && folder[0]["Type"] == "Directory");
    assert_eq!(get(&at("/Environment/ParentPath", &[("path", sub_path)])), root);
    assert_eq!(names(&contents("includeFiles"), "Name"), set(["A film.mp4", "A film-poster.png", "Track.flac"]));
    for (path, is_file, status) in
        [(&sub, false, 204), (&movie, true, 204), (&movie, false, 404), (&sub.join("missing"), true, 404)]
    {
        admin.post("/Environment/ValidatePath", json!({"Path": path.to_str(), "IsFile": is_file}), status);
    }

    // Each notice of a changed file makes the scanner find it.
    let search = |term: &str| get(&format!("/Items?searchTerm={term}"))["Items"].clone();
    for event in ["Movies/Added", "Movies/Updated", "Series/Added", "Series/Updated", "Media/Updated"] {
        let name = event.replace('/', "");
        let target = sub.join(format!("{name}.mp4"));
        copy(&movie, &target);
        assert!(!search(&name).truthy());
        let path = format!("/Library/{event}");
        if event == "Media/Updated" {
            admin.post(path, json!({"Updates": [{"Path": target.to_str(), "UpdateType": "Created"}]}), 204);
        } else {
            admin.call("POST", path, 204);
        }
        assert_eq!(search(&name)[0]["Name"], name);
    }

    let second = media.join("Second");
    link(&movie, second.join("Other.mp4"));
    let second_path = second.to_str().unwrap();
    // Jellyfin Web sends every LibraryOptions field. The unread ones are kept for the next edit.
    let web_options = json!({"Enabled": true, "EnableRealtimeMonitor": false, "SaveLocalMetadata": false,
        "TypeOptions": [{"Type": "Movie", "MetadataFetchers": [], "ImageFetchers": []}]});
    let add = at(FOLDERS, &[("name", "Recent"), ("collectionType", "movies"), ("paths", sub_path)]);
    admin.post(add, json!({"LibraryOptions": web_options}), 204);
    let library = |name: &str| get(FOLDERS).sole("Name", name).clone();
    let created = library("Recent");
    assert_eq!(created["LibraryOptions"], library_defaults(sub_path).with("TypeOptions", [type_defaults()]));
    assert!(created["CollectionType"] == "movies" && created["RefreshStatus"] == "Idle");
    let id = created["ItemId"].str();
    // As in Jellyfin, saved options replace the previous ones and the paths stay.
    let options = json!({"SeasonZeroDisplayName": "Bonus", "PathInfos": [{"Path": sub_path}]});
    admin.post(OPTIONS, json!({"Id": id, "LibraryOptions": options}), 204);
    assert_eq!(
        library("Recent")["LibraryOptions"],
        created["LibraryOptions"].merged(json!({"SeasonZeroDisplayName": "Bonus", "TypeOptions": []}))
    );
    let mixed = at(FOLDERS, &[("name", "Mixed"), ("collectionType", "mixed"), ("paths", second_path)]);
    admin.call("POST", mixed, 204);
    assert_eq!(library("Mixed")["CollectionType"], "mixed");
    assert!(!get("/Library/MediaFolders")["Items"].sole("Name", "Mixed").has("CollectionType"));
    admin.call("DELETE", format!("{FOLDERS}?name=Mixed"), 204);
    let third = mkdir(media.join("Third"));
    let third_path = third.to_str().unwrap();
    admin.call("POST", at(FOLDERS, &[("name", "Pair"), ("paths", second_path), ("paths", third_path)]), 204);
    assert_eq!(library("Pair")["Locations"], [second_path, third_path]);
    admin.call("DELETE", format!("{FOLDERS}?name=Pair"), 204);
    assert_eq!(get(&format!("/Items/{id}"))["Name"], "Recent");

    let titles = |client: &Client| names(&client.get(format!("/Items?parentId={id}"))["Items"], "Name");
    let films = || -> BTreeSet<String> {
        listdir(&sub).iter().filter_map(|name| name.strip_suffix(".mp4").map(String::from)).collect()
    };
    let original = films();
    assert_eq!(titles(&admin), original);
    let change_type = |kind: &str| admin.call("POST", format!("/Items/{id}/ContentType?contentType={kind}"), 204);
    change_type("music");
    assert!(titles(&admin).is_empty());
    change_type("movies");
    assert_eq!(titles(&admin), original);
    admin.call("POST", format!("{FOLDERS}/Name?name=Recent&newName=Movies"), 409);
    admin.call("POST", format!("{FOLDERS}/Name?name=Recent&newName=New"), 204);
    admin.post(format!("{PATHS}?refreshLibrary=true"), json!({"Name": "New", "PathInfo": {"Path": second_path}}), 204);
    admin.post(PATHS, json!({"Name": "New", "Path": second_path}), 204);
    assert_eq!(titles(&admin), &original | &set(["Other"]));
    let physical = get("/Library/PhysicalPaths");
    let physical: BTreeSet<_> = physical.iter().map(Json::str).collect();
    assert_eq!(physical, BTreeSet::from([root, sub_path, second_path]));
    let storage = || get("/System/Info/Storage")["Libraries"].sole("Id", id)["Folders"].clone();
    assert_eq!(names(&storage(), "Path"), set([sub_path, second_path]));
    // A folder replaced by a link reports its path without the target's disk usage.
    let moved = media.join("moved");
    rename(&second, &moved);
    symlink(directory, &second);
    let folders = storage();
    remove(&second);
    rename(&moved, &second);
    assert!(folders.iter().any(|folder| *folder == json!({"Path": second_path})), "{folders}");
    admin.call("DELETE", at(PATHS, &[("name", "New"), ("path", sub_path)]), 204);
    assert_eq!(titles(&admin), set(["Other"]));
    admin.post(format!("{PATHS}/Update"), json!({"Name": "New", "PathInfo": {"Path": sub_path}}), 204);
    assert_eq!(titles(&admin), original);
    for enabled in [false, true] {
        admin.post(OPTIONS, json!({"Id": id, "LibraryOptions": {"Enabled": enabled}}), 204);
        assert_eq!(names(&get("/UserViews")["Items"], "Id").contains(id), enabled);
        assert_eq!(titles(&admin), if enabled { original.clone() } else { set([]) });
    }
    server.stop();

    let server = managed.start();
    let admin = server.login("viewer", &password);
    assert_eq!(admin.get(FOLDERS)[1]["LibraryOptions"], movie_options);
    assert_eq!(admin.get(format!("/Items/{id}"))["Name"], "New");
    assert_eq!(titles(&admin), original);
    admin.call("DELETE", format!("{FOLDERS}?name=New"), 204);
    admin.call("GET", format!("/Items/{id}"), 404);
    assert_eq!(admin.get("/Library/PhysicalPaths"), [root]);
    assert_eq!(films(), original);
    assert!(admin.get("/Items?searchTerm=Other")["Items"].truthy());
}
