//! Runs a plugin: one WebAssembly module, interpreted, that sees only what it is given here.
//!
//! Version 1 of the interface. The module exports
//! - `memory`,
//! - `jelly_abi_1`, of any kind, so that a module for another version is refused,
//! - `alloc(length: u32) -> u32`, which returns the address of a new buffer,
//! - the functions of its kind, `(address: u32, length: u32) -> u64`. Each reads a JSON object and
//!   returns JSON, its address in the high half and its length in the low half.
//!
//! The bundled Intro Skipper exports `analyze`. Its object holds the plugin's `configuration` and
//! the `items` of one season or one movie. It may import
//! `jelly.fingerprint(item: u32, address: u32)`, which writes the `frames` points of an item as
//! little-endian `u32`.
//!
//! A subtitle provider exports `search` and `fetch`, see `subtitles.rs`. It may import
//! `jelly.http(address: u32, length: u32) -> u64`, which takes and returns JSON in the same way:
//! `{"method", "url", "headers", "body"}`, of which only `url` is required and `body` is any JSON,
//! and `{"status", "body"}` with the response as text. The status is 0 without a response.
use super::modules::About;
use crate::tmdb;
use anyhow::{Context, Result, ensure};
use reqwest::{
    Method, Url,
    header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    env,
    net::SocketAddr,
    sync::LazyLock,
    time::{Duration, Instant},
};
use wasmi::{
    Caller, Config, Engine, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder,
};

const MEMORY_LIMIT: usize = 64 << 20;
const OUTPUT_LIMIT: usize = 1 << 20;
/// Comparing two unrelated 50-minute episodes takes 3e10 with the default settings and about 6e11 with
/// the widest ones. A plugin that never returns stops after some 20 seconds per item on a desktop CPU.
const FUEL_PER_ITEM: u64 = 1_000_000_000_000;
/// Half a second on a desktop CPU. Providers only read and write JSON.
const FUEL_PER_REQUEST: u64 = 20_000_000_000;
const HTTP_REQUESTS: usize = 4;
/// For all requests of a call together. Other searches wait for it.
const HTTP_TIME: Duration = Duration::from_secs(20);
const HTTP_INPUT_LIMIT: usize = 64 << 10;
const HTTP_OUTPUT_LIMIT: usize = 2 << 20;

struct Host {
    limits: StoreLimits,
    access: Access,
}

/// What the plugin can reach beyond its input.
enum Access {
    Fingerprints(Vec<Vec<u32>>),
    Http {
        hosts: Vec<String>,
        left: usize,
        deadline: Instant,
    },
}

fn exported_memory(caller: &Caller<'_, Host>) -> Result<Memory, wasmi::Error> {
    caller
        .get_export("memory")
        .and_then(wasmi::Extern::into_memory)
        .ok_or_else(|| wasmi::Error::new("the plugin exports no memory"))
}

/// Only instructions use fuel, so a loop of copies would run far longer than one without.
fn charge(caller: &mut Caller<'_, Host>, bytes: usize) -> Result<(), wasmi::Error> {
    let fuel = caller.get_fuel()?;
    caller.set_fuel(fuel.saturating_sub(bytes as u64))
}

fn fingerprint(mut caller: Caller<'_, Host>, item: u32, address: u32) -> Result<(), wasmi::Error> {
    let memory = exported_memory(&caller)?;
    let (memory, host) = memory.data_and_store_mut(&mut caller);
    let Access::Fingerprints(fingerprints) = &host.access else {
        return Err(wasmi::Error::new("the plugin has no fingerprints"));
    };
    let points = fingerprints
        .get(item as usize)
        .ok_or_else(|| wasmi::Error::new("the plugin asked for an unknown item"))?;
    let target = memory
        .get_mut(address as usize..)
        .and_then(|memory| memory.get_mut(..points.len() * 4))
        .ok_or_else(|| wasmi::Error::new("the plugin has no room for a fingerprint"))?;
    for (bytes, point) in target.as_chunks_mut().0.iter_mut().zip(points) {
        *bytes = point.to_le_bytes();
    }
    let copied = target.len();
    charge(&mut caller, copied)
}

fn http(mut caller: Caller<'_, Host>, address: u32, length: u32) -> Result<u64, wasmi::Error> {
    let memory = exported_memory(&caller)?;
    let request = memory
        .data(&caller)
        .get(address as usize..)
        .and_then(|memory| memory.get(..length as usize))
        .filter(|request| request.len() <= HTTP_INPUT_LIMIT)
        .ok_or_else(|| wasmi::Error::new("the plugin sent a bad request"))?
        .to_vec();
    let Access::Http {
        hosts,
        left,
        deadline,
    } = &mut caller.data_mut().access
    else {
        return Err(wasmi::Error::new("the plugin has no network"));
    };
    *left = left
        .checked_sub(1)
        .ok_or_else(|| wasmi::Error::new("the plugin made too many requests"))?;
    let response = exchange(&request, hosts, *deadline)
        .map_err(|error| wasmi::Error::new(format!("{error:#}")))?
        .to_string();
    charge(&mut caller, response.len())?;
    let length = response.len() as u32;
    let alloc = caller
        .get_export("alloc")
        .and_then(wasmi::Extern::into_func)
        .ok_or_else(|| wasmi::Error::new("the plugin exports no alloc"))?
        .typed::<u32, u32>(&caller)?;
    let address = alloc.call(&mut caller, length)?;
    memory
        .write(&mut caller, address as usize, response.as_bytes())
        .map_err(|_| wasmi::Error::new("the plugin returned a bad buffer"))?;
    Ok(u64::from(address) << 32 | u64::from(length))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    #[serde(default)]
    method: Option<String>,
    url: String,
    #[serde(default)]
    headers: HashMap<String, String>,
    #[serde(default)]
    body: Option<Value>,
}

/// These decide which server or which request the rest belongs to.
const RESERVED_HEADERS: [&str; 6] = [
    "host",
    "connection",
    "content-length",
    "transfer-encoding",
    "upgrade",
    "expect",
];

fn permitted(url: &str, hosts: &[String]) -> Result<Url> {
    let url = Url::parse(url).context("the plugin asked for a bad address")?;
    let host = url.host_str().unwrap_or_default();
    ensure!(
        url.scheme() == "https"
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && hosts.iter().any(|declared| declared == host),
        "the plugin may not connect to {}://{host}",
        url.scheme()
    );
    Ok(url)
}

/// Sends a request to one of the plugin's `hosts`, and fails only if the plugin broke a rule.
fn exchange(request: &[u8], hosts: &[String], deadline: Instant) -> Result<Value> {
    static HTTP: LazyLock<Option<tmdb::Http>> = LazyLock::new(|| tmdb::Http::new().ok());
    let request: Request =
        serde_json::from_slice(request).context("the plugin sent a bad request")?;
    let url = permitted(&request.url, hosts)?;
    let method = match request.method.as_deref() {
        None | Some("GET") => Method::GET,
        Some("POST") => Method::POST,
        Some(_) => anyhow::bail!("the plugin may only use GET and POST"),
    };
    let mut headers = HeaderMap::new();
    for (name, value) in &request.headers {
        let name: HeaderName = name.parse().context("the plugin sent a bad header")?;
        ensure!(
            !RESERVED_HEADERS.contains(&name.as_str()),
            "the plugin may not set the header {name}"
        );
        headers.insert(
            name,
            HeaderValue::from_str(value).context("the plugin sent a bad header")?,
        );
    }
    let client = &HTTP.as_ref().context("no HTTP client")?.client;
    let mut outgoing = client.request(method, reach(url)).headers(headers);
    if let Some(body) = request.body {
        outgoing = outgoing
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string());
    }
    let answer = async {
        let response = outgoing.send().await.ok()?;
        let status = response.status().as_u16();
        let body = tmdb::body(response, HTTP_OUTPUT_LIMIT).await.ok()?;
        Some(json!({"status": status, "body": String::from_utf8_lossy(&body)}))
    };
    let response = tokio::runtime::Handle::current()
        .block_on(async { tokio::time::timeout_at(deadline.into(), answer).await });
    Ok(response
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({"status": 0, "body": ""})))
}

/// A loopback server that stands in for every HTTPS host, as `/<host>/<path>`.
fn gateway() -> Option<SocketAddr> {
    env::var("JFRS_PLUGIN_GATEWAY")
        .ok()?
        .parse::<SocketAddr>()
        .ok()
        .filter(|address| address.ip().is_loopback())
}

/// Where to send a request for this address: there, or to the gateway.
pub fn reach(url: Url) -> Url {
    let Some(gateway) = gateway().filter(|_| url.scheme() == "https") else {
        return url;
    };
    let host = url.host_str().unwrap_or_default();
    let mut target = Url::parse(&format!("http://{gateway}/{host}{}", url.path()))
        .expect("a URL's host and path fit in another URL");
    target.set_query(url.query());
    target
}

fn load(wasm: &[u8]) -> Result<(Engine, Module)> {
    let engine = Engine::new(Config::default().consume_fuel(true));
    let module = Module::new(&engine, wasm)?;
    ensure!(
        module.get_export("jelly_abi_1").is_some(),
        "the plugin is not made for version 1 of the plugin interface"
    );
    Ok((engine, module))
}

/// What a subtitle provider says about itself in its custom section `jelly`.
pub fn describe(wasm: &[u8]) -> Result<About> {
    let (_, module) = load(wasm)?;
    ensure!(
        ["search", "fetch"]
            .iter()
            .all(|name| module.get_export(name).is_some()),
        "the plugin is no subtitle provider"
    );
    let mut sections = module
        .custom_sections()
        .filter(|section| section.name() == "jelly");
    let section = sections.next().context("the plugin has no description")?;
    ensure!(sections.next().is_none(), "the plugin has two descriptions");
    let about: About =
        serde_json::from_slice(section.data()).context("the plugin has a bad description")?;
    about.check()?;
    Ok(about)
}

fn call(wasm: &[u8], function: &str, input: &[u8], access: Access, fuel: u64) -> Result<Vec<u8>> {
    let (engine, module) = load(wasm)?;
    let limits = StoreLimitsBuilder::new()
        .memory_size(MEMORY_LIMIT)
        .memories(1)
        .table_elements(10_000)
        .tables(1)
        .trap_on_grow_failure(true)
        .build();
    let mut linker = Linker::new(&engine);
    match access {
        Access::Fingerprints(_) => linker.func_wrap("jelly", "fingerprint", fingerprint)?,
        Access::Http { .. } => linker.func_wrap("jelly", "http", http)?,
    };
    let mut store = Store::new(&engine, Host { limits, access });
    store.limiter(|host| &mut host.limits);
    store.set_fuel(fuel)?;
    let instance = linker.instantiate_and_start(&mut store, &module)?;
    let memory = instance
        .get_memory(&store, "memory")
        .context("the plugin exports no memory")?;
    let alloc = instance.get_typed_func::<u32, u32>(&store, "alloc")?;
    let function = instance.get_typed_func::<(u32, u32), u64>(&store, function)?;

    let length = u32::try_from(input.len())?;
    let address = alloc.call(&mut store, length)?;
    memory
        .write(&mut store, address as usize, input)
        .context("the plugin returned a bad buffer")?;
    let output = function.call(&mut store, (address, length))?;
    let (address, length) = ((output >> 32) as usize, output as u32 as usize);
    ensure!(length <= OUTPUT_LIMIT, "the plugin returned too much");
    let output = memory
        .data(&store)
        .get(address..)
        .and_then(|memory| memory.get(..length))
        .context("the plugin returned a bad address")?;
    Ok(output.to_vec())
}

/// Loads the plugin, calls `analyze` once and unloads it, so an idle server spends no memory on it.
/// `fingerprints` has one entry for each of the input's items.
pub async fn analyze<T: DeserializeOwned>(
    wasm: &'static [u8],
    input: Value,
    fingerprints: Vec<Vec<u32>>,
) -> Result<T> {
    let output = tokio::task::spawn_blocking(move || {
        let fuel = FUEL_PER_ITEM * fingerprints.len() as u64;
        let access = Access::Fingerprints(fingerprints);
        call(wasm, "analyze", input.to_string().as_bytes(), access, fuel)
    })
    .await??;
    serde_json::from_slice(&output).context("the plugin returned invalid JSON")
}

/// Loads a provider, calls `function` once and unloads it. It can connect to `hosts`.
pub async fn request<T: DeserializeOwned>(
    wasm: Vec<u8>,
    function: &'static str,
    input: Value,
    hosts: Vec<String>,
) -> Result<T> {
    let output = tokio::task::spawn_blocking(move || {
        let access = Access::Http {
            hosts,
            left: HTTP_REQUESTS,
            deadline: Instant::now() + HTTP_TIME,
        };
        let input = input.to_string();
        call(&wasm, function, input.as_bytes(), access, FUEL_PER_REQUEST)
    })
    .await??;
    serde_json::from_slice(&output).context("the plugin returned invalid JSON")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn analyze(wasm: &[u8], fingerprints: Vec<Vec<u32>>) -> Result<Vec<u8>> {
        let access = Access::Fingerprints(fingerprints);
        call(wasm, "analyze", b"{}", access, 1_000_000)
    }

    /// The error of a module that has the given parts, `memory` and `jelly_abi_1`.
    fn error(alloc: &str, analyze: &str, rest: &str) -> String {
        let module = format!(
            "(module {rest} (memory (export \"memory\") 1) (global (export \"jelly_abi_1\") i32 (i32.const 0))
               (func (export \"alloc\") (param i32) (result i32) {alloc})
               (func (export \"analyze\") (param i32 i32) (result i64) {analyze}))"
        );
        failure(&module)
    }

    fn failure(module: &str) -> String {
        let wasm = wat::parse_str(module).unwrap();
        let error = analyze(&wasm, vec![vec![7; 3]]).unwrap_err();
        format!("{error:#}")
    }

    #[test]
    fn a_plugin_gets_its_input_and_the_fingerprints() {
        let wasm = wat::parse_str(
            "(module (import \"jelly\" \"fingerprint\" (func $fingerprint (param i32 i32)))
               (memory (export \"memory\") 1) (func (export \"jelly_abi_1\"))
               (func (export \"alloc\") (param i32) (result i32) (i32.const 8))
               (func (export \"analyze\") (param i32 i32) (result i64)
                 (call $fingerprint (i32.const 1) (i32.add (local.get 0) (local.get 1)))
                 (i64.or (i64.shl (i64.extend_i32_u (local.get 0)) (i64.const 32)) (i64.const 10))))",
        )
        .unwrap();
        let output = analyze(&wasm, vec![vec![], vec![1, 0x0203_0405]]).unwrap();
        assert_eq!(output, b"{}\x01\0\0\0\x05\x04\x03\x02");
    }

    #[test]
    fn a_plugin_cannot_run_forever_or_take_all_memory() {
        let endless = error("(loop (br 0)) (i32.const 0)", "(i64.const 0)", "");
        assert!(endless.contains("fuel"), "{endless}");
        let greedy = error("(memory.grow (i32.const 1024))", "(i64.const 0)", "");
        assert!(greedy.contains("limit"), "{greedy}");
    }

    #[test]
    fn a_plugin_can_import_only_fingerprints() {
        let import = "(import \"jelly\" \"open\" (func))";
        let undeclared = error("(i32.const 0)", "(i64.const 0)", import);
        assert!(undeclared.contains("open"), "{undeclared}");
    }

    #[test]
    fn addresses_from_a_plugin_are_checked() {
        for (alloc, analyze, expected) in [
            ("(i32.const -1)", "(i64.const 0)", "bad buffer"),
            ("(i32.const 65535)", "(i64.const 0)", "bad buffer"),
            ("(i32.const 0)", "(i64.const -1)", "too much"),
            (
                "(i32.const 0)",
                "(i64.const 0xffffffff00000001)",
                "bad address",
            ),
            (
                "(i32.const 0)",
                "(i64.const 0x0000ffff00000002)",
                "bad address",
            ),
        ] {
            let error = error(alloc, analyze, "");
            assert!(error.contains(expected), "{alloc} {analyze}: {error}");
        }
        for (arguments, expected) in [
            ("(i32.const 1) (i32.const 0)", "unknown item"),
            ("(i32.const 0) (i32.const -1)", "no room"),
            ("(i32.const 0) (i32.const 65525)", "no room"),
        ] {
            let analyze = format!("(call $fingerprint {arguments}) (i64.const 0)");
            let import = "(import \"jelly\" \"fingerprint\" (func $fingerprint (param i32 i32)))";
            let error = error("(i32.const 0)", &analyze, import);
            assert!(error.contains(expected), "{arguments}: {error}");
        }
    }

    #[test]
    fn a_module_for_another_version_is_refused() {
        let error = failure("(module (memory (export \"memory\") 1))");
        assert!(error.contains("version 1"), "{error}");
    }

    #[test]
    fn requests_stay_within_the_declared_hosts() {
        let hosts = ["api.example.org".to_owned()];
        assert!(permitted("https://api.example.org/v1?q=1", &hosts).is_ok());
        for url in [
            "http://api.example.org/",
            "https://api.example.org:8443/",
            "https://user@api.example.org/",
            "https://example.org/",
            "https://api.example.org.evil.example/",
            "https://127.0.0.1/",
            "file:///etc/passwd",
            "nonsense",
        ] {
            assert!(permitted(url, &hosts).is_err(), "{url}");
        }
        for (request, expected) in [
            (
                r#"{"url":"https://example.org/?key=secret"}"#,
                "may not connect to https://example.org",
            ),
            (
                r#"{"url":"https://api.example.org/","headers":{"Host":"other.example"}}"#,
                "header host",
            ),
            (
                r#"{"url":"https://api.example.org/","method":"DELETE"}"#,
                "GET and POST",
            ),
            (
                r#"{"url":"https://api.example.org/","file":"/etc/passwd"}"#,
                "bad request",
            ),
        ] {
            let error = format!(
                "{:#}",
                exchange(request.as_bytes(), &hosts, Instant::now()).unwrap_err()
            );
            assert!(
                error.contains(expected) && !error.contains("secret"),
                "{error}"
            );
        }
    }

    #[test]
    fn only_providers_reach_the_network() {
        let module = |rest: &str| {
            wat::parse_str(format!(
                "(module (import \"jelly\" \"http\" (func $http (param i32 i32) (result i64)))
                   (memory (export \"memory\") 1) (func (export \"jelly_abi_1\"))
                   (func (export \"alloc\") (param i32) (result i32) (i32.const 0))
                   (func (export \"analyze\") (param i32 i32) (result i64) {rest}))"
            ))
            .unwrap()
        };
        let error = analyze(&module("(i64.const 0)"), vec![]).unwrap_err();
        assert!(format!("{error:#}").contains("http"), "{error:#}");
        let request = |left| {
            let access = Access::Http {
                hosts: vec![],
                left,
                deadline: Instant::now(),
            };
            let input = br#"{"url":"https://example.org/"}"#;
            let wasm = module("(call $http (local.get 0) (local.get 1))");
            format!(
                "{:#}",
                call(&wasm, "analyze", input, access, 1_000_000).unwrap_err()
            )
        };
        assert!(request(1).contains("may not connect"));
        assert!(request(0).contains("too many requests"));
    }
}
