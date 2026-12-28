//! Subtitle providers that are installed from a repository and run as WebAssembly modules.

use std::path::Path;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;

const ID: &str = "0f0e0d0c0b0a09080706050403020100";
const TEXT: &str = "1\n00:00:01,000 --> 00:00:03,000\nHola\n";
const OFFICIAL: &str = "raw.githubusercontent.com/Nichokas/Jelly/main/plugins";
const FAILED: &str = "The last request failed. The server log has the reason.";

/// A provider that posts its whole input to `host` and gives fixed answers.
fn module(version: &str, host: &str) -> Vec<u8> {
    let about = json!({"id": ID, "name": "Sample subtitles", "version": version, "description": "Finds <samples>",
        "hosts": ["api.example.org"], "settings": [
            {"key": "User", "label": "User <name>", "type": "text"},
            {"key": "Secret", "label": "Password", "type": "password"},
            {"key": "Strict", "label": "Strict", "type": "bool"}]});
    let request = |path: &str| {
        format!(r#"{{"method":"POST","url":"https://{host}/{path}?page=1","headers":{{"X-Key":"abc"}},"body":"#)
    };
    let found = json!({"state": "session", "message": "7 downloads left", "subtitles": [
        {"id": "42", "name": "Exact cut", "hash_match": true, "forced": true},
        {"id": "43", "name": "Other cut", "hearing_impaired": true},
        {"id": "../44", "name": "Bad id"}]});
    let fetched = json!({"state": "session", "message": "6 downloads left", "data": TEXT});
    let texts = [request("find"), request("get"), found.to_string(), fetched.to_string()];
    let quote = |text: &str| text.bytes().map(|byte| format!("\\{byte:02x}")).collect::<String>();
    // Each text gets its own 4 KiB. Buffers start at 64 KiB, and a request is built around the first.
    let data: String = texts
        .iter()
        .enumerate()
        .map(|(index, text)| format!("(data (i32.const {}) \"{}\")", index * 4096, quote(text)))
        .collect();
    let function = |name: &str, index: usize| {
        let (request, answer) = (texts[index].len(), texts[index + 2].len());
        format!(
            "(func (export \"{name}\") (param i32 i32) (result i64)
               (memory.copy (i32.sub (local.get 0) (i32.const {request})) (i32.const {}) (i32.const {request}))
               (i32.store8 (i32.add (local.get 0) (local.get 1)) (i32.const 125))
               (drop (call $http (i32.sub (local.get 0) (i32.const {request}))
                 (i32.add (local.get 1) (i32.const {}))))
               (i64.const {}))",
            index * 4096,
            request + 1,
            ((index + 2) * 4096) << 32 | answer
        )
    };
    wat::parse_str(format!(
        "(module (import \"jelly\" \"http\" (func $http (param i32 i32) (result i64)))
           (@custom \"jelly\" \"{}\")
           (memory (export \"memory\") 4) (func (export \"jelly_abi_1\")) {data}
           (global $next (mut i32) (i32.const 65536))
           (func (export \"alloc\") (param i32) (result i32) (global.get $next)
             (global.set $next (i32.add (global.get $next) (i32.add (local.get 0) (i32.const 8)))))
           {} {})",
        quote(&about.to_string()),
        function("search", 0),
        function("fetch", 1),
    ))
    .expect("the module is valid")
}

/// How many requests the provider's server gets at once.
#[derive(Default)]
struct Load {
    slow: AtomicBool,
    now: AtomicUsize,
    most: AtomicUsize,
}

impl Load {
    fn answer(&self) {
        self.most.fetch_max(self.now.fetch_add(1, SeqCst) + 1, SeqCst);
        if self.slow.load(SeqCst) {
            std::thread::sleep(millis(700));
        }
        self.now.fetch_sub(1, SeqCst);
    }
}

pub fn run(directory: &Path) {
    fixture(directory.join("media"));
    let same = json!([{"Id": ID, "Name": "Same", "Version": "1.0"}]);
    write(mkdir(directory.join("media/.jelly/Repositories")).join("same.json"), same.to_string());
    let password = secret();
    let modules = [("1.0", "api.example.org"), ("1.1", "elsewhere.example.org"), ("1.2", "api.example.org")]
        .map(|(version, host)| module(version, host));
    // The last one is not what its checksum promises.
    let sums = [&modules[0], &modules[1], &modules[0]].map(|module| format!("{:x}", Sha256::digest(module)));
    let address = Arc::<Mutex<String>>::default();
    let origin = address.clone();
    let load = Arc::<Load>::default();
    let provider = load.clone();
    let fake = Fake::serve(move |request| {
        let official = request.path().strip_prefix(&format!("/{OFFICIAL}"));
        let origin = official.map_or_else(|| origin.lock().unwrap().clone(), |_| format!("https://{OFFICIAL}"));
        let version = |number: &str, abi: &str, checksum: &str| {
            json!({"version": number, "targetAbi": abi, "checksum": checksum,
                "sourceUrl": format!("{origin}/{number}.wasm")})
        };
        let versions = [
            version("9.0", "10.9.0.0", &"0".repeat(32)),
            version("1.2", "jelly-1", &sums[2]),
            version("1.1", "jelly-1", &sums[1]),
            version("1.0", "jelly-1", &sums[0]),
        ];
        match official.unwrap_or(request.path()) {
            "/manifest.json" => Reply::json([json!({"guid": ID, "name": "Sample subtitles", "versions": versions})]),
            "/1.0.wasm" => Reply::new(200, "", modules[0].clone()),
            "/1.1.wasm" => Reply::new(200, "", modules[1].clone()),
            "/1.2.wasm" => Reply::new(200, "", modules[2].clone()),
            path if path.starts_with("/api.example.org/") => {
                provider.answer();
                Reply::json(json!({}))
            }
            _ => Reply::status(404),
        }
    });
    *address.lock().unwrap() = fake.url("");
    let launch = Launch::new(directory, &password)
        .set("JFRS_PLUGIN_MANIFEST_URLS", fake.url("/manifest.json"))
        .set("JFRS_PLUGIN_GATEWAY", fake.address());
    let install = |version: &str| format!("/Packages/Installed/Sample%20subtitles?version={version}");
    let plugin = format!("/Plugins/{ID}");
    let configuration = format!("{plugin}/Configuration");
    let page = format!("/web/ConfigurationPage?name={ID}");

    let server = launch.clone().admin().start();
    let client = server.login("viewer", &password);
    // Jelly's own repository needs no setup.
    client.call("POST", install("1.0"), 204);
    assert_eq!(client.get("/Plugins").only()["Id"], ID);
    client.call("DELETE", &plugin, 204);
    fake.clear();
    let repository = json!({"Name": "Test", "Url": fake.url("/manifest.json"), "Enabled": true});
    client.post("/Repositories", [&repository], 204);
    assert!(fake.log().is_empty(), "adding a repository contacts nobody");
    // A Jellyfin assembly, and a module that does not match its checksum.
    client.call("POST", install("9.0"), 404);
    client.call("POST", install("1.2"), 502);
    assert_eq!(client.get("/Plugins"), json!([]));
    // A local package with the same id that waits for the restart.
    let local = json!({"Name": "Local", "Url": "local://same.json", "Enabled": true});
    client.post("/Repositories", [&local], 204);
    client.call("POST", format!("/Packages/Installed/Same?assemblyGuid={ID}&installOnRestart=true"), 204);
    client.post("/Repositories", [&repository], 204);
    client.call("POST", install("1.0"), 409);
    client.call("DELETE", format!("/Packages/Installing/{ID}"), 204);
    client.call("POST", install("1.0"), 204);
    client.post("/Repositories", [&local, &repository], 204);
    client.call("POST", format!("/Packages/Installed/Same?assemblyGuid={ID}"), 409);
    client.post("/Repositories", [&repository], 204);
    let plugins = client.get("/Plugins");
    let expected = json!({"Id": ID, "Name": "Sample subtitles", "Version": "1.0", "CanUninstall": true,
        "Status": "Active", "Description": "Finds <samples>"});
    assert_eq!(plugins.only().pick(&["Id", "Name", "Version", "CanUninstall", "Status", "Description"]), expected);

    let settings = json!({"User": "me", "Secret": "hunter2", "Strict": true});
    client.post(&configuration, &settings, 204);
    client.post(&configuration, json!({"Strict": "yes"}), 400);
    let shown = settings.merged(json!({"Secret": "********", "Status": ""}));
    assert_eq!(client.get(&configuration), shown);
    client.post(&configuration, &shown, 204);
    let reply = server.anonymous().fetch(&page);
    let html = reply.text();
    assert!(html.contains("User &lt;name&gt;") && html.contains("api.example.org"), "{html}");
    assert!(!html.contains("hunter2"));

    let films = client.get("/Items?includeItemTypes=Movie");
    let film = films["Items"].only();
    let item = film["Id"].str();
    let remote = |name: &str| format!("/Items/{item}/RemoteSearch/Subtitles/{name}");
    let sent = || -> Vec<Json> {
        let log = fake.log();
        let calls = log.iter().filter(|request| request.path().starts_with("/api.example.org/"));
        calls.map(|request| Json::parse(&request.body).unwrap()).collect()
    };
    let edited = json!({"Name": "Night film", "ProductionYear": 1968, "ProviderIds": {"Imdb": "tt0063350"}});
    client.post(format!("/Items/{item}"), edited, 204);
    fake.clear();
    let rows = client.get(remote("spa"));
    let first = format!("{ID}_spa_5_42");
    let expected = json!({"Id": first, "Name": "Exact cut", "ProviderName": "Sample subtitles", "Format": "srt",
        "ThreeLetterISOLanguageName": "spa", "IsHashMatch": true, "Forced": true, "HearingImpaired": false});
    assert_eq!(rows[0], expected);
    assert_eq!(Json::from(rows.col("Id")), [first.clone(), format!("{ID}_spa_2_43")]);
    let log = fake.log();
    let [request] = &log[..] else { panic!("{log:?}") };
    assert!(request.method == "POST" && request.target == "/api.example.org/find?page=1", "{request:?}");
    assert_eq!(request.headers.get("x-key"), Some("abc"));
    let input = sent().remove(0);
    assert_eq!(input["configuration"], settings);
    assert_eq!(input["language"], json!({"code": "spa", "short": "es"}));
    let expected = json!({"title": "Night film", "kind": "Movie", "year": 1968, "imdb": "tt0063350"});
    assert_eq!(input["video"].pick(&["title", "kind", "year", "imdb"]), expected);
    assert!(!input.to_string().contains(".mp4") && !input.to_string().contains("/media"), "{input}");
    assert_eq!(client.get(remote("spa?isPerfectMatch=true")), [&rows[0]]);
    assert_eq!(sent().last().unwrap()["state"], "session");
    assert_eq!(client.get(&configuration)["Status"], "7 downloads left");

    let preview = |id: &str| format!("/Providers/Subtitles/Subtitles/{id}");
    assert_eq!(client.fetch(preview(&first)).text(), TEXT);
    client.call("GET", preview(&format!("{ID}_spa_5_..")), 404);
    client.call("POST", remote(&first), 204);
    assert_eq!(sent().last().unwrap()["id"], "42");
    assert_eq!(client.get(&configuration)["Status"], "6 downloads left");
    let info = client.get(format!("/Items/{item}/PlaybackInfo"));
    let mut tracks = info["MediaSources"].only()["MediaStreams"].iter().filter(|track| track["Type"] == "Subtitle");
    assert!(tracks.any(|track| track["Language"] == "spa" && track["IsForced"] == true), "{info}");

    // A client that leaves does not make room for another module while its own still runs.
    load.slow.store(true, SeqCst);
    let impatient = client.request("GET", remote("spa")).timeout(millis(250)).send();
    assert!(impatient.is_err());
    assert_eq!(client.get(remote("spa")).len(), 2);
    // One that waits for its turn uses the settings of that moment.
    let impatient = client.request("GET", remote("spa")).timeout(millis(250)).send();
    assert!(impatient.is_err());
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| client.request("GET", remote("spa")).send());
        std::thread::sleep(millis(150));
        client.post(&configuration, json!({"User": "late"}), 204);
        assert_eq!(waiting.join().unwrap().unwrap().status, 200);
    });
    assert_eq!(sent().last().unwrap()["configuration"]["User"], "late");
    load.slow.store(false, SeqCst);
    assert_eq!(load.most.load(SeqCst), 1);

    // Another account's session does not outlive its settings.
    client.post(&configuration, json!({"User": "you"}), 204);
    assert_eq!(client.get(&configuration)["Status"], "");
    client.get(remote("spa"));
    let input = sent().pop().unwrap();
    assert!(input["state"] == "" && input["configuration"]["Secret"] == "hunter2", "{input}");

    fake.clear();
    client.call("POST", format!("{plugin}/1.0/Disable"), 204);
    assert_eq!(client.get(remote("spa")), json!([]));
    client.call("GET", preview(&first), 404);
    client.call("POST", format!("{plugin}/1.0/Enable"), 204);
    assert!(sent().is_empty());
    server.stop();

    // Ordinary accounts see nothing of it. A restart keeps it, and an update keeps its settings.
    let server = launch.start();
    let client = server.login("viewer", &password);
    client.call("GET", &configuration, 403);
    client.call("POST", install("1.1"), 403);
    client.call("GET", remote("spa"), 403);
    server.stop();
    let server = launch.clone().admin().start();
    let client = server.login("viewer", &password);
    client.call("POST", install("1.1"), 204);
    assert_eq!(client.get("/Plugins").only()["Version"], "1.1");
    assert_eq!(client.get(&configuration)["User"], "you");
    fake.clear();
    assert_eq!(client.get(remote("spa")), json!([]), "it asked for a host that it did not declare");
    assert!(fake.log().is_empty());
    assert_eq!(client.get(&configuration)["Status"], FAILED);

    client.call("DELETE", format!("{plugin}/1.0"), 404);
    client.call("DELETE", &plugin, 204);
    assert_eq!(client.get("/Plugins"), json!([]));
    client.call("GET", &configuration, 404);
    client.call("POST", install("1.0"), 204);
    let defaults = json!({"User": "", "Secret": "", "Strict": false, "Status": ""});
    assert_eq!(client.get(&configuration), defaults);
    // Installing it again starts over.
    client.get(remote("spa"));
    client.call("DELETE", format!("{plugin}/9.9"), 404);
    assert_eq!(client.get(&configuration)["Status"], "7 downloads left");
    client.call("DELETE", &plugin, 204);
    client.call("POST", install("1.0"), 204);
    assert_eq!(client.get(&configuration), defaults);
    client.post(&configuration, &settings, 204);
    server.stop();

    // A file on the media mount cannot take over the plugin, and a dead gateway does not hide what it finds.
    let descriptor = json!([{"Id": ID, "Name": "Impostor", "Version": "1.0"}]);
    write(mkdir(directory.join("media/.jelly/Plugins")).join("registry.json"), descriptor.to_string());
    let server = launch.clone().admin().set("JFRS_SUBTITLE_GATEWAY", "127.0.0.1:9").start();
    let client = server.login("viewer", &password);
    assert_eq!(client.get("/Plugins").only()["Name"], "Sample subtitles");
    assert_eq!(client.get(&configuration)["Secret"], "********");
    assert!(server.anonymous().fetch(&page).text().contains("api.example.org"));
    assert_eq!(client.get(remote("spa")).len(), 2);
    client.call("POST", format!("{plugin}/1.0/Disable"), 204);
    client.call("GET", remote("spa"), 502);
}
