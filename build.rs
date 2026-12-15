//! Collects the route templates `src/canonical.rs` matches requests against: every literal passed
//! to `.route(` in `src/`, then every path in `docs/operations.tsv`, which also covers the routes
//! Jelly registers from computed strings.

use std::{fs, path::Path};

fn literals(directory: &Path, found: &mut Vec<String>) {
    let mut entries: Vec<_> = fs::read_dir(directory)
        .expect("read src")
        .map(|entry| entry.expect("read src entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            literals(&path, found);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            let text = fs::read_to_string(&path).expect("read source");
            for (start, _) in text.match_indices(".route(") {
                let rest = text[start + ".route(".len()..].trim_start();
                if let Some(literal) = rest.strip_prefix('"')
                    && let Some(end) = literal.find('"')
                {
                    found.push(literal[..end].to_owned());
                }
            }
        }
    }
}

fn main() {
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=docs/operations.tsv");
    let mut templates = Vec::new();
    literals(Path::new("src"), &mut templates);
    let inventory = fs::read_to_string("docs/operations.tsv").expect("read docs/operations.tsv");
    templates.extend(
        inventory
            .lines()
            .skip(1)
            .filter_map(|line| line.split('\t').nth(1))
            .map(str::to_owned),
    );
    let mut unique = Vec::new();
    for template in templates {
        if template.starts_with('/') && !unique.contains(&template) {
            unique.push(template);
        }
    }
    let out = Path::new(&std::env::var("OUT_DIR").expect("OUT_DIR")).join("routes.rs");
    fs::write(
        out,
        format!("pub const TEMPLATES: &[&str] = &{unique:?};\n"),
    )
    .expect("write routes.rs");
}
