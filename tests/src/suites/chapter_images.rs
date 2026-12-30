//! The Extract Chapter Images task draws, lists and serves chapter images only while the library
//! enables chapter image extraction, and never writes beside the media.

use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use crate::harness::media::{BLUE, LIME, ffmpeg, near, pixel};
use crate::harness::*;
use crate::json;

const TASK: &str = "4e6637c832ed644d1af3370a2506e80a";

/// Ten-second red, lime and blue blocks with chapters at 0, 10 and 20 s.
fn film(path: &Path, metadata: &Path) {
    let mut text = String::from(";FFMETADATA1\n");
    for (start, title) in [(0, "Red"), (10_000, "00:00:10.000"), (20_000, "Blue")] {
        text += &format!("[CHAPTER]\nTIMEBASE=1/1000\nSTART={start}\nEND={}\ntitle={title}\n", start + 10_000);
    }
    write(metadata, text);
    let blocks = ["red", "lime", "blue"].map(|color| format!("color={color}:s=960x540:r=4:d=10[{color}];"));
    let source = format!("{}[red][lime][blue]concat=n=3", blocks.concat());
    let mut command = ffmpeg();
    command.args(["-f", "lavfi", "-i", &source, "-i"]).arg(metadata);
    command.args("-map_metadata 1 -map_chapters 1 -c:v libx264 -threads 1 -g 8".split(' '));
    crate::harness::run(command.arg(path));
}

pub fn run(directory: &Path) {
    let media = mkdir(directory.join("media"));
    film(&media.join("Chapters.mkv"), &directory.join("chapters.txt"));
    let files = || -> Vec<PathBuf> {
        WalkDir::new(&media).sort_by_file_name().into_iter().map(|entry| entry.unwrap().into_path()).collect()
    };
    let before = files();
    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let client = server.login("viewer", &password);

    let task = client.get(format!("/ScheduledTasks/{TASK}"));
    assert_eq!(
        task.pick(&["Id", "Key", "Name", "Description", "Category", "IsHidden", "Triggers"]),
        json!({"Id": TASK, "Key": "RefreshChapterImages", "Name": "Extract Chapter Images",
            "Description": "Creates thumbnails for videos that have chapters.", "Category": "Library", "IsHidden": false,
            "Triggers": [{"Type": "DailyTrigger", "TimeOfDayTicks": 72_000_000_000_i64,
                          "MaxRuntimeTicks": 144_000_000_000_i64}]})
    );
    let run_task = || client.run_task(TASK, secs(60));
    let extraction = |enabled: bool| {
        let folders = client.get("/Library/VirtualFolders");
        let library = &folders.sole("CollectionType", "movies")["ItemId"];
        let body = json!({"Id": library, "LibraryOptions": {"EnableChapterImageExtraction": enabled}});
        client.post("/Library/VirtualFolders/LibraryOptions", body, 204);
    };
    let rows = || -> Vec<(i64, String, bool)> {
        let db = database(directory.join("test.db"));
        let mut query = db.prepare("SELECT idx, name, data IS NOT NULL FROM chapter_images ORDER BY idx").unwrap();
        let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    };
    let listed = || client.get("/Items?includeItemTypes=Movie&recursive=true&fields=Chapters")["Items"].only().clone();

    let item = listed();
    let detail = format!("/Items/{}", item["Id"].str());
    let image = format!("{detail}/Images/Chapter");
    // The chapters of the file show without pictures.
    let plain = json!([[0, "Red"], [100_000_000, "Chapter 2"], [200_000_000, "Blue"]]);
    assert_eq!(Json::from(item["Chapters"].cols(&["StartPositionTicks", "Name"])), plain);
    assert!(item["Chapters"].iter().all(|chapter| !chapter.has("ImageTag")), "{item}");
    // Off by default: the task stores nothing and nothing is served.
    run_task();
    assert_eq!(rows(), []);
    client.call("GET", format!("{image}/0"), 404);

    extraction(true);
    client.refresh();
    assert_eq!(rows(), []);
    let folders = client.get("/Library/VirtualFolders");
    let options = json!({"EnableChapterImageExtraction":true,"ExtractChapterImagesDuringLibraryScan":true});
    let body = json!({"Id": folders.sole("CollectionType", "movies")["ItemId"], "LibraryOptions": options});
    client.post("/Library/VirtualFolders/LibraryOptions", body, 204);
    client.refresh();
    assert!(!rows().is_empty());
    run_task();
    assert_eq!(rows(), [(0, "Red".into(), true), (1, "Chapter 2".into(), true), (2, "Blue".into(), true)]);
    let chapters = client.get(&detail)["Chapters"].clone();
    assert_eq!(Json::from(chapters.cols(&["StartPositionTicks", "Name"])), plain);
    for chapter in &chapters {
        assert!(chapter["ImageTag"].len() == 32 && chapter["ImageDateModified"].str().ends_with('Z'), "{chapter}");
    }
    assert_eq!(listed()["Chapters"], chapters);
    // The first chapter shows the frame 15 seconds in, the others their start.
    for (index, color) in [LIME, LIME, BLUE].into_iter().enumerate() {
        let reply = client.fetch(format!("{image}/{index}?tag={}", chapters[index]["ImageTag"].str()));
        assert_eq!(reply.header("Content-Type"), Some("image/jpeg"));
        assert!(reply.body.starts_with(b"\xff\xd8"));
        let (width, height, centre) = pixel(&reply.body);
        assert!((width, height) == (640, 360) && near(centre, color), "{index}: {width}x{height} {centre:?}");
        let etag = reply.header("ETag").expect("an ETag");
        client.request("GET", format!("{image}/{index}")).header("If-None-Match", etag).expect(304);
    }
    let (width, height, centre) = pixel(&client.fetch(format!("{image}/2?maxWidth=80")).body);
    assert!((width, height) == (80, 45) && near(centre, BLUE), "{width}x{height} {centre:?}");
    client.call("GET", format!("{image}/3"), 404);
    client.call("GET", format!("/Items/{}/Images/Chapter/0", "0".repeat(32)), 400);
    client.call("GET", format!("/Items/{}1/Images/Chapter/0", "0".repeat(31)), 404);

    // The image is still subject to the user's library policy, even with a known tag.
    let reader = client.post("/Users/New", json!({"Name": "Restricted", "Password": password}), 200).json();
    let policy = reader["Policy"].merged(json!({"EnableAllFolders": false, "EnabledFolders": []}));
    client.post(format!("/Users/{}/Policy", reader["Id"].str()), policy, 204);
    let restricted = server.login("Restricted", &password);
    restricted.call("GET", format!("{image}/0?tag={}", chapters[0]["ImageTag"].str()), 404);

    // A later run keeps finished images.
    run_task();
    assert_eq!(client.get(&detail)["Chapters"].col("ImageTag"), chapters.col("ImageTag"));

    // Disabling stops serving at once, and the next run forgets the images.
    extraction(false);
    client.call("GET", format!("{image}/0"), 404);
    assert_eq!(client.get(&detail)["Chapters"], item["Chapters"]);
    run_task();
    assert_eq!(rows(), []);
    server.stop();
    assert_eq!(files(), before);
}
