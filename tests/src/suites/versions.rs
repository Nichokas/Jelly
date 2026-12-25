//! Merges two local cuts, plays the alternate file, then splits them without deleting media.

use std::path::Path;

use crate::harness::media::{ffmpeg, fixture};
use crate::harness::*;
use crate::json;

const MOVIES: &str = "/Items?includeItemTypes=Movie&fields=MediaSources";
const COUNTS: &str = "/Items/Counts";

fn sources(item: &Json) -> Json {
    item["MediaSources"].col("Id").into()
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (original, _) = fixture(&media);
    let alternate = media.join("Short cut.mp4");
    output(ffmpeg().arg("-i").arg(&original).args(["-t", "2", "-c", "copy"]).arg(&alternate), b"");
    let password = secret();
    let launch = Launch::new(directory, &password);

    let server = launch.clone().admin().start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    let titles = get(MOVIES)["Items"].clone();
    let id = |name: &str| titles.sole("Name", name)["Id"].str();
    let (main, cut) = (id("A film"), id("Short cut"));
    let song = get("/Items?includeItemTypes=Audio")["Items"].only()["Id"].clone();

    let before = get(COUNTS);
    assert!(!get(&format!("{COUNTS}?isFavorite=true")).obj().values().any(Json::truthy));
    assert_eq!(get(&format!("{COUNTS}?isFavorite=")), before);
    assert_eq!(get(&format!("{COUNTS}?userId={}", "0".repeat(32))), before);
    let invalid = client.call("GET", format!("{COUNTS}?isFavorite=123"), 400).json();
    assert_eq!(invalid["errors"], json!({"isFavorite": ["The value '123' is not valid."]}));
    for item in [cut, song.str()] {
        client.call("POST", format!("/UserFavoriteItems/{item}"), 200);
    }
    let favorites = get(&format!("{COUNTS}?ISFAVORITE=True"));
    assert!(favorites["ItemCount"] == 2 && favorites["MovieCount"] == 1 && favorites["SongCount"] == 1);
    let others = get(&format!("{COUNTS}?isFavorite=false"));
    for (key, count) in before.obj() {
        assert_eq!(others[key].int() + favorites[key].int(), count.int(), "{key}");
    }

    let merge = |ids: &str, status| client.call("POST", format!("/Videos/MergeVersions?ids={ids}"), status);
    let split = format!("/Videos/{main}/AlternateSources");
    let play = format!("/Items/{main}/PlaybackInfo");
    let stream = format!("/Videos/{main}/stream.mp4");
    merge(main, 400);
    merge(&format!("{main},{main}"), 400);
    merge(&format!("{main},{cut},{}", song.str()), 400);
    assert_eq!(get(MOVIES)["TotalRecordCount"], 2);
    merge(&format!("{main},{cut}"), 204);
    merge(&format!("{main}&ids={}", dashed(cut)), 204);
    let movies = get(MOVIES);
    let row = movies["Items"].only();
    assert!(row["Id"] == main && row["MediaSourceCount"] == 2);
    assert_eq!(sources(row), [main, cut]);
    assert_eq!(get(COUNTS)["MovieCount"], 1);
    assert_eq!(get(&format!("{COUNTS}?isFavorite=true"))["MovieCount"], 0);
    assert_eq!(sources(&get(&format!("/Items/{main}"))), [main, cut]);
    assert_eq!(sources(&get(&play)), [main, cut]);
    assert_eq!(sources(&client.post(&play, json!({"MediaSourceId": cut}), 200).json()), [cut]);
    assert_eq!(sources(&get(&format!("{play}?mediaSourceId={main}"))), [main]);
    // Each version remembers its own subtitle choice.
    let progress = json!({"ItemId": main, "MediaSourceId": cut, "SubtitleStreamIndex": -1});
    client.post("/Sessions/Playing/Progress", progress, 204);
    let info = get(&play);
    assert_eq!(sources(&info), [main, cut]);
    assert!(info["MediaSources"][0].get("DefaultSubtitleStreamIndex").is_none_or(|index| *index != -1));
    assert_eq!(info["MediaSources"][1]["DefaultSubtitleStreamIndex"], -1);
    assert_eq!(client.fetch(&stream).body, read(&original));
    assert_eq!(client.fetch(format!("{stream}?mediaSourceId={cut}")).body, read(&alternate));
    client.call("GET", format!("{stream}?mediaSourceId={}", random_id()), 404);
    client.refresh();
    server.stop();

    let server = launch.start();
    let client = server.login("viewer", &password);
    client.call("POST", format!("/Videos/MergeVersions?ids={main},{cut}"), 403);
    client.call("DELETE", &split, 403);
    assert_eq!(sources(&client.get(&play)), [main, cut]);
    server.stop();

    let server = launch.admin().start();
    let client = server.login("viewer", &password);
    client.call("DELETE", &split, 204);
    assert_eq!(sources(&client.get(&play)), [main]);
    assert_eq!(client.get(format!("{play}?mediaSourceId={cut}"))["ErrorCode"], "NoCompatibleStream");
    assert_eq!(client.get(MOVIES)["TotalRecordCount"], 2);
    assert_eq!(client.get(COUNTS)["MovieCount"], 2);
    assert_eq!(client.fetch(format!("/Videos/{cut}/stream.mp4")).body, read(&alternate));
    let info = client.get(format!("/Items/{cut}/PlaybackInfo"));
    assert_eq!(info["MediaSources"][0]["DefaultSubtitleStreamIndex"], -1);
    client.call("DELETE", format!("/Videos/{}/AlternateSources", random_id()), 404);
}
