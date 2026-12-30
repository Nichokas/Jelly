//! Data-only dashboard plugins, and the native providers that appear as Jellyfin's bundled plugins.

use std::path::Path;

use crate::harness::media::poster;
use crate::harness::*;
use crate::json;

const PAGES: &str = "/web/ConfigurationPages";

fn page(name: &str) -> String {
    format!("/web/ConfigurationPage?name={}", quote(name))
}

fn configuration(plugin: &Json) -> String {
    format!("/Plugins/{}/Configuration", plugin["Id"].str())
}

/// Jellyfin 12.4's /Plugins entries for its bundled providers, which Jelly implements natively.
/// Jelly ships no copies of their images.
fn bundled() -> [Json; 6] {
    [
        (
            "AudioDB",
            "AudioDb",
            "Get artist and album metadata or images from AudioDB.",
            "a629c0dafac54c7e931a7174223f14c8",
        ),
        (
            "ListenBrainz Similarity Provider",
            "ListenBrainz",
            "Get similar artist recommendations from ListenBrainz Labs.",
            "a5b2e8c19d4f4a3b8c7e6f1a2b3c4d5e",
        ),
        (
            "MusicBrainz",
            "MusicBrainz",
            "Get artist and album metadata from any MusicBrainz server.",
            "8c95c4d2e50c4fb0a4f36c06ff0f9a1a",
        ),
        (
            "OMDb",
            "Omdb",
            "Get metadata for movies and other video content from OMDb.",
            "a628c0dafac54c7e9d1a7134223f14c8",
        ),
        (
            "Studio Images",
            "StudioImages",
            "Get artwork for studios from any Jellyfin-compatible repository.",
            "872a78491171458da6fb3de3d442ad30",
        ),
        (
            "TMDb",
            "Tmdb",
            "Get metadata for movies and other video content from TheMovieDb.",
            "b8715ed16c4745289ad3f72deb539cd4",
        ),
    ]
    .map(|(name, file, description, id)| {
        json!({"Name": name, "Version": "12.4.0.0", "ConfigurationFileName": format!("Jellyfin.Plugin.{file}.xml"),
            "Description": description, "Id": id, "CanUninstall": false, "HasImage": true, "Status": "Active"})
    })
}

/// Configured providers appear as Jellyfin's bundled plugins. Their settings are read-only.
fn natives(managed: &Launch, password: &str) {
    let plugins = bundled();
    let [audiodb, listenbrainz, musicbrainz, omdb, studios, tmdb] = &plugins;
    // Nothing listens here, and an empty library makes no lookups.
    let gateways = ["TMDB", "OMDB", "MUSICBRAINZ", "AUDIODB", "LISTENBRAINZ", "STUDIO_ARTWORK"];
    let launch = gateways.iter().fold(managed.clone().set("JFRS_OMDB_CAST", "1"), |launch, name| {
        launch.set(&format!("JFRS_{name}_GATEWAY"), "127.0.0.1:9")
    });
    let server = launch.start();
    let client = server.login("viewer", password);
    let get = |path: &str| client.get(path);
    assert_eq!(get("/Plugins"), plugins);
    let listed = |plugin: &Json| {
        json!({"Name": plugin["Name"], "PluginId": plugin["Id"], "DisplayName": plugin["Name"],
            "EnableInMainMenu": false})
    };
    let notice = format!("{}Notice", listenbrainz["Name"].str());
    let mut pages: Vec<_> = plugins.iter().rev().map(listed).collect();
    pages.insert(5, listed(listenbrainz).with("Name", &notice));
    assert_eq!(get(PAGES), pages);
    for value in ["false", "", "%20%20", "False"] {
        assert_eq!(get(&format!("{PAGES}?enableInMainMenu={value}")), pages, "{value:?}");
    }
    assert_eq!(get(&format!("{PAGES}?enableinmainmenu=%20True%20")), json!([]));
    assert_eq!(get(&format!("{PAGES}?enableInMainMenu=true")), json!([]));
    let invalid = client.call("GET", format!("{PAGES}?enableInMainMenu=0"), 400).json();
    assert_eq!(invalid["errors"], json!({"enableInMainMenu": ["The value '0' is not valid."]}));
    let shown = client.fetch(page(&notice));
    assert!(shown.headers.media_type() == "text/html" && shown.text().contains("MusicBrainz IDs"));
    assert_eq!(client.fetch(page(&notice.to_lowercase())).body, shown.body);

    assert_eq!(
        get(&configuration(studios)),
        json!({"RepositoryUrl": "https://raw.githubusercontent.com/jellyfin/emby-artwork/master/studios"})
    );
    let tmdb_config = get(&configuration(tmdb));
    let mut keys: Vec<_> = tmdb_config.obj().keys().collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "EnabledMissingEpisodeLibraries",
            "ExcludeTagsMovies",
            "ExcludeTagsSeries",
            "HideMissingCastMembers",
            "HideMissingCrewMembers",
            "ImportMissingEpisodes",
            "ImportSeasonName",
            "ImportSpecials",
            "ImportUnairedEpisodes",
            "IncludeAdult",
            "MaxCastMembers",
            "MaxCrewMembers",
            "MissingEpisodeRefreshIntervalDays",
            "SimilarItemsCacheDays",
            "TmdbApiKey",
            "UpcomingEpisodeGracePeriodDays"
        ]
    );
    assert_eq!(tmdb_config["TmdbApiKey"], "");
    assert!(tmdb_config["ImportSeasonName"].truthy() && tmdb_config["MaxCastMembers"] == 100);
    assert_eq!(get(&configuration(omdb)), json!({"CastAndCrew": true}));
    assert_eq!(get(&configuration(audiodb)), json!({"ReplaceAlbumName": false}));
    assert_eq!(
        get(&configuration(musicbrainz)),
        json!({"Server": "https://musicbrainz.org", "RateLimit": 1.1, "ReplaceArtistName": false})
    );
    assert_eq!(get(&configuration(listenbrainz))["SimilarItemsCacheDays"], 14);
    for plugin in &plugins {
        let (id, name) = (plugin["Id"].str(), plugin["Name"].str());
        let versioned = format!("/Plugins/{id}/{}", plugin["Version"].str());
        let path = configuration(plugin);
        let config = get(&path);
        // Saving what is in effect succeeds and changes nothing.
        client.post(&path, config.with("Unknown", 1), 204);
        assert_eq!(get(&path), config);
        // Jellyfin cannot enable or disable a bundled plugin either.
        client.call("POST", format!("{versioned}/Disable"), 404);
        client.call("POST", format!("{versioned}/Enable"), 404);
        client.call("POST", format!("/Plugins/{id}/Manifest"), 204);
        let image = client.fetch(format!("{versioned}/Image"));
        assert!(image.headers.media_type() == "image/png" && image.body.starts_with(b"\x89PNG\r\n\x1a\n"));
        let shown = client.fetch(page(name));
        let html = shown.text();
        assert!(shown.headers.media_type() == "text/html" && html.contains(id));
        assert!(html.contains("pluginConfigurationPage") && !html.contains(r#"type="submit""#));
        let lower = page(&name.to_lowercase()).replace("?name=", "?NAME=");
        assert_eq!(client.fetch(lower).body, shown.body);
        client.call("GET", page(id), 404);
    }
    client.call("GET", page(" TMDb "), 404);
    // A change Jelly would not apply is refused, and so is a missing key it would reset.
    client.post(configuration(tmdb), tmdb_config.with("IncludeAdult", true), 400);
    client.post(configuration(tmdb), tmdb_config.with("TmdbApiKey", "x"), 400);
    client.post(configuration(omdb), json!({}), 400);
    client.post(configuration(omdb), json!({"CastAndCrew": "yes"}), 400);
    client.post(configuration(audiodb), json!({}), 204);
    assert_eq!(get(&configuration(omdb)), json!({"CastAndCrew": true}));
    server.stop();

    // Only configured providers appear, and the TMDb token never leaves the server.
    let token = format!("tmdb-{}", random_id());
    let server = managed.clone().set("JFRS_TMDB_TOKEN", &token).start();
    let client = server.login("viewer", password);
    assert_eq!(client.get("/Plugins"), [tmdb]);
    assert_eq!(client.get(configuration(tmdb))["TmdbApiKey"], "");
    for path in ["/Plugins", PAGES, &configuration(tmdb)] {
        assert!(!client.fetch(path).text().contains(&token), "{path}");
    }
    assert!(!client.fetch(page("TMDb")).text().contains(&token));
    client.call("GET", page("OMDb"), 404);
    client.call("GET", configuration(omdb), 404);
}

pub fn run(directory: &Path) {
    let plugins = mkdir(directory.join("media/.jelly/Plugins"));
    let key = random_id();
    let registry = plugins.join("registry.json");
    let image = poster(plugins.join(format!("{key}.png")));
    let descriptor =
        json!({"Id": dashed(&key), "Name": "Library & news", "Version": "1.2.0", "Description": "Welcome"});
    let password = secret();
    let ordinary = Launch::new(directory, &password);
    let managed = ordinary.clone().admin();
    let plugin = format!("/Plugins/{}", dashed(&key));
    let config = format!("{plugin}/Configuration");
    let version = format!("{plugin}/1.2.0");
    let page = page(&key);
    let main_menu = format!("{PAGES}?enableInMainMenu=true");

    let server = managed.start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    assert_eq!(get("/Plugins"), json!([]));
    write(&registry, json!([descriptor]).to_string());
    let item = get("/Plugins").only().clone();
    assert!(item["Name"] == "Library & news" && item["Status"] == "Active");
    assert!(item["HasImage"].truthy() && !item["CanUninstall"].truthy());
    let shown = client.fetch(format!("{version}/Image"));
    assert!(shown.headers.media_type() == "image/png" && shown.body == image);
    client.call("POST", format!("{plugin}/3.0/Disable"), 404);
    client.call("POST", format!("/Plugins/{}/Manifest", random_id()), 404);
    let manifest = client.call("POST", format!("{plugin}/Manifest"), 204);
    assert!(manifest.header("ETag").is_some_and(|tag| !tag.is_empty()));
    assert_eq!(get(&config), json!({}));
    assert_eq!(get(&main_menu), json!([]));
    let entry = get(PAGES).only().clone();
    assert!(entry["PluginId"] == key && entry["Name"] == key && entry["DisplayName"] == "Library & news", "{entry}");
    let shown = client.fetch(&page);
    assert_eq!(shown.headers.media_type(), "text/html");
    assert!(shown.text().contains("Library &amp; news") && shown.text().contains("Welcome"));
    client.post(&config, json!({"EnableInMainMenu": true, "Message": "Read <more> & enjoy"}), 204);
    assert_eq!(get(&main_menu), [entry.with("EnableInMainMenu", true)]);
    assert!(client.fetch(&page).text().contains("Read &lt;more&gt; &amp; enjoy"));
    client.call("POST", format!("{version}/Disable"), 204);
    let disabled = item.with("Status", "Disabled");
    assert_eq!(get("/Plugins"), [&disabled]);
    assert_eq!(get(PAGES), json!([]));
    client.call("GET", &page, 404);
    server.stop();

    let server = managed.start();
    let client = server.login("viewer", &password);
    assert_eq!(client.get("/Plugins"), [&disabled]);
    client.call("POST", format!("{version}/Enable"), 204);
    assert_eq!(client.get("/Plugins"), [&item]);
    assert!(client.fetch(&page).text().contains("Read &lt;more&gt;"));
    client.post(&config, json!({}), 204);
    assert!(client.fetch(&page).text().contains("Welcome"));
    assert!(!client.get(PAGES)[0]["EnableInMainMenu"].truthy());
    server.stop();

    let server = ordinary.start();
    let guest = server.anonymous();
    let client = server.login("viewer", &password);
    for path in ["/Plugins", PAGES, &config] {
        guest.call("GET", path, 401);
        client.call("GET", path, 403);
    }
    guest.call("GET", &page, 401);
    guest.call("GET", format!("{version}/Image"), 401);
    let login = guest.post("/Users/AuthenticateByName", json!({"Username":"viewer","Pw":password}), 200);
    let cookie = login
        .headers
        .0
        .iter()
        .find(|(key, value)| key.eq_ignore_ascii_case("set-cookie") && value.contains("Path=/Plugins/;"))
        .unwrap()
        .1
        .split(';')
        .next()
        .unwrap();
    let icon = guest.request("GET", format!("{version}/Image")).header("Cookie", cookie).expect(200);
    assert_eq!(icon.body, image);
    guest.request("GET", &page).header("Cookie", cookie).expect(401);
    assert!(client.fetch(&page).text().contains("Welcome"));
    assert_eq!(client.fetch(format!("{version}/Image")).body, image);
    let invalid = client.call("GET", "/Plugins/not-a-guid/1.0/Image", 400).json();
    assert!(invalid["errors"]["pluginId"].truthy());
    client.call("GET", format!("/Plugins/{}/1.0/Image", random_id()), 404);
    client.post(&config, json!({}), 403);
    client.call("POST", format!("{version}/Disable"), 403);
    remove(&registry);
    client.call("GET", &page, 404);
    server.stop();

    natives(&managed, &password);
}
