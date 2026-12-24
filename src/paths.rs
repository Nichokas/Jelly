//! Request paths as Jellyfin 12.4 matches them, before Jelly routes the request.
//!
//! ASP.NET Core ignores the case of literal path segments and a trailing slash, so Jellyfin Web
//! can request `/GetUTCTime` or `/Localization/cultures`. Jellyfin 12.4 also still answers the
//! obsolete routes that name the account in the path, such as `/Users/{userId}/PlayedItems/{id}`,
//! which Jellyfin Web 12.4 calls to mark items, save settings and change passwords. Each one is
//! rewritten to the current route with the account in `userId`, so the current handler applies
//! its own access check. Official routes come from the operation inventory.
use axum::{extract::Request, http::Uri};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

type Template = Vec<&'static str>;

/// Obsolete Jellyfin 12.4 routes and the current routes that replace them.
const LEGACY: &[(&str, &str)] = &[
    (
        "/Users/{userId}/FavoriteItems/{itemId}",
        "/UserFavoriteItems/{itemId}",
    ),
    (
        "/Users/{userId}/PlayedItems/{itemId}",
        "/UserPlayedItems/{itemId}",
    ),
    (
        "/Users/{userId}/Items/{itemId}/Rating",
        "/UserItems/{itemId}/Rating",
    ),
    (
        "/Users/{userId}/Items/{itemId}/UserData",
        "/UserItems/{itemId}/UserData",
    ),
    ("/Users/{userId}/Items/Root", "/Items/Root"),
    ("/Users/{userId}/Items/Latest", "/Items/Latest"),
    ("/Users/{userId}/Items/Resume", "/UserItems/Resume"),
    ("/Users/{userId}/Views", "/UserViews"),
    (
        "/Users/{userId}/GroupingOptions",
        "/UserViews/GroupingOptions",
    ),
    ("/Users/{userId}/Suggestions", "/Items/Suggestions"),
    ("/Users/{userId}/Configuration", "/Users/Configuration"),
    ("/Users/{userId}/Password", "/Users/Password"),
];

fn split(path: &'static str) -> Template {
    path.split('/').skip(1).collect()
}

/// Templates by segment count and first literal, so a request is compared to a few of them.
struct TemplateIndex<V> {
    by_head: HashMap<(usize, String), Vec<(Template, V)>>,
    wildcards: HashMap<usize, Vec<(Template, V)>>,
}

impl<V> TemplateIndex<V> {
    fn build(entries: impl IntoIterator<Item = (Template, V)>) -> Self {
        let mut by_head: HashMap<(usize, String), Vec<(Template, V)>> = HashMap::new();
        let mut wildcards: HashMap<usize, Vec<(Template, V)>> = HashMap::new();
        for (template, value) in entries {
            let len = template.len();
            if let Some(first) = template.first()
                && parameter_prefix(first).is_none()
            {
                by_head
                    .entry((len, first.to_ascii_lowercase()))
                    .or_default()
                    .push((template, value));
            } else {
                wildcards.entry(len).or_default().push((template, value));
            }
        }
        Self { by_head, wildcards }
    }

    /// The template with the most literal segments, as ASP.NET prefers `/Items/Latest` to
    /// `/Items/{itemId}`.
    fn best(&self, parts: &[&str]) -> Option<(&Template, &V)> {
        let head = parts.first()?.to_ascii_lowercase();
        let by_head = self.by_head.get(&(parts.len(), head));
        let wildcards = self.wildcards.get(&parts.len());
        by_head
            .into_iter()
            .chain(wildcards)
            .flatten()
            .filter_map(|(template, value)| Some((literals(template, parts)?, template, value)))
            .max_by_key(|(count, ..)| *count)
            .map(|(_, template, value)| (template, value))
    }
}

static OFFICIAL: LazyLock<TemplateIndex<()>> = LazyLock::new(|| {
    let mut paths: Vec<_> = include_str!("../docs/operations.tsv")
        .lines()
        .skip(1)
        .filter_map(|line| line.split('\t').nth(1))
        .collect();
    // These legacy routes still have their own handlers and need the same casing rules.
    paths.extend([
        // The HLS routes are absent from the OpenAPI inventory.
        "/Videos/{itemId}/master.m3u8",
        "/Videos/{itemId}/main.m3u8",
        "/Videos/{itemId}/hls1/{playlistId}/{segment}",
        "/Users/{userId}/Items",
        "/Users/{userId}/Items/{itemId}",
        "/Users/{userId}/Items/{itemId}/Intros",
        "/Users/{userId}/Items/{itemId}/SpecialFeatures",
        "/Users/{userId}/Items/{itemId}/LocalTrailers",
    ]);
    paths.sort_unstable();
    paths.dedup();
    TemplateIndex::build(paths.into_iter().map(|p| (split(p), ())))
});

static OBSOLETE: LazyLock<TemplateIndex<Template>> = LazyLock::new(|| {
    TemplateIndex::build(LEGACY.iter().map(|(from, to)| (split(from), split(to))))
});

/// A parameter can occupy a whole segment or follow a prefix such as
/// `Stream.` in a subtitle URL resolved relative to a lower-case HLS path.
fn parameter_prefix(segment: &str) -> Option<&str> {
    segment.split_once('{').map(|(prefix, _)| prefix)
}

/// The number of literal segments when `parts` matches `template`, ignoring case.
fn literals(template: &[&str], parts: &[&str]) -> Option<usize> {
    if template.len() != parts.len() {
        return None;
    }
    let mut count = 0;
    for (expected, actual) in template.iter().zip(parts) {
        if let Some(prefix) = parameter_prefix(expected) {
            if actual.len() <= prefix.len()
                || !actual.get(..prefix.len())?.eq_ignore_ascii_case(prefix)
            {
                return None;
            }
            count += usize::from(!prefix.is_empty());
        } else if expected.eq_ignore_ascii_case(actual) {
            count += 1;
        } else {
            return None;
        }
    }
    Some(count)
}

/// Whether `parts` already matches every literal and parameter prefix of `template` byte-for-byte.
fn matches_exact(template: &[&str], parts: &[&str]) -> bool {
    template.len() == parts.len()
        && template.iter().zip(parts).all(|(expected, actual)| {
            if let Some(prefix) = parameter_prefix(expected) {
                actual.starts_with(prefix)
            } else {
                expected == actual
            }
        })
}

fn fill(template: &[&str], source: &[&str], parts: &[&str]) -> String {
    let mut path = String::new();
    for segment in template {
        path.push('/');
        if let Some(prefix) = parameter_prefix(segment) {
            if let Some(index) = source.iter().position(|name| name == segment) {
                path.push_str(prefix);
                path.push_str(&parts[index][prefix.len()..]);
            }
        } else {
            path.push_str(segment);
        }
    }
    path
}

// Boolean query parameters from the 12.4 contract. Keep free text such as search terms intact.
const BOOLEAN_KEYS: &str =
    "addCurrentProgram addVttTimeMap allowAudioStreamCopy allowVideoStreamCopy
alwaysBurnInSubtitleWhenTranscoding autoOpenLiveStream collapseBoxSetItems copyTimestamps
deInterlace enableAudioVbrEncoding enableAutoStreamCopy enableDirectPlay enableDirectStream
enableFavoriteSorting enableImages enableInMainMenu enableMpegtsM2TsMode enableRedirection
enableRemoteMedia enableResumable enableRewatching enableTotalRecordCount enableTranscoding
enableUserData excludeActiveSessions groupItems hasAired hasImdbId hasOfficialRating
hasOverview hasParentalRating hasSpecialFeature hasSubtitles hasThemeSong hasThemeVideo
hasTmdbId hasTrailer hasTvdbId hasUserId includeAllLanguages includeArtists includeDirectories
includeExternalContent includeFiles includeGenres includeHidden includeMedia includePeople
includeStudios inheritFromParent is3D is4K isActive isAiring isDisabled isDisliked isEnabled
isFavorite isHd isHidden isInProgress isKids isLibraryItem isLiked isLocked isMissing isMovie
isNewLibrary isNews isPerfectMatch isPlaceHolder isPlayed isScheduled isSeries isSpecialSeason
isSports isUnaired likes newDevicesOnly recursive refreshLibrary regenerateTrickplay
replaceAllImages replaceAllMetadata requireAvc requireNonAnamorphic static supportsLatestItems
supportsMediaControl supportsMediaDeletion supportsPersistentIdentifier validateListings
validateLogin";

static BOOLEAN_KEY_SET: LazyLock<HashSet<String>> = LazyLock::new(|| {
    BOOLEAN_KEYS
        .split_ascii_whitespace()
        .map(str::to_ascii_lowercase)
        .collect()
});

fn is_boolean_key(key: &str) -> bool {
    BOOLEAN_KEY_SET.contains(&key.to_ascii_lowercase())
}

/// Whether `normalized` may change `query`. Most requests skip that copy.
fn needs_normalization(query: &str) -> bool {
    query.split('&').any(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        value.is_empty()
            || !matches!(value, "true" | "false")
                && (value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("false"))
                && is_boolean_key(key)
    })
}

fn normalize_booleans(query: &mut str) {
    let mut rest = query;
    while !rest.is_empty() {
        let end = rest.find('&').unwrap_or(rest.len());
        let (pair, tail) = rest.split_at_mut(end);
        rest = if tail.is_empty() {
            tail
        } else {
            &mut tail[1..]
        };
        if let Some(index) = pair.find('=') {
            let (key, rest) = pair.split_at_mut(index);
            let value = &mut rest[1..];
            if !matches!(&*value, "true" | "false")
                && (value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("false"))
                && is_boolean_key(key)
            {
                value.make_ascii_lowercase();
            }
        }
    }
}

// Jellyfin 12.4 rejects an empty value for these flags, numbers and enums, which cannot be null.
// The lists have their own rules for one. Handlers must see the empty value in both cases.
const KEEP_EMPTY: &str =
    "addCurrentProgram addVttTimeMap categoryLimit enableAudioVbrEncoding enableFavoriteSorting
enableRedirection enableResumable enableRewatching enableTotalRecordCount excludeActiveSessions
groupItems ids imageRefreshMode includeAllLanguages includeArtists includeDirectories
includeFiles includeGenres includeHidden includeMedia includePeople includeSegmentTypes
includeStudios inheritFromParent isNewLibrary itemIds itemLimit itemType metadataRefreshMode
newDevicesOnly newIndex playCommand refreshLibrary regenerateTrickplay replaceAllImages
replaceAllMetadata size sortBy sortOrder supportsMediaControl supportsPersistentIdentifier
validateListings validateLogin";

/// Drops the other parameters without a value. ASP.NET binds `limit=` like an absent `limit`,
/// and clients such as Tsukimi send parameters they have no value for.
fn without_empty(query: &str) -> Option<String> {
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            !value.is_empty()
                || KEEP_EMPTY
                    .split_ascii_whitespace()
                    .any(|name| name.eq_ignore_ascii_case(key))
        })
        .collect();
    (!kept.is_empty()).then(|| kept.join("&"))
}

fn normalized(query: &str) -> Option<String> {
    let mut query = without_empty(query)?;
    normalize_booleans(&mut query);
    Some(query)
}

/// The request target Jelly routes, when it differs from `uri`.
fn rewrite(uri: &Uri) -> Option<Uri> {
    let path = uri.path();
    let trimmed = path.strip_suffix('/').filter(|rest| !rest.is_empty());
    let parts: Vec<&str> = trimmed.unwrap_or(path).split('/').skip(1).collect();
    let raw_query = uri.query();
    let (target, query) = if let Some((source, target)) = OBSOLETE.best(&parts) {
        let query = raw_query.and_then(normalized);
        let user = fill(&["{userId}"], source, &parts);
        let mut pairs: Vec<&str> = query
            .as_deref()
            .unwrap_or("")
            .split('&')
            .filter(|pair| {
                !pair.is_empty()
                    && !pair
                        .split('=')
                        .next()
                        .is_some_and(|key| key.eq_ignore_ascii_case("userId"))
            })
            .collect();
        let user = format!("userId={}", &user[1..]);
        pairs.push(&user);
        (fill(target, source, &parts), Some(pairs.join("&")))
    } else {
        let (template, ()) = OFFICIAL.best(&parts)?;
        if trimmed.is_none()
            && matches_exact(template, &parts)
            && !raw_query.is_some_and(needs_normalization)
        {
            return None;
        }
        let canonical = fill(template, template, &parts);
        let query = raw_query.and_then(normalized);
        if canonical == path && query.as_deref() == raw_query {
            return None;
        }
        (canonical, query)
    };
    let target = match query {
        Some(query) => format!("{target}?{query}"),
        None => target,
    };
    target.parse().ok()
}

/// Rewrites the request path before routing; see the module documentation.
pub async fn canonical(mut request: Request) -> Request {
    if let Some(uri) = rewrite(request.uri()) {
        *request.uri_mut() = uri;
    }
    request
}

#[cfg(test)]
mod tests {
    use super::rewrite;

    fn target(uri: &str) -> Option<String> {
        rewrite(&uri.parse().unwrap()).map(|uri| uri.to_string())
    }

    #[test]
    fn literal_case_and_trailing_slash_follow_the_official_route() {
        assert_eq!(target("/GetUTCTime").as_deref(), Some("/GetUtcTime"));
        assert_eq!(
            target("/localization/cultures?x=1").as_deref(),
            Some("/Localization/Cultures?x=1")
        );
        assert_eq!(target("/Items/abc/").as_deref(), Some("/Items/abc"));
        assert_eq!(target("/items/LATEST").as_deref(), Some("/Items/Latest"));
        assert_eq!(target("/Items/Latest"), None);
        assert_eq!(target("/web/index.html"), None);
        assert_eq!(target("/"), None);
    }

    #[test]
    fn stream_routes_keep_the_format_and_fix_literal_case() {
        assert_eq!(
            target("/videos/A/A/subtitles/0/stream.vtt?copyTimestamps=True").as_deref(),
            Some("/Videos/A/A/Subtitles/0/Stream.vtt?copyTimestamps=true")
        );
        assert_eq!(
            target("/videos/A/A/subtitles/0/123/STREAM.SRT").as_deref(),
            Some("/Videos/A/A/Subtitles/0/123/Stream.SRT")
        );
        assert_eq!(
            target("/videos/A/STREAM.mp4").as_deref(),
            Some("/Videos/A/stream.mp4")
        );
        assert_eq!(target("/videos/A/A/subtitles/0/wrong.vtt"), None);
    }

    #[test]
    fn query_case_only_changes_boolean_parameters() {
        assert_eq!(
            target("/Items?Recursive=True&searchTerm=TRUE&isPlayed=FALSE").as_deref(),
            Some("/Items?Recursive=true&searchTerm=TRUE&isPlayed=false")
        );
        assert_eq!(target("/Items?searchTerm=False"), None);
        assert_eq!(
            target("/users/u/items?Recursive=True").as_deref(),
            Some("/Users/u/Items?Recursive=true")
        );
    }

    #[test]
    fn parameters_without_a_value_are_absent() {
        assert_eq!(
            target("/Items/a/PlaybackInfo?UserId=u&MediaSourceId=&SubtitleStreamIndex=").as_deref(),
            Some("/Items/a/PlaybackInfo?UserId=u")
        );
        assert_eq!(target("/Items?limit=").as_deref(), Some("/Items"));
        assert_eq!(
            target("/Users/u1/Items/Resume?limit=&fields=Path").as_deref(),
            Some("/UserItems/Resume?fields=Path&userId=u1")
        );
        assert_eq!(target("/Items?limit=0&searchTerm=a%3D"), None);
        assert_eq!(target("/Items?EnableTotalRecordCount="), None);
    }

    #[test]
    fn obsolete_user_routes_move_the_account_into_the_query() {
        assert_eq!(
            target("/Users/u1/PlayedItems/i1?datePlayed=x").as_deref(),
            Some("/UserPlayedItems/i1?datePlayed=x&userId=u1")
        );
        assert_eq!(
            target("/users/u1/items/i1/rating?likes=true&UserId=u2").as_deref(),
            Some("/UserItems/i1/Rating?likes=true&userId=u1")
        );
        assert_eq!(
            target("/Users/u1/Items/Resume").as_deref(),
            Some("/UserItems/Resume?userId=u1")
        );
        assert_eq!(
            target("/Users/u1/Configuration").as_deref(),
            Some("/Users/Configuration?userId=u1")
        );
        assert_eq!(target("/Users/u1"), None);
        assert_eq!(target("/Users/u1/Policy"), None);
    }
}
