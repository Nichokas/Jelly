//! The Refresh People task against a loopback fake TMDb.
//!
//! Jellyfin 12.4 refreshes people never refreshed before, and people refreshed over 30 days ago
//! that still lack a Primary image or an overview. Jelly fills only empty fields from TMDb, keeps
//! locks, ids and concurrent edits, and makes no request unless background TMDb lookups are on.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, channel};

use uuid::Uuid;

use crate::harness::media::{fixture, poster};
use crate::harness::*;
use crate::json;

const TASK: &str = "866456ed0d44e15468124ce33d85961e";
const CAST: [&str; 8] =
    ["Ava Ray", "Noor Sun", "Dana Lee", "Wes Ink", "Ola Pen", "Kim Lock", "Nobody Known", "Edit Race"];

fn person_id(name: &str) -> String {
    let key = format!("jelly:Person:{}", name.to_lowercase());
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes()).simple().to_string()
}

/// TMDb paths the task asks for. The answer for Edit Race waits until the sender of `edited` is dropped.
fn fake_tmdb(png: Vec<u8>, edited: Receiver<()>) -> Fake {
    let edited = Mutex::new(edited);
    Fake::serve(move |request| {
        let path = request.path();
        if path.starts_with("/t/p/") {
            return Reply::new(200, "image/png", png.clone());
        }
        if path == "/3/search/person" {
            let known = request.param("query").is_some_and(|name| name == "Ava Ray");
            let hit = known.then(|| json!({"id": 11, "name": "Ava Ray", "profile_path": "/p11.png"}));
            return Reply::json(json!({"results": Vec::from_iter(hit)}));
        }
        let id = path.strip_prefix("/3/person/").and_then(|id| id.parse().ok()).unwrap_or(0);
        let name = match id {
            11 => "Ava Ray",
            12 => "Noor Sun",
            13 => return Reply::new(500, "application/json", "{}"),
            14 => "Kim Lock",
            15 => {
                let _ = edited.lock().unwrap().recv_timeout(secs(10));
                "Edit Race"
            }
            _ => return Reply::new(404, "application/json", "{}"),
        };
        let portrait = format!("/p{id}.png");
        Reply::json(json!({"id": id, "name": name, "biography": format!("{name} from TMDb."),
            "birthday": "1980-02-03", "place_of_birth": "Paris", "imdb_id": format!("nm{id}"),
            "profile_path": portrait, "images": {"profiles": [{"file_path": portrait}]}}))
    })
}

pub fn run(directory: &Path) {
    fixture(directory.join("media"));
    let png = poster(directory.join("art.png"));
    let password = secret();
    let (editing, edited) = channel();
    let tmdb = fake_tmdb(png, edited);
    let asked = || -> Vec<String> {
        let log = tmdb.log();
        let paths = log.iter().map(FakeRequest::path);
        paths
            .filter(|path| path.starts_with("/3/person/") || path.starts_with("/3/search/person"))
            .map(Into::into)
            .collect()
    };
    let launch = Launch::new(directory, &password).user("editor").admin().set("JFRS_TMDB_GATEWAY", tmdb.address());
    let server = launch.clone().set("JFRS_TMDB_AUTO", "0").start();
    let client = server.login("editor", &password);
    let task = client.get(format!("/ScheduledTasks/{TASK}"));
    assert_eq!(
        task.pick(&["Name", "Key", "Description", "Category", "IsHidden", "Triggers"]),
        json!({"Name": "Refresh People", "Key": "RefreshPeople",
            "Description": "Updates metadata for actors and directors in your media library.",
            "Category": "Library", "IsHidden": false,
            "Triggers": [{"Type": "IntervalTrigger", "IntervalTicks": 6_048_000_000_000_i64}]})
    );
    let listed = |filter: &str| client.get(format!("/ScheduledTasks?{filter}")).col("Id").iter().any(|id| *id == TASK);
    assert!(listed("isHidden=false&isEnabled=true") && !listed("isEnabled=false"));
    let films = client.get("/Items?includeItemTypes=Movie&recursive=true");
    let cast = CAST.map(|name| json!({"Name": name, "Type": "Actor"}));
    client.post(format!("/Items/{}", films["Items"].only()["Id"].str()), json!({"People": cast}), 204);
    let edit = |client: &Client, name: &str, fields: Json| {
        client.post(format!("/Items/{}", person_id(name)), fields, 204);
    };
    for (name, fields) in [
        ("Noor Sun", json!({"Overview": "Written by hand.", "ProviderIds": {"Tmdb": "12"}})),
        ("Dana Lee", json!({"ProviderIds": {"Tmdb": "99"}})),
        ("Wes Ink", json!({"ProviderIds": {"Tmdb": "13"}})),
        ("Ola Pen", json!({"LockData": true, "ProviderIds": {"Tmdb": "11"}})),
        ("Kim Lock", json!({"LockedFields": ["Overview"], "ProviderIds": {"Tmdb": "14"}})),
        ("Edit Race", json!({"ProviderIds": {"Tmdb": "15"}})),
    ] {
        edit(&client, name, fields);
    }
    // TMDb without background lookups stays manual: the task completes without a request.
    client.run_task(TASK, secs(30));
    assert!(asked().is_empty(), "{:?}", asked());
    server.stop();

    let server = launch.start();
    let client = server.login("editor", &password);
    // The details the task fills. Empty values are null.
    let person = |name: &str| {
        let found = client.get(format!("/Items/{}", person_id(name)));
        let field = |key: &str| found.get(key).filter(|value| value.truthy());
        json!({"Overview": field("Overview"), "PremiereDate": field("PremiereDate"),
            "ProductionLocations": field("ProductionLocations"), "ProviderIds": field("ProviderIds"),
            "LockData": field("LockData"),
            "Primary": field("ImageTags").is_some_and(|tags| tags.has("Primary"))})
    };
    std::thread::scope(|scope| {
        let task = scope.spawn(|| client.run_task(TASK, secs(30)));
        // Edit Race's lookup is held until it has been edited.
        wait_until(secs(15), "the lookup of Edit Race", || asked().iter().any(|path| path == "/3/person/15"));
        edit(&client, "Edit Race", json!({"Overview": "Edited during the lookup."}));
        drop(editing);
        task.join().unwrap();
    });
    let first_run = asked();
    assert_eq!(
        BTreeSet::from_iter(first_run.iter().map(String::as_str)),
        BTreeSet::from([
            "/3/search/person",
            "/3/person/11",
            "/3/person/12",
            "/3/person/13",
            "/3/person/14",
            "/3/person/15",
            "/3/person/99",
        ])
    );
    let log = tmdb.log();
    let searches = log.iter().filter(|request| request.path() == "/3/search/person");
    let mut searched: Vec<_> = searches.map(|request| request.param("query").expect("a query")).collect();
    searched.sort();
    assert_eq!(searched, ["Ava Ray", "Nobody Known"]);
    let date = "1980-02-03T00:00:00.0000000Z";
    wait_until(secs(10), "the portrait of Ava Ray", || person("Ava Ray")["Primary"] == true);
    assert_eq!(
        person("Ava Ray"),
        json!({"Overview": "Ava Ray from TMDb.", "PremiereDate": date, "ProductionLocations": ["Paris"],
            "ProviderIds": {"Tmdb": "11", "Imdb": "nm11"}, "LockData": null, "Primary": true})
    );
    // Values already set stay. Missing ones are filled.
    let noor = person("Noor Sun");
    assert!(noor["Overview"] == "Written by hand." && noor["PremiereDate"] == date, "{noor}");
    assert_eq!(noor["ProviderIds"], json!({"Tmdb": "12", "Imdb": "nm12"}));
    // TMDb no longer knowing an id, or failing, keeps the id and the details.
    assert_eq!(person("Dana Lee")["ProviderIds"], json!({"Tmdb": "99"}));
    let wes = person("Wes Ink");
    assert!(wes["ProviderIds"] == json!({"Tmdb": "13"}) && wes["Overview"].is_null(), "{wes}");
    // A locked person is not looked up. A locked field stays empty.
    let ola = person("Ola Pen");
    assert!(ola["LockData"] == true && ola["Overview"].is_null(), "{ola}");
    assert_eq!(ola["ProviderIds"], json!({"Tmdb": "11"}));
    let kim = person("Kim Lock");
    assert!(kim["Overview"].is_null() && kim["PremiereDate"] == date, "{kim}");
    assert!(person("Nobody Known")["ProviderIds"].is_null());
    // An edit made while TMDb answered wins over the answer.
    let race = person("Edit Race");
    assert!(race["Overview"] == "Edited during the lookup." && race["PremiereDate"] == date, "{race}");
    let refreshed: BTreeSet<String> = {
        let db = database(directory.join("test.db"));
        let mut query = db.prepare("SELECT owner FROM provider_checks WHERE provider='RefreshPeople'").unwrap();
        query.query_map([], |row| row.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
    };
    assert_eq!(refreshed, CAST.into_iter().filter(|name| *name != "Wes Ink").map(person_id).collect());

    // The next run retries only the failed lookup.
    client.run_task(TASK, secs(30));
    assert_eq!(asked()[first_run.len()..], ["/3/person/13"]);
    assert_eq!(person("Wes Ink")["ProviderIds"], json!({"Tmdb": "13"}));
}
