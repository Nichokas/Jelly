//! Describes how Jelly's run differs from Jellyfin's.

use std::collections::{BTreeMap, BTreeSet};

use indexmap::{IndexMap, IndexSet};
use jiff::Timestamp;

use super::record::{Report, Requests, Scenario};
use crate::harness::Json;

fn find<'a>(report: &'a Report, name: &str) -> Option<&'a Scenario> {
    report.scenarios.iter().find(|scenario| scenario.name == name)
}

fn mark(scenario: Option<&Scenario>) -> &'static str {
    match scenario.map(|scenario| scenario.ok) {
        None => "missing",
        Some(None) => "skip",
        Some(Some(true)) => "PASS",
        Some(Some(false)) => "FAIL",
    }
}

fn cut(text: &str, length: usize) -> String {
    text.chars().take(length).collect()
}

/// `['a', 'b']`, sorted.
fn list<'a>(values: impl IntoIterator<Item = &'a String>) -> String {
    let values: BTreeSet<_> = values.into_iter().map(|value| format!("'{value}'")).collect();
    format!("[{}]", values.into_iter().collect::<Vec<_>>().join(", "))
}

/// The keys of both maps, sorted.
fn keys<'a, T>(a: &'a IndexMap<String, T>, b: &'a IndexMap<String, T>) -> BTreeSet<&'a String> {
    a.keys().chain(b.keys()).collect()
}

/// Differences between the JSON bodies of one endpoint over the whole run.
#[derive(Default)]
struct Gap {
    missing: BTreeSet<String>,
    types: BTreeSet<String>,
    null: BTreeSet<String>,
    extra: BTreeSet<String>,
}

impl Gap {
    fn add(&mut self, theirs: &Requests, ours: &Requests) {
        let join = |kinds: &IndexSet<String>| kinds.iter().map(String::as_str).collect::<Vec<_>>().join("/");
        let only_null = |kinds: &IndexSet<String>| kinds.iter().all(|kind| kind == "null");
        for (path, kinds) in &theirs.shape {
            let Some(found) = ours.shape.get(path) else {
                if only_null(kinds) { &mut self.null } else { &mut self.missing }.insert(path.clone());
                continue;
            };
            if kinds.is_disjoint(found) && !kinds.contains("null") && !found.contains("null") {
                self.types.insert(format!("{path} {}→{}", join(kinds), join(found)));
            } else if !only_null(kinds) && only_null(found) {
                self.types.insert(format!("{path} {}→null", join(kinds)));
            }
        }
        self.extra.extend(ours.shape.keys().filter(|path| !theirs.shape.contains_key(*path)).cloned());
    }
}

fn sample(requests: &Requests) -> String {
    requests.sample.as_ref().map_or(String::new(), |sample| format!(" `{sample}`"))
}

/// Compares the statuses that an endpoint answered. `None` means nothing worth a line.
fn statuses(key: &str, theirs: Option<&Requests>, ours: Option<&Requests>) -> Option<String> {
    let split = |requests: &Requests| -> (BTreeSet<String>, BTreeSet<String>) {
        requests.status.keys().cloned().partition(|status| status.as_str() < "400")
    };
    let all = |requests: &Requests| list(requests.status.keys());
    let (theirs, ours) = match (theirs, ours) {
        (Some(theirs), Some(ours)) => (theirs, ours),
        (Some(theirs), None) => return Some(format!("- Only Jellyfin requested `{key}` → {}", all(theirs))),
        (None, Some(ours)) => {
            let sample = if split(ours).1.is_empty() { String::new() } else { sample(ours) };
            return Some(format!("- Only Jelly requested `{key}` → {}{sample}", all(ours)));
        }
        (None, None) => return None,
    };
    let ((their_good, their_bad), (our_good, our_bad)) = (split(theirs), split(ours));
    let line = format!("- Status `{key}`: Jellyfin {} vs Jelly {}", all(theirs), all(ours));
    if !our_bad.is_subset(&their_bad) || !their_good.is_empty() && our_good.is_empty() {
        Some(line + &sample(ours))
    } else if !their_bad.is_subset(&our_bad) {
        Some(line + " (Jellyfin failed)")
    } else {
        None
    }
}

fn compare(theirs: &Scenario, ours: &Scenario) -> Vec<String> {
    let mut lines = Vec::new();
    for (name, scenario) in [("Jellyfin", theirs), ("Jelly", ours)] {
        if let Some(error) = scenario.error.as_ref().filter(|_| scenario.ok != Some(true)) {
            lines.push(format!("- {name} error: {error}"));
        }
    }
    for key in keys(&theirs.seen, &ours.seen) {
        let value = |scenario: &Scenario| scenario.seen.get(key).cloned().unwrap_or_default();
        let (a, b) = (value(theirs), value(ours));
        if a != b {
            let show = |value: &Json| cut(&value.to_string(), 300);
            lines.push(format!("- Rendered `{key}`: Jellyfin `{}` vs Jelly `{}`", show(&a), show(&b)));
        }
    }
    let failed = |scenario: &Scenario| scenario.failed.iter().cloned().collect::<IndexSet<_>>();
    for (kind, theirs, ours) in [
        ("console", &theirs.console, &ours.console),
        ("page_errors", &theirs.page_errors, &ours.page_errors),
        ("failed", &failed(theirs), &failed(ours)),
    ] {
        let only = |a: &IndexSet<String>, b: &IndexSet<String>, name: &str, limit| {
            let messages = a.difference(b).take(limit);
            messages.map(|text| format!("- {kind} only on {name}: `{}`", cut(text, 240))).collect::<Vec<_>>()
        };
        lines.extend(only(ours, theirs, "Jelly", 8));
        lines.extend(only(theirs, ours, "Jellyfin", 4));
    }
    let types = |scenario: &Scenario| list(scenario.ws.keys());
    if types(theirs) != types(ours) {
        lines.push(format!("- WebSocket types: Jellyfin {} vs Jelly {}", types(theirs), types(ours)));
    }
    let endpoints = keys(&theirs.requests, &ours.requests).into_iter();
    lines.extend(endpoints.filter_map(|key| statuses(key, theirs.requests.get(key), ours.requests.get(key))));
    lines
}

pub fn markdown(jelly: &Report, jellyfin: &Report) -> String {
    let mut lines = vec![
        "# Jellyfin Web differential run\n".to_string(),
        format!("Generated {} UTC by `cargo e2e web-e2e`.\n", Timestamp::now().strftime("%Y-%m-%d %H:%M")),
        "| Scenario | Jellyfin 12.4 | Jelly | Notes |\n| --- | --- | --- | --- |".into(),
    ];
    let names: IndexSet<_> =
        jellyfin.scenarios.iter().chain(&jelly.scenarios).map(|scenario| scenario.name.as_str()).collect();
    for name in &names {
        let ours = find(jelly, name);
        let notes = ours.into_iter().flat_map(|scenario| scenario.error.iter().chain(&scenario.notes));
        let notes = notes.filter(|note| !note.is_empty()).cloned().collect::<Vec<_>>().join("; ");
        let (theirs, ours) = (mark(find(jellyfin, name)), mark(ours));
        lines.push(format!("| {name} | {theirs} | {ours} | {} |", cut(&notes, 200).replace('|', "/")));
    }
    let passed = |report: &Report| format!("{}/{}", report.passed(), report.scenarios.len());
    lines.push(format!("\nPassed: Jellyfin {}, Jelly {}.\n", passed(jellyfin), passed(jelly)));

    let mut gaps: BTreeMap<&String, Gap> = BTreeMap::new();
    for name in &names {
        let (Some(theirs), Some(ours)) = (find(jellyfin, name), find(jelly, name)) else { continue };
        let section = compare(theirs, ours);
        if !section.is_empty() {
            lines.push(format!("## {name}\n\n{}\n", section.join("\n")));
        }
        for (key, requests) in &theirs.requests {
            if let Some(found) = ours.requests.get(key) {
                gaps.entry(key).or_default().add(requests, found);
            }
        }
    }
    lines.push(
        "## JSON field differences by endpoint\n\n\
         Paths use `[]` for list items. \"null\" lists fields Jellyfin sends as null that Jelly omits.\n"
            .into(),
    );
    for (key, gap) in gaps {
        let kinds = [("missing", gap.missing), ("type", gap.types), ("null", gap.null), ("extra", gap.extra)];
        let describe = |(label, paths): &(&str, BTreeSet<String>)| {
            let shown: Vec<_> = paths.iter().take(60).map(|path| format!("`{path}`")).collect();
            let more = if paths.len() > 60 { " …" } else { "" };
            format!("- {label} ({}): {}{more}\n", paths.len(), shown.join(", "))
        };
        let found: String = kinds.iter().filter(|(_, paths)| !paths.is_empty()).map(describe).collect();
        if !found.is_empty() {
            lines.push(format!("### `{key}`\n{found}"));
        }
    }
    lines.join("\n")
}
