//! Trickplay manifests, playlists and JPEG sheets follow the saved options, and the Generate
//! Trickplay Images task stores sheets for enabled libraries only.

use std::path::Path;
use std::time::Instant;

use uuid::Uuid;

use super::hls::{encoders, mtime_ns};
use crate::harness::media::{BLUE, LIME, RED, decode, make};
use crate::harness::*;
use crate::json;

type Color = [u8; 3];
const WHITE: Color = [255, 255, 255];
const YELLOW: Color = [255, 255, 0];
const BLACK: Color = [0, 0, 0];

const COLORS: [&str; 5] = ["red", "lime", "blue", "white", "yellow"];
const TASK: &str = "64f5f44cd30dc273cb9890205473bbcc";
const MIGRATE: &str = "ebb6e58c4e9a8f5d1f77ab6ddefb3143";
const SYSTEM: &str = "/System/Configuration";

/// Five-second colour blocks at 2 fps, 22.5 s long, with keyframes only at 0, 10 and 20 s.
fn film(path: &Path, colors: [&str; 5]) {
    let blocks = colors.iter().enumerate();
    let blocks: String = blocks.map(|(i, color)| format!("color={color}:s=480x270:r=2:d=5[v{i}];")).collect();
    make(
        &format!(
            "-f lavfi -i {blocks}[v0][v1][v2][v3][v4]concat=n=5 -t 22.5 -c:v libx264 -threads 1 -g 1000 \
             -sc_threshold 0 -force_key_frames 0,10,20"
        ),
        path,
    );
}

/// The first AC entry of the luma table, 2 * qscale for ffmpeg's MJPEG encoder.
fn first_quantizer(jpeg: &[u8]) -> u8 {
    let mut index = 2;
    while jpeg[index + 1] != 0xdb {
        index += 2 + u16::from_be_bytes([jpeg[index + 2], jpeg[index + 3]]) as usize;
    }
    jpeg[index + 6]
}

fn is_jpeg(data: &[u8]) -> bool {
    data.starts_with(b"\xff\xd8") && data.ends_with(b"\xff\xd9")
}

/// Checks the picture in the middle of every tile. Tiles after the expected ones are black.
fn inspect(jpeg: &[u8], size: (usize, usize), layout: (usize, usize), expected: &[Color]) {
    assert!(is_jpeg(jpeg));
    let ((width, height), (columns, rows)) = (size, layout);
    let (sheet_width, sheet_height, rgb) = decode(jpeg);
    assert_eq!((sheet_width, sheet_height), (width * columns, height * rows));
    for index in 0..columns * rows {
        let color = expected.get(index).unwrap_or(&BLACK);
        let (x, y) = (width / 2 + width * (index % columns), height / 2 + height * (index / columns));
        let pixel = &rgb[3 * (y * sheet_width + x)..][..3];
        let close = pixel.iter().zip(color).all(|(a, b)| a.abs_diff(*b) < 16);
        assert!(close, "tile {index} is {pixel:?}, not {color:?}");
    }
}

/// Changes some trickplay options and returns all of them.
fn save(client: &Client, options: Json) -> Json {
    let config = client.get(SYSTEM);
    let options = config["TrickplayOptions"].merged(options);
    client.post(SYSTEM, config.with("TrickplayOptions", &options), 204);
    options
}

/// The only film and its trickplay data by width.
fn manifest(client: &Client) -> (String, Json) {
    let films = client.get("/Items?includeItemTypes=Movie&fields=Trickplay");
    let film = films["Items"].only();
    let id = film["Id"].str();
    assert_eq!(client.get(format!("/Items/{id}"))["Trickplay"], film["Trickplay"]);
    (id.into(), film["Trickplay"][id].clone())
}

/// The lines of an image playlist and the URLs of its sheets.
fn playlist(client: &Client, item: &str, width: usize) -> (Vec<String>, Vec<String>) {
    let token = client.token();
    let base = format!("/Videos/{item}/Trickplay/{width}/");
    let dashed = Uuid::parse_str(item).unwrap().hyphenated();
    let url = format!("{base}tiles.m3u8?mediaSourceId={dashed}&api_key={token}");
    let reply = client.anonymous().fetch(&url);
    assert_eq!(reply.header("Content-Type"), Some("application/x-mpegURL"));
    let text = reply.text();
    assert!(!text.contains(token) && !text.contains("api_key"), "{text}");
    let lines: Vec<String> = text.lines().map(String::from).collect();
    assert!(lines[0] == "#EXTM3U" && lines.last().unwrap() == "#EXT-X-ENDLIST", "{text}");
    assert!(text.contains("\n#EXT-X-IMAGES-ONLY\n"), "{text}");
    let links = lines.iter().filter(|line| !line.starts_with('#'));
    let urls: Vec<_> = links.map(|link| join_url(&url, link)).collect();
    let expected = |index| format!("{base}{index}.jpg?mediaSourceId={item}");
    assert_eq!(urls, (0..urls.len()).map(expected).collect::<Vec<_>>());
    (lines, urls)
}

fn durations(lines: &[String]) -> Vec<&str> {
    lines.iter().filter_map(|line| line.strip_prefix("#EXTINF:")).collect()
}

fn count(lines: &[String], wanted: &str) -> usize {
    lines.iter().filter(|line| *line == wanted).count()
}

pub fn run(directory: &Path) {
    let path = mkdir(directory.join("media")).join("Colors.mp4");
    film(&path, COLORS);
    let password = secret();
    let launch = Launch::new(directory, &password).admin();

    let server = launch.start();
    let guest = server.anonymous();
    let client = server.login("viewer", &password);
    let sheet = |url: &str| client.fetch(url).body;
    let refused = |url: &str, status| client.call("GET", url, status);
    client.refresh();

    // Jellyfin 12.4 defaults: 320 px, 10 x 10 tiles every 10 s.
    let (item, sizes) = manifest(&client);
    assert_eq!(
        sizes,
        json!({"320": {"Width": 320, "Height": 180, "TileWidth": 10, "TileHeight": 10, "ThumbnailCount": 3,
            "Interval": 10000, "Bandwidth": 5760}})
    );
    let base = format!("/Videos/{item}/Trickplay/320/");
    for name in ["tiles.m3u8", "0.jpg"] {
        let url = format!("{base}{name}");
        guest.call("GET", &url, 401);
        guest.call("GET", format!("{url}?api_key=invalid"), 401);
        refused(&format!("{url}?mediaSourceId={}", Uuid::new_v4()), 404);
        refused(&url.replace(&item, &Uuid::new_v4().simple().to_string()), 404);
        refused(&url.replace("/320/", "/321/"), 404);
    }
    for name in ["1.jpg", "-1.jpg", "0.png", "4294967296.jpg", "18446744073709551616.jpg"] {
        refused(&format!("{base}{name}"), 404);
    }
    let (lines, urls) = playlist(&client, &item, 320);
    assert_eq!(count(&lines, "#EXT-X-TARGETDURATION:23"), 1);
    assert_eq!(durations(&lines), ["22.500,"]);
    assert_eq!(count(&lines, "#EXT-X-TILES:RESOLUTION=320x180,LAYOUT=10x10,DURATION=10.000"), 1);
    let replies: Vec<Response> = std::thread::scope(|scope| {
        let workers = [(); 4].map(|()| scope.spawn(|| client.fetch(&urls[0])));
        workers.into_iter().map(|worker| worker.join().unwrap()).collect()
    });
    assert_eq!(replies[0].header("Content-Type"), Some("image/jpeg"));
    assert!(replies[0].header("Cache-Control").unwrap().contains("no-store"));
    let default = &replies[0].body;
    assert!(replies.iter().all(|reply| reply.body == *default));
    let bandwidth = |sizes: &Json, width: usize| sizes[&width.to_string()]["Bandwidth"].float();
    assert!(default.len() as f64 * 8.0 / 100.0 / 10.0 <= bandwidth(&sizes, 320), "{}", default.len());
    assert_eq!(first_quantizer(default), 2 * 4);
    inspect(default, (320, 180), (10, 10), &[RED, BLUE, YELLOW]);

    // Saved options change the manifest, playlist and sheets. Widths round down to even, the
    // source's 480 px is never exceeded, and widths that draw the same size are listed once.
    let options = json!({"Interval": 2500, "WidthResolutions": [481, 321, 1000, 640], "TileWidth": 3,
        "TileHeight": 2, "Qscale": 2, "JpegQuality": 30});
    let saved = save(&client, options);
    assert_eq!(client.get(SYSTEM)["TrickplayOptions"], saved);
    let (item, sizes) = manifest(&client);
    let tiles = json!({"TileWidth": 3, "TileHeight": 2, "ThumbnailCount": 9, "Interval": 2500});
    let expected = json!({
        "480": tiles.merged(json!({"Width": 480, "Height": 270, "Bandwidth": 51840})),
        "320": tiles.merged(json!({"Width": 320, "Height": 180, "Bandwidth": 23040})),
    });
    assert_eq!(sizes, expected);
    for name in ["640/tiles.m3u8", "481/tiles.m3u8", "480/2.jpg"] {
        refused(&format!("/Videos/{item}/Trickplay/{name}"), 404);
    }
    let blocks = [RED, RED, LIME, LIME, BLUE, BLUE];
    let mut coarse = Vec::new();
    let mut urls = Vec::new();
    for (width, height) in [(480, 270), (320, 180)] {
        let (lines, sheets) = playlist(&client, &item, width);
        assert_eq!(count(&lines, "#EXT-X-TARGETDURATION:15"), 1);
        assert_eq!(durations(&lines), ["15.000,", "7.500,"]);
        let tiles = format!("#EXT-X-TILES:RESOLUTION={width}x{height},LAYOUT=3x2,DURATION=2.500");
        assert_eq!(count(&lines, &tiles), 2);
        let first = sheet(&sheets[0]);
        // The same URL served the 10 x 10 default sheet before the save.
        assert!(first != *default);
        inspect(&first, (width, height), (3, 2), &blocks);
        let last = guest.fetch(format!("{}&api_key={}", sheets[1], client.token())).body;
        inspect(&last, (width, height), (3, 2), &[WHITE, WHITE, YELLOW]);
        // JPEG quality 30 is coarser than Qscale 2, so it wins: q 19.
        assert_eq!(first_quantizer(&first), 2 * 19);
        assert!(first.len() as f64 * 8.0 / 6.0 / 2.5 <= bandwidth(&sizes, width), "{}", first.len());
        (coarse, urls) = (first, sheets);
    }

    // Qscale wins when it is the coarser setting, and the cached sheet is redrawn.
    save(&client, json!({"Qscale": 9, "JpegQuality": 100}));
    let fine = sheet(&urls[0]);
    assert!(first_quantizer(&fine) == 2 * 9 && fine != coarse);
    inspect(&fine, (320, 180), (3, 2), &blocks);

    // Keyframe-only extraction shows the last keyframe at or before each thumbnail, including
    // the one before a sheet's start.
    save(&client, json!({"EnableKeyFrameOnlyExtraction": true}));
    inspect(&sheet(&urls[0]), (320, 180), (3, 2), &[RED, RED, RED, RED, BLUE, BLUE]);
    inspect(&sheet(&urls[1]), (320, 180), (3, 2), &[BLUE, BLUE, YELLOW]);
    save(&client, json!({"EnableKeyFrameOnlyExtraction": false}));

    // A grid too large for the sheet limits shrinks, and the manifest reports the drawn grid.
    save(&client, json!({"TileWidth": 100, "TileHeight": 100, "WidthResolutions": [480]}));
    let (item, sizes) = manifest(&client);
    assert!(sizes["480"]["TileWidth"] == 34 && sizes["480"]["TileHeight"] == 1, "{sizes}");
    let (lines, urls) = playlist(&client, &item, 480);
    assert_eq!(count(&lines, "#EXT-X-TILES:RESOLUTION=480x270,LAYOUT=34x1,DURATION=2.500"), 1);
    let row = [RED, RED, LIME, LIME, BLUE, BLUE, WHITE, WHITE, YELLOW];
    inspect(&sheet(&urls[0]), (480, 270), (34, 1), &row);

    // An interval longer than the video leaves no trickplay data.
    save(&client, json!({"Interval": 30000, "TileWidth": 2, "TileHeight": 2}));
    let films = client.get("/Items?includeItemTypes=Movie&fields=Trickplay");
    if let Some(data) = films["Items"].only().get("Trickplay") {
        assert!(*data == json!({}) || *data == json!({&item: {}}), "{data}");
    }
    refused(&format!("/Videos/{item}/Trickplay/480/tiles.m3u8"), 404);

    // A partial save keeps the other saved fields.
    client.post(SYSTEM, json!({"TrickplayOptions": {"Interval": 5000}}), 204);
    let (item, sizes) = manifest(&client);
    assert_eq!(
        sizes,
        json!({"480": {"Width": 480, "Height": 270, "TileWidth": 2, "TileHeight": 2, "ThumbnailCount": 5,
            "Interval": 5000, "Bandwidth": 25920}})
    );
    server.stop();

    // Saved options are loaded at startup.
    let server = launch.start();
    let client = server.login("viewer", &password);
    let sheet = |url: &str| client.fetch(url).body;
    assert_eq!(manifest(&client).1, sizes);
    let (lines, urls) = playlist(&client, &item, 480);
    assert_eq!(durations(&lines), ["20.000,", "2.500,"]);
    inspect(&sheet(&urls[0]), (480, 270), (2, 2), &[RED, LIME, BLUE, WHITE]);
    inspect(&sheet(&urls[1]), (480, 270), (2, 2), &[YELLOW]);

    // Replacing the file draws new sheets.
    let outside = directory.join("saved.mp4");
    rename(&path, &outside);
    symlink(&outside, &path);
    client.call("GET", urls[0].replace("0.jpg", "tiles.m3u8"), 404);
    client.call("GET", &urls[0], 404);
    remove(&path);
    film(&path, ["blue"; 5]);
    inspect(&sheet(&urls[0]), (480, 270), (2, 2), &[BLUE; 4]);
    client.call("POST", "/Sessions/Logout", 204);
    server.anonymous().call("GET", format!("{}&api_key={}", urls[0], client.token()), 401);
    server.stop();
    scheduled(&mkdir(directory.join("scheduled")));
}

/// A stored sheet, as the database keeps it.
#[derive(Debug, PartialEq)]
struct Sheet {
    layout: String,
    index: i64,
    size: i64,
    mtime: i64,
    data: Vec<u8>,
}

/// Generation by the task, import of Jellyfin's files, cancellation and replaced films.
fn scheduled(directory: &Path) {
    let path = mkdir(directory.join("media/Films")).join("Colors.mp4");
    film(&path, COLORS);
    let password = secret();
    let database = || database(directory.join("test.db"));
    let stored = || -> Vec<Sheet> {
        let db = database();
        let query = "SELECT layout, idx, size, mtime_ns, data, tag FROM trickplay_sheets ORDER BY layout, idx";
        let mut query = db.prepare(query).unwrap();
        let rows = query.query_map([], |row| {
            let (layout, index, size) = (row.get(0)?, row.get(1)?, row.get(2)?);
            let mut data: Vec<u8> = row.get(4)?;
            // An empty column means the sheet is in the file named after its tag.
            if data.is_empty() {
                let tag: String = row.get(5)?;
                data = read(directory.join("test.db.images").join(&tag[..2]).join(tag));
            }
            Ok(Sheet { layout, index, size, mtime: row.get(3)?, data })
        });
        rows.unwrap().map(Result::unwrap).collect()
    };
    let pictures = || stored().into_iter().map(|sheet| sheet.data).collect::<Vec<_>>();

    let server = Launch::new(directory, &password).admin().start();
    let client = server.login("viewer", &password);
    let sheet = |url: &str| client.fetch(url).body;
    let run_task = || client.run_task(TASK, secs(60));
    let migrate = || client.run_task(MIGRATE, secs(60));
    let extraction = |enabled: bool, with_media: bool| {
        let folders = client.get("/Library/VirtualFolders");
        let options = json!({"EnableTrickplayImageExtraction": enabled, "SaveTrickplayWithMedia": with_media});
        let body = json!({"Id": folders.sole("CollectionType", "movies")["ItemId"], "LibraryOptions": options});
        client.post("/Library/VirtualFolders/LibraryOptions", body, 204);
    };

    client.refresh();
    let films = client.get("/Items?includeItemTypes=Movie");
    let item = films["Items"].only()["Id"].str();
    let detail = format!("/ScheduledTasks/{TASK}");
    let task = client.get(&detail);
    assert_eq!(
        task.pick(&["Name", "Key", "Category", "Triggers"]),
        json!({"Name": "Generate Trickplay Images", "Key": "RefreshTrickplayImages", "Category": "Library",
            "Triggers": [{"Type": "DailyTrigger", "TimeOfDayTicks": 108000000000_i64}]})
    );

    // Libraries leave extraction off by default, so the task draws nothing.
    save(&client, json!({"Interval": 2500, "TileWidth": 3, "TileHeight": 2, "WidthResolutions": [320]}));
    run_task();
    assert_eq!(stored(), []);

    // An enabled library gets every sheet of every configured width, drawn from all frames.
    extraction(true, false);
    client.refresh();
    assert_eq!(stored(), []);
    let folders = client.get("/Library/VirtualFolders");
    let options = json!({"EnableTrickplayImageExtraction":true,"ExtractTrickplayImagesDuringLibraryScan":true});
    let body = json!({"Id": folders.sole("CollectionType", "movies")["ItemId"], "LibraryOptions": options});
    client.post("/Library/VirtualFolders/LibraryOptions", body, 204);
    client.refresh();
    assert!(!stored().is_empty());
    run_task();
    let (size, mtime, time) = (read(&path).len() as i64, mtime_ns(&path), modified(&path));
    let base = format!("/Videos/{item}/Trickplay/320/");
    let sheets = [0, 1].map(|index| sheet(&format!("{base}{index}.jpg")));
    let expected = |index: usize| Sheet {
        layout: "320x180 3x2 2500ms 22500ms q4 all".into(),
        index: index as i64,
        size,
        mtime,
        data: sheets[index].clone(),
    };
    assert!(stored() == [0, 1].map(expected));
    inspect(&sheets[0], (320, 180), (3, 2), &[RED, RED, LIME, LIME, BLUE, BLUE]);
    inspect(&sheets[1], (320, 180), (3, 2), &[WHITE, WHITE, YELLOW]);

    // Jellyfin 12.4 stores sheets as Movie.trickplay/<width> - <columns>x<rows>/<index>.jpg.
    // Reverse the two JPEGs so serving the imported bytes cannot pass by drawing on demand.
    database().execute("DELETE FROM trickplay_sheets", []).unwrap();
    let reversed = [sheets[1].clone(), sheets[0].clone()];
    let grid = mkdir(path.with_extension("trickplay").join("320 - 3x2"));
    let [first, last] = ["0.jpg", "1.jpg"].map(|name| grid.join(name));
    write(&first, &reversed[0]);
    write(&last, &reversed[1]);
    extraction(false, false);
    migrate();
    assert_eq!(stored(), []);
    let films = path.parent().unwrap().to_str().unwrap();
    let folder = query([("name", "Imported"), ("collectionType", "movies"), ("paths", films)]);
    let options = json!({"LibraryOptions": {"EnableTrickplayImageExtraction": true, "Enabled": true}});
    client.post(format!("/Library/VirtualFolders?{folder}"), options, 204);
    migrate();
    assert!(pictures() == reversed);
    run_task();
    assert!(pictures() == reversed);
    client.call("DELETE", "/Library/VirtualFolders?name=Imported", 204);
    run_task();
    assert_eq!(stored(), []);
    extraction(true, true);
    migrate();
    assert_eq!(stored(), []);
    extraction(true, false);

    // A stale image, broken JPEG, link, wrong size and incompatible sheet count are rejected.
    let rejected = |what: &str| {
        migrate();
        assert!(stored().is_empty(), "{what}");
    };
    set_modified(&first, time - std::time::Duration::from_nanos(1));
    rejected("stale");
    write(&first, b"\xff\xd8invalid\xff\xd9");
    rejected("broken");
    let outside = directory.join("outside.jpg");
    write(&outside, &sheets[1]);
    remove(&first);
    symlink(&outside, &first);
    rejected("link");
    remove(&first);
    make("-f lavfi -i color=black:s=96x54 -frames:v 1 -threads 1 -f mjpeg", &first);
    rejected("size");
    write(&first, &sheets[1]);
    let extra = grid.join("2.jpg");
    write(&extra, &sheets[0]);
    rejected("count");
    remove(&extra);
    migrate();
    assert!(pictures() == reversed);
    assert!([0, 1].map(|index| sheet(&format!("{base}{index}.jpg"))) == reversed);
    assert!([read(&first), read(&last)] == reversed);
    write(&first, &sheets[0]);
    migrate();
    assert!(pictures() == reversed, "an import must not replace stored sheets");
    // Previews come from the stored sheets, and a later run keeps them rather than redraw.
    database().execute("UPDATE trickplay_sheets SET data=? WHERE idx=0", [&sheets[1]]).unwrap();
    assert!(sheet(&format!("{base}0.jpg")) == sheets[1]);
    run_task();
    assert!(pictures()[0] == sheets[1]);

    // A changed file invalidates its stored sheets. Previews are drawn again on demand until
    // the next run replaces them.
    set_modified(&path, time + secs(1));
    assert!(sheet(&format!("{base}0.jpg")) == sheets[0]);
    run_task();
    assert!(pictures() == sheets);
    assert!(stored().iter().all(|sheet| sheet.mtime == mtime + 1_000_000_000));

    // Cancelling stops the drawing and keeps the finished sheets. The next run draws only the
    // rest and drops the sheets of the old options.
    save(&client, json!({"Interval": 1000, "TileWidth": 1, "TileHeight": 1, "WidthResolutions": [320, 480]}));
    let layouts = ["320x180", "480x270"].map(|size| format!("{size} 1x1 1000ms 22500ms q4 all"));
    let drawn = || stored().into_iter().filter(|sheet| layouts.contains(&sheet.layout)).collect::<Vec<_>>();
    let result = |task: &Json| task.get("LastExecutionResult").cloned().unwrap_or_default();
    let previous = result(&client.get(&detail));
    let running = format!("/ScheduledTasks/Running/{TASK}");
    client.call("POST", &running, 204);
    let deadline = Instant::now() + secs(30);
    // Poll fast, because the task must still have sheets to draw when it is cancelled.
    while !drawn().iter().any(|sheet| sheet.layout == layouts[0]) && Instant::now() < deadline {
        pause(5);
    }
    client.call("DELETE", &running, 204);
    let task = wait_for(secs(60), "the cancelled task", || {
        let task = client.get(&detail);
        (task["State"] == "Idle" && result(&task).truthy() && result(&task) != previous).then_some(task)
    });
    assert_eq!(task["LastExecutionResult"]["Status"], "Cancelled");
    // A killed process can take a moment to end on a busy machine.
    wait_until(secs(5), "the encoders to end", || encoders(server.pid()).iter().all(|state| *state == 'Z'));
    let partial = drawn();
    assert!((1..46).contains(&partial.len()), "{}", partial.len());
    assert!(partial.iter().all(|sheet| is_jpeg(&sheet.data)));
    let query = "UPDATE trickplay_sheets SET data=? WHERE layout=? AND idx=?";
    database().execute(query, (&sheets[1], &partial[0].layout, partial[0].index)).unwrap();
    run_task();
    let complete = stored();
    let every = layouts.iter().flat_map(|layout| (0..23).map(move |index| (layout, index)));
    assert!(complete.iter().map(|sheet| (&sheet.layout, sheet.index)).eq(every));
    assert!(complete[0].data == sheets[1]);
    inspect(&sheet(&format!("/Videos/{item}/Trickplay/480/5.jpg")), (480, 270), (1, 1), &[LIME]);

    // Turning extraction off removes the stored sheets, as Jellyfin deletes the trickplay data.
    extraction(false, false);
    run_task();
    assert_eq!(stored(), []);
    inspect(&sheet(&format!("{base}0.jpg")), (320, 180), (1, 1), &[RED]);
}
