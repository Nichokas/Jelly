//! Jellyfin 12.4 distinguishes missing ids from empty filtered pages.

use std::path::Path;

use uuid::Uuid;

use crate::harness::media::library;
use crate::harness::*;
use crate::json;

pub fn run(directory: &Path) {
    library(directory);
    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    let refuse = |path: &str, status| client.call("GET", path, status);
    let items = get("/Items?recursive=true")["Items"].clone();
    // Names can repeat, and the last item wins.
    let id = |name: &str| items.iter().rfind(|item| item["Name"] == name).expect("the item is listed")["Id"].str();
    let (movie, series, song) = (id("Alpha River"), id("The Pilots"), id("First Song"));
    for (title, label) in [
        ("Alpha River", "Alpha River (2024)"),
        ("First Song", "01 - First Song"),
        ("Pilot", "The Pilots - S01E01 - Pilot"),
    ] {
        let detail = get(&format!("/Items/{}", id(title)));
        assert!(detail["Name"] == title && detail["MediaSources"][0]["Name"] == label, "{title}");
    }

    let missing = Uuid::new_v4().to_string();
    let query = format!("?userId={missing}");
    let as_missing = |path: &str| get(&format!("{path}{query}"));
    for path in ["/Devices", "/UserViews", &format!("/Items/{movie}"), &format!("/Audio/{song}/universal")] {
        refuse(&format!("{path}{query}"), 404);
    }
    for path in ["/Movies/Recommendations", "/Years"] {
        refuse(&format!("{path}{query}"), 400);
    }
    for path in [
        "/Shows/Upcoming",
        &format!("/Items/{movie}/ThemeSongs"),
        &format!("/Items/{movie}/ThemeVideos"),
        &format!("/Videos/{movie}/AdditionalParts"),
    ] {
        assert!(as_missing(path).items().is_empty(), "{path}");
    }
    assert!(as_missing(&format!("/Items/{movie}/ThemeMedia"))["ThemeSongsResult"].items().is_empty());
    assert_eq!(as_missing("/Items/Filters")["Genres"], ["Comedy", "Drama", "Mystery", "Soundtrack"]);
    let artist = as_missing("/Artists/Example%20Artist");
    assert!(!artist.has("RecursiveItemCount") && !artist.has("UserData"));

    // Without a user the ancestors are the physical folders.
    let physical = as_missing(&format!("/Items/{movie}/Ancestors"));
    assert_eq!(
        Json::from(physical.cols(&["Type", "Name"])),
        json!([["Folder", "movies"], ["AggregateFolder", "root"]])
    );
    let (movies, root) = (&physical[0], &physical[1]);
    assert_eq!(movies["ParentId"], root["Id"]);
    for folder in &physical {
        for field in ["DisplayPreferencesId", "Etag", "DateCreated"] {
            assert!(folder[field].truthy(), "{field}");
        }
        assert!(folder["ChannelId"].is_null() && folder["EnableMediaSourceDisplay"] == true);
        assert_eq!(folder["SortName"], folder["Name"].str().to_lowercase());
        assert!(folder["LockData"] == false && folder["ProviderIds"] == json!({}));
        assert!(folder["LocalTrailerCount"] == 0 && folder["SpecialFeatureCount"] == 0);
        for field in [
            "Chapters",
            "BackdropImageTags",
            "ExternalUrls",
            "GenreItems",
            "Genres",
            "LockedFields",
            "People",
            "RemoteTrailers",
            "Studios",
            "Taglines",
            "Tags",
        ] {
            assert_eq!(folder[field], json!([]), "{field}");
        }
        for field in ["UserData", "ChildCount", "PlayAccess"] {
            assert!(!folder.has(field), "{field}");
        }
    }
    assert!(movies["CanDelete"] == true && root["CanDelete"] == false);
    assert_eq!(movies["Path"], directory.join("media/movies").to_str().unwrap());
    assert!(root["ParentId"].is_null() && root["ImageTags"]["Primary"].truthy());
    let ancestors = get(&format!("/Items/{series}/Ancestors"));
    assert_eq!(ancestors.arr().last().unwrap()["Type"], "UserRootFolder");
    refuse(&format!("/Videos/{series}/{movie}/Attachments/0"), 400);
    let year = as_missing("/Years/2024");
    assert!(year["Name"] == "2024" && !year.has("UserData"));

    for wrong in [&missing, movie] {
        refuse(&format!("/Shows/{wrong}/Seasons"), 404);
        assert_eq!(refuse(&format!("/Shows/{wrong}/Episodes"), 404).json(), "Series not found");
        refuse(&format!("/Shows/{series}/Episodes?seasonId={wrong}"), 404);
    }
    assert_eq!(get(&format!("/Shows/{series}/Seasons?isMissing=false"))["TotalRecordCount"], 2);
    assert!(get(&format!("/Shows/{series}/Episodes?season=999")).items().is_empty());
    let season = get(&format!("/Shows/{series}/Episodes?seasonId={}", id("Season 1")));
    assert_eq!(season["TotalRecordCount"], 2);

    let folder = format!("/Items/{}", movies["Id"].str());
    assert_eq!(get(&folder)["Path"], movies["Path"]);
    client.post("/Users/New", json!({"Name": "reader", "Password": password}), 200);
    let reader = server.login("reader", &password);
    assert_eq!(reader.get(&folder)["Path"], "");
    let film = reader.get(format!("/Items/{movie}"));
    assert_eq!(film["Path"], "movies/Alpha River (2024).mp4");
    assert_eq!(film["MediaSources"].only()["Path"], film["Path"]);
    assert_eq!(film["MediaStreams"].sole("Type", "Subtitle")["Path"], "movies/Alpha River (2024).eng.srt");
}
