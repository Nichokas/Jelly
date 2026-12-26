//! Commands outside the suites: comparisons with Jellyfin, fuzzing, stress, benchmarks and reports.

use crate::ToolMain;

mod benchmark;
mod browser;
mod client_flows;
mod client_outcomes;
mod client_report;
mod compare_clients;
mod diff_params;
mod extract_bodies;
mod extract_ratings;
mod figures;
mod fuzz_auth;
mod fuzz_inputs;
mod import;
pub mod jellyup;
mod jellyup_live;
mod lowspec;
mod parameter_outcomes;
mod plugin_wasm;
mod proc;
mod provider_icons;
mod response_contract;
mod route_table;
mod search_parity;
mod slow_disk;
mod spec_drift;
mod stress;
mod stress_playback;
mod stress_races;
mod stress_scale;
mod stress_syncplay;
mod web_e2e;
mod web_smoke;

pub const TOOLS: &[(&str, &str, ToolMain)] = &[
    ("import", "import a Jellyfin server into Jelly", import::main),
    ("jellyup", "check scripts/jellyup against fake services", jellyup::main),
    ("jellyup-live", "swap a real Jellyfin for Jelly and back with jellyup", jellyup_live::main),
    ("diff-params", "compare parameters, bodies and errors with Jellyfin", diff_params::main),
    ("parameter-outcomes", "compare stateful outcomes with Jellyfin", parameter_outcomes::main),
    ("client-flows", "replay recorded client sessions on both servers", client_flows::main),
    ("client-outcomes", "check a client-flows report", client_outcomes::main),
    ("search-parity", "compare search results with Jellyfin", search_parity::main),
    ("web-smoke", "play a film in Jellyfin Web", web_smoke::main),
    ("web-e2e", "run the Jellyfin Web scenarios", web_e2e::main),
    ("spec-drift", "compare the pinned specification with the latest release", spec_drift::main),
    ("fuzz-auth", "probe access control", fuzz_auth::main),
    ("fuzz-inputs", "send malformed input", fuzz_inputs::main),
    ("stress-playback", "hold streams and conversions open", stress_playback::main),
    ("stress-races", "race writes against each other", stress_races::main),
    ("stress-scale", "index and browse a large library", stress_scale::main),
    ("stress-syncplay", "measure SyncPlay drift", stress_syncplay::main),
    ("benchmark", "measure both servers under systemd limits", benchmark::main),
    ("lowspec", "compare two Jelly builds on a slow disk with little memory", lowspec::main),
    ("slow-disk", "attach a block device as slow as a hard disk, for lowspec", slow_disk::main),
    ("compare-clients", "measure concurrent requests on both servers", compare_clients::main),
    ("client-report", "render compare-clients samples as HTML", client_report::main),
    ("figures", "draw the README and findings figures", figures::main),
    ("provider-icons", "draw the metadata provider tiles", provider_icons::main),
    ("extract-ratings", "rebuild src/access/ratings.json from a Jellyfin release", extract_ratings::main),
    ("extract-bodies", "rebuild src/body/types.json from a Jellyfin release", extract_bodies::main),
    ("plugin-wasm", "rebuild the bundled plugin, or compare it with --check", plugin_wasm::main),
    ("route-table", "rebuild docs/routes.tsv from decompiled controllers", route_table::main),
];
