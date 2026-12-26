//! Dashboard packages from local descriptors and from Jellyfin manifests the operator approved.

use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::harness::*;
use crate::json;

const INSTALL: &str = "/Packages/Installed/Local%20news";
const UPDATE_TASK: &str = "f9b057c054e9e6daee4a88ffd146a403";

/// The list of a server whose administrator never changed it.
pub fn official_repository() -> Json {
    json!([{"Name": "Jelly", "Enabled": true,
        "Url": "https://raw.githubusercontent.com/Nichokas/Jelly/main/plugins/manifest.json"}])
}

fn package_names(client: &Client) -> Json {
    client.get("/Packages").col("name").into()
}

pub fn run(directory: &Path) {
    let manifest = mkdir(directory.join("media/.jelly/Repositories")).join("news.json");
    let key = random_id();
    let descriptor = json!({"Id": dashed(&key), "Name": "Local news", "Version": "1.2", "Description": "First issue"});
    let updated = descriptor.merged(json!({"Version": "1.10", "Description": "Updated issue"}));
    write(&manifest, json!([descriptor, updated]).to_string());
    let repository = json!({"Name": "Community", "Url": "local://news.json", "Enabled": true});
    let disabled = repository.with("Enabled", false);
    let plugin = format!("/Plugins/{}", dashed(&key));
    let page = format!("/web/ConfigurationPage?name={key}");
    let old_version =
        query([("version", "1.2"), ("assemblyGuid", &dashed(&key)), ("repositoryUrl", "local://news.json")]);
    let install_old = format!("{INSTALL}?{old_version}");
    let install_later = format!("{INSTALL}?installOnRestart=true");
    let password = secret();
    let ordinary = Launch::new(directory, &password);
    let managed = ordinary.clone().admin();
    let shows = |server: &Server, text: &str| server.anonymous().fetch(&page).text().contains(text);
    let version = |client: &Client| client.get("/Plugins")[0]["Version"].clone();

    let server = ordinary.start();
    let client = server.login("viewer", &password);
    client.call("GET", "/Repositories", 403);
    client.post("/Repositories", [&repository], 403);
    client.call("GET", "/Packages", 403);
    client.call("POST", INSTALL, 403);
    client.call("DELETE", &plugin, 403);
    server.stop();

    let server = managed.start();
    let client = server.login("viewer", &password);
    assert_eq!(client.get("/Repositories"), official_repository());
    assert_eq!(
        client.get("/Packages").only().pick(&["name", "guid", "category"]),
        json!({"name": "Intro Skipper", "guid": "c83d86bba1e04c35a113e2101cf4ee6b", "category": "MoviesAndShows"})
    );
    client.post("/Repositories", [&repository], 204);
    assert_eq!(client.get("/Repositories"), [&repository]);
    let packages = client.get("/Packages");
    let package = packages.sole("guid", &key);
    assert_eq!(package["name"], "Local news");
    assert_eq!(Json::from(package["versions"].col("version")), ["1.10", "1.2"]);
    assert!(package["versions"].iter().all(|version| version["repositoryUrl"] == repository["Url"]));
    assert_eq!(client.get("/Packages/Local%20news"), package);
    assert_eq!(client.get(format!("/Packages/ignored?assemblyGuid={}", dashed(&key))), package);
    client.call("POST", format!("{INSTALL}?version=3.0"), 404);
    assert_eq!(client.get("/Plugins"), json!([]));
    client.call("POST", &install_old, 204);
    let installed = client.get("/Plugins");
    assert!(installed.only()["CanUninstall"].truthy() && installed[0]["Version"] == "1.2");
    assert!(shows(&server, "First issue"));
    let cancel = format!("/Packages/Installing/{key}");
    client.call("POST", &install_later, 204);
    client.call("DELETE", &cancel, 204);
    client.call("DELETE", &cancel, 404);
    server.stop();

    // An install put off until the restart waits for it.
    let server = managed.start();
    let client = server.login("viewer", &password);
    assert_eq!(version(&client), "1.2");
    client.call("POST", &install_later, 204);
    assert_eq!(version(&client), "1.2");
    server.stop();

    let server = managed.start();
    let client = server.login("viewer", &password);
    let installed = client.get("/Plugins");
    assert_eq!(installed.only()["Version"], "1.10");
    client.call("DELETE", format!("{plugin}/1.2"), 404);
    client.post("/Repositories", [&disabled], 204);
    assert_eq!(package_names(&client), ["Intro Skipper"]);
    client.call("POST", INSTALL, 404);
    server.stop();

    let server = managed.start();
    let client = server.login("viewer", &password);
    assert_eq!(client.get("/Repositories"), [&disabled]);
    assert_eq!(client.get("/Plugins"), installed);
    assert!(shows(&server, "Updated issue"));
    client.call("DELETE", format!("{plugin}/1.10"), 204);
    assert_eq!(client.get("/Plugins"), json!([]));
    server.anonymous().call("GET", &page, 404);
    client.post("/Repositories", [&repository], 204);
    client.call("POST", INSTALL, 204);
    client.call("DELETE", &plugin, 204);
    assert_eq!(client.get("/Plugins"), json!([]));
    assert!(manifest.is_file());
    client.call("POST", &install_old, 204);
    server.stop();

    // The update task installs new versions of the plugins the operator named, and only those installed.
    let server = managed.clone().set("JFRS_PLUGIN_AUTO_UPDATE", dashed(&key)).start();
    let client = server.login("viewer", &password);
    let update = || client.run_task(UPDATE_TASK, secs(5));
    // The task also runs at startup, in the background.
    wait_for(secs(10), "the update at startup", || (version(&client) == "1.10").then_some(()));
    client.call("POST", &install_old, 204);
    client.post("/Repositories", [&disabled], 204);
    update();
    assert_eq!(version(&client), "1.2");
    client.post("/Repositories", [&repository], 204);
    update();
    assert_eq!(version(&client), "1.10");
    client.call("DELETE", &plugin, 204);
    update();
    assert_eq!(client.get("/Plugins"), json!([]));
    server.stop();

    remote_manifests(&managed, &password, &repository, &key);
    official(&managed, &password, directory);
}

/// Jelly's own repository is there from the start, and stays away once an administrator removes it.
fn official(managed: &Launch, password: &str, directory: &Path) {
    let fake = Fake::serve(|_| {
        let version = json!({"version": "1.0", "targetAbi": "jelly-1"});
        Reply::json([json!({"guid": "f".repeat(32), "name": "Official", "versions": [version]})])
    });
    let launch = managed.clone().set("JFRS_PLUGIN_GATEWAY", fake.address());
    // An older Jelly stored the empty list whenever the dashboard saved its general page.
    database(directory.join("test.db"))
        .execute_batch(
            "DELETE FROM settings WHERE key='official_repository_v1';
             UPDATE settings SET value='[]' WHERE key='repositories';",
        )
        .unwrap();

    let server = launch.start();
    let client = server.login("viewer", password);
    assert_eq!(client.get("/Repositories"), official_repository());
    assert_eq!(client.get("/System/Configuration")["PluginRepositories"], official_repository());
    client.get("/Plugins");
    assert!(fake.log().is_empty(), "only the catalog contacts the repository");
    assert_eq!(package_names(&client), ["Intro Skipper", "Official"]);
    assert_eq!(
        fake.log().iter().map(|request| request.path()).collect::<Vec<_>>(),
        ["/raw.githubusercontent.com/Nichokas/Jelly/main/plugins/manifest.json"]
    );
    client.post("/Repositories", json!([]), 204);
    fake.clear();
    server.stop();

    let server = launch.start();
    let client = server.login("viewer", password);
    assert_eq!(client.get("/Repositories"), json!([]));
    assert_eq!(package_names(&client), ["Intro Skipper"]);
    assert!(fake.log().is_empty());
}

/// Jellyfin manifests can be read from the addresses the operator approved. Its assemblies cannot be installed.
fn remote_manifests(managed: &Launch, password: &str, local: &Json, local_key: &str) {
    let key = random_id();
    let version = json!({"version": "1.2.3.4", "changelog": "New", "targetAbi": "10.9.0.0", "checksum": "0".repeat(32),
        "sourceUrl": "https://example.org/sample.zip", "timestamp": "2025-01-01T00:00:00Z"});
    let entry = json!({"guid": dashed(&key), "name": "Sample", "category": "General", "owner": "Example",
        "description": "Sample plugin", "overview": "Short", "versions": [version],
        "imageUrl": "https://example.org/sample.png"});
    let served = Arc::new(Mutex::new(entry.clone()));
    let (shared, local_guid) = (served.clone(), dashed(local_key));
    let fake = Fake::serve(move |request| {
        if request.target == "/redirect" {
            return Reply::status(302).header("Location", "/other");
        }
        let entry = shared.lock().unwrap().clone();
        Reply::new(200, "", json!([entry, entry.with("guid", &local_guid)]).to_string())
    });
    let hits = || fake.log().into_iter().map(|request| request.target).collect::<Vec<_>>();
    let repository = json!({"Name": "Loopback", "Url": fake.url("/manifest.json"), "Enabled": true});
    let redirect = repository.with("Url", fake.url("/redirect"));
    let unapproved = managed.clone().set("JFRS_PLUGIN_MANIFEST_URLS", "");

    let server = unapproved.start();
    let client = server.login("viewer", password);
    client.post("/Repositories", [&repository], 400);
    assert_eq!(client.get("/Repositories"), [local]);
    server.stop();

    let approved = format!("{} {}", fake.url("/manifest.json"), fake.url("/redirect"));
    let server = managed.clone().set("JFRS_PLUGIN_MANIFEST_URLS", approved).start();
    let client = server.login("viewer", password);
    client.post("/Repositories", [repository.with("Url", fake.url("/manifest.json?other"))], 400);
    client.post("/Repositories", [local, &repository, &redirect], 204);
    assert_eq!(client.get("/Repositories"), [local, &repository, &redirect]);
    assert!(hits().is_empty());
    let packages = client.get("/Packages");
    assert_eq!(packages.find("guid", local_key)["name"], "Local news");
    let listed = version
        .merged(json!({"VersionNumber": "1.2.3.4", "repositoryName": "Loopback", "repositoryUrl": repository["Url"]}));
    let expected = entry.merged(json!({"guid": key, "versions": [listed]}));
    assert_eq!(packages.find("guid", &key), expected);
    assert_eq!(client.get("/Packages/Sample"), expected);
    assert_eq!(client.get(format!("/Packages/ignored?assemblyGuid={}", dashed(&key))), expected);
    assert_eq!(hits(), ["/manifest.json", "/redirect"].repeat(3));
    for invalid in [json!("https://user:password@example.org/private"), json!("file:///secret"), Json::Null] {
        served.lock().unwrap().set("imageUrl", invalid);
        assert!(!client.get("/Packages/Sample").has("imageUrl"));
    }
    fake.clear();
    client.call("POST", "/Packages/Installed/Sample", 404);
    assert_eq!(hits(), ["/manifest.json", "/redirect"]);
    assert_eq!(client.get("/Plugins"), json!([]));
    client.post("/Repositories", [repository.with("Enabled", false)], 204);
    assert_eq!(package_names(&client), ["Intro Skipper"]);
    client.post("/Repositories", [&repository], 204);
    server.stop();
    fake.clear();

    let server = unapproved.start();
    let client = server.login("viewer", password);
    assert_eq!(client.get("/Repositories"), [&repository]);
    assert_eq!(package_names(&client), ["Intro Skipper"]);
    assert!(hits().is_empty());
}
