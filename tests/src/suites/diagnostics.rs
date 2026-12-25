//! Storage, logs and the activity log: contents, filters, permissions and what they must not reveal.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;

const LOGS: &str = "/System/Logs";
const DOWNLOAD: &str = "/System/Logs/Log";
const STORAGE: &str = "/System/Info/Storage";
const ACTIVITY: &str = "/System/ActivityLog/Entries";

fn verify_folder(folder: &Json, path: &Path) {
    assert_eq!(folder["Path"], path.canonicalize().unwrap().to_str().unwrap());
    assert_eq!(folder["DeviceId"], path.metadata().unwrap().dev().to_string());
    let usage = output(Command::new("stat").args(["-f", "-c", "%b %S"]).arg(path), b"");
    let total: i64 = String::from_utf8(usage).unwrap().split_whitespace().map(|n| n.parse::<i64>().unwrap()).product();
    let (used, free) = (folder["UsedSpace"].int(), folder["FreeSpace"].int());
    assert!(0 < used && 0 <= free && used + free <= total, "{folder} {total}");
}

fn log(client: &Client, name: &str) -> Response {
    client.fetch(format!("{DOWNLOAD}?{}", query([("name", name)])))
}

/// Checks the only log, which describes this start, and returns its text.
fn startup_log(client: &Client, secrets: &[&str]) -> String {
    let logs = client.get(LOGS);
    let record = logs.only();
    let created = record["DateCreated"].str();
    let name = record["Name"].str();
    // The name carries the local date, so read the time with its own offset.
    let date = chrono::DateTime::parse_from_rfc3339(created).unwrap();
    assert_eq!(name, date.format("log_%Y%m%d.log").to_string());
    let reply = log(client, name);
    assert_eq!(reply.headers.media_type(), "text/plain");
    assert_eq!(reply.header("Cache-Control"), Some("no-store"));
    assert_eq!(log(client, "startup.log").body, reply.body);
    client.call("GET", format!("{DOWNLOAD}?name=log_00000000.log"), 404);
    assert!(record["Size"] == reply.body.len() && !reply.body.is_empty());
    assert_eq!(record["DateCreated"], record["DateModified"]);
    let text = reply.text();
    assert!(text.starts_with(created));
    reveals_nothing(text, secrets);
    reveals_nothing(text, &[client.token()]);
    text.into()
}

#[track_caller]
fn reveals_nothing(text: impl ToString, secrets: &[&str]) {
    let text = text.to_string();
    assert!(secrets.iter().all(|secret| !text.contains(secret)), "{text}");
}

fn entries(client: &Client, filters: &[(&str, &str)]) -> Json {
    client.get(format!("{ACTIVITY}?{}", query(filters.iter().copied())))
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, audio) = fixture(&media);
    let password = secret();
    let ordinary = Launch::new(directory, &password);
    let managed = ordinary.clone().admin();

    let server = ordinary.start();
    let reader = server.login("viewer", &password);
    for path in [STORAGE, ACTIVITY, LOGS, DOWNLOAD, "/System/Logs/Log?name=startup.log"] {
        server.anonymous().call("GET", path, 401);
        reader.call("GET", path, 403);
    }
    server.stop();

    let private = [password.as_str(), directory.to_str().unwrap(), "A film.mp4"];
    assert!(movie.ends_with(private[2]));
    let web = mkdir(directory.join("web assets"));
    write(web.join("index.html"), "Test");
    let server = managed.clone().set("JFRS_WEB", &web).start();
    let admin = server.login("viewer", &password);
    let info = admin.get(STORAGE);
    for key in ["ProgramDataFolder", "LogFolder", "InternalMetadataFolder", "CacheFolder", "ImageCacheFolder"] {
        verify_folder(&info[key], directory);
    }
    verify_folder(&info["WebFolder"], &web);
    assert_eq!(info["TranscodingTempFolder"], json!({"Path": ""}));
    let reply = admin.fetch("/Items?recursive=true");
    assert!(reply.header("x-response-time-ms").unwrap().parse::<f64>().unwrap() >= 0.0);
    let video = format!("/Items/{}", reply.json()["Items"].find("Type", "Movie")["Id"].str());
    assert_eq!(admin.get(&video)["Chapters"], json!([]));
    admin.post("/System/Configuration", json!({"DummyChapterDuration": 2}), 204);
    let chapters =
        [0, 1, 2].map(|i| json!({"Name": format!("Chapter {}", i + 1), "StartPositionTicks": i * 20_000_000}));
    assert_eq!(admin.get(&video)["Chapters"], chapters);
    let named = |rows: &Json| {
        let mut rows = rows.cols(&["Name", "Id"]);
        rows.sort_by_key(Json::to_string);
        rows
    };
    assert_eq!(named(&admin.get("/Library/MediaFolders")["Items"]), named(&info["Libraries"]));
    assert!(info["Libraries"].truthy());
    for library in &info["Libraries"] {
        verify_folder(library["Folders"].only(), &media);
    }
    assert!(startup_log(&admin, &private).contains("unchanged=2"));

    let entries_of = |filters: &[(&str, &str)]| entries(&admin, filters);
    let user_events = entries_of(&[("hasUserId", "true")]);
    let events = user_events.items();
    assert_eq!(user_events["TotalRecordCount"], 5);
    assert_eq!(
        Json::from(user_events["Items"].col("Type")),
        [
            "AuthenticationSucceeded",
            "SessionStarted",
            "AuthenticationSucceeded",
            "SessionStarted",
            "UserPasswordChanged"
        ]
    );
    let account = admin.get("/Users/Me")["Id"].clone();
    assert!(events.iter().all(|row| row["UserId"] == account && !row.has("Overview")));
    assert_eq!(entries_of(&[("userName", "VIE")])["Items"], *events);
    assert_eq!(entries_of(&[("shortOverview", "address")])["Items"], events[..4]);
    let page = entries_of(&[("limit", "2"), ("startIndex", "1"), ("hasUserId", "true")]);
    assert_eq!(page["Items"], events[1..3]);
    assert!(!events[4].has("ShortOverview"));
    assert_eq!(events[0]["ShortOverview"], "IP address: 127.0.0.1");
    reveals_nothing(&user_events, &[&password, admin.token(), reader.token()]);

    let of_server = ("hasUserId", "false");
    assert_eq!(entries_of(&[of_server])["TotalRecordCount"], 0);
    admin.refresh();
    let latest = entries_of(&[of_server, ("limit", "1")]);
    assert!(latest["StartIndex"] == 0 && latest["TotalRecordCount"] == 1);
    let scan = latest["Items"].only();
    assert!(scan["Type"] == "LibraryScanCompleted" && scan["Overview"].str().contains("unchanged=2"));
    assert_eq!(scan["Severity"], "Information");
    reveals_nothing(scan, &private);
    reveals_nothing(scan, &[admin.token()]);
    assert_eq!(entries_of(&[of_server, ("startIndex", "1")])["Items"], json!([]));
    assert_eq!(entries_of(&[("limit", "0")])["TotalRecordCount"], 6);
    let ascending = ("sortOrder", "Ascending");
    assert_eq!(entries_of(&[ascending]), entries_of(&[]));
    assert_eq!(entries_of(&[("sortBy", "DateCreated"), ascending]).items().last().unwrap(), scan);
    assert_eq!(entries_of(&[("sortBy", "Name"), ("sortBy", "Type"), ascending])["Items"][0], scan);
    let date = scan["Date"].str();
    let exact = [
        ("minDate", date),
        ("maxDate", date),
        ("name", "SCAN"),
        ("overview", "unchanged=2"),
        ("severity", "Information"),
        of_server,
    ];
    assert_eq!(entries_of(&exact)["Items"], [scan]);
    for filter in [
        ("severity", "Error"),
        ("username", "missing-user"),
        ("maxDate", "2000-01-01T00:00:00Z"),
        ("minDate", "2100-01-01T00:00:00Z"),
    ] {
        assert_eq!(entries_of(&[filter])["TotalRecordCount"], 0, "{filter:?}");
    }
    admin.call("GET", format!("{ACTIVITY}?minDate=invalid"), 400);

    let visitor_password = secret();
    let account = json!({"Name": "Visitor", "Password": visitor_password});
    let visitor = admin.post("/Users/New", account, 200).json();
    let device = r#"MediaBrowser Client="Activity", Device="Loopback", DeviceId="audit", Version="1""#;
    let sign_in = || {
        let guest = server.anonymous();
        let request = guest.request("POST", "/Users/AuthenticateByName").header("Authorization", device);
        let session = request.json(json!({"Username": "Visitor", "Pw": visitor_password})).expect(200).json();
        server.client(session["AccessToken"].str())
    };
    sign_in();
    let signed = sign_in();
    assert_eq!(admin.get("/Sessions?deviceId=audit").only()["RemoteEndPoint"], "127.0.0.1");
    signed.call("POST", "/Sessions/Logout", 204);
    let visits = entries_of(&[("userName", "Visitor")])["Items"].clone();
    assert_eq!(
        Json::from(visits.col("Type")),
        [
            "SessionEnded",
            "AuthenticationSucceeded",
            "SessionStarted",
            "SessionEnded",
            "AuthenticationSucceeded",
            "SessionStarted",
            "UserPasswordChanged",
            "UserCreated"
        ]
    );
    assert!(visits.iter().all(|row| row["UserId"] == visitor["Id"]));
    assert_eq!(visits[2]["Name"], "Visitor is online from Loopback");
    assert_eq!(visits[0]["Name"], "Visitor has disconnected from Loopback");
    reveals_nothing(&visits, &[&visitor_password, signed.token()]);
    admin.call("GET", DOWNLOAD, 400);
    admin.call("GET", format!("{DOWNLOAD}?name="), 400);
    let live_database = directory.join("test.db");
    for name in [
        "test.db",
        "unknown.log",
        "../startup.log",
        "..\\startup.log",
        live_database.to_str().unwrap(),
        "startup.log\0",
    ] {
        admin.call("GET", format!("{DOWNLOAD}?{}", query([("name", name)])), 404);
    }
    server.stop();

    remove(&audio);
    let server = managed.transcode().start();
    let admin = server.login("viewer", &password);
    assert!(startup_log(&admin, &private).contains("removed=1"));
    assert_eq!(entries(&admin, &[of_server])["Items"], [scan]);
    let info = admin.get(STORAGE);
    assert_eq!(info["WebFolder"]["Path"], "");
    assert_eq!(admin.get(&video)["Chapters"], chapters);
    admin.post("/System/Configuration", json!({"DummyChapterDuration": 0}), 204);
    assert_eq!(admin.get(&video)["Chapters"], json!([]));
    let system = admin.get("/System/Info");
    let path = system["TranscodingTempPath"].str();
    assert!(!path.is_empty());
    verify_folder(&info["TranscodingTempFolder"], Path::new(path));
    let payload = "Prueba de reproducción\n";
    let upload = admin.request("POST", "/ClientLog/Document").header("Content-Type", "text/plain; charset=utf-8");
    let uploaded = upload.body(payload).expect(200).json();
    let name = uploaded["FileName"].str();
    assert_eq!(admin.get(LOGS).sole("Name", name)["Size"], payload.len());
    assert_eq!(log(&admin, name).text(), payload);
}
