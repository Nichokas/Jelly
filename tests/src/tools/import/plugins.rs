use super::*;

pub(super) fn provision(data: &Path, owner: &Device) {
    let plugins = data.join("plugins");
    mkdir(plugins.join("Other Plugin_2_1.0.0.0"));
    let intro = mkdir(plugins.join("versions/active-intro"));
    symlink(&intro, plugins.join("Intro Skipper_12.0.8.0"));
    write(intro.join("meta.json"), r#"{"guid":"c83d86bb-a1e0-4c35-a113-e2101cf4ee6b","status":"Active"}"#);
    write(
        mkdir(plugins.join("configurations")).join("IntroSkipper.xml"),
        "<PluginConfiguration>
            <AutoDetectIntros>false</AutoDetectIntros>
            <AnalysisPercent>31</AnalysisPercent>
            <MaximumTimeSkip>2.5</MaximumTimeSkip>
            <MovieExclusions><string>Beta</string></MovieExclusions>
            <SeriesExclusions><string>Another show</string></SeriesExclusions>
            <PathExclusions><string>Extras/</string><string>TV/Show/Season 1/Show - S01E02.mkv</string></PathExclusions>
        </PluginConfiguration>",
    );
    let db = database(mkdir(data.join("data/introskipper")).join("introskipper-v2.db"));
    db.execute_batch(
        "CREATE TABLE Segments(ItemId TEXT,Type INTEGER,State INTEGER,StartTicks INTEGER,EndTicks INTEGER);
         CREATE TABLE DisabledItems(ItemId TEXT PRIMARY KEY);",
    )
    .unwrap();
    let titles = ids(owner);
    let guid = |name: &str| uuid::Uuid::parse_str(&titles[name]).unwrap().to_string().to_uppercase();
    db.execute("INSERT INTO DisabledItems VALUES(?), (?)", [guid("Show - S01E02"), guid("Show - S01E03")]).unwrap();
    db.execute(
        "INSERT INTO Segments VALUES (?1,0,0,10000000,320000000), (?1,1,0,5000000000,5900000000),
                                     (?1,0,1,350000000,400000000), (?1,2,0,420000000,540000000),
                                     (?2,0,0,10000000,320000000)",
        [guid("Show - S01E01"), guid("Show - S01E02")],
    )
    .unwrap();
}

pub(super) fn check(owner: &Device, report: &str) {
    assert!(report.contains("Other Plugin_2") && report.contains("Intro Skipper segments: 2"), "{report}");
    let config = owner.get("/Plugins/c83d86bba1e04c35a113e2101cf4ee6b/Configuration");
    assert_eq!(config["AutoDetectIntros"], false);
    assert_eq!(config["AnalysisPercent"], 31);
    assert_eq!(config["MaximumTimeSkip"], json!(2.5));
    assert_eq!(config["MovieExclusions"], json!(["Beta"]));
    assert_eq!(config["SeriesExclusions"], json!(["Another show"]));
    assert_eq!(
        config["PathExclusions"],
        json!(["Extras/", "TV/Show/Season 1/Show - S01E02.mkv", "TV/Show/Season 1/Show - S01E03.mkv"])
    );
    let id = &ids(owner)["Show - S01E01"];
    let route = format!("/MediaSegments/{id}");
    let segments = owner.get(&route);
    assert_eq!(segments.items().len(), 2);
    for (kind, start, end) in [("Intro", 10_000_000_i64, 330_000_000_i64), ("Outro", 5_000_000_000, 5_900_000_000)] {
        let segment = segments["Items"].sole("Type", kind);
        assert_eq!(segment["StartTicks"].int(), start);
        assert_eq!(segment["EndTicks"].int(), end);
    }
    let tasks = owner.get("/ScheduledTasks");
    let task = tasks.sole("Key", "IntroSkipperDetectSegmentsTask")["Id"].str();
    owner.call("POST", &format!("/ScheduledTasks/Running/{task}"));
    let result = wait_for(secs(90), "Intro Skipper analysis", || {
        let status = owner.get(&format!("/ScheduledTasks/{task}"));
        (status["State"] == "Idle" && status.get("LastExecutionResult").is_some_and(Json::truthy)).then_some(status)
    });
    assert_eq!(result["LastExecutionResult"]["Status"], "Completed", "{result}");
    assert_eq!(owner.get(&route), segments, "an empty analysis erased the imported ranges");
}
