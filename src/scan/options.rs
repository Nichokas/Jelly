use crate::{App, library, naming};
use serde::{Deserialize, Serialize};
use sqlx::types::Json;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
// Stored in items.subtitle_mode to invalidate only files whose filter changed.
#[repr(i64)]
pub(crate) enum Subtitles {
    #[default]
    #[serde(rename = "AllowAll")]
    All = 0,
    #[serde(rename = "AllowText")]
    Text = 1,
    #[serde(rename = "AllowImage")]
    Image = 2,
    #[serde(rename = "AllowNone")]
    None = 3,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub(crate) struct Options {
    #[serde(skip_serializing)]
    pub enable_chapter_image_extraction: bool,
    #[serde(skip_serializing)]
    pub extract_chapter_images_during_library_scan: bool,
    #[serde(skip_serializing)]
    pub enable_trickplay_image_extraction: bool,
    #[serde(skip_serializing)]
    pub extract_trickplay_images_during_library_scan: bool,
    #[serde(skip_serializing)]
    pub disabled_media_segment_providers: Vec<String>,
    #[serde(skip_serializing)]
    pub automatic_refresh_interval_days: i32,
    pub season_zero_display_name: Option<String>,
    pub enable_embedded_titles: bool,
    pub enable_embedded_extras_titles: bool,
    pub enable_embedded_episode_infos: bool,
    pub enable_automatic_series_grouping: Option<bool>,
    pub allow_embedded_subtitles: Subtitles,
}

impl Options {
    pub fn intro_skipper(&self) -> bool {
        let disabled = &self.disabled_media_segment_providers;
        !disabled.iter().any(|name| {
            name.eq_ignore_ascii_case(crate::plugins::intro_skipper::NAME)
                || name.eq_ignore_ascii_case(crate::plugins::intro_skipper::ID)
        })
    }

    pub fn chapters(&self) -> bool {
        self.enable_chapter_image_extraction && self.extract_chapter_images_during_library_scan
    }

    pub fn trickplay(&self) -> bool {
        self.enable_trickplay_image_extraction && self.extract_trickplay_images_during_library_scan
    }
}

#[derive(Default)]
pub(super) struct Shows(BTreeMap<PathBuf, Option<String>>);

impl Shows {
    pub fn observe(&mut self, show: &Path, video: &Path) {
        let title = || {
            let folder = show.file_name()?.to_str()?;
            let stem = video.file_stem()?.to_str()?;
            naming::longer_series_name(folder, stem)
        };
        let previous = self.0.get_mut(show);
        if let Some(name) = &previous
            && (name.is_none() || name.as_deref() == title().as_deref())
        {
            return;
        }
        if crate::extras::is_candidate(video, false, false) {
            return;
        }
        if let Some(name) = previous {
            *name = None;
        } else {
            self.0
                .insert(show.to_owned(), title().map(std::borrow::Cow::into_owned));
        }
    }
}

#[derive(Default, Serialize)]
pub(crate) struct Libraries {
    movies: Options,
    shows: Options,
    grouped: BTreeMap<PathBuf, PathBuf>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub series_names: BTreeMap<PathBuf, String>,
    folders: Vec<(String, String, PathBuf, Options)>,
}

impl Libraries {
    pub async fn load(app: &App) -> sqlx::Result<Self> {
        let mut options = Self::default();
        for (id, target) in [
            (library::MOVIES, &mut options.movies),
            (library::TV, &mut options.shows),
        ] {
            if let Some(Json(saved)) =
                sqlx::query_scalar("SELECT value FROM settings WHERE key='library_options:' || ?")
                    .bind(id)
                    .fetch_optional(&app.db)
                    .await?
            {
                *target = saved;
            }
        }
        let roots: Vec<(String, String, String, Json<Options>)> = sqlx::query_as(
            "SELECT f.id,f.kind,p.value,f.options FROM virtual_folders f JOIN json_each(f.paths) p
             WHERE f.options->>'Enabled'=1 AND f.kind IN ('movies','tvshows','homevideos','unknown')
             ORDER BY length(p.value) DESC,f.id,p.value",
        )
        .fetch_all(&app.db)
        .await?;
        for (id, kind, root, Json(saved)) in roots {
            options.folders.push((id, kind, root.into(), saved));
        }
        Ok(options)
    }

    pub fn video(&self, path: &Path) -> (bool, &Options) {
        let shows = match naming::library(path) {
            Some(naming::Library::Shows) => true,
            Some(_) => false,
            None => path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(naming::is_numbered),
        };
        (shows, self.for_kind(path, shows).1)
    }

    pub fn for_kind(&self, path: &Path, shows: bool) -> (&str, &Options) {
        for (id, kind, root, saved) in &self.folders {
            if path.starts_with(root)
                && match kind.as_str() {
                    "tvshows" => shows,
                    "movies" => !shows,
                    _ => true,
                }
            {
                return (id, saved);
            }
        }
        if shows {
            (library::TV, &self.shows)
        } else {
            (library::MOVIES, &self.movies)
        }
    }

    /// Joins the folders that hold one show. The show keeps the ID of a folder that is already in
    /// the catalog, because favorites and matches belong to that ID.
    pub(super) fn group(&mut self, shows: Shows, known: &HashSet<String>) {
        let mut folders: HashMap<_, Vec<&Path>> = HashMap::new();
        for path in shows.0.keys() {
            let (id, options) = self.for_kind(path, true);
            if options.enable_automatic_series_grouping == Some(false) {
                continue;
            }
            let Some(folder) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            // As in Jellyfin, an id in the folder name identifies the show before its title does.
            let ids = naming::ids(folder, &["Tvdb", "Imdb", "Tmdb"]);
            let given = ["Tvdb", "Imdb", "Tmdb"]
                .into_iter()
                .find_map(|name| Some(format!("{name}:{}", ids.get(name)?)));
            let title = naming::series(folder);
            let name =
                given.unwrap_or_else(|| format!("{}:{:?}", title.name.to_lowercase(), title.year));
            folders.entry((id, name)).or_default().push(path);
        }
        let mut grouped = BTreeMap::new();
        for paths in folders.into_values().filter(|paths| paths.len() > 1) {
            let main = paths
                .iter()
                .find(|path| known.contains(&library::series_id(path).simple().to_string()))
                .unwrap_or(&paths[0]);
            for path in paths.iter().filter(|path| *path != main) {
                grouped.insert(path.to_path_buf(), main.to_path_buf());
            }
        }
        self.grouped = grouped;
        self.series_names = shows
            .0
            .into_iter()
            .filter_map(|(path, name)| Some((path, name?)))
            .collect();
    }

    pub fn canonical<'a>(&'a self, path: &'a Path) -> &'a Path {
        self.grouped.get(path).map_or(path, PathBuf::as_path)
    }

    pub fn filters_subtitles(&self) -> bool {
        self.all()
            .any(|options| !matches!(options.allow_embedded_subtitles, Subtitles::All))
    }

    pub fn all(&self) -> impl Iterator<Item = &Options> {
        [&self.movies, &self.shows]
            .into_iter()
            .chain(self.folders.iter().map(|folder| &folder.3))
    }

    pub fn fingerprint(&self) -> String {
        uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_URL,
            &serde_json::to_vec(self).unwrap(),
        )
        .simple()
        .to_string()
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct VideoTags {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode: Option<i64>,
}

impl VideoTags {
    pub fn parse(tags: &serde_json::Value) -> Self {
        let mut found = Self::default();
        for (key, value) in tags.as_object().into_iter().flatten() {
            let Some(text) = value.as_str().map(str::trim).filter(|v| !v.is_empty()) else {
                continue;
            };
            // As in Jellyfin, a zero says nothing, so the file name decides.
            let number = || text.parse::<u16>().ok().filter(|n| *n > 0).map(i64::from);
            match key.to_ascii_lowercase().as_str() {
                "title" => found.title = Some(super::tag_text(text, 4096).to_owned()),
                "season" | "season_number" => found.season = number().or(found.season),
                "episode" | "episode_id" | "episode_sort" | "episode_number" => {
                    found.episode = number().or(found.episode)
                }
                _ => {}
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longer_series_names_require_agreement() {
        let folder = Path::new("TV/JoJo's");
        let title = |names: &[&str]| {
            let mut shows = Shows::default();
            for name in names {
                shows.observe(folder, Path::new(name));
            }
            let mut libraries = Libraries::default();
            libraries.group(shows, &HashSet::new());
            libraries.series_names.remove(folder)
        };
        let first =
            "JoJo's Bizarre Adventure S03E01 MULTi 1080p WEB AV1 AAC -Tsundere-Raws (NF).mkv";
        let second = "JoJo's Bizarre Adventure S03E02.mkv";
        let other = "JoJo's Other Show S03E03.mkv";
        assert_eq!(
            title(&[first, "trailer.mkv", second]).as_deref(),
            Some("JoJo's Bizarre Adventure")
        );
        assert_eq!(
            title(&["trailer.mkv", first]),
            title(&[first, "trailer.mkv"])
        );
        assert_eq!(
            title(&["JoJo's.Bizarre.Adventure.S03E01.mkv", second]),
            title(&[first])
        );
        assert_eq!(title(&[first, other, second]), None);
        assert_eq!(title(&[other, first]), None);
        assert_eq!(title(&["S03E01.mkv", second]), None);
        assert_eq!(title(&[second, "S03E01.mkv"]), None);
        assert_eq!(title(&["JoJo'sExtra Stuff S03E01.mkv"]), None);
        assert_eq!(title(&["JoJo's S03E01 - Episode Title.mkv"]), None);
    }

    #[test]
    fn a_zero_in_the_tags_leaves_the_numbers_to_the_file_name() {
        let parse = |season: &str, episode: &str| {
            let tags = serde_json::json!({"season_number": season, "episode_id": episode});
            let found = VideoTags::parse(&tags);
            (found.season, found.episode)
        };
        assert_eq!(parse("3", "7"), (Some(3), Some(7)));
        assert_eq!(parse("0", "7"), (None, Some(7)));
        assert_eq!(parse("3", "0"), (Some(3), None));
    }
}
