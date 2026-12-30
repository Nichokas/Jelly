//! The TMDb virtual episode job, with local videos and a loopback API.

use std::path::Path;
use std::sync::{Arc, Mutex};

use jiff::civil::Date;
use jiff::{Timestamp, ToSpan};

use crate::harness::media::{fixture, link};
use crate::harness::providers::{self, Answer};
use crate::harness::*;
use crate::json;

const TASK: &str = "1ee23a5dd39fb4225715375c91bc2990";

/// A show with specials and two seasons. S01E03 airs `third` days from today, and the answer for
/// season 2 calls itself season `second`.
fn show(today: Date, third: i64, second: i64) -> Vec<Answer> {
    let episode = |season: i64, number: i64, days: i64| {
        json!({"id": 100 * (season + 1) + number, "season_number": season, "episode_number": number,
            "name": format!("Episode {season}-{number}"), "air_date": (today + days.days()).to_string(),
            "overview": "From TMDb"})
    };
    let season = |number: i64, episodes: Vec<Json>| json!({"season_number": number, "episodes": episodes});
    let first = vec![episode(1, 1, -50), episode(1, 2, -15), episode(1, 3, third)];
    let seasons = [0, 1, 2].map(|number| json!({"season_number": number}));
    let answers = [
        ("/3/tv/21/season/0", season(0, vec![episode(0, 1, 1)])),
        ("/3/tv/21/season/1", season(1, first)),
        ("/3/tv/21/season/2", season(second, vec![episode(2, 1, 10)])),
        ("/3/tv/21", json!({"id": 21, "seasons": seasons})),
    ];
    let extra = answers.map(|(path, body)| Answer::json("*", path, "", body)).into();
    providers::table(b"", extra)
}

/// Runs the job and expects it to end with this status.
fn refresh(client: &Client, status: &str) {
    let result =
        || client.get(format!("/ScheduledTasks/{TASK}")).get("LastExecutionResult").cloned().unwrap_or_default();
    let last = result();
    client.call("POST", format!("/ScheduledTasks/Running/{TASK}"), 204);
    let current = wait_for(secs(15), "the TMDb refresh", || {
        let current = result();
        (current.truthy() && current != last).then_some(current)
    });
    assert_eq!(current["Status"], status, "{current}");
}

fn episodes(client: &Client, filter: &str) -> Vec<Json> {
    client.get(format!("/Items?recursive=true&includeItemTypes=Episode{filter}")).items().clone()
}

fn local(client: &Client) -> Vec<Json> {
    episodes(client, "").into_iter().filter(|episode| episode["LocationType"] == "FileSystem").collect()
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, _) = fixture(&media);
    let folder = media.join("Horizon");
    link(&movie, folder.join("S01E01.mp4"));
    write(folder.join("tvshow.nfo"), r#"<tvshow><title>Horizon</title><uniqueid type="tmdb">21</uniqueid></tvshow>"#);
    let password = secret();
    let today = jiff::tz::Offset::UTC.to_datetime(Timestamp::now()).date();
    let answers = Arc::new(Mutex::new(show(today, 4, 2)));
    let served = answers.clone();
    let tmdb = Fake::serve(move |request| providers::reply(&served.lock().unwrap(), None, request));
    let offline = Launch::new(directory, &password).admin();
    let start = |launch: &Launch| {
        let server = launch.start();
        let client = server.login("viewer", &password);
        (server, client)
    };

    let online = offline.clone().set("JFRS_TMDB_GATEWAY", tmdb.address()).set("JFRS_TMDB_AUTO", "0");
    let (server, client) = start(&online);
    refresh(&client, "Completed");
    assert!(tmdb.log().is_empty() && episodes(&client, "").len() == 1);
    let physical_counts = client.get("/Items/Counts");
    server.stop();

    let unaired = online.set("JFRS_TMDB_UNAIRED", "1");
    let (server, client) = start(&unaired);
    refresh(&client, "Completed");
    let upcoming = || client.get("/Shows/Upcoming?fields=Overview")["Items"].clone();
    let rows = upcoming();
    assert_eq!(Json::from(rows.col("Name")), ["Episode 1-3", "Episode 2-1"]);
    assert!(rows.iter().all(|row| row["LocationType"] == "Virtual" && row["Overview"] == "From TMDb"), "{rows}");
    // As in Jellyfin, an episode is missing while it has no file, aired or not.
    assert!(episodes(&client, "").len() == 3 && episodes(&client, "&isMissing=true").len() == 2);
    assert_eq!(client.get("/Items/Counts"), physical_counts);
    let unplayed =
        || client.get(format!("/Items/{}", rows[0]["SeriesId"].str()))["UserData"]["UnplayedItemCount"].clone();
    assert_eq!(unplayed(), 1);
    let files = Json::from(local(&client));
    client.call("POST", format!("/UserPlayedItems/{}", files.only()["Id"].str()), 200);
    assert!(client.get("/Shows/NextUp").items().is_empty());
    assert_eq!(unplayed(), 0);
    assert_eq!(episodes(&client, "&isUnaired=true").len(), 2);
    let item = format!("/Items/{}", rows[0]["Id"].str());
    let details = client.get(&item);
    assert!(details["ProviderIds"]["Tmdb"] == "203" && details["MediaSources"] == json!([]), "{details}");
    assert!(details["CanDownload"] == false && details["PlayAccess"] == "None", "{details}");
    client.call("GET", format!("{item}/PlaybackInfo"), 404);
    // The local episode sits in the show's folder, so its season has no directory either.
    for row in &rows {
        assert_eq!(client.get(format!("/Items/{}", row["SeasonId"].str()))["LocationType"], "Virtual");
    }
    // Losing a season response should leave the previous snapshot intact.
    *answers.lock().unwrap() = show(today, 4, 9);
    refresh(&client, "Failed");
    assert_eq!(upcoming(), rows);
    let seasons: Vec<_> = (1..=101).map(|n| json!({"season_number": n})).collect();
    let before = tmdb.log().len();
    *answers.lock().unwrap() = vec![Answer::json("*", "/3/tv/21", "", json!({"id": 21, "seasons": seasons}))];
    refresh(&client, "Failed");
    assert_eq!(tmdb.log().len(), before + 1);
    assert_eq!(upcoming(), rows);
    let tomorrow = (today + 1.days()).to_string();
    let future: Vec<_> = (1..=501)
        .map(|n| json!({"id": n, "season_number": 1, "episode_number": n, "name": "Episode", "air_date": tomorrow}))
        .collect();
    *answers.lock().unwrap() = vec![
        Answer::json("*", "/3/tv/21/season/1", "", json!({"season_number": 1, "episodes": future})),
        Answer::json("*", "/3/tv/21", "", json!({"id": 21, "seasons": [{"season_number": 1}]})),
    ];
    refresh(&client, "Failed");
    assert_eq!(upcoming(), rows);
    *answers.lock().unwrap() = show(today, -2, 2);
    refresh(&client, "Completed");
    let premiere = client.get(&item)["PremiereDate"].clone();
    assert!(premiere.str().starts_with(&(today - 2.days()).to_string()), "{premiere}");
    *answers.lock().unwrap() = show(today, -8, 2);
    refresh(&client, "Completed");
    client.call("GET", &item, 404);
    assert_eq!(episodes(&client, "").len(), 2);
    server.stop();

    let everything = unaired.set("JFRS_TMDB_MISSING", "1").set("JFRS_TMDB_SPECIALS", "1");
    let (server, client) = start(&everything);
    refresh(&client, "Completed");
    assert_eq!(episodes(&client, "").len(), 5);
    assert_eq!(episodes(&client, "&isMissing=true").len(), 4);
    assert_eq!(client.get("/Shows/Upcoming?fields=Overview").items().len(), 1);
    // Shows list only episodes on disk, unless the account asks for the missing ones.
    let series = episodes(&client, "")[0]["SeriesId"].str().to_string();
    let names = |path: String| Json::from(client.get(path)["Items"].col("Name"));
    let of_show = |route: &str| names(format!("/Shows/{series}/{route}"));
    let children = || names(format!("/Items?parentId={series}"));
    assert_eq!(of_show("Episodes").len(), 1);
    assert_eq!(of_show("Seasons"), ["Season 1"]);
    assert_eq!(children(), ["Season 1"]);
    assert_eq!(of_show("Episodes?isMissing=true"), json!([]));
    let configuration = client.get("/Users/Me")["Configuration"].clone();
    client.post("/Users/Configuration", configuration.with("DisplayMissingEpisodes", true), 204);
    let rows = client.get(format!("/Shows/{series}/Episodes"))["Items"].clone();
    assert_eq!(rows.len(), 5);
    assert_eq!(rows.iter().filter(|row| row["LocationType"] == "Virtual").count(), 4);
    assert_eq!(of_show("Episodes?isMissing=true").len(), 4);
    assert_eq!(of_show("Seasons"), ["Specials", "Season 1", "Season 2"]);
    assert_eq!(children(), ["Specials", "Season 1", "Season 2"]);
    client.post("/Users/Configuration", configuration, 204);
    link(&movie, folder.join("S01E02.mp4"));
    client.refresh();
    assert_eq!(episodes(&client, "").len(), 5);
    assert_eq!(episodes(&client, "&isMissing=true").len(), 3);
    assert_eq!(local(&client).len(), 2);
    // Explicitly disabling the episode provider removes placeholders without contacting TMDb.
    let folders = client.get("/Library/VirtualFolders");
    let tv = folders.find("CollectionType", "tvshows");
    let set_fetchers = |fetchers: &[&str]| {
        let types = json!([{"Type": "Episode", "MetadataFetchers": fetchers}]);
        let body = json!({"Id": tv["ItemId"], "LibraryOptions": tv["LibraryOptions"].with("TypeOptions", types)});
        client.post("/Library/VirtualFolders/LibraryOptions", body, 204);
    };
    set_fetchers(&[]);
    tmdb.clear();
    refresh(&client, "Completed");
    assert!(tmdb.log().is_empty() && episodes(&client, "").len() == 2);
    set_fetchers(&["TheMovieDb"]);
    refresh(&client, "Completed");
    assert!(!tmdb.log().is_empty() && episodes(&client, "").len() == 5);
    server.stop();

    tmdb.clear();
    let (server, client) = start(&offline);
    refresh(&client, "Completed");
    assert!(episodes(&client, "").len() == 2 && tmdb.log().is_empty());
    assert_eq!(client.get("/Items?includeItemTypes=Season").items().len(), 1);
    server.stop();

    let (_server, client) = start(&everything);
    refresh(&client, "Completed");
    assert_eq!(episodes(&client, "").len(), 5);
    for name in ["S01E01.mp4", "S01E02.mp4"] {
        remove(folder.join(name));
    }
    client.refresh();
    assert!(episodes(&client, "").is_empty());
    assert!(client.get("/Items?includeItemTypes=Series,Season").items().is_empty());
}
