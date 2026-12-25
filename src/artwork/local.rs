//! Finds the pictures that lie beside the files they show. The names and their order are those
//! of Jellyfin's `LocalImageProvider` and `EpisodeLocalImageProvider`.
use crate::library::{Sidecar, Sidecars};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    path::Path,
};

/// In order of preference.
pub const EXTENSIONS: [&str; 4] = ["png", "jpg", "jpeg", "webp"];

const COMMON: [&str; 4] = ["poster", "folder", "cover", "default"];
const MUSIC: [&str; 6] = ["folder", "poster", "cover", "jacket", "default", "albumart"];

/// Directories the scan enters only for the pictures in them.
pub fn is_picture_folder(name: &str) -> bool {
    ["extrafanart", "metadata"]
        .iter()
        .any(|folder| name.eq_ignore_ascii_case(folder))
}

/// Every picture by directory and lowercase name without its extension.
#[derive(Default)]
pub struct Pictures<'a>(HashMap<Cow<'a, Path>, Files<'a>>);

type Files<'a> = BTreeMap<String, &'a Sidecar>;

/// The key of a directory. Jellyfin finds `extrafanart` in any letter case, but not `metadata`.
fn directory(dir: &Path) -> Cow<'_, Path> {
    let extra = dir
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("extrafanart"));
    if extra {
        dir.with_file_name("extrafanart").into()
    } else {
        dir.into()
    }
}

/// An item that can have pictures.
pub struct Subject<'a> {
    pub kind: &'static str,
    pub dir: &'a Path,
    /// The name of its file without the extension, or of its directory.
    pub stem: &'a str,
    /// Whether other titles share the directory, so that only names with the stem count.
    pub mixed: bool,
    /// The directory of the show a season belongs to.
    pub show: Option<&'a Path>,
}

type Found<'a> = Vec<(&'static str, &'a Sidecar)>;

impl<'a> Pictures<'a> {
    pub fn new(files: &'a Sidecars) -> Self {
        let mut found: HashMap<Cow<Path>, Files> = HashMap::new();
        let rank = |file: &Sidecar| {
            let extension = Path::new(&file.path).extension().unwrap_or_default();
            EXTENSIONS
                .iter()
                .position(|known| extension.eq_ignore_ascii_case(known))
        };
        for file in files.iter() {
            let path = Path::new(&file.path);
            let (Some(dir), Some(stem)) = (path.parent(), path.file_stem()) else {
                continue;
            };
            let stem = stem.to_string_lossy().to_lowercase();
            let files = found.entry(directory(dir)).or_default();
            let best = files.entry(stem).or_insert(file);
            if rank(file) < rank(best) {
                *best = file;
            }
        }
        Self(found)
    }

    /// The pictures of an item, best first for every type that holds one.
    pub fn of(&self, item: &Subject) -> Found<'a> {
        let mut found = Vec::new();
        if self.0.is_empty() {
            return found;
        }
        if item.kind == "Episode" {
            self.episode(item, &mut found);
            return found;
        }
        // Without a picture here, there can still be some in `extrafanart`.
        let none = Files::new();
        let files = self.0.get(item.dir).unwrap_or(&none);
        let stem = item.stem.to_lowercase();
        let prefix = format!("{stem}-");
        let prefixed = files
            .range(prefix.clone()..)
            .next()
            .is_some_and(|(name, _)| name.starts_with(&prefix));
        let own = |name: &str| {
            prefixed
                .then(|| files.get(&format!("{prefix}{name}")))
                .flatten()
                .copied()
        };
        let plain = |name: &str| (!item.mixed).then(|| files.get(name)).flatten().copied();
        let either = |name: &&str| own(name).or_else(|| plain(name));

        let last = match item.kind {
            "Series" => Some("show"),
            "Movie" => Some("movie"),
            _ => None,
        };
        let names: Vec<&str> = if item.kind == "MusicAlbum" || item.kind == "MusicArtist" {
            MUSIC.to_vec()
        } else {
            COMMON.into_iter().chain(last).collect()
        };
        let primary = files
            .get(&stem)
            .copied()
            .or_else(|| names.iter().find_map(|name| own(name)))
            .or_else(|| names.iter().find_map(|name| plain(name)));
        found.extend(primary.map(|file| ("Primary", file)));
        let disc: &[&str] = match item.kind {
            "Movie" => &["disc", "cdart", "discart"],
            "MusicAlbum" => &["cdart", "disc"],
            _ => &[],
        };
        for (kind, names) in [
            ("Logo", &["logo", "clearlogo"][..]),
            ("Art", &["clearart"]),
            ("Disc", disc),
            ("Banner", &["banner"]),
            ("Thumb", &["landscape", "thumb"]),
        ] {
            found.extend(names.iter().find_map(either).map(|file| (kind, file)));
        }

        let mut backdrops = Vec::new();
        backdrops.extend(own(&format!("{prefix}fanart")));
        backdrops.extend(plain(&format!("{prefix}fanart")));
        for (first, next) in [
            ("fanart", "fanart-"),
            ("background", "background-"),
            ("art", "art-"),
        ] {
            numbered(&mut backdrops, first, next, &own);
            numbered(&mut backdrops, first, next, &plain);
        }
        backdrops.extend(self.folder(item.dir, "extrafanart").map(|(_, file)| file));
        numbered(&mut backdrops, "backdrop", "backdrop", &own);
        numbered(&mut backdrops, "backdrop", "backdrop", &plain);
        found.extend(backdrops.into_iter().map(|file| ("Backdrop", file)));
        found
    }

    /// The pictures that a show's directory holds for one of its seasons.
    pub fn of_season(&self, show: &Path, number: i64) -> Found<'a> {
        let Some(files) = self.0.get(show) else {
            return Vec::new();
        };
        let (name, code) = if number == 0 {
            ("specials".to_owned(), "season-specials".to_owned())
        } else {
            (format!("season{number}"), format!("season{number:02}"))
        };
        let mut found = Vec::new();
        for name in [name, code] {
            for (suffix, kind) in [
                ("poster", "Primary"),
                ("fanart", "Backdrop"),
                ("banner", "Banner"),
                ("landscape", "Thumb"),
            ] {
                let file = files.get(&format!("{name}-{suffix}"));
                found.extend(file.map(|file| (kind, *file)));
            }
        }
        found
    }

    fn episode(&self, item: &Subject, found: &mut Found<'a>) {
        let stem = item.stem.to_lowercase();
        let names = [stem.clone(), format!("{stem}-thumb")];
        found.extend(
            names
                .iter()
                .find_map(|name| self.0.get(item.dir)?.get(name).copied())
                .or_else(|| {
                    self.folder(item.dir, "metadata")
                        .find(|(name, _)| names.contains(name))
                        .map(|(_, file)| file)
                })
                .map(|file| ("Primary", file)),
        );
    }

    fn folder(&self, dir: &Path, name: &str) -> impl Iterator<Item = (&String, &'a Sidecar)> {
        self.0
            .get(dir.join(name).as_path())
            .into_iter()
            .flatten()
            .map(|(name, file)| (name, *file))
    }
}

/// `fanart`, `fanart-1`, `fanart-2` and so on, until three numbers have been missing.
fn numbered<'a>(
    found: &mut Vec<&'a Sidecar>,
    first: &str,
    next: &str,
    get: &impl Fn(&str) -> Option<&'a Sidecar>,
) {
    found.extend(get(first));
    let mut missing = 0;
    for number in 1..=20 {
        match get(&format!("{next}{number}")) {
            Some(file) => found.push(file),
            None => missing += 1,
        }
        if missing == 3 {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(files: &[&str], kind: &'static str, stem: &str, mixed: bool) -> Vec<String> {
        let mut sidecars = Sidecars::default();
        for file in files {
            sidecars.add(&format!("dir/{file}"), 1, 1);
        }
        let item = Subject {
            kind,
            dir: Path::new("dir"),
            stem,
            mixed,
            show: None,
        };
        Pictures::new(&sidecars)
            .of(&item)
            .into_iter()
            .map(|(kind, file)| format!("{kind} {}", &file.path[4..]))
            .collect()
    }

    #[test]
    fn a_title_of_its_own_takes_plain_names() {
        let files = [
            "folder.jpg",
            "poster.jpg",
            "Film-poster.jpg",
            "clearlogo.png",
            "landscape.jpg",
            "thumb.jpg",
            "fanart.jpg",
            "fanart-2.jpg",
            "extrafanart/b.jpg",
            "Film-backdrop.jpg",
        ];
        let expected = [
            "Primary Film-poster.jpg",
            "Logo clearlogo.png",
            "Thumb landscape.jpg",
            "Backdrop fanart.jpg",
            "Backdrop fanart-2.jpg",
            "Backdrop extrafanart/b.jpg",
            "Backdrop Film-backdrop.jpg",
        ];
        assert_eq!(found(&files, "Movie", "Film", false), expected);
    }

    #[test]
    fn extra_fanart_needs_no_other_picture() {
        assert_eq!(
            found(&["ExtraFanArt/a.jpg"], "Movie", "Film", false),
            ["Backdrop ExtraFanArt/a.jpg"]
        );
        // Like Jellyfin, gaps add up: 1, 3 and 5 are missing, so 6 is never tried.
        let gaps = ["fanart-2.jpg", "fanart-4.jpg", "fanart-6.jpg"];
        assert_eq!(
            found(&gaps, "Movie", "Film", false),
            ["Backdrop fanart-2.jpg", "Backdrop fanart-4.jpg"]
        );
    }

    #[test]
    fn shared_directories_need_the_name_of_the_file() {
        let files = ["poster.jpg", "Film.jpg", "Film-fanart.jpg", "fanart.jpg"];
        assert_eq!(
            found(&files, "Movie", "Film", true),
            ["Primary Film.jpg", "Backdrop Film-fanart.jpg"]
        );
    }

    #[test]
    fn episodes_have_one_picture() {
        let files = ["metadata/E1.jpg", "fanart.jpg", "poster.jpg"];
        assert_eq!(
            found(&files, "Episode", "E1", false),
            ["Primary metadata/E1.jpg"]
        );
    }
}
