//! Jelly's tests. They run the release binary and check it over HTTP, as a client would.
//!
//!     cargo e2e suites            every API suite
//!     cargo e2e suites editor hls two of them
//!     cargo e2e help              everything else

#![recursion_limit = "512"] // Large json! tables.

use std::process::ExitCode;

mod harness;
mod runner;
mod suites;
mod tools;

/// A command. The first argument is its name.
pub type ToolMain = fn(Vec<String>) -> ExitCode;

fn help() {
    println!("usage: cargo e2e <command> [options]\n\n  {:19} run the API suites", "suites");
    println!("  {:19} send a suite's requests to Jelly and to Jellyfin at $JFRS_UPSTREAM", "compare <suite>");
    for (name, description, _) in tools::TOOLS {
        println!("  {name:19} {description}");
    }
    let names: Vec<_> = suites::COMPARISONS.iter().map(|(name, _)| *name).collect();
    println!("\nsuites with a comparison: {}", names.join(", "));
}

fn main() -> ExitCode {
    if let Some(code) = tools::jellyup::fake() {
        return code;
    }
    let mut arguments: Vec<String> = std::env::args().skip(1).collect();
    let command = arguments.first().cloned().unwrap_or_default();
    if command == "suites" {
        return runner::main(arguments);
    }
    if command == "compare" && arguments.len() > 1 {
        arguments.remove(0);
        if let Some((_, main)) = suites::COMPARISONS.iter().find(|(name, _)| *name == arguments[0]) {
            return main(arguments);
        }
    }
    if let Some((_, _, main)) = tools::TOOLS.iter().find(|(name, ..)| *name == command) {
        return main(arguments);
    }
    help();
    if matches!(command.as_str(), "help" | "--help" | "-h") { ExitCode::SUCCESS } else { ExitCode::from(2) }
}
