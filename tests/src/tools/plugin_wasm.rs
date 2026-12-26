//! Builds the bundled plugin into `src/plugins/intro_skipper/intro_skipper.wasm`.

use std::path::PathBuf;
use std::process::{Command, ExitCode};

use crate::harness::{output, read, repository, write};

/// Another compiler gives other bytes. The `plugin` job in ci.yml installs the same version.
const RUST: &str = "1.100.1";
const TARGET: &str = "wasm32-unknown-unknown";

fn rustc(argument: &[&str]) -> String {
    String::from_utf8(output(Command::new("rustc").args(argument), b"")).expect("rustc prints text")
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let version = rustc(&["-vV"]);
    if !version.contains(&format!("\nrelease: {RUST}\n")) {
        eprintln!("the plugin needs Rust {RUST}. Run this with RUSTUP_TOOLCHAIN={RUST}");
        return ExitCode::FAILURE;
    }
    // Panic messages name source files, so Cargo's home and Rust's sources get fixed names.
    let commit = version.lines().find_map(|line| line.strip_prefix("commit-hash: ")).expect("rustc has a commit");
    let home = std::env::var("CARGO_HOME")
        .unwrap_or_else(|_| format!("{}/.cargo", std::env::var("HOME").expect("HOME is set")));
    let flags = [
        format!("--remap-path-prefix={home}=/cargo"),
        format!("--remap-path-prefix={}/lib/rustlib/src/rust=/rustc/{commit}", rustc(&["--print", "sysroot"]).trim()),
    ];
    let target = std::env::var_os("CARGO_TARGET_DIR").map_or("target".into(), PathBuf::from);
    let mut cargo = Command::new("cargo");
    cargo.args(["build", "--locked", "--package", "intro-skipper", "--profile", "plugin", "--target", TARGET]);
    cargo.current_dir(repository()).env("CARGO_ENCODED_RUSTFLAGS", flags.join("\u{1f}"));
    output(&mut cargo, b"");
    let built = read(repository().join(target).join(TARGET).join("plugin/intro_skipper.wasm"));

    let committed = repository().join("src/plugins/intro_skipper/intro_skipper.wasm");
    if !arguments.iter().any(|argument| argument == "--check") {
        write(committed, built);
    } else if read(committed) != built {
        eprintln!("intro_skipper.wasm does not match its source. Run cargo e2e plugin-wasm");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
