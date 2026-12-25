//! Which files of a directory are one title: the parts of a stack and the versions of a movie or
//! episode. Follows Jellyfin 12.4's `StackResolver` and `VideoListResolver`.
use crate::naming::{self, Library};
use fancy_regex::Regex;
use std::{cmp::Ordering, collections::HashMap, path::Path, sync::LazyLock};

/// One title. The numbers are positions in the list of files that was grouped.
#[derive(Debug, PartialEq)]
pub struct Title {
    pub main: usize,
    /// The files that continue `main`, in order.
    pub parts: Vec<usize>,
    /// Other versions of the same title, each with its own parts.
    pub versions: Vec<Title>,
    /// Set when the files share a name that is not the one of `main` alone.
    pub name: Option<String>,
}

impl Title {
    fn single(main: usize) -> Self {
        Self {
            main,
            parts: Vec::new(),
            versions: Vec::new(),
            name: None,
        }
    }
}

fn stem(file: &str) -> &str {
    file.rsplit_once('.').map_or(file, |(stem, _)| stem)
}

/// Splits `Film cd1.mkv` into the title, the kind of part and its number or letter.
fn part(file: &str) -> Option<(&str, String, &str, bool)> {
    static RULES: LazyLock<[Regex; 2]> = LazyLock::new(|| {
        ["[0-9]+", "[a-d]"].map(|number| {
            naming::compile(&format!(
                r"^(?<filename>.*?)(?:(?<=[\]\)\}}])|[ _.-]+)[\(\[]?(?<parttype>cd|dvd|part|pt|dis[ck])[ _.-]*(?<number>{number})[\)\]]?(?:\.[^.]+)?$"
            ))
        })
    });
    // Few names hold one of these words, so most never reach the patterns.
    let lower = file.to_ascii_lowercase();
    if !["cd", "dvd", "part", "pt", "disc", "disk"]
        .iter()
        .any(|word| lower.contains(word))
    {
        return None;
    }
    RULES.iter().enumerate().find_map(|(rule, pattern)| {
        let parts = pattern.captures(file).ok()??;
        Some((
            parts.name("filename")?.as_str(),
            parts.name("parttype")?.as_str().to_ascii_lowercase(),
            parts.name("number")?.as_str(),
            rule == 0,
        ))
    })
}

/// The stacks among `files`, as the shared name and the positions of the parts.
fn stacks(files: &[&str]) -> Vec<(String, Vec<usize>)> {
    struct Stack<'a> {
        name: &'a str,
        kind: String,
        numeric: bool,
        parts: Vec<(String, usize)>,
    }
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.sort_by(|a, b| files[*a].cmp(files[*b]));
    let mut found: Vec<Stack> = Vec::new();
    for file in order {
        let Some((name, kind, number, numeric)) = part(files[file]) else {
            continue;
        };
        let number = number.to_ascii_lowercase();
        match found.iter_mut().find(|stack| stack.name == name) {
            None => found.push(Stack {
                name,
                kind,
                numeric,
                parts: vec![(number, file)],
            }),
            Some(stack)
                if stack.kind == kind
                    && stack.numeric == numeric
                    && stack.parts.iter().all(|(known, _)| *known != number) =>
            {
                stack.parts.push((number, file));
            }
            Some(_) => (),
        }
    }
    found
        .into_iter()
        .filter(|stack| stack.parts.len() > 1)
        .map(|mut stack| {
            // The tenth part plays after the second.
            stack.parts.sort_by(|a, b| natural(&a.0, &b.0));
            let parts = stack.parts.into_iter().map(|(_, file)| file).collect();
            (stack.name.to_owned(), parts)
        })
        .collect()
}

/// Compares names with their numbers read as numbers, so `720p` stands before `1080p`.
fn natural(left: &str, right: &str) -> Ordering {
    fn chunks(text: &str) -> Vec<(Option<u128>, String)> {
        let mut chunks: Vec<(Option<u128>, String)> = Vec::new();
        for c in text.chars().flat_map(char::to_lowercase) {
            let digit = c.is_ascii_digit();
            match chunks.last_mut() {
                Some((number, chunk)) if number.is_some() == digit => chunk.push(c),
                _ => chunks.push((digit.then_some(0), c.to_string())),
            }
        }
        for (number, chunk) in &mut chunks {
            if number.is_some() {
                *number = Some(chunk.parse().unwrap_or(u128::MAX));
                chunk.clear();
            }
        }
        chunks
    }
    chunks(left).cmp(&chunks(right))
}

/// Joins the versions of one title. The first is what clients show and play by default.
fn versions(mut titles: Vec<Title>, files: &[&str], folder: Option<&str>) -> Title {
    static RESOLUTION: LazyLock<Regex> = LazyLock::new(|| naming::compile("[0-9]{2}[0-9]+[ip]"));
    if titles.len() > 1 {
        titles.sort_by_cached_key(|title| {
            let name = stem(files[title.main]);
            let resolution = RESOLUTION
                .find(name)
                .ok()
                .flatten()
                .map(|found| found.as_str().to_owned());
            Rank(resolution, name.to_owned())
        });
    }
    let main = folder
        .and_then(|folder| {
            titles
                .iter()
                .position(|title| stem(files[title.main]) == folder)
        })
        .or_else(|| titles.iter().position(|title| !title.parts.is_empty()))
        .unwrap_or(0);
    let mut main = titles.remove(main);
    main.versions = titles;
    if let Some(folder) = folder {
        main.name = Some(folder.to_owned());
    }
    main
}

/// Higher resolutions first, then names. Names without a resolution come last.
#[derive(PartialEq, Eq)]
struct Rank(Option<String>, String);

impl PartialOrd for Rank {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Rank {
    fn cmp(&self, other: &Self) -> Ordering {
        let resolution = match (&self.0, &other.0) {
            (Some(left), Some(right)) => natural(right, left),
            (left, right) => right.is_some().cmp(&left.is_some()),
        };
        resolution.then_with(|| natural(&self.1, &other.1))
    }
}

/// Whether a file named `file` in `folder` can be a version of the movie `folder` names.
fn is_version(folder: &str, file: &str) -> bool {
    let Some(start) = file.get(..folder.len()) else {
        return false;
    };
    if start.to_lowercase() != folder.to_lowercase() {
        return false;
    }
    let rest = file[folder.len()..].trim();
    let rest = naming::clean(rest).unwrap_or_else(|| rest.to_owned());
    let rest = rest.trim();
    rest.is_empty()
        || rest.starts_with(['-', '_', '.'])
        || rest
            .strip_prefix('[')
            .is_some_and(|rest| rest.contains(']'))
}

/// What makes two files the same episode.
fn episode_key(path: &str) -> Option<String> {
    let found = naming::episode(path)?;
    if let Some(date) = found.date {
        return Some(format!("D{date}"));
    }
    Some(format!("S{}E{}", found.season?, found.number?))
}

/// Groups the videos of one directory, without its extras. `dir` is the path below the media root.
pub fn group(dir: &Path, files: &[&str], library: Option<Library>) -> Vec<Title> {
    let mut titles = Vec::new();
    let mut stacked = vec![false; files.len()];
    for (name, parts) in stacks(files) {
        for file in &parts {
            stacked[*file] = true;
        }
        titles.push(Title {
            main: parts[0],
            parts: parts[1..].to_vec(),
            versions: Vec::new(),
            name: Some(name),
        });
    }
    titles.extend(
        (0..files.len())
            .filter(|file| !stacked[*file])
            .map(Title::single),
    );
    let folder = dir.file_name().unwrap_or_default().to_string_lossy();
    match library {
        Some(Library::HomeVideos) | None => titles,
        Some(Library::Movies) => {
            let same_title = folder.chars().count() > 1
                && !titles.is_empty()
                && titles
                    .iter()
                    .all(|title| is_version(&folder, stem(files[title.main])))
                && titles
                    .iter()
                    .map(|title| naming::title(stem(files[title.main])).year)
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    == 1;
            if same_title {
                vec![versions(titles, files, Some(&folder))]
            } else {
                titles
            }
        }
        Some(Library::Shows) => {
            if titles.len() < 2 {
                return titles;
            }
            let mut grouped = Vec::new();
            let mut episodes: HashMap<String, Vec<Title>> = HashMap::new();
            let mut order = Vec::new();
            for title in titles {
                let path = dir.join(files[title.main]);
                let Some(key) = episode_key(&path.to_string_lossy()) else {
                    grouped.push(title);
                    continue;
                };
                episodes
                    .entry(key.clone())
                    .or_insert_with(|| {
                        order.push(key);
                        Vec::new()
                    })
                    .push(title);
            }
            grouped.extend(
                order
                    .iter()
                    .filter_map(|key| episodes.remove(key))
                    .map(|titles| versions(titles, files, None)),
            );
            grouped
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each title as `main+part/version+part`.
    fn names(dir: &str, files: &[&str], library: Library) -> Vec<String> {
        fn text(title: &Title, files: &[&str]) -> String {
            let parts = title.parts.iter().map(|part| files[*part]);
            let own: Vec<_> = [files[title.main]].into_iter().chain(parts).collect();
            let others = title.versions.iter().map(|other| text(other, files));
            [own.join("+")]
                .into_iter()
                .chain(others)
                .collect::<Vec<_>>()
                .join("/")
        }
        let titles = group(Path::new(dir), files, Some(library));
        titles.iter().map(|title| text(title, files)).collect()
    }

    #[test]
    fn stacked_files_are_one_title() {
        for (files, expected) in [
            (
                &["A-cd2.mp4", "A-cd1.mp4"][..],
                &["A-cd1.mp4+A-cd2.mp4"][..],
            ),
            (
                &["A part a.mkv", "A part b.mkv"],
                &["A part a.mkv+A part b.mkv"],
            ),
            (
                &["A (disc 1).mkv", "A (disc 2).mkv"],
                &["A (disc 1).mkv+A (disc 2).mkv"],
            ),
            (&["A cd1.mkv", "A dvd2.mkv"], &["A cd1.mkv", "A dvd2.mkv"]),
            (&["A cd1.mkv", "B cd2.mkv"], &["A cd1.mkv", "B cd2.mkv"]),
        ] {
            assert_eq!(names("movies", files, Library::Movies), expected);
        }
    }

    #[test]
    fn versions_need_the_name_of_the_folder() {
        let folder = "movies/Film (2019)";
        for (files, expected) in [
            (
                &[
                    "Film (2019) - 720p.mkv",
                    "Film (2019) - 1080p.mkv",
                    "Film (2019) - Cut.mkv",
                ][..],
                &["Film (2019) - 1080p.mkv/Film (2019) - 720p.mkv/Film (2019) - Cut.mkv"][..],
            ),
            (
                &["Film (2019) [4k].mkv", "Film (2019).mkv"],
                &["Film (2019).mkv/Film (2019) [4k].mkv"],
            ),
            (
                &["Film (2019).mkv", "Other (2019).mkv"],
                &["Film (2019).mkv", "Other (2019).mkv"],
            ),
            (
                &["Film (2019).mkv", "Film (2019) Two.mkv"],
                &["Film (2019).mkv", "Film (2019) Two.mkv"],
            ),
        ] {
            assert_eq!(names(folder, files, Library::Movies), expected);
        }
    }

    #[test]
    fn episodes_with_one_number_are_versions() {
        assert_eq!(
            names(
                "tv/Show/Season 1",
                &[
                    "Show S01E01 720p.mkv",
                    "Show S01E02.mkv",
                    "Show S01E01 1080p.mkv"
                ],
                Library::Shows
            ),
            [
                "Show S01E01 1080p.mkv/Show S01E01 720p.mkv",
                "Show S01E02.mkv"
            ]
        );
    }
}
