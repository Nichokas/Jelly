//! Browses, plays and reversibly archives local TV recordings.

use std::path::Path;

use super::livetv::names;
use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;

const PATH: &str = "/LiveTv/Recordings";

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, _) = fixture(&media);
    let raw = read(&movie);
    let root = media.join(".jelly/LiveTv/Recordings");
    let first = root.join("A show.mp4");
    let password = secret();
    let launch = Launch::new(directory, &password);

    let server = launch.start();
    let client = server.login("viewer", &password);
    let list = |query: &str| client.get(format!("{PATH}{query}"));
    server.anonymous().call("GET", PATH, 401);
    assert!(list("").items().is_empty() && list("/Folders").items().is_empty());
    mkdir(&root);
    write(&first, &raw);
    hard_link(&movie, root.join("B show.mp4"));
    write(root.join("note.txt"), "TV");
    write(root.join("empty.mp4"), "");
    let folder = list("/Folders")["Items"].only().clone();
    assert!(folder["IsFolder"].truthy() && folder["Name"] == "Recordings");
    let listing = list("?status=Completed&isInProgress=false");
    assert_eq!(listing["TotalRecordCount"], 2);
    assert_eq!(names(&listing), ["A show", "B show"]);
    let (one, two) = (&listing["Items"][0], &listing["Items"][1]);
    assert!(one["Type"] == "Recording" && one["ParentId"] == folder["Id"]);
    assert!(!one["CanDelete"].truthy());
    assert_eq!(list("?startIndex=1&limit=1"), json!({"Items": [two], "StartIndex": 1, "TotalRecordCount": 2}));
    assert_eq!(list("?limit=0")["TotalRecordCount"], 2);
    assert_eq!(list("?enableTotalRecordCount=false")["TotalRecordCount"], 0);
    for query in ["isMovie=true", "isInProgress=true", "status=New", "isLibraryItem=true"] {
        assert!(list(&format!("?{query}")).items().is_empty(), "{query}");
    }
    let detail = format!("{PATH}/{}", dashed(one["Id"].str()));
    assert_eq!(client.get(&detail), one);
    client.call("GET", format!("{detail}?userId={}", random_id()), 404);
    client.call("DELETE", &detail, 403);
    let source = one["MediaSources"].only();
    assert!(source["Size"] == raw.len() && source["Container"] == "mp4");
    let stream = source["Path"].str();
    server.anonymous().call("GET", stream, 401);
    let whole = client.fetch(stream);
    assert!(whole.headers.media_type() == "video/mp4" && whole.body == raw);
    let part = client.request("GET", stream).header("Range", "bytes=12-32").expect(206);
    assert_eq!(part.header("Content-Range"), Some(format!("bytes 12-32/{}", raw.len()).as_str()));
    assert_eq!(part.body, raw[12..33]);
    server.stop();

    let server = launch.clone().admin().start();
    let admin = server.login("viewer", &password);
    assert!(admin.get(&detail)["CanDelete"].truthy());
    assert_eq!(admin.get("/Items?includeItemTypes=Movie")["TotalRecordCount"], 1);
    admin.call("DELETE", &detail, 204);
    admin.call("GET", &detail, 404);
    admin.call("GET", stream, 404);
    assert!(!first.exists() && read(&movie) == raw);
    let archives: Vec<_> = listdir(&root)
        .into_iter()
        .filter(|name| name.starts_with(".archive-"))
        .map(|name| root.join(name).join("A show.mp4"))
        .filter(|path| path.exists())
        .collect();
    let [archived] = &archives[..] else { panic!("one archive, not {archives:?}") };
    assert_eq!(read(archived), raw);
    server.stop();

    let server = launch.start();
    let client = server.login("viewer", &password);
    assert_eq!(client.get(PATH)["Items"], [two]);
    assert_eq!(client.get("/Items?includeItemTypes=Movie")["TotalRecordCount"], 1);
    rename(archived, &first);
    assert!(client.get(&detail) == one && client.fetch(stream).body == raw);
}
