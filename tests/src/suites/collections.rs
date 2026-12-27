//! Collections: curation by administrators, atomic edits, browsing, persistence and safe deletion.
//! Then the settings that show collections in place of the titles they hold.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use uuid::Uuid;

use crate::harness::media::{fixture, link};
use crate::harness::*;
use crate::json;

const CATALOG: &str = "/Items?includeItemTypes=BoxSet";

/// The IDs of a page's items, sorted.
#[track_caller]
fn ids(client: &Client, path: &str) -> Vec<String> {
    let mut ids: Vec<_> = client.get(path).items().iter().map(|row| row["Id"].str().to_string()).collect();
    ids.sort();
    ids
}

pub fn run(directory: &Path) {
    let (movie, audio) = fixture(directory.join("media"));
    write(movie.with_extension("nfo"), "<movie><title>A film</title><mpaa>PG</mpaa></movie>");
    let media = [&movie, &audio].map(read);
    let password = secret();
    let missing = Uuid::new_v4().simple().to_string();
    let dashed = |id: &str| Uuid::parse_str(id).unwrap().to_string();
    let count = |client: &Client, path: &str| client.get(path)["TotalRecordCount"].int();
    let total = |client: &Client, id: &str| client.get(format!("/Items/{id}"))["ChildCount"].int();

    let server = Launch::new(directory, &password).start();
    let viewer = server.login("viewer", &password);
    let first_id = |kind: &str| viewer.get(format!("/Items?includeItemTypes={kind}"))["Items"][0]["Id"].clone();
    let (film, track) = (first_id("Movie"), first_id("Audio"));
    let (film, track) = (film.str(), track.str());
    let mut both = [film, track];
    both.sort();
    server.anonymous().call("POST", "/Collections?name=Denied", 401);
    viewer.call("POST", format!("/Collections?name=Denied&ids={film}"), 403);
    assert_eq!(count(&viewer, CATALOG), 0);
    let holding = format!("/Items/{film}/Collections");
    assert_eq!(count(&viewer, &holding), 0);
    server.stop();

    let launch = Launch::new(directory, &password).user("editor").admin();
    let server = launch.start();
    let editor = server.login("editor", &password);
    let viewer = server.client(viewer.token());
    let admin = |client: &Client| client.get("/Users/Me")["Policy"]["IsAdministrator"].bool();
    assert!(admin(&editor) && !admin(&viewer));
    viewer.call("POST", "/Collections?name=Denied", 403);
    for invalid in ["", "?name=%20", "?name=Bad&ids=not-a-uuid"] {
        editor.call("POST", format!("/Collections{invalid}"), 400);
    }
    editor.call("POST", format!("/Collections?name=Atomic&ids={film},{missing}"), 404);
    assert_eq!(count(&editor, CATALOG), 0);

    let create = |query: String| editor.call("POST", format!("/Collections?{query}"), 200).json()["Id"].clone();
    // Duplicate ids, dashed or not, collapse to one member.
    let created = create(format!("name=Soundtrack&isLocked=true&ids={film},{},{track}&ids={track}", dashed(film)));
    let favourites = create("name=Favourites".into());
    let (collection, empty) = (created.str(), favourites.str());
    assert_ne!(collection, empty);
    let detail = format!("/Items/{collection}");
    let managed = editor.get("/Library/VirtualFolders").sole("CollectionType", "boxsets").clone();
    assert!(managed["Locations"] == json!([]) && managed["Name"] == "Collections", "{managed}");
    let storage = editor.get("/System/Info/Storage");
    let stored = storage["Libraries"].sole("Id", &managed["ItemId"]);
    let data = directory.canonicalize().unwrap();
    let data = data.to_str().unwrap();
    assert!(stored["Name"] == managed["Name"] && stored["Folders"].only()["Path"] == data, "{stored}");
    assert!(editor.get("/Library/PhysicalPaths").iter().all(|path| *path != data));

    let members = format!("/Collections/{collection}/Items");
    let browse = |client: &Client, query: &str| ids(client, &format!("/Items?parentId={collection}{query}"));
    let header = viewer.get(&detail);
    assert!(header["Type"] == "BoxSet" && header["Name"] == "Soundtrack" && header["IsFolder"] == true, "{header}");
    assert!(header["ChildCount"] == 2 && header["LockData"] == true && header["CanDelete"] == false, "{header}");
    assert_eq!(editor.get(&detail)["CanDelete"], true);
    // A collection list carries the requested fields, whether or not it asks for collections only.
    for listing in [CATALOG.to_string(), format!("/Items?ids={collection}")] {
        let row = |query: &str| editor.get(format!("{listing}{query}"))["Items"].sole("Id", collection).clone();
        let plain = row("");
        for name in ["ChildCount", "ParentId", "CanDelete", "Studios", "LockData"] {
            assert!(!plain.has(name), "{name}: {plain}");
        }
        let added = json!({"ChildCount": 2, "CanDelete": true});
        assert_eq!(row("&fields=ChildCount,CanDelete"), plain.merged(added));
    }
    assert_eq!(total(&viewer, empty), 0);
    assert_eq!(browse(&editor, ""), both);
    assert_eq!(browse(&viewer, ""), both);
    assert_eq!(browse(&editor, "&includeItemTypes=Movie"), [film]);
    assert_eq!(browse(&editor, &format!("&ids={track}")), [track]);
    let page = editor.get(format!("/Items?parentId={collection}&startIndex=1&limit=1"));
    assert!(page["TotalRecordCount"] == 2 && page["StartIndex"] == 1 && page["Items"].len() == 1, "{page}");
    assert_eq!(count(&viewer, &format!("/Items?parentId={empty}")), 0);

    // Filters over the catalog of collections.
    let catalog = |client: &Client, query: &str| ids(client, &format!("{CATALOG}{query}"));
    let listing = viewer.get(CATALOG);
    assert_eq!(listing["TotalRecordCount"], 2);
    assert_eq!(listing["Items"].col("Name"), ["Favourites", "Soundtrack"]);
    let descending = viewer.get(format!("{CATALOG}&sortBy=SortName&sortOrder=Descending"));
    assert_eq!(descending["Items"].col("Id"), [collection, empty]);
    assert_eq!(catalog(&viewer, "&searchTerm=sound"), [collection]);
    assert!(catalog(&viewer, "&searchTerm=nothing").is_empty());
    assert_eq!(catalog(&viewer, &format!("&ids={}", dashed(empty))), [empty]);
    assert!(catalog(&viewer, "&excludeItemTypes=BoxSet").is_empty());
    let page = viewer.get(format!("{CATALOG}&startIndex=1&limit=1"));
    assert!(page["TotalRecordCount"] == 2 && page["Items"].only()["Id"] == collection, "{page}");

    // Which collections hold an item. Jellyfin 12.4 returns a projection, not the full detail page.
    let page = viewer.get(&holding);
    assert_eq!(page["TotalRecordCount"], 1);
    let summary = page["Items"].only();
    let data = json!({"PlayedPercentage": 0, "UnplayedItemCount": 2, "PlaybackPositionTicks": 0, "PlayCount": 0,
        "IsFavorite": false, "Played": false, "ItemId": collection, "Key": dashed(collection)});
    let expected = json!({
        "Name": "Soundtrack", "Id": collection, "ServerId": header["ServerId"], "OfficialRating": "PG",
        "ChannelId": null, "IsFolder": true, "Type": "BoxSet", "DisplayOrder": "PremiereDate",
        "ImageTags": {}, "BackdropImageTags": [], "ImageBlurHashes": {},
        "LocationType": "FileSystem", "MediaType": "Unknown", "UserData": data,
    });
    assert_eq!(*summary, expected);
    let extra = viewer.get(format!("{holding}?fields=Overview,Genres,ChildCount,CanDelete"));
    let added = json!({"Genres": [], "GenreItems": [], "ChildCount": 2, "CanDelete": false});
    assert_eq!(extra["Items"], [summary.merged(added)]);
    let none = json!({"Items": [], "TotalRecordCount": 1, "StartIndex": 0});
    assert_eq!(viewer.get(format!("{holding}?limit=0")), none);

    let me = viewer.get("/Users/Me");
    let as_viewer = format!("{holding}?userId={}", me["Id"].str());
    let favorite = format!("/UserFavoriteItems/{collection}");
    let state = |client: &Client, path: &str| client.get(path)["Items"][0]["UserData"].clone();
    assert_eq!(viewer.call("POST", &favorite, 200).json()["IsFavorite"], true);
    assert_eq!(catalog(&viewer, "&isFavorite=true"), [collection]);
    assert_eq!(catalog(&viewer, "&filters=IsFavorite"), [collection]);
    assert_eq!(catalog(&viewer, "&isFavorite=false"), [empty]);
    assert!(catalog(&editor, "&isFavorite=true").is_empty());
    assert_eq!(viewer.get(&detail)["UserData"]["IsFavorite"], true);
    assert_eq!(state(&editor, &as_viewer)["IsFavorite"], true);
    assert_eq!(state(&editor, &holding)["IsFavorite"], false);
    assert_eq!(viewer.call("DELETE", &favorite, 200).json()["IsFavorite"], false);
    assert!(catalog(&viewer, "&isFavorite=true").is_empty());
    editor.call("GET", format!("{holding}?userId={missing}"), 401);
    viewer.call("POST", format!("/UserPlayedItems/{film}"), 200);
    let half = data.merged(json!({"PlayedPercentage": 50, "UnplayedItemCount": 1}));
    assert_eq!(state(&editor, &as_viewer), half);
    assert_eq!(state(&editor, &holding), data);
    viewer.call("POST", format!("/UserPlayedItems/{track}"), 200);
    let finished = data.merged(json!({"PlayedPercentage": 100, "UnplayedItemCount": 0, "Played": true}));
    assert_eq!(state(&viewer, &holding), finished);
    for item in [film, track] {
        viewer.call("DELETE", format!("/UserPlayedItems/{item}"), 200);
    }
    viewer.call("GET", format!("/Items/{missing}/Collections"), 404);
    viewer.call("GET", format!("{holding}?userId={missing}"), 403);
    // A collection is never a member of a collection, and unrelated collections are not similar.
    let similar = |id: &str, query: &str| ids(&viewer, &format!("/Items/{id}/Similar{query}"));
    for id in [collection, empty] {
        assert!(ids(&viewer, &format!("/Items/{id}/Collections")).is_empty());
        assert!(similar(id, "").is_empty());
    }
    viewer.call("GET", format!("/Items/{missing}/Similar"), 404);

    // Ordinary users browse but never curate. Jellyfin answers a delete without
    // EnableContentDeletion with 401.
    viewer.call("POST", format!("{members}?ids={film}"), 403);
    viewer.call("DELETE", format!("{members}?ids={film}"), 403);
    viewer.call("DELETE", &detail, 401);
    server.anonymous().call("POST", format!("{members}?ids={film}"), 401);
    assert_eq!(browse(&editor, ""), both);

    // Adding is atomic and idempotent. Removing an item that is no member does nothing.
    let empty_members = format!("/Collections/{empty}/Items");
    editor.call("POST", format!("{empty_members}?ids={film},{missing}"), 404);
    editor.call("POST", format!("{empty_members}?ids={film}&ids={missing}"), 404);
    assert_eq!(total(&editor, empty), 0);
    editor.call("POST", &empty_members, 400);
    editor.call("POST", format!("{empty_members}?ids=bogus"), 400);
    editor.call("POST", format!("/Collections/{missing}/Items?ids={film}"), 404);
    editor.call("DELETE", format!("/Collections/{missing}/Items?ids={film}"), 404);
    editor.call("POST", format!("{members}?ids={film},{}", dashed(film)), 204);
    assert_eq!(total(&editor, collection), 2);
    for _ in 0..2 {
        editor.call("DELETE", format!("{members}?ids={track}"), 204);
    }
    assert_eq!(browse(&editor, ""), [film]);
    std::thread::scope(|scope| {
        for item in [film, track, film, track] {
            let (editor, empty_members) = (&editor, &empty_members);
            scope.spawn(move || editor.call("POST", format!("{empty_members}?ids={item}"), 204));
        }
    });
    assert_eq!(ids(&editor, &format!("/Items?parentId={empty}")), both);
    let mut sorted = [collection, empty];
    sorted.sort();
    assert_eq!(ids(&viewer, &holding), sorted);
    let page = viewer.get(format!("{holding}?startIndex=1&limit=1"));
    assert!(page["TotalRecordCount"] == 2 && page["StartIndex"] == 1, "{page}");
    assert_eq!(page["Items"].only()["Id"], collection);
    // Collections that share members are similar to each other.
    assert_eq!(similar(collection, ""), [empty]);
    assert_eq!(similar(empty, "?limit=12"), [collection]);
    assert_eq!(count(&viewer, &format!("/Items/{empty}/Similar?limit=0")), 1);
    server.stop();

    let server = launch.start();
    let (editor, viewer) = (server.client(editor.token()), server.client(viewer.token()));
    assert_eq!(browse(&editor, ""), [film]);
    assert_eq!(ids(&viewer, &format!("/Items?parentId={empty}")), both);
    assert_eq!(viewer.get(&detail)["LockData"], true);
    assert_eq!(count(&viewer, CATALOG), 2);
    let batch = [0, 1].map(|number| {
        let created = editor.call("POST", format!("/Collections?name=Batch{number}"), 200).json();
        created["Id"].str().to_string()
    });
    let path = format!("/Items?ids={}", batch.join(","));
    viewer.call("DELETE", &path, 401);
    editor.call("DELETE", format!("{path},{film}"), 404);
    let listed = catalog(&editor, "");
    assert!(batch.iter().all(|id| listed.contains(id)), "{listed:?}");
    editor.call("DELETE", format!("{path},{}", batch[0]), 204);
    let listed = catalog(&editor, "");
    assert!(!batch.iter().any(|id| listed.contains(id)), "{listed:?}");

    // Deleting a collection removes only the collection, never its media.
    let similar = |id: &str| ids(&viewer, &format!("/Items/{id}/Similar"));
    editor.call("DELETE", format!("/Items/{empty}"), 204);
    editor.call("GET", format!("/Items/{empty}"), 404);
    viewer.call("GET", format!("/Items/{empty}/Collections"), 404);
    viewer.call("GET", format!("/Items/{empty}/Similar"), 404);
    assert!(similar(collection).is_empty());
    editor.call("DELETE", format!("/Items/{empty}"), 404);
    editor.call("POST", format!("{empty_members}?ids={film}"), 404);
    assert_eq!(catalog(&viewer, ""), [collection]);
    assert_eq!(ids(&viewer, &holding), [collection]);
    assert!(ids(&viewer, &format!("/Items/{track}/Collections")).is_empty());
    for item in [film, track] {
        assert_eq!(viewer.get(format!("/Items/{item}"))["Id"], item);
    }
    assert!([&movie, &audio].map(read) == media, "the media changed");
    server.stop();

    let server = Launch::new(directory, &password).start();
    let viewer = server.client(viewer.token());
    assert_eq!(catalog(&viewer, ""), [collection]);
    assert_eq!(browse(&viewer, ""), [film]);
    viewer.call("GET", format!("/Items/{empty}"), 404);
    viewer.call("DELETE", &detail, 401);
    viewer.call("POST", format!("{members}?ids={track}"), 403);
    assert_eq!(count(&viewer, "/Items?includeItemTypes=Movie"), 1);
    assert_eq!(count(&viewer, "/Items?includeItemTypes=Audio"), 1);
    assert!([&movie, &audio].map(read) == media, "the media changed");
    server.stop();

    grouping(&mkdir(directory.join("grouping")));
    movie_sets(&mkdir(directory.join("sets")));
}

fn movie_sets(directory: &Path) {
    let media = directory.join("media");
    let (movie, _) = fixture(&media);
    let folder = media.join("Classics");
    for (title, set) in [
        ("Alien", " Alien Saga "),
        ("Aliens", "<name>Alien saga</name><overview>Two films</overview>"),
        ("Heat", "Crime"),
        ("Alone", "Single"),
        ("Solo", " "),
    ] {
        let file = link(&movie, folder.join(format!("{title}.mp4")));
        write(file.with_extension("nfo"), format!("<movie><title>{title}</title><set>{set}</set></movie>"));
    }
    let quiet = media.join("Quiet");
    for file in [media.join("Other.mp4"), quiet.join("Hush.mp4"), quiet.join("Whisper.mp4")] {
        let set = if file.starts_with(&quiet) { "Quiet" } else { "Outside" };
        write(link(&movie, file).with_extension("nfo"), format!("<movie><set>{set}</set></movie>"));
    }
    write(movie.with_extension("nfo"), "<movie><set>Outside</set></movie>");
    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let admin = server.login("viewer", &password);
    assert!(ids(&admin, CATALOG).is_empty());
    let track = ids(&admin, "/Items?includeItemTypes=Audio");
    let manual = admin.call("POST", format!("/Collections?name=Crime&ids={}", track[0]), 200).json();
    let paths = query([("paths", folder.to_str().unwrap())]);
    let add = format!("/Library/VirtualFolders?name=Classics&collectionType=movies&{paths}");
    admin.post(add, json!({"LibraryOptions": {"AutomaticallyAddToCollection": true}}), 204);
    admin.refresh();
    let sets = admin.get(CATALOG);
    let saga = sets["Items"].sole("Name", "Alien Saga")["Id"].str();
    assert_eq!(sets.items().len(), 2);
    let check_members = || {
        let members = |id: &str| admin.get(format!("/Items?parentId={id}&sortBy=Name"))["Items"].col("Name");
        assert_eq!(members(saga), ["Alien", "Aliens"]);
        assert_eq!(members(manual["Id"].str()), ["Heat", "Track"]);
    };
    check_members();
    admin.refresh();
    assert_eq!(admin.get(CATALOG)["Items"].col("Id"), sets["Items"].col("Id"));
    check_members();

    // The built-in library covers the movies outside other libraries, which keep their own option.
    let paths = query([("paths", quiet.to_str().unwrap())]);
    let add = format!("/Library/VirtualFolders?name=Quiet&collectionType=movies&{paths}");
    admin.post(add, json!({"LibraryOptions": {"AutomaticallyAddToCollection": false}}), 204);
    let movies = admin.get("/Library/VirtualFolders").sole("Name", "Movies")["ItemId"].clone();
    let options = json!({"Id": movies, "LibraryOptions": {"AutomaticallyAddToCollection": true}});
    admin.post("/Library/VirtualFolders/LibraryOptions", options, 204);
    admin.refresh();
    let mut names = admin.get(CATALOG)["Items"].col("Name");
    names.sort_by_key(|name| name.str().to_owned());
    assert_eq!(names, ["Alien Saga", "Crime", "Outside"]);
    check_members();
}

/// Saved settings show collections in place of the movies and shows they hold. Every expected list
/// was observed on Jellyfin 12.4 over the same titles, years, ratings, collections and settings.
fn grouping(directory: &Path) {
    let media = directory.join("media");
    let (movie, _) = fixture(&media);
    for (title, year, rating) in [
        ("Alien", 2001, "<mpaa>R</mpaa>"),
        ("Aliens", 2002, "<mpaa>PG</mpaa>"),
        ("Batman", 2003, "<mpaa>R</mpaa>"),
        ("The Zorro", 2004, ""),
        ("Mask", 2005, ""),
    ] {
        let film = link(&movie, media.join(format!("{title}.mp4")));
        let details = format!("<movie><title>{title}</title><year>{year}</year>{rating}</movie>");
        write(film.with_extension("nfo"), details);
    }
    for show in ["2 Kids Show", "The One Show"] {
        link(&movie, media.join(show).join("Season 1/S01E01 - Pilot.mp4"));
    }
    remove(movie);
    write(
        media.join("2 Kids Show/tvshow.nfo"),
        "<tvshow><title>2 Kids Show</title><premiered>2006-08-14</premiered></tvshow>",
    );
    let password = secret();
    let launch = Launch::new(directory, &password).admin();
    let server = launch.start();
    let admin = server.login("viewer", &password);
    let get = |path: &str| admin.get(path);
    let titles = get("/Items?recursive=true&includeItemTypes=Movie,Series")["Items"].clone();
    let title = |name: &str| titles.sole("Name", name)["Id"].str();
    let libraries = get("/Library/VirtualFolders");
    let library = |kind: &str| libraries.sole("CollectionType", kind)["ItemId"].str();
    pause(1100); // Collections are created after the scan, so DateCreated sorts them apart.
    let mut labels = HashMap::new();
    let mut collection = |name: &str, members: &[&str]| {
        let members: Vec<_> = members.iter().map(|name| title(name)).collect();
        let path = format!("/Collections?{}", query([("name", name), ("ids", &members.join(","))]));
        let id = admin.call("POST", path, 200).json()["Id"].str().to_string();
        labels.insert(id.clone(), format!("[{name}]"));
        id
    };
    let saga = collection("Alien Saga", &["Alien", "Aliens"]);
    collection("Zeta Mixed", &["Batman", "2 Kids Show"]);
    collection("Empty Box", &[]);

    // Collections appear in brackets, which tells them from titles.
    let label = |row: &Json| labels.get(row["Id"].str()).cloned().unwrap_or_else(|| row["Name"].str().into());
    let names = |page: &Json| page.items().iter().map(label).collect::<Vec<_>>();
    let listing = |client: &Client, path: &str, total: usize, expected: &[&str]| {
        let page = client.get(path);
        assert_eq!(names(&page), expected, "{path}");
        assert_eq!(page["TotalRecordCount"], total, "{path}");
    };
    let expect = |path: &str, expected: &[&str]| listing(&admin, path, expected.len(), expected);
    let save = |client: &Client, movies: bool, shows: bool| {
        let changes =
            json!({"EnableGroupingMoviesIntoCollections": movies, "EnableGroupingShowsIntoCollections": shows});
        let configuration = client.get("/System/Configuration").merged(changes);
        client.post("/System/Configuration", configuration, 204);
    };

    let everywhere = "/Items?recursive=true&includeItemTypes=Movie&sortBy=SortName";
    let movies = format!("/Items?parentId={}&{}", library("movies"), &everywhere[7..]);
    let shows =
        format!("/Items?parentId={}&recursive=true&includeItemTypes=Series&sortBy=SortName", library("tvshows"));
    let mixed = "/Items?recursive=true&includeItemTypes=Movie,Series&sortBy=SortName";
    let plain = ["Alien", "Aliens", "Batman", "Mask", "The Zorro"];
    let grouped = ["[Alien Saga]", "Mask", "[Zeta Mixed]", "The Zorro"];
    let with = |query: &str| format!("{movies}&{query}");
    let sorted = |keys: &str| movies.replace("SortName", &format!("{keys},SortName"));

    // Off by default. An explicit request still groups every title.
    assert_eq!(get("/System/Configuration")["EnableGroupingMoviesIntoCollections"], false);
    expect(&movies, &plain);
    expect(&with("collapseBoxSetItems=true"), &grouped);

    save(&admin, true, false);
    expect(&movies, &grouped);
    expect(everywhere, &grouped);
    expect(&format!("/Items?parentId={}&sortBy=SortName", library("movies")), &grouped);
    let me = get("/Users/Me");
    let user = me["Id"].str();
    expect(&with(&format!("userId={user}")), &grouped);
    // The legacy client alias has no operation in the 12.4 OpenAPI document.
    let authorization = format!(
        r#"MediaBrowser Client="compat", Device="check", DeviceId="compat", Version="1.0", Token="{}""#,
        admin.token()
    );
    let legacy = server
        .anonymous()
        .request("GET", format!("/Users/{user}{movies}"))
        .header("Authorization", authorization)
        .send()
        .unwrap();
    assert_eq!(legacy.status, 200);
    assert!(legacy.json()["TotalRecordCount"] == 4 && names(&legacy.json()) == grouped, "{}", legacy.preview());
    // Order, names and paging apply to the grouped list.
    listing(&admin, &with("startIndex=1&limit=2"), 4, &grouped[1..3]);
    let backwards: Vec<_> = grouped.into_iter().rev().collect();
    expect(&with("sortOrder=Descending"), &backwards);
    for keys in ["ProductionYear", "PremiereDate"] {
        expect(&sorted(keys), &["[Alien Saga]", "The Zorro", "Mask", "[Zeta Mixed]"]);
    }
    let newest = ["[Zeta Mixed]", "[Alien Saga]", "The Zorro", "Mask"];
    expect(&format!("{}&sortOrder=Descending", sorted("DateCreated")), &newest);
    expect(&with("nameStartsWith=A"), &["[Alien Saga]"]);
    expect(&with("nameStartsWith=Z"), &["[Zeta Mixed]", "The Zorro"]);
    expect(&with("nameLessThan=B"), &["[Alien Saga]"]);
    expect(&with("nameStartsWithOrGreater=B"), &grouped[1..]);
    // Filters pick titles first, so one remaining member keeps its collection.
    expect(&with(&format!("excludeItemIds={}", title("Alien"))), &grouped);
    expect(&with(&format!("adjacentTo={}", title("Batman"))), &[]);
    // These filters, sorts, searches and explicit ids list every title on its own.
    for query in [
        "isFavorite=false",
        "filters=IsUnplayed",
        "years=2001,2002,2003,2004,2005",
        "sortBy=Runtime",
        "collapseBoxSetItems=false",
    ] {
        assert_eq!(get(&with(query))["TotalRecordCount"], 5, "{query}");
    }
    expect(&with("searchTerm=alien"), &["Alien", "Aliens"]);
    expect(&with(&format!("ids={},{}", title("Alien"), title("Mask"))), &["Alien", "Mask"]);
    expect(&format!("/Items?parentId={saga}&sortBy=SortName"), &["Alien", "Aliens"]);
    let latest = get(&format!("/Items/Latest?parentId={}", library("movies"))).col("Name");
    let mut latest: Vec<_> = latest.iter().map(Json::str).collect();
    latest.sort();
    assert_eq!(latest, plain);
    expect(&shows, &["2 Kids Show", "The One Show"]);
    expect(mixed, &["2 Kids Show", "[Alien Saga]", "Mask", "The One Show", "[Zeta Mixed]", "The Zorro"]);
    let row = get(&with("limit=1&fields=ChildCount,SortName"))["Items"][0].clone();
    assert!(row["Type"] == "BoxSet" && row["Id"] == saga && row["ChildCount"] == 2, "{row}");
    assert!(row["SortName"] == "alien saga" && row["ProductionYear"] == 2001, "{row}");
    assert_eq!(row["OfficialRating"], "PG");

    save(&admin, false, true);
    expect(&movies, &plain);
    expect(&with("collapseBoxSetItems=true"), &plain);
    expect(&shows, &["The One Show", "[Zeta Mixed]"]);
    expect(mixed, &["Alien", "Aliens", "Batman", "Mask", "The One Show", "[Zeta Mixed]", "The Zorro"]);

    save(&admin, true, true);
    expect(mixed, &["[Alien Saga]", "Mask", "The One Show", "[Zeta Mixed]", "The Zorro"]);
    // Grouping every title drops collections that hold none of the matches.
    let everything: BTreeSet<_> = names(&get("/Items?recursive=true&sortBy=SortName&limit=100")).into_iter().collect();
    assert!(["[Alien Saga]", "[Zeta Mixed]"].iter().all(|name| everything.contains(*name)), "{everything:?}");
    let hidden = ["[Empty Box]", "Alien", "Aliens", "Batman", "2 Kids Show"];
    assert!(!hidden.iter().any(|name| everything.contains(*name)), "{everything:?}");

    let account = |name: &str, changes: Json| {
        let created = admin.post("/Users/New", json!({"Name": name, "Password": password}), 200).json();
        let path = format!("/Users/{}", created["Id"].str());
        admin.post(format!("{path}/Policy"), get(&path)["Policy"].merged(changes), 204);
        server.login(name, &password)
    };
    // Hidden titles never bring their collection along.
    let kid = account("kid", json!({"MaxParentalRating": 10}));
    listing(&kid, &movies, 3, &["[Alien Saga]", "Mask", "The Zorro"]);
    assert_eq!(kid.get(format!("/Items/{saga}"))["ChildCount"], 1);
    // Jellyfin 12.4 would still group for an account without the Collections library, but
    // Jelly cannot open a collection for it, so its titles stay separate.
    let narrow = account("narrow", json!({"EnableAllFolders": false, "EnabledFolders": [library("movies")]}));
    listing(&narrow, &movies, 5, &plain);
    narrow.call("POST", format!("/UserFavoriteItems/{saga}"), 404);
    narrow.call("GET", format!("/UserItems/{saga}/UserData"), 404);
    server.stop();

    let server = launch.start();
    let admin = server.login("viewer", &password);
    assert_eq!(names(&admin.get(&movies)), grouped);
    save(&admin, false, false);
    listing(&admin, &movies, 5, &plain);
}
