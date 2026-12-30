//! Server identity and settings, the setup wizard and the dashboard's forms, across restarts.

use std::path::Path;

use crate::harness::*;
use crate::json;
use crate::suites::packages::official_repository;

const SYSTEM: &str = "/System/Configuration";
const ENCODING: &str = "/System/Configuration/encoding";
const NETWORK: &str = "/System/Configuration/network";
const STARTUP: &str = "/Startup/Configuration";
const PUBLIC: &str = "/System/Info/Public";
const AVAILABLE: &str = "/Libraries/AvailableOptions";

/// The settings of a new server, apart from those the setup wizard asks for.
fn defaults() -> Json {
    let settings = json!({"CacheSize": 0, "AllowClientLogUpload": true, "LibraryUpdateDuration": 30,
        "ActivityLogRetentionDays": 30, "MinResumePct": 5, "MaxResumePct": 90, "MinResumeDurationSeconds": 300,
        "MinAudiobookResume": 5, "MaxAudiobookResume": 5, "EnableMetrics": false, "MetadataPath": "",
        "CodecsUsed": [], "ContentTypes": [], "PathSubstitutions": [], "InactiveSessionThreshold": 0,
        "CorsHosts": [], "LibraryScanFanoutConcurrency": 0, "ParallelImageEncodingLimit": 0,
        "LibraryMetadataRefreshConcurrency": 0, "SortRemoveWords": ["the", "a", "an"],
        "EnableLegacyAuthorization": true,
        "CastReceiverApplications": [{"Id": "F007D354", "Name": "Stable"}, {"Id": "6F511C87", "Name": "Unstable"}]});
    // Jellyfin 12.4's system.xml defaults for the settings the dashboard can change.
    let dashboard = json!({"DisplaySpecialsWithinSeasons": true, "EnableExternalContentInSuggestions": true,
        "EnableFolderView": false, "EnableGroupingMoviesIntoCollections": false,
        "EnableGroupingShowsIntoCollections": false, "RemoteClientBitrateLimit": 0,
        "EnableSlowResponseWarning": true, "SlowResponseThresholdMs": 500, "DummyChapterDuration": 0,
        "ChapterImageResolution": "MatchSource", "LogFileRetentionDays": 3,
        "TrickplayOptions": {"EnableHwAcceleration": false, "EnableHwEncoding": false,
            "EnableKeyFrameOnlyExtraction": false, "ScanBehavior": "NonBlocking", "ProcessPriority": "BelowNormal",
            "Interval": 10000, "WidthResolutions": [320], "TileWidth": 10, "TileHeight": 10, "Qscale": 4,
            "JpegQuality": 90, "ProcessThreads": 1}});
    let kinds = ["Book", "Movie", "MusicVideo", "Series", "MusicAlbum", "MusicArtist", "BoxSet", "Season", "Episode"];
    let metadata = kinds.map(|kind| {
        let (fetchers, images) = match kind {
            "MusicVideo" => (json!(["The Open Movie Database"]), json!(["The Open Movie Database"])),
            "MusicAlbum" | "MusicArtist" => (json!(["TheAudioDB"]), json!([])),
            _ => (json!([]), json!([])),
        };
        json!({"ItemType": kind, "DisabledMetadataSavers": [], "LocalMetadataReaderOrder": [],
            "MetadataFetcherOrder": [], "DisabledMetadataFetchers": fetchers, "ImageFetcherOrder": [],
            "DisabledImageFetchers": images})
    });
    // Settings Jelly does not change. Saving a complete form back must still work.
    let fixed = json!({"EnableNormalizedItemByNameIds": true, "EnableCaseSensitiveItemIds": true,
        "IsPortAuthorized": true, "DisableLiveTvChannelUserDataName": true, "SkipDeserializationForBasicTypes": true,
        "SaveMetadataHidden": false, "LibraryMonitorDelay": 60, "ImageSavingConvention": "Legacy",
        "ImageExtractionTimeoutMs": 0, "PluginRepositories": official_repository(), "SortReplaceCharacters": [".", "+", "%"],
        "SortRemoveCharacters": [",", "&", "-", "{", "}", "'"], "MetadataOptions": metadata});
    settings.merged(dashboard).merged(fixed)
}

fn port(server: &Server) -> u16 {
    server.address.rsplit_once(':').unwrap().1.parse().unwrap()
}

fn wizard_completed(server: &Server) -> bool {
    server.anonymous().get(PUBLIC)["StartupWizardCompleted"].truthy()
}

fn network(server: &Server, admin: &Client) {
    admin.post("/Startup/RemoteAccess", json!({"EnableRemoteAccess": false}), 204);
    let form = admin.get(NETWORK);
    assert!(form["EnableRemoteAccess"] == false && form["EnableIPv4"].truthy() && !form["EnableHttps"].truthy());
    assert!(!form["EnableUPnP"].truthy() && !form["EnablePublishedServerUriByRequest"].truthy());
    assert!(form["VirtualInterfaceNames"] == ["veth"] && !form["IgnoreVirtualInterfaces"].truthy());
    assert_eq!(form["LocalNetworkAddresses"], ["127.0.0.1"]);
    assert_eq!(form["InternalHttpPort"], port(server));
    let remote = form.with("EnableRemoteAccess", true);
    for change in [
        json!({"EnableHttps": true}),
        json!({"BaseUrl": "/../other"}),
        json!({"InternalHttpPort": 0}),
        json!({"UnknownPort": 1234}),
        json!({"IgnoreVirtualInterfaces": true}),
        json!({"VirtualInterfaceNames": []}),
    ] {
        admin.post(NETWORK, remote.merged(change), 400);
    }
    assert_eq!(admin.get(NETWORK), form);
    admin.post(NETWORK, remote, 204);
    assert!(admin.get(NETWORK)["EnableRemoteAccess"].truthy());
}

fn proxies(admin: &Client, password: &str) {
    let endpoint = |chain| admin.request("GET", "/System/Endpoint").header("X-Forwarded-For", chain);
    assert_eq!(endpoint("192.0.2.1").expect(200).json()["IsLocal"], true);
    let form = admin.get(NETWORK).merged(json!({
        "KnownProxies": ["127.0.0.1", "10.0.0.0/24"],
        "LocalNetworkSubnets": ["192.0.2.0/24"],
        "RemoteIPFilter": ["2001:db8::/32"],
    }));
    admin.post(NETWORK, form.with("KnownProxies", ["bad-address"]), 400);
    admin.post(NETWORK, form.with("RemoteIPFilter", ["10.0.0.0/33"]), 400);
    admin.post(NETWORK, form.with("EnableRemoteAccess", false), 204);
    endpoint("2001:db8::1").expect(403);
    assert_eq!(endpoint("192.0.2.1").expect(200).json(), json!({"IsLocal": false, "IsInNetwork": true}));
    admin.post(NETWORK, &form, 204);
    endpoint("192.0.2.1, 10.1.0.1").expect(403);
    assert_eq!(endpoint("2001:db8::1, 10.0.0.2").expect(200).json()["IsInNetwork"], false);
    admin.post(NETWORK, form.with("IsRemoteIPFilterBlacklist", true), 204);
    endpoint("2001:db8::1").expect(403);
    let session = admin
        .anonymous()
        .request("POST", "/Users/AuthenticateByName")
        .header("X-Forwarded-For", "198.51.100.2, 10.0.0.2")
        .json(json!({"Username": "viewer", "Pw": password}))
        .expect(200)
        .json();
    assert_eq!(session["SessionInfo"]["RemoteEndPoint"], "198.51.100.2");
}

/// Changes the encoding options and returns them.
fn encoding(admin: &Client) -> Json {
    let options = admin.get(ENCODING);
    assert!(options["H264Crf"] == 23 && options["HardwareAccelerationType"] == "none");
    let saved = options
        .merged(json!({"EncoderPreset": "fast", "H264Crf": 19, "EncodingThreadCount": 2, "MaxMuxingQueueSize": 1024}));
    admin.post(ENCODING, saved.with("H264Crf", "19"), 204);
    for invalid in [
        json!({"EncoderPreset": "unknown"}),
        json!({"H264Crf": 52}),
        json!({"EncodingThreadCount": -2}),
        json!({"MaxMuxingQueueSize": 0}),
        json!({"HardwareAccelerationType": "vaapi"}),
    ] {
        admin.post(ENCODING, invalid, 400);
    }
    assert_eq!(admin.get(ENCODING), saved);
    saved
}

/// The general page: partial saves, whole forms, repositories and refused values.
fn general(server: &Server, admin: &Client, directory: &Path, defaults: &Json) {
    let save = |changes: Json, status| admin.post(SYSTEM, changes, status);
    let form = admin.get(SYSTEM);
    let repositories = json!([{"Name": "Local", "Url": "local://plugins.json", "Enabled": true}]);
    let with_repositories = form.with("PluginRepositories", &repositories);
    save(with_repositories.clone(), 204);
    assert_eq!(admin.get(SYSTEM), with_repositories);
    assert_eq!(admin.get("/Repositories"), repositories);
    save(form.with("PluginRepositories", json!([{"Url": 1}])), 400);
    save(form, 204);
    assert_eq!(admin.get("/Repositories"), official_repository());
    save(json!({"ServerName": "Sala"}), 204);
    let info = admin.get("/System/Info");
    assert_eq!(info["CastReceiverApplications"], defaults["CastReceiverApplications"]);
    save(json!({"CastReceiverApplications": []}), 400);
    assert!(info["ServerName"] == "Sala" && info["WebSocketPortNumber"] == port(server));
    let data = directory.canonicalize().unwrap();
    assert!(info["ProgramDataPath"] == data.to_str().unwrap() && info["TranscodingTempPath"] == "");
    assert!(!server.anonymous().get(PUBLIC).has("ProgramDataPath"));
    save(json!({"AllowClientLogUpload": false}), 204);
    admin.request("POST", "/ClientLog/Document").header("Content-Type", "text/plain").body("disabled").expect(403);
    save(json!({"AllowClientLogUpload": true}), 204);
    save(json!({"LibraryUpdateDuration": -1}), 400);
    save(json!({"ServerName": " "}), 400);
    // Jellyfin 12.4 ignores fields it does not know.
    save(json!({"Unsupported": true}), 204);
    save(json!({"ActivityLogRetentionDays": -1}), 400);
    // The dashboard's general page saves the whole configuration it was shown plus its form.
    let shown = admin.get(SYSTEM);
    assert_eq!(shown["QuickConnectAvailable"], false);
    let form = shown.merged(json!({"ServerName": "Form", "CachePath": "", "MetadataPath": "",
        "LibraryScanFanoutConcurrency": 0, "ParallelImageEncodingLimit": 0}));
    save(form.clone(), 204);
    assert_eq!(admin.get(SYSTEM), shown.with("ServerName", "Form"));
    for unsupported in [
        json!({"CacheSize": 800}),
        json!({"QuickConnectAvailable": "true"}),
        json!({"CachePath": "/tmp"}),
        json!({"ParallelImageEncodingLimit": 2}),
        json!({"EnableMetrics": true}),
        json!({"CorsHosts": ["*"]}),
        json!({"SortRemoveWords": []}),
    ] {
        save(form.with("ServerName", "Rejected").merged(unsupported), 400);
    }
    assert_eq!(admin.get(SYSTEM), shown.with("ServerName", "Form"));
    save(json!({"ServerName": "Sala"}), 204);
    save(json!({"ActivityLogRetentionDays": 14}), 204);
    assert_eq!(admin.get(SYSTEM)["ActivityLogRetentionDays"], 14);
    save(json!({"ActivityLogRetentionDays": null}), 204);
}

/// Saves every dashboard page once and returns the resulting configuration.
fn dashboard(admin: &Client, defaults: &Json) -> Json {
    // Each 12.4 dashboard page reads the whole configuration, edits its fields and saves it all back.
    let edit = |edits: Json| {
        let page = admin.get(SYSTEM).merged(edits);
        admin.post(SYSTEM, &page, 204);
        assert_eq!(admin.get(SYSTEM), page);
        page
    };
    edit(json!({"EnableFolderView": true, "DisplaySpecialsWithinSeasons": false,
        "EnableGroupingMoviesIntoCollections": true, "EnableGroupingShowsIntoCollections": true,
        "EnableExternalContentInSuggestions": false}));
    edit(json!({"EnableSlowResponseWarning": false, "SlowResponseThresholdMs": 1500}));
    edit(json!({"PreferredMetadataLanguage": "fr", "MetadataCountryCode": "FR", "DummyChapterDuration": 300,
        "ChapterImageResolution": "P720"}));
    edit(json!({"RemoteClientBitrateLimit": 2147250000}));
    let trickplay = defaults["TrickplayOptions"].merged(json!({"EnableKeyFrameOnlyExtraction": true,
        "ScanBehavior": "Blocking", "ProcessPriority": "Idle", "Interval": 5000, "WidthResolutions": [320, 640],
        "TileWidth": 4, "TileHeight": 4, "Qscale": 8, "JpegQuality": 80, "ProcessThreads": 0}));
    let edited = edit(json!({"TrickplayOptions": trickplay, "LogFileRetentionDays": 7}));
    // A partial object keeps the other saved trickplay fields.
    admin.post(SYSTEM, json!({"TrickplayOptions": {"Qscale": 6}}), 204);
    assert_eq!(admin.get(SYSTEM)["TrickplayOptions"], trickplay.with("Qscale", 6));
    admin.post(SYSTEM, json!({"TrickplayOptions": trickplay}), 204);
    let refused = [
        json!({"EnableFolderView": "true"}),
        json!({"DisplaySpecialsWithinSeasons": null}),
        json!({"EnableExternalContentInSuggestions": 1}),
        json!({"EnableSlowResponseWarning": null}),
        json!({"RemoteClientBitrateLimit": -1}),
        json!({"RemoteClientBitrateLimit": 1_i64 << 31}),
        json!({"RemoteClientBitrateLimit": 1.5}),
        json!({"SlowResponseThresholdMs": -1}),
        json!({"SlowResponseThresholdMs": "long"}),
        json!({"DummyChapterDuration": 1_i64 << 31}),
        json!({"ChapterImageResolution": "P4320"}),
        json!({"ChapterImageResolution": null}),
        json!({"LogFileRetentionDays": -1}),
        json!({"LogFileRetentionDays": null}),
        json!({"TrickplayOptions": null}),
        json!({"TrickplayOptions": []}),
    ];
    // The trickplay form sends [0] for an empty width list. Jelly has no hardware trickplay path.
    let refused_trickplay = [
        json!({"Interval": 0}),
        json!({"WidthResolutions": []}),
        json!({"WidthResolutions": [0]}),
        json!({"WidthResolutions": "320"}),
        json!({"TileWidth": 0}),
        json!({"TileHeight": -1}),
        json!({"Qscale": 1}),
        json!({"Qscale": 32}),
        json!({"JpegQuality": 0}),
        json!({"JpegQuality": 101}),
        json!({"ProcessThreads": -1}),
        json!({"ScanBehavior": "Later"}),
        json!({"ProcessPriority": "Low"}),
        json!({"EnableHwAcceleration": true}),
        json!({"EnableHwEncoding": true}),
        json!({"EnableKeyFrameOnlyExtraction": null}),
    ]
    .map(|change| json!({"TrickplayOptions": trickplay.merged(change)}));
    for invalid in refused.into_iter().chain(refused_trickplay) {
        admin.post(SYSTEM, edited.with("ServerName", "Rejected").merged(invalid), 400);
    }
    assert_eq!(admin.get(SYSTEM), edited);
    edited
}

/// The choices the library dialog offers for each content type.
fn library_options(admin: &Client) {
    let options = admin.get(AVAILABLE);
    let types = |options: &Json| Json::from(options["TypeOptions"].col("Type"));
    let mixed = ["Series", "Season", "Episode", "Movie"];
    assert_eq!(types(&options), mixed);
    assert!(options["MediaSegmentProviders"] == json!([]) && options["MetadataSavers"] == json!([]));
    assert_eq!(options["MetadataReaders"], json!([{"Name": "Nfo", "DefaultEnabled": true}]));
    let [series, season, episode, movie] = options["TypeOptions"].arr().as_slice() else {
        panic!("expected four types, got {options}")
    };
    for title in [movie, series] {
        assert_eq!(title["SupportedImageTypes"], ["Primary", "Backdrop", "Logo", "Thumb"]);
    }
    for title in [season, episode] {
        assert_eq!(title["SupportedImageTypes"], ["Primary"]);
    }
    assert_eq!(
        episode["DefaultImageOptions"],
        json!([{"Type": "Backdrop", "Limit": 0, "MinWidth": 1280}, {"Type": "Primary", "Limit": 1, "MinWidth": 0}])
    );
    assert_eq!(movie["DefaultImageOptions"][0], json!({"Type": "Backdrop", "Limit": 1, "MinWidth": 1280}));
    assert!(!movie["MetadataFetchers"].truthy(), "this server has no provider credentials");
    for (label, kinds) in [
        ("unknown", &mixed[..]),
        ("folders", &mixed),
        ("tvshows", &mixed[..3]),
        ("MOVIES", &["Movie"]),
        ("music", &["MusicArtist", "MusicAlbum", "Audio", "MusicVideo"]),
        ("musicvideos", &["MusicVideo"]),
        ("photos", &["Video", "Photo"]),
        ("books", &["Book", "AudioBook"]),
        ("homevideos", &["Video", "Photo"]),
        ("playlists", &["Playlist"]),
        ("boxsets", &["BoxSet"]),
    ] {
        let result = admin.get(format!("{AVAILABLE}?libraryContentType={label}&isNewLibrary=True"));
        assert_eq!(types(&result), *kinds, "{label}");
        if ["books", "playlists", "boxsets"].contains(&label) {
            assert_eq!(result["MetadataReaders"], json!([]), "{label}");
        }
    }
    for query in ["LibraryContentType=movies&IsNewLibrary=False", "LIBRARYCONTENTTYPE=%20movies%20&ISNEWLIBRARY=false"]
    {
        assert_eq!(admin.get(format!("{AVAILABLE}?{query}"))["TypeOptions"], [movie]);
    }
    for (value, message) in [("bogus", "The value 'bogus' is not valid."), ("", "The value '' is invalid.")] {
        let error = admin.call("GET", format!("{AVAILABLE}?isNewLibrary={value}"), 400).json();
        assert_eq!(error["errors"], json!({"isNewLibrary": [message]}));
    }
    assert_eq!(
        admin.get(format!("{SYSTEM}/MetadataOptions/Default")),
        json!({"LocalMetadataReaderOrder": [], "MetadataFetcherOrder": [], "ImageFetcherOrder": [],
            "DisabledMetadataSavers": [], "DisabledMetadataFetchers": [], "DisabledImageFetchers": []})
    );
}

/// The browser wizard has no token until setup creates the first managed administrator.
fn browser_wizard(directory: &Path, password: &str) {
    mkdir(directory.join("media"));
    let launch = Launch::new(directory, password).admin().set("JFRS_SETUP", "1");
    let server = launch.start();
    let guest = server.anonymous();
    let origin = format!("http://{}", server.address);
    guest.call("GET", SYSTEM, 401);
    guest.call("GET", "/Library/VirtualFolders", 401);
    for (name, value) in
        [("Origin", "https://other.invalid"), ("Host", "other.invalid"), ("X-Forwarded-For", "127.0.0.1")]
    {
        guest.request("GET", STARTUP).header(name, value).expect(401);
    }
    server.client("invalid").call("GET", STARTUP, 401);
    // Fields outside the form are ignored, so the wizard stays open.
    guest.post(STARTUP, json!({"IsStartupWizardCompleted": true}), 204);
    for catalog in ["Options", "Countries", "Cultures"] {
        assert!(guest.get(format!("/Localization/{catalog}")).truthy());
    }
    let form = guest.get(STARTUP);
    let mut keys: Vec<_> = form.obj().keys().collect();
    keys.sort();
    assert_eq!(keys, ["MetadataCountryCode", "PreferredMetadataLanguage", "ServerName", "UICulture"]);
    let from_origin = |path: &str| guest.request("POST", path).header("Origin", &origin);
    from_origin(STARTUP).json(form.with("ServerName", "Wizard")).expect(204);
    assert_eq!(guest.get("/Startup/User"), json!({"Name": "viewer"}));
    let managed = secret();
    let account = json!({"Name": "Owner", "Password": managed});
    from_origin("/Startup/User").json(&account).expect(204);
    guest.post("/Startup/User", &account, 409);
    guest.post("/Startup/RemoteAccess", json!({"EnableRemoteAccess": false}), 204);
    from_origin("/Startup/Complete").expect(204);
    assert!(wizard_completed(&server));
    for path in [STARTUP, "/Startup/User", "/Localization/Options"] {
        guest.call("GET", path, 401);
    }
    guest.post("/Startup/User", &account, 401);
    let owner = server.login("Owner", &managed);
    assert!(owner.get("/Users/Me")["Policy"]["IsAdministrator"].truthy());
    owner.post(SYSTEM, json!({"IsStartupWizardCompleted": false}), 204);
    guest.call("GET", STARTUP, 401);
    server.stop();

    // A restart with the opt-in flags must not reopen anonymous access to an existing database.
    let server = launch.start();
    let guest = server.anonymous();
    assert!(!wizard_completed(&server));
    guest.call("GET", STARTUP, 401);
    guest.post("/Startup/User", account, 401);
    server.login("viewer", password).call("POST", "/Startup/Complete", 204);
}

pub fn run(directory: &Path) {
    mkdir(directory.join("media"));
    let password = secret();
    let defaults = defaults();
    let ordinary = Launch::new(directory, &password);
    let managed = ordinary.clone().admin();

    let server = managed.clone().set("JFRS_SETUP", "1").start();
    let guest = server.anonymous();
    let admin = server.login("viewer", &password);
    assert!(!wizard_completed(&server));
    for path in ["/Startup/FirstUser", "/Startup/User"] {
        assert_eq!(admin.get(path), json!({"Name": "viewer"}));
    }
    let operator_password = secret();
    admin.post("/Startup/User", json!({"Name": "Operator", "Password": operator_password}), 204);
    assert_eq!(admin.get("/Startup/User"), json!({"Name": "Operator"}));
    let operator = server.login("Operator", &operator_password);
    assert!(operator.get("/Users/Me")["Policy"]["IsAdministrator"].truthy());
    network(&server, &admin);
    proxies(&admin, &password);
    let initial = admin.get(STARTUP);
    assert_eq!(initial["ServerName"], "Jelly");
    assert!(defaults.obj().keys().all(|key| !initial.has(key)), "{initial}");
    let saved_encoding = encoding(&admin);
    let initial = initial.merged(json!({"ServerName": "Casa", "UICulture": "es-ES",
        "PreferredMetadataLanguage": "es", "MetadataCountryCode": "ES"}));
    admin.post(STARTUP, &initial, 204);
    assert_eq!(admin.get(STARTUP), initial);
    assert_eq!(guest.get(PUBLIC)["ServerName"], "Casa");
    admin.call("POST", "/Startup/Complete", 204);
    assert!(wizard_completed(&server));
    let completed = json!({"IsStartupWizardCompleted": true, "QuickConnectAvailable": false});
    assert_eq!(admin.get(SYSTEM), initial.merged(completed).merged(&defaults));
    general(&server, &admin, directory, &defaults);
    let edited = dashboard(&admin, &defaults);
    library_options(&admin);

    // Strict authorization takes effect immediately and survives a restart.
    admin.post(SYSTEM, json!({"EnableLegacyAuthorization": false}), 204);
    admin.call("GET", "/Users/Me", 401);
    let standard = format!(r#"MediaBrowser Token="{}""#, admin.token());
    guest.request("GET", "/Users/Me").header("Authorization", standard).expect(200);
    server.stop();

    let server = managed.start();
    let guest = server.anonymous();
    let admin = server.login("viewer", &password);
    let standard = format!(r#"MediaBrowser Token="{}""#, admin.token());
    let strict = |method: &str| guest.request(method, SYSTEM).header("Authorization", &standard);
    assert_eq!(strict("GET").expect(200).json()["EnableLegacyAuthorization"], false);
    for (name, value) in
        [("X-Emby-Token", admin.token()), ("X-MediaBrowser-Token", admin.token()), ("X-Emby-Authorization", &standard)]
    {
        guest.request("GET", "/Users/Me").header(name, value).expect(401);
    }
    strict("POST").json(json!({"EnableLegacyAuthorization": true})).expect(204);
    let network = admin.get(NETWORK);
    assert_eq!(network["KnownProxies"], ["127.0.0.1", "10.0.0.0/24"]);
    assert_eq!(network["LocalNetworkSubnets"], ["192.0.2.0/24"]);
    assert_eq!(network["RemoteIPFilter"], ["2001:db8::/32"]);
    admin.request("GET", PUBLIC).header("X-Forwarded-For", "2001:db8::2").expect(403);
    // Every dashboard edit survives the restart.
    assert_eq!(admin.get(SYSTEM), edited);
    assert_eq!(admin.get(ENCODING), saved_encoding);
    server.stop();

    let server = ordinary.set("JFRS_SETUP", "1").start();
    let reader = server.login("viewer", &password);
    assert!(wizard_completed(&server));
    for path in [NETWORK, SYSTEM, ENCODING] {
        let refused = reader.call("GET", path, 403);
        assert_eq!(refused.header("X-Content-Type-Options"), Some("nosniff"));
    }
    reader.post(ENCODING, json!({"H264Crf": 25}), 403);
    let info = reader.get("/System/Info");
    for private in [
        "ProgramDataPath",
        "InternalMetadataPath",
        "ItemsByNamePath",
        "LogPath",
        "CachePath",
        "WebPath",
        "TranscodingTempPath",
    ] {
        assert!(!info.has(private), "{private}");
    }
    reader.call("GET", STARTUP, 403);
    reader.post(SYSTEM, initial, 403);
    reader.call("POST", "/Startup/Complete", 403);
    server.stop();

    // The NFO saver is offered only when the operator permits media writes, with Jellyfin
    // 12.4's defaults: on for an existing library, off for a new one.
    let server = managed.set("JFRS_NFO_SAVER", "1").start();
    let admin = server.login("viewer", &password);
    for (label, offered) in [
        ("", true),
        ("movies", true),
        ("tvshows", true),
        ("mixed", true),
        ("music", true),
        ("books", false),
        ("playlists", false),
        ("boxsets", false),
        ("homevideos", false),
    ] {
        let savers = |enabled: bool| match offered {
            true => json!([{"Name": "Nfo", "DefaultEnabled": enabled}]),
            false => json!([]),
        };
        let path = format!("{AVAILABLE}?libraryContentType={label}");
        assert_eq!(admin.get(&path)["MetadataSavers"], savers(true), "{label}");
        assert_eq!(admin.get(path + "&isNewLibrary=true")["MetadataSavers"], savers(false), "{label}");
    }
    server.stop();

    browser_wizard(&directory.join("wizard"), &password);
    https(&directory.join("https"), &password);
}

fn https(directory: &Path, password: &str) {
    use std::process::Command;
    mkdir(directory.join("media"));
    let openssl = |args: &str| {
        let mut command = Command::new("openssl");
        command.current_dir(directory).args(args.split_whitespace());
        command
    };
    crate::harness::run(&mut openssl(
        "req -x509 -newkey rsa:2048 -nodes -keyout key.pem -out cert.pem -days 1 -subj /CN=localhost",
    ));
    crate::harness::run(&mut openssl(
        "pkcs12 -export -inkey key.pem -in cert.pem -out server.pfx -passout pass:temporary",
    ));
    let launch = Launch::new(directory, password).admin();
    let server = launch.start();
    let admin = server.login("viewer", password);
    admin.post(NETWORK, json!({"CertificatePath":null,"CertificatePassword":null}), 204);
    let tls = free_port();
    let path = std::path::absolute(directory.join("server.pfx")).unwrap();
    let form = admin.get(NETWORK).merged(json!({
        "EnableHttps": true, "RequireHttps": true, "InternalHttpsPort": tls, "PublicHttpsPort": tls,
        "CertificatePath": path.to_str().unwrap(), "CertificatePassword": "temporary"
    }));
    admin.post(NETWORK, form, 204);
    let saved = admin.get(NETWORK);
    assert_eq!(saved["CertificatePassword"], "");
    admin.post(NETWORK, saved.merged(json!({"CertificatePassword":null})), 204);
    server.stop();

    let server = launch.start();
    let response = server.anonymous().call("GET", "/System/Info/Public?x=1", 307);
    let expected = format!("https://127.0.0.1:{tls}/System/Info/Public?x=1");
    assert_eq!(response.header("Location"), Some(expected.as_str()));
    let reply = output(
        &mut openssl(&format!(
            "s_client -quiet -ignore_unexpected_eof -verify_return_error -CAfile cert.pem -connect 127.0.0.1:{tls}"
        )),
        b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert!(reply.starts_with(b"HTTP/1.1 200") && reply.ends_with(b"Healthy"));
    server.stop();

    write(path, "not a certificate");
    let server = launch.start();
    assert_eq!(server.anonymous().get(PUBLIC)["ServerName"], "Jelly");
}
