//! `.ignore` files, which hide a folder from the library. An empty one hides everything beside and
//! below it. One with lines hides what they match, in the syntax of `.gitignore`.
use regex_lite::Regex;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
};

/// Larger files are not lists somebody wrote.
const MAX_BYTES: u64 = 1024 * 1024;

struct Rule {
    pattern: Regex,
    /// `!pattern` shows again what an earlier line hid.
    shows: bool,
    folders_only: bool,
    /// A pattern with a slash starts at the folder of the file. Others match at any depth.
    anchored: bool,
}

struct Rules {
    folder: PathBuf,
    lines: Vec<Rule>,
    /// Nothing is written in the file, or nothing that can be read.
    empty: bool,
}

/// The rules met during one walk, by folder.
#[derive(Default)]
pub struct Ignored {
    folders: HashMap<PathBuf, Option<Rc<Rules>>>,
}

impl Ignored {
    /// Whether a file or folder under `root` is hidden. Only the closest `.ignore` counts.
    pub fn hides(&mut self, root: &Path, path: &Path, is_folder: bool) -> bool {
        let folder = if is_folder { Some(path) } else { path.parent() };
        folder
            .and_then(|folder| self.of(root, folder))
            .is_some_and(|rules| rules.hide(path, is_folder))
    }

    fn of(&mut self, root: &Path, folder: &Path) -> Option<Rc<Rules>> {
        if let Some(known) = self.folders.get(folder) {
            return known.clone();
        }
        let rules = Rules::read(folder).map(Rc::new).or_else(|| {
            let parent = folder.parent().filter(|_| folder != root)?;
            self.of(root, parent)
        });
        self.folders.insert(folder.to_owned(), rules.clone());
        rules
    }
}

impl Rules {
    fn read(folder: &Path) -> Option<Self> {
        let file = folder.join(".ignore");
        let metadata = file.symlink_metadata().ok()?;
        if !metadata.is_file() || metadata.len() > MAX_BYTES {
            return None;
        }
        let text = std::fs::read(&file).ok()?;
        Some(Self::parse(folder, &String::from_utf8_lossy(&text)))
    }

    fn parse(folder: &Path, text: &str) -> Self {
        let text = text.trim_start_matches('\u{feff}');
        let written = text.lines().map(str::trim).filter(|line| !line.is_empty());
        let comments = written.clone().any(|line| line.starts_with('#'));
        let rules = written.filter(|line| !line.starts_with('#'));
        // Truncation could expose files hidden by a later rule.
        if rules
            .clone()
            .enumerate()
            .any(|(i, line)| i >= 512 || line.len() > 512)
        {
            return Self {
                folder: folder.to_owned(),
                empty: true,
                lines: Vec::new(),
            };
        }
        let lines: Vec<_> = rules
            .filter_map(|line| {
                let (shows, line) = match line.strip_prefix('!') {
                    Some(rest) => (true, rest),
                    None => (false, line),
                };
                let pattern = line.trim_end_matches('/');
                Some(Rule {
                    shows,
                    folders_only: pattern.len() < line.len(),
                    anchored: pattern.contains('/'),
                    pattern: compile(pattern.trim_start_matches('/'))?,
                })
            })
            .collect();
        Self {
            folder: folder.to_owned(),
            empty: lines.is_empty() && !comments,
            lines,
        }
    }

    fn hide(&self, path: &Path, is_folder: bool) -> bool {
        if self.empty {
            return true;
        }
        let Some(relative) = path.strip_prefix(&self.folder).ok().and_then(Path::to_str) else {
            return false;
        };
        // The patterns are about what is inside the folder of the file.
        if relative.is_empty() {
            return false;
        }
        let name = relative.rsplit('/').next().unwrap_or(relative);
        // The last line that matches decides.
        (self.lines.iter().rev())
            .filter(|rule| is_folder || !rule.folders_only)
            .find(|rule| {
                let text = if rule.anchored { relative } else { name };
                rule.pattern.is_match(text)
            })
            .is_some_and(|rule| !rule.shows)
    }
}

/// The pattern as a regular expression without regard to case, which takes linear time whatever somebody wrote. `*` and
/// `?` stay inside one name and `**` crosses folders. Nothing for a pattern that means nothing.
fn compile(pattern: &str) -> Option<Regex> {
    let mut text = String::from("(?i)^");
    let mut rest = pattern;
    while let Some(next) = rest.chars().next() {
        let mut taken = next.len_utf8();
        match next {
            '*' if rest.starts_with("**/") => {
                text.push_str("(?:.*/)?");
                taken = 3;
            }
            '*' if rest.starts_with("**") => {
                text.push_str(".*");
                taken = 2;
            }
            '*' => text.push_str("[^/]*"),
            '?' => text.push_str("[^/]"),
            '[' => {
                // A bracket that comes first is one of the letters.
                let first = 1 + usize::from(rest[1..].starts_with(['!', '^']));
                let end = rest.char_indices().skip(first + 1).find(|(_, c)| *c == ']');
                let end = end.map(|(at, _)| at)?;
                let letters = rest[first..end].replace('\\', "\\\\").replace('[', "\\[");
                let letters = match letters.strip_prefix(']') {
                    Some(more) => format!("\\]{more}"),
                    None => letters,
                };
                text.push_str(if first > 1 { "[^" } else { "[" });
                text.push_str(&letters);
                text.push(']');
                taken = end + 1;
            }
            '\\' => {
                let letter = rest[1..].chars().next()?;
                text.push_str(&regex_lite::escape(letter.encode_utf8(&mut [0; 4])));
                taken += letter.len_utf8();
            }
            letter => text.push_str(&regex_lite::escape(letter.encode_utf8(&mut [0; 4]))),
        }
        rest = &rest[taken..];
    }
    text.push('$');
    Regex::new(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_hide_and_show() {
        let folder = Path::new("/media/Films");
        let hidden = |text: &str, path: &str, is_folder| {
            Rules::parse(folder, text).hide(&folder.join(path), is_folder)
        };
        assert!(hidden(&"*.mp4\n".repeat(513), "Film.mkv", false));
        assert!(hidden(&"a".repeat(513), "Film.mkv", false));
        assert!(!hidden(&"a".repeat(512), "Film.mkv", false));
        for (text, path, is_folder, expected) in [
            ("", "Film.mkv", false, true),
            ("# note\n", "Film.mkv", false, false),
            ("[", "Film.mkv", false, true),
            ("*.MKV", "Film.mkv", false, true),
            ("*.mkv", "Deep/Film.mkv", false, true),
            ("*.mkv", "Film.mp4", false, false),
            ("*.mkv\n!Kept*", "Kept.mkv", false, false),
            ("Trash/", "Trash", true, true),
            ("Trash/", "Trash", false, false),
            ("/Film.mkv", "Deep/Film.mkv", false, false),
            ("Deep/*.mkv", "Deep/Film.mkv", false, true),
            ("Deep/*.mkv", "Deep/More/Film.mkv", false, false),
            ("**/old/**", "a/b/old/Film.mkv", false, true),
            ("Film ?.mkv", "Film 1.mkv", false, true),
            ("Film[0-9].mkv", "Film1.mkv", false, true),
            ("Film[!0-9].mkv", "Film1.mkv", false, false),
            ("\\#Private.mkv", "#Private.mkv", false, true),
            ("*\n!Kept.mkv", "", true, false),
            ("*\n!Kept.mkv", "Film.mkv", false, true),
            ("*\n!Kept.mkv", "Kept.mkv", false, false),
        ] {
            assert_eq!(hidden(text, path, is_folder), expected, "{text} {path}");
        }
        // Many stars must not take exponential time.
        let stars = format!("{}b", "*a".repeat(30));
        assert!(!hidden(&stars, &"a".repeat(200), false));
    }
}
