//! Media segments from a local sidecar: timing, identity and type filters.

use std::collections::HashSet;
use std::path::Path;

use uuid::Uuid;

use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;

pub fn run(directory: &Path) {
    let (movie, _) = fixture(directory.join("media"));
    let sidecar = movie.with_extension("segments.json");
    let password = secret();
    let server = Launch::new(directory, &password).start();
    let client = server.login("viewer", &password);
    let films = client.get("/Items?includeItemTypes=Movie");
    let item = films["Items"].only()["Id"].str();
    let path = format!("/MediaSegments/{item}");
    server.anonymous().call("GET", &path, 401);
    let unknown = Uuid::new_v4().simple();
    client.call("GET", format!("/MediaSegments/{unknown}"), 404);
    let get = |query: &str| {
        let page = client.get(format!("{path}{query}"));
        assert!(page["StartIndex"] == 0 && page["TotalRecordCount"] == page["Items"].len(), "{page}");
        page.items().clone()
    };

    assert!(get("").is_empty());
    let segment = |kind: &str, start: i64, end: i64| json!({"Type": kind, "StartTicks": start, "EndTicks": end});
    let intro = segment("Intro", 0, 10_000_000);
    let recap = segment("Recap", 10_000_000, 20_000_000);
    let outro = segment("Outro", 50_000_000, 59_000_000);
    let entries = json!([outro, recap, intro, intro, intro.with("EndTicks", 0)]);
    write(&sidecar, entries.to_string());
    let rows = get("");
    let ids: HashSet<_> = rows.iter().map(|row| Uuid::parse_str(row["Id"].str()).unwrap()).collect();
    assert_eq!(ids.len(), 3);
    assert!(rows.iter().all(|row| row["ItemId"] == item));
    let timing = |row: &Json| row.pick(&["Type", "StartTicks", "EndTicks"]);
    assert_eq!(rows.iter().map(timing).collect::<Vec<_>>(), [intro, recap.clone(), outro]);
    assert_eq!(get("?includeSegmentTypes=Intro&includeSegmentTypes=Outro"), [rows[0].clone(), rows[2].clone()]);
    assert_eq!(get("?IncludeSegmentTypes=Recap&IncludeSegmentTypes=Outro"), rows[1..]);
    assert!(get("?includeSegmentTypes=Commercial").is_empty());
    assert_eq!(get("?includeSegmentTypes=intro"), rows[..1]);
    for invalid in ["", "x", "Intro,Invalid", "Recap,Outro"] {
        let refused = client.call("GET", format!("{path}?includeSegmentTypes={invalid}"), 400);
        assert!(refused.json()["errors"]["includeSegmentTypes"].truthy());
    }
    write(&sidecar, json!([recap]).to_string());
    assert_eq!(get(""), rows[1..2]);
    remove(&sidecar);
    assert!(get("").is_empty());
}
