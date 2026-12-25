//! Request paths as Jellyfin 12.4 matches them, before Jelly routes the request.
//!
//! ASP.NET Core ignores the case of literal path segments and a trailing slash, so Jellyfin Web
//! can request `/GetUTCTime` or `/Localization/cultures`. Jellyfin 12.4 also still answers the
//! obsolete routes that name the account in the path, such as `/Users/{userId}/PlayedItems/{id}`,
//! which Jellyfin Web 12.4 calls to mark items, save settings and change passwords. Each one is
//! rewritten to the current route with the account in `userId`, so the current handler applies
//! its own access check. Official routes come from the operation inventory.
use crate::routes::{self, Route};
use axum::{
    extract::Request,
    http::{Method, Uri},
};
use std::collections::HashSet;
use std::sync::LazyLock;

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
    (
        "/Users/{userId}/Items/{itemId}/Intros",
        "/Items/{itemId}/Intros",
    ),
    (
        "/Users/{userId}/Items/{itemId}/LocalTrailers",
        "/Items/{itemId}/LocalTrailers",
    ),
    (
        "/Users/{userId}/Items/{itemId}/SpecialFeatures",
        "/Items/{itemId}/SpecialFeatures",
    ),
    ("/Users/{userId}/Items/{itemId}", "/Items/{itemId}"),
    ("/Users/{userId}/Items/Root", "/Items/Root"),
    ("/Users/{userId}/Items/Latest", "/Items/Latest"),
    ("/Users/{userId}/Items/Resume", "/UserItems/Resume"),
    ("/Users/{userId}/Items", "/Items"),
    ("/Users/{userId}/Views", "/UserViews"),
    (
        "/Users/{userId}/GroupingOptions",
        "/UserViews/GroupingOptions",
    ),
    ("/Users/{userId}/Suggestions", "/Items/Suggestions"),
    ("/Users/{userId}/Configuration", "/Users/Configuration"),
    ("/Users/{userId}/Password", "/Users/Password"),
];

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

/// The query with the account of an obsolete path in `userId`, replacing any the client sent.
fn with_account(query: Option<String>, user: &str) -> String {
    let query = query.unwrap_or_default();
    let mut pairs: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            let key = pair.split('=').next().unwrap_or_default();
            !pair.is_empty() && !key.eq_ignore_ascii_case("userId")
        })
        .collect();
    let user = format!("userId={user}");
    pairs.push(&user);
    pairs.join("&")
}

/// The official route of a request, and the target Jelly routes when it differs from `uri`.
fn resolve(method: &Method, uri: &Uri) -> Option<(&'static Route, Option<Uri>)> {
    let path = uri.path();
    let trimmed = path.strip_suffix('/').filter(|rest| !rest.is_empty());
    let parts: Vec<&str> = trimmed.unwrap_or(path).split('/').skip(1).collect();
    let route = routes::find(method, &parts)?;
    let raw = uri.query();
    if let Some((_, current)) = LEGACY.iter().find(|(from, _)| *from == route.path) {
        let target = routes::fill(current, route, &parts);
        let current: Vec<&str> = target.split('/').skip(1).collect();
        let query = with_account(raw.and_then(normalized), parts[1]);
        return Some((
            routes::find(method, &current)?,
            format!("{target}?{query}").parse().ok(),
        ));
    }
    if trimmed.is_none() && route.is_exact(&parts) && !raw.is_some_and(needs_normalization) {
        return Some((route, None));
    }
    let query = raw.and_then(normalized);
    let mut target = route.canonical(&parts);
    if target == path && query.as_deref() == raw {
        return Some((route, None));
    }
    if let Some(query) = query {
        target = format!("{target}?{query}");
    }
    Some((route, target.parse().ok()))
}

/// Rewrites the request target before routing, and attaches the `Route` it matched.
pub async fn canonical(mut request: Request) -> Request {
    if let Some((route, target)) = resolve(request.method(), request.uri()) {
        request.extensions_mut().insert(route);
        if let Some(uri) = target {
            *request.uri_mut() = uri;
        }
    }
    request
}

#[cfg(test)]
mod tests {
    use super::resolve;
    use axum::http::Method;

    fn target(uri: &str) -> Option<String> {
        let (_, target) = resolve(&Method::GET, &uri.parse().unwrap())?;
        target.map(|uri| uri.to_string())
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
            Some("/Items?Recursive=true&userId=u")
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
