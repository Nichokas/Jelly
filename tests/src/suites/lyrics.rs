//! Read-only LRC sidecars, administrator lyric overrides and the LRCLIB provider.

use std::path::Path;

use crate::harness::media::{ffmpeg, fixture};
use crate::harness::*;
use crate::json;

const LOCAL: &str = "[ar:Ana]\n[ti:Sol]\n[offset:-20]\n[00:01.25][00:02.123]Día\n[00:01.50]Luz";
const DOWNLOAD_TASK: &str = "26649fe0aad57557245351f220da916c";

fn provider() -> Fake {
    Fake::serve(|request| {
        let synced = json!({"id": 17, "artistName": "Luz", "trackName": "Track", "albumName": "Sol",
            "syncedLyrics": "[00:00.50]Brillo", "plainLyrics": "Brillo"});
        let plain = json!({"id": 18, "syncedLyrics": null, "plainLyrics": "Nube"});
        match request.path() {
            "/api/search" => Reply::json(json!([synced, plain, {"id": 19, "instrumental": true}])),
            "/api/get/17" | "/api/get" => Reply::json(synced),
            "/api/get/18" => Reply::json(plain),
            "/api/get/20" => Reply::status(302).header("Location", "/api/get/17"),
            _ => Reply::status(404),
        }
    })
}

/// The path and sorted query of every request that reached the provider.
fn calls(provider: &Fake) -> Vec<(String, Vec<(String, String)>)> {
    let call = |request: FakeRequest| {
        let mut query = parse_query(request.target.split_once('?').map_or("", |parts| parts.1));
        query.sort();
        (request.path().to_string(), query)
    };
    provider.log().into_iter().map(call).collect()
}

fn call(path: &str, query: &[(&str, &str)]) -> (String, Vec<(String, String)>) {
    let owned = |(key, value): &(&str, &str)| (key.to_string(), value.to_string());
    (path.into(), query.iter().map(owned).collect())
}

pub fn run(directory: &Path) {
    let (_, audio) = fixture(directory.join("media"));
    let password = secret();
    let sidecar = audio.with_extension("lrc");
    write(&sidecar, LOCAL);
    let ordinary = Launch::new(directory, &password);
    let admin = ordinary.clone().admin();

    let server = ordinary.start();
    let reader = server.login("viewer", &password);
    let songs = reader.get("/Items?includeItemTypes=Audio");
    let song = songs["Items"].only()["Id"].str();
    let path = format!("/Audio/{song}/Lyrics");
    let search = format!("/Audio/{song}/RemoteSearch/Lyrics");
    let preview = |id: &str| format!("/Providers/Lyrics/{id}");
    let apply = |id: &str| format!("{search}/{id}");
    let upload = |client: &Client, name: &str, content: &str, status| {
        client
            .request("POST", format!("{path}?fileName={name}"))
            .header("Content-Type", "text/plain; charset=utf-8")
            .body(content)
            .expect(status)
    };
    let saved = |client: &Client, name: &str, content: &str| {
        let reply = upload(client, name, content, 200);
        assert_eq!(reply.headers.media_type(), "application/json");
        reply.json()
    };
    reader.call("GET", &search, 403);
    reader.call("GET", preview("lrclib-17"), 403);
    reader.call("POST", apply("lrclib-17"), 403);
    server.anonymous().call("GET", &path, 401);
    let original = reader.get(&path);
    assert_eq!(original["Metadata"], json!({"Artist": "Ana", "Title": "Sol", "Offset": -200000, "IsSynced": true}));
    assert_eq!(
        original["Lyrics"],
        json!([{"Text": "Día", "Start": 12500000}, {"Text": "Luz", "Start": 15000000},
            {"Text": "Día", "Start": 21230000}])
    );
    upload(&reader, "track.txt", "Uno", 403);
    reader.call("DELETE", &path, 403);
    server.stop();

    let server = admin.start();
    let client = server.login("viewer", &password);
    assert!(client.get(&search).arr().is_empty());
    client.call("GET", preview("lrclib-17"), 404);
    let timed = saved(&client, "track.lrc", "[00:01.50]Primera");
    assert_eq!(timed["Lyrics"], json!([{"Text": "Primera", "Start": 15000000}]));
    assert_eq!(client.get(&path), timed);
    let plain = saved(&client, "track.txt", "Uno\r\nDos");
    assert_eq!(plain["Metadata"]["IsSynced"], false);
    assert_eq!(plain["Lyrics"].col("Text"), ["Uno", "Dos"].map(Json::from));
    upload(&client, "track.lrc", "[ar:Ana]", 400);
    upload(&client, "track.jpg", "Otra", 400);
    server.stop();

    let server = admin.start();
    let client = server.login("viewer", &password);
    assert_eq!(client.get(&path), plain);
    client.call("DELETE", &path, 204);
    assert_eq!(client.get(&path), original);
    assert_eq!(read_text(&sidecar), LOCAL);
    remove(&sidecar);
    client.call("GET", &path, 404);
    client.call("DELETE", &path, 404);
    server.stop();

    let lrclib = provider();
    let server = admin.clone().set("JFRS_LRCLIB_GATEWAY", lrclib.address()).start();
    let client = server.login("viewer", &password);
    assert!(lrclib.log().is_empty());
    let found = client.get(&search);
    let [first, second] = found.arr().as_slice() else { panic!("expected two results: {found}") };
    assert_eq!(calls(&lrclib), [call("/api/search", &[("track_name", "Track")])]);
    assert!(first["ProviderName"] == "LRCLIB" && first["Id"] == "lrclib-17");
    let timed = client.get(preview(first["Id"].str()));
    assert_eq!(timed, first["Lyrics"]);
    assert_eq!(timed["Metadata"], json!({"Artist": "Luz", "Title": "Track", "Album": "Sol", "IsSynced": true}));
    assert_eq!(timed["Lyrics"], json!([{"Start": 5000000, "Text": "Brillo"}]));
    let plain = client.get(preview(second["Id"].str()));
    assert!(plain == second["Lyrics"] && !plain["Metadata"]["IsSynced"].truthy());
    assert_eq!(plain["Lyrics"][0]["Text"], "Nube");
    client.call("GET", &path, 404);
    assert_eq!(client.call("POST", apply(first["Id"].str()), 200).json(), timed);
    // The provider answers this one with a redirect, which must not be followed.
    client.call("POST", apply("lrclib-20"), 503);
    assert_eq!(lrclib.log().last().unwrap().path(), "/api/get/20");
    client.call("POST", apply("lrclib-21"), 404);
    assert_eq!(client.get(&path), timed);
    server.stop();

    let server = ordinary.start();
    assert_eq!(server.login("viewer", &password).get(&path), timed);
    server.stop();

    let tagged = audio.with_file_name("Another.flac");
    crate::harness::run(
        ffmpeg()
            .arg("-i")
            .arg(&audio)
            .args(["-c", "copy"])
            .args(["-metadata", "title=Track", "-metadata", "artist=Luz", "-metadata", "album=Sol"])
            .arg(&tagged),
    );
    let download = |client: &Client| client.run_task(DOWNLOAD_TASK, secs(5));
    let lrclib = provider();
    let online = admin.set("JFRS_LRCLIB_GATEWAY", lrclib.address());
    let server = online.start();
    download(&server.login("viewer", &password));
    assert!(lrclib.log().is_empty(), "automatic downloads are opt-in");
    server.stop();

    write(tagged.with_extension("lrc"), LOCAL);
    let server = online.set("JFRS_LRCLIB_AUTO", "1").start();
    let client = server.login("viewer", &password);
    download(&client);
    assert!(lrclib.log().is_empty());
    remove(tagged.with_extension("lrc"));
    download(&client);
    let lookup = [("album_name", "Sol"), ("artist_name", "Luz"), ("duration", "2"), ("track_name", "Track")];
    assert_eq!(calls(&lrclib), [call("/api/get", &lookup)]);
    download(&client);
    assert_eq!(lrclib.log().len(), 1);
    let songs = client.get("/Items?includeItemTypes=Audio");
    assert_eq!(songs.items().len(), 2);
    for song in songs.items() {
        assert_eq!(client.get(format!("/Audio/{}/Lyrics", song["Id"].str())), timed);
    }
}
