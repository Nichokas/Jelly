//! The metadata providers Jellyfin 12.4 bundles as plugins, shown for Jelly's native providers.
//!
//! A provider appears only while it is configured, which is when libraries can select it. The
//! server operator configures providers through the environment, so the configuration describes
//! what Jelly does and accepts only saves that would leave it unchanged. Secrets are never
//! reported: `TmdbApiKey` is always empty.
use crate::{ApiError, ApiResult, App, providers::MetadataProvider};
use axum::http::StatusCode;
use serde_json::{Map, Value, json};

const BAD_REQUEST: ApiError = ApiError(StatusCode::BAD_REQUEST);

pub(super) struct Native {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub file: &'static str,
    pub image: &'static [u8],
    provider: MetadataProvider,
    /// The upstream plugin's configuration defaults, which a save fills missing keys from.
    defaults: fn() -> Value,
    /// Where Jelly's behavior differs from the defaults.
    jelly: fn() -> Value,
    summary: &'static str,
    labels: &'static [(&'static str, &'static str)],
}

pub(super) const LISTENBRAINZ: &str = "ListenBrainz Similarity Provider";
pub(super) const NOTICE: &str = "ListenBrainz Similarity ProviderNotice";

pub(super) const VERSION: &str = "12.4.0.0";

pub(super) static NATIVE: [Native; 6] = [
    Native {
        id: "a629c0dafac54c7e931a7174223f14c8",
        name: "AudioDB",
        description: "Get artist and album metadata or images from AudioDB.",
        file: "Jellyfin.Plugin.AudioDb.xml",
        image: include_bytes!("icons/AudioDb.png"),
        provider: MetadataProvider::AudioDb,
        defaults: || json!({"ReplaceAlbumName": false}),
        jelly: || json!({}),
        summary: "Jelly looks up artists by MusicBrainz artist id and albums by MusicBrainz \
                  release group id, then adds AudioDB overviews and artwork. The server operator \
                  sets the AudioDB key with JFRS_AUDIODB_KEY.",
        labels: &[("ReplaceAlbumName", "Replace album names")],
    },
    Native {
        id: "a5b2e8c19d4f4a3b8c7e6f1a2b3c4d5e",
        name: LISTENBRAINZ,
        description: "Get similar artist recommendations from ListenBrainz Labs.",
        file: "Jellyfin.Plugin.ListenBrainz.xml",
        image: include_bytes!("icons/ListenBrainz.png"),
        provider: MetadataProvider::ListenBrainz,
        defaults: || {
            json!({
                "LabsServer": "https://labs.api.listenbrainz.org",
                "Algorithm": "SessionBased1825Days",
                "RateLimit": 1,
                "SimilarItemsCacheDays": 14,
                "AlgorithmString": "session_based_days_1825_session_300_contribution_3_threshold_10_limit_100_filter_True_skip_30"
            })
        },
        // Jelly sends similar artist requests as items need them, without a minimum interval.
        jelly: || json!({"RateLimit": 0}),
        summary: "Jelly asks ListenBrainz Labs for similar artists when a music library lists \
                  ListenBrainz among its similar item providers. The server operator turns it on \
                  with JFRS_LISTENBRAINZ=1.",
        labels: &[
            ("LabsServer", "Server"),
            ("Algorithm", "Algorithm"),
            ("RateLimit", "Seconds between requests"),
            ("SimilarItemsCacheDays", "Days to keep similar artists"),
        ],
    },
    Native {
        id: "8c95c4d2e50c4fb0a4f36c06ff0f9a1a",
        name: "MusicBrainz",
        description: "Get artist and album metadata from any MusicBrainz server.",
        file: "Jellyfin.Plugin.MusicBrainz.xml",
        image: include_bytes!("icons/MusicBrainz.png"),
        provider: MetadataProvider::MusicBrainz,
        defaults: || json!({"Server": "https://musicbrainz.org", "RateLimit": 1, "ReplaceArtistName": false}),
        // Jelly paces MusicBrainz requests 1.1 seconds apart.
        jelly: || json!({"RateLimit": 1.1}),
        summary: "Jelly matches artists and albums by MusicBrainz ids from file tags, or by an \
                  exact name search, then adds dates, genres, tags, labels and places. The server \
                  operator turns it on with JFRS_MUSICBRAINZ=1.",
        labels: &[
            ("Server", "Server"),
            ("RateLimit", "Seconds between requests"),
            ("ReplaceArtistName", "Replace artist names"),
        ],
    },
    Native {
        id: "a628c0dafac54c7e9d1a7134223f14c8",
        name: "OMDb",
        description: "Get metadata for movies and other video content from OMDb.",
        file: "Jellyfin.Plugin.Omdb.xml",
        image: include_bytes!("icons/Omdb.png"),
        provider: MetadataProvider::Omdb,
        defaults: || json!({"CastAndCrew": false}),
        // The OMDb provider reads the same flag for every lookup.
        jelly: || json!({"CastAndCrew": std::env::var("JFRS_OMDB_CAST").as_deref() == Ok("1")}),
        summary: "Jelly fills ratings, posters and other fields that earlier providers left empty, \
                  by IMDb id. The server operator sets the OMDb key with JFRS_OMDB_KEY and \
                  imports cast and crew with JFRS_OMDB_CAST=1.",
        labels: &[("CastAndCrew", "Import cast and crew")],
    },
    Native {
        id: "872a78491171458da6fb3de3d442ad30",
        name: "Studio Images",
        description: "Get artwork for studios from any Jellyfin-compatible repository.",
        file: "Jellyfin.Plugin.StudioImages.xml",
        image: include_bytes!("icons/StudioImages.png"),
        provider: MetadataProvider::StudioImages,
        defaults: || json!({"RepositoryUrl": "https://raw.githubusercontent.com/jellyfin/emby-artwork/master/studios"}),
        jelly: || json!({}),
        summary: "Jelly downloads studio thumbnails from the Jellyfin artwork repository when a \
                  studio's name matches a listed folder. The server operator turns it on with \
                  JFRS_STUDIO_ARTWORK=1.",
        labels: &[("RepositoryUrl", "Repository")],
    },
    Native {
        id: "b8715ed16c4745289ad3f72deb539cd4",
        name: "TMDb",
        description: "Get metadata for movies and other video content from TheMovieDb.",
        file: "Jellyfin.Plugin.Tmdb.xml",
        image: include_bytes!("icons/Tmdb.png"),
        provider: MetadataProvider::Tmdb,
        defaults: || {
            json!({
                "TmdbApiKey": "",
                "IncludeAdult": false,
                "ExcludeTagsSeries": false,
                "ExcludeTagsMovies": false,
                "ImportSeasonName": false,
                "ImportUnairedEpisodes": false,
                "ImportMissingEpisodes": false,
                "ImportSpecials": false,
                "EnabledMissingEpisodeLibraries": [],
                "MissingEpisodeRefreshIntervalDays": 7,
                "UpcomingEpisodeGracePeriodDays": 7,
                "MaxCastMembers": 15,
                "MaxCrewMembers": 15,
                "HideMissingCastMembers": false,
                "HideMissingCrewMembers": false,
                "SimilarItemsCacheDays": 90
            })
        },
        // Jelly requests no TMDb keywords, names seasons from TMDb and reads up to 100 entries of
        // each credits list.
        jelly: || {
            json!({
                "ExcludeTagsSeries": true,
                "ExcludeTagsMovies": true,
                "ImportSeasonName": true,
                "ImportUnairedEpisodes": crate::tmdb::upcoming::unaired(),
                "ImportMissingEpisodes": crate::tmdb::upcoming::missing(),
                "ImportSpecials": crate::tmdb::upcoming::specials(),
                "MaxCastMembers": 100,
                "MaxCrewMembers": 100
            })
        },
        summary: "Jelly matches movies, series, seasons and episodes on TheMovieDb and downloads \
                  portraits for the first 15 cast members. Set JFRS_TMDB_AUTO=0 to disable automatic \
                  matching, JFRS_TMDB_TOKEN to supply your own token and JFRS_TMDB_LANGUAGE to \
                  choose the metadata language.",
        labels: &[
            ("IncludeAdult", "Include adult content in search results"),
            ("ExcludeTagsMovies", "Exclude tags from movies"),
            ("ExcludeTagsSeries", "Exclude tags from series"),
            ("ImportSeasonName", "Import season names"),
            ("ImportMissingEpisodes", "Import missing episodes"),
            ("ImportUnairedEpisodes", "Import unaired episodes"),
            ("ImportSpecials", "Import specials"),
            ("MaxCastMembers", "Maximum cast members"),
            ("MaxCrewMembers", "Maximum crew members"),
            ("HideMissingCastMembers", "Hide cast members without images"),
            ("HideMissingCrewMembers", "Hide crew members without images"),
            ("SimilarItemsCacheDays", "Days to keep similar items"),
        ],
    },
];

pub(super) fn by_id(id: &str) -> Option<&'static Native> {
    NATIVE.iter().find(|native| native.id == id)
}

pub(super) fn by_page(name: &str) -> Option<&'static Native> {
    NATIVE
        .iter()
        .find(|native| native.name.eq_ignore_ascii_case(name))
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => unreachable!("provider configuration tables are objects"),
    }
}

impl Native {
    pub fn active(&self, app: &App) -> bool {
        self.provider.active(app)
    }

    pub fn configuration(&self) -> Value {
        let mut config = object((self.defaults)());
        config.extend(object((self.jelly)()));
        Value::Object(config)
    }

    /// Accepts a save that leaves every setting as Jelly applies it. Upstream fills missing keys
    /// with defaults and ignores unknown ones, so a save is compared on those terms.
    pub fn update(&self, value: &Value) -> ApiResult<()> {
        let saved = value.as_object().ok_or(BAD_REQUEST)?;
        let defaults = object((self.defaults)());
        let current = self.configuration();
        for (key, default) in &defaults {
            let requested = saved.get(key).unwrap_or(default);
            if !same(requested, &current[key]) {
                return Err(BAD_REQUEST);
            }
        }
        Ok(())
    }

    pub fn page(&self) -> String {
        let config = self.configuration();
        let fields: String = self
            .labels
            .iter()
            .map(|(key, label)| match config[*key] {
                Value::Bool(_) => format!(
                    "<label class=\"checkboxContainer\"><input type=\"checkbox\" disabled data-key=\"{key}\"> <span>{label}</span></label>\n"
                ),
                Value::Number(_) => format!(
                    "<div class=\"inputContainer\"><label>{label} <input type=\"number\" step=\"any\" readonly data-key=\"{key}\"></label></div>\n"
                ),
                _ => format!(
                    "<div class=\"inputContainer\"><label>{label} <input type=\"text\" readonly data-key=\"{key}\"></label></div>\n"
                ),
            })
            .collect();
        format!(
            r##"<div data-role="page" class="page type-interior pluginConfigurationPage" data-require="emby-input,emby-checkbox">
<div data-role="content">
<div class="content-primary">
<h1>{name}</h1>
<p>{summary}</p>
<p>Choose which libraries use {name} in each library's metadata settings.</p>
<form id="nativeProviderForm">
<h2>Settings in effect</h2>
<p>The server operator sets these through Jelly's environment, so this page only shows them.</p>
{fields}<p id="nativeProviderStatus" role="status"></p>
</form>
</div>
</div>
<script>
(() => {{
  const pluginId = '{id}';
  const form = document.getElementById('nativeProviderForm');
  const api = window.ApiClient;
  const read = api && api.getPluginConfiguration
    ? api.getPluginConfiguration(pluginId)
    : fetch('/Plugins/' + pluginId + '/Configuration').then(r => r.json());
  Promise.resolve(read).then(config => {{
    form.querySelectorAll('[data-key]').forEach(input => {{
      const value = config[input.dataset.key];
      if (input.type === 'checkbox') input.checked = !!value;
      else input.value = Array.isArray(value) ? value.join(', ') : value;
    }});
  }}).catch(() => {{
    document.getElementById('nativeProviderStatus').textContent = 'Unable to load the configuration.';
  }});
}})();
</script>
</div>"##,
            name = self.name,
            summary = self.summary,
            id = self.id,
        )
    }
}

fn same(requested: &Value, current: &Value) -> bool {
    match (requested, current) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        _ => requested == current,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_are_consistent() {
        for native in &NATIVE {
            let defaults = object((native.defaults)());
            let config = native.configuration();
            assert!(
                object((native.jelly)())
                    .keys()
                    .all(|key| defaults.contains_key(key))
            );
            for (key, _) in native.labels {
                assert!(config.get(key).is_some(), "{} labels {key}", native.name);
            }
            assert_eq!(native.id.len(), 32);
            assert!(by_page(native.name).is_some_and(|found| found.id == native.id));
        }
        assert_eq!(
            by_id("b8715ed16c4745289ad3f72deb539cd4")
                .unwrap()
                .configuration()["TmdbApiKey"],
            ""
        );
    }

    #[test]
    fn saves_must_leave_settings_unchanged() {
        let tmdb = by_id("b8715ed16c4745289ad3f72deb539cd4").unwrap();
        let current = tmdb.configuration();
        assert!(tmdb.update(&current).is_ok());
        let mut extra = current.clone();
        extra["Unknown"] = json!(1);
        assert!(tmdb.update(&extra).is_ok());
        let mut changed = current.clone();
        changed["IncludeAdult"] = json!(true);
        assert!(tmdb.update(&changed).is_err());
        let mut keyed = current.clone();
        keyed["TmdbApiKey"] = json!("secret");
        assert!(tmdb.update(&keyed).is_err());
        // A missing key means the upstream default, which Jelly does not apply here.
        assert!(tmdb.update(&json!({})).is_err());
        assert!(tmdb.update(&json!([])).is_err());

        let musicbrainz = by_page("MusicBrainz").unwrap();
        assert!(musicbrainz.update(&json!({"RateLimit": 1.1})).is_ok());
        assert!(musicbrainz.update(&json!({"RateLimit": "1.1"})).is_err());
        let audiodb = by_page("AudioDB").unwrap();
        assert!(audiodb.update(&json!({})).is_ok());
    }
}
