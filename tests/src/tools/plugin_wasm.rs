//! Builds the plugins. Jelly bundles Intro Skipper. The others are published: servers read
//! `plugins/manifest.json` and their modules from the `main` branch.
//!
//! A published version never changes, because servers compare its checksum. To change a plugin,
//! raise the version in its `plugin.json` and describe the change in its `CHANGELOG.md`.

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, ExitCode};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::harness::{output, read, read_text, repository, write};

/// Another compiler gives other bytes. The `plugins` job in ci.yml installs the same version.
const RUST: &str = "1.100.1";
const TARGET: &str = "wasm32-unknown-unknown";
const BUNDLED: &str = "src/plugins/intro_skipper/intro_skipper.wasm";
/// Each has a directory and a workspace of its own in `plugins/`. The second value is its category
/// in the catalog.
const PUBLISHED: [(&str, &str); 1] = [("open-subtitles", "Subtitles")];
const SOURCE: &str = "https://raw.githubusercontent.com/Nichokas/Jelly/main/plugins";

fn rustc(argument: &[&str]) -> String {
    String::from_utf8(output(Command::new("rustc").args(argument), b"")).expect("rustc prints text")
}

fn build(package: &str, workspace: &Path, flags: &[String]) -> Vec<u8> {
    let target = std::env::var_os("CARGO_TARGET_DIR").unwrap_or_else(|| OsString::from("target"));
    let target = repository().join(target);
    let mut cargo = Command::new("cargo");
    cargo.args(["build", "--locked", "--package", package, "--profile", "plugin", "--target", TARGET]);
    cargo.current_dir(workspace).env("CARGO_TARGET_DIR", &target).env("CARGO_ENCODED_RUSTFLAGS", flags.join("\u{1f}"));
    output(&mut cargo, b"");
    read(target.join(TARGET).join("plugin").join(format!("{}.wasm", package.replace('-', "_"))))
}

/// Puts the plugin's current version in the manifest. Returns the module's path in `plugins/`.
fn list(manifest: &mut Vec<Value>, plugin: &str, category: &str, module: &[u8]) -> String {
    let directory = repository().join("plugins").join(plugin);
    let about: Value = serde_json::from_slice(&read(directory.join("plugin.json"))).expect("plugin.json is valid");
    let version = about["version"].as_str().expect("the plugin has a version");
    let file = |version: &str| format!("modules/{plugin}-{version}.wasm");
    let source = |version: &str| format!("{SOURCE}/{}", file(version));
    let checksum = |module: &[u8]| format!("{:x}", Sha256::digest(module));
    let changelog = read_text(directory.join("CHANGELOG.md"));
    let change = changelog.lines().find_map(|line| line.strip_prefix(&format!("- {version}: ")));
    let release = json!({
        "version": version,
        "changelog": change.unwrap_or_else(|| panic!("CHANGELOG.md of {plugin} has no line for {version}")),
        "targetAbi": "jelly-1",
        "sourceUrl": source(version),
        "checksum": checksum(module),
    });
    let index = manifest.iter().position(|entry| entry["guid"] == about["id"]).unwrap_or_else(|| {
        manifest.push(json!({"versions": []}));
        manifest.len() - 1
    });
    let mut versions = manifest[index]["versions"].as_array().expect("an entry has versions").clone();
    match versions.iter_mut().find(|known| known["version"] == release["version"]) {
        Some(known) => *known = release,
        None => versions.insert(0, release),
    }
    // CI keeps published modules from changing, so this keeps their entries from pointing elsewhere.
    for old in versions.iter().filter(|known| known["version"] != version) {
        let number = old["version"].as_str().expect("a version is text");
        let module = read(repository().join("plugins").join(file(number)));
        assert_eq!(old["sourceUrl"], source(number), "{plugin} {number} has another address");
        assert_eq!(old["checksum"], checksum(&module), "{plugin} {number} has another checksum");
    }
    manifest[index] = json!({
        "guid": about["id"],
        "name": about["name"],
        "description": about["description"],
        "overview": about["description"],
        "owner": "Jelly",
        "category": category,
        "versions": versions,
    });
    file(version)
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let version = rustc(&["-vV"]);
    if !version.contains(&format!("\nrelease: {RUST}\n")) {
        eprintln!("the plugins need Rust {RUST}. Run this with RUSTUP_TOOLCHAIN={RUST}");
        return ExitCode::FAILURE;
    }
    // Panic messages name source files, so Cargo's home and Rust's sources get fixed names.
    let commit = version.lines().find_map(|line| line.strip_prefix("commit-hash: ")).expect("rustc has a commit");
    let home = std::env::var("CARGO_HOME")
        .unwrap_or_else(|_| format!("{}/.cargo", std::env::var("HOME").expect("HOME is set")));
    let mut flags = vec![
        format!("--remap-path-prefix={home}=/cargo"),
        format!("--remap-path-prefix={}/lib/rustlib/src/rust=/rustc/{commit}", rustc(&["--print", "sysroot"]).trim()),
    ];
    let mut files = vec![(BUNDLED.to_string(), build("intro-skipper", repository(), &flags))];
    // Stripping would remove what a published plugin says about itself.
    flags.push("-Clink-arg=--keep-section=jelly".into());
    let path = repository().join("plugins/manifest.json");
    let mut manifest = serde_json::from_slice(&read(path)).expect("the manifest is a list");
    for (plugin, category) in PUBLISHED {
        let module = build(plugin, &repository().join("plugins").join(plugin), &flags);
        files.push((format!("plugins/{}", list(&mut manifest, plugin, category, &module)), module));
    }
    let manifest = serde_json::to_string_pretty(&manifest).expect("JSON can be written") + "\n";
    files.push(("plugins/manifest.json".into(), manifest.into_bytes()));

    let check = arguments.iter().any(|argument| argument == "--check");
    let mut current = true;
    for (file, contents) in files {
        let committed = repository().join(&file);
        if !check {
            write(committed, contents);
        } else if !committed.exists() || read(committed) != contents {
            eprintln!(
                "{file} does not match its source. Run cargo e2e plugin-wasm, after raising the version in \
                 plugin.json if this one is published"
            );
            current = false;
        }
    }
    if current { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
