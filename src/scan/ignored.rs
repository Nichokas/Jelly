//! `.ignore` files, which hide a folder from the library. An empty one hides everything beside and
//! below it. One with lines hides what they match, in the syntax of `.gitignore`.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
};

/// Larger files are not lists somebody wrote.
const MAX_BYTES: u64 = 1024 * 1024;

struct Rule {
    pattern: String,
    /// `!pattern` shows again what an earlier line hid.
    shows: bool,
    folders_only: bool,
    /// A pattern with a slash starts at the folder of the file. Others match at any depth.
    anchored: bool,
}

struct Rules {
    folder: PathBuf,
    lines: Vec<Rule>,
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
        let lines = text.trim_start_matches('\u{feff}').lines();
        let lines = lines
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| {
                let (shows, line) = match line.strip_prefix('!') {
                    Some(rest) => (true, rest),
                    None => (false, line),
                };
                let pattern = line.trim_end_matches('/');
                Rule {
                    shows,
                    folders_only: pattern.len() < line.len(),
                    anchored: pattern.contains('/'),
                    pattern: pattern.trim_start_matches('/').to_owned(),
                }
            });
        Self {
            folder: folder.to_owned(),
            lines: lines.collect(),
        }
    }

    fn hide(&self, path: &Path, is_folder: bool) -> bool {
        if self.lines.is_empty() {
            return true;
        }
        let Some(relative) = path.strip_prefix(&self.folder).ok().and_then(Path::to_str) else {
            return false;
        };
        let name = relative.rsplit('/').next().unwrap_or(relative);
        // The last line that matches decides.
        (self.lines.iter().rev())
            .filter(|rule| is_folder || !rule.folders_only)
            .find(|rule| {
                let text = if rule.anchored { relative } else { name };
                matches(rule.pattern.as_bytes(), text.as_bytes())
            })
            .is_some_and(|rule| !rule.shows)
    }
}

/// Matches `*` and `?` inside one name and `**` across folders.
fn matches(pattern: &[u8], text: &[u8]) -> bool {
    match pattern {
        [] => text.is_empty(),
        [b'*', b'*', b'/', rest @ ..] => {
            matches(rest, text)
                || (0..text.len()).any(|at| text[at] == b'/' && matches(rest, &text[at + 1..]))
        }
        [b'*', b'*'] => true,
        [b'*', rest @ ..] => (0..=text.len())
            .take_while(|&at| at == 0 || text[at - 1] != b'/')
            .any(|at| matches(rest, &text[at..])),
        [b'?', rest @ ..] => text.first().is_some_and(|c| *c != b'/') && matches(rest, &text[1..]),
        [letter, rest @ ..] => text.first() == Some(letter) && matches(rest, &text[1..]),
    }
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
        for (text, path, is_folder, expected) in [
            ("", "Film.mkv", false, true),
            ("# note\n", "Film.mkv", false, true),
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
        ] {
            assert_eq!(hidden(text, path, is_folder), expected, "{text} {path}");
        }
    }
}
