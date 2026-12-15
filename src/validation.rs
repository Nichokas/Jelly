use axum::{
    body::{Body, to_bytes},
    extract::Request,
    http::{StatusCode, header},
    response::Response,
};
use uuid::Uuid;

const UUID_PATHS: &[&str] = &[
    "/Albums/{itemId}/InstantMix",
    "/Albums/{itemId}/Similar",
    "/Artists/{itemId}/InstantMix",
    "/Artists/{itemId}/Similar",
    "/Audio/{itemId}/Lyrics",
    "/Audio/{itemId}/RemoteSearch/Lyrics",
    "/Audio/{itemId}/RemoteSearch/Lyrics/{lyricId}",
    "/Audio/{itemId}/stream",
    "/Audio/{itemId}/stream.{container}",
    "/Audio/{itemId}/universal",
    "/Channels/{channelId}/Features",
    "/Channels/{channelId}/Items",
    "/Collections/{collectionId}/Items",
    "/Items/RemoteSearch/Apply/{itemId}",
    "/Items/{itemId}",
    "/Items/{itemId}/Ancestors",
    "/Items/{itemId}/Collections",
    "/Items/{itemId}/ContentType",
    "/Items/{itemId}/Download",
    "/Items/{itemId}/ExternalIdInfos",
    "/Items/{itemId}/File",
    "/Items/{itemId}/Images",
    "/Items/{itemId}/Images/{imageType}",
    "/Items/{itemId}/Images/{imageType}/{imageIndex}",
    "/Items/{itemId}/Images/{imageType}/{imageIndex}/Index",
    "/Items/{itemId}/Images/{imageType}/{imageIndex}/{tag}/{format}/{maxWidth}/{maxHeight}/{percentPlayed}/{unplayedCount}",
    "/Items/{itemId}/InstantMix",
    "/Items/{itemId}/Intros",
    "/Items/{itemId}/LocalTrailers",
    "/Items/{itemId}/MetadataEditor",
    "/Items/{itemId}/PlaybackInfo",
    "/Items/{itemId}/Refresh",
    "/Items/{itemId}/RemoteImages",
    "/Items/{itemId}/RemoteImages/Download",
    "/Items/{itemId}/RemoteImages/Providers",
    "/Items/{itemId}/RemoteSearch/Subtitles/{language}",
    "/Items/{itemId}/RemoteSearch/Subtitles/{subtitleId}",
    "/Items/{itemId}/Similar",
    "/Items/{itemId}/SpecialFeatures",
    "/Items/{itemId}/ThemeMedia",
    "/Items/{itemId}/ThemeSongs",
    "/Items/{itemId}/ThemeVideos",
    "/LiveTv/Channels/{channelId}",
    "/LiveTv/Recordings/{recordingId}",
    "/MediaSegments/{itemId}",
    "/Movies/{itemId}/Similar",
    "/Packages/Installing/{packageId}",
    "/Playlists/{itemId}/InstantMix",
    "/Playlists/{playlistId}",
    "/Playlists/{playlistId}/Items",
    "/Playlists/{playlistId}/Users",
    "/Playlists/{playlistId}/Users/{userId}",
    "/Plugins/{pluginId}",
    "/Plugins/{pluginId}/Configuration",
    "/Plugins/{pluginId}/Manifest",
    "/Plugins/{pluginId}/{version}",
    "/Plugins/{pluginId}/{version}/Disable",
    "/Plugins/{pluginId}/{version}/Enable",
    "/Plugins/{pluginId}/{version}/Image",
    "/Sessions/{sessionId}/User/{userId}",
    "/Shows/{itemId}/Similar",
    "/Shows/{seriesId}/Episodes",
    "/Shows/{seriesId}/Seasons",
    "/Songs/{itemId}/InstantMix",
    "/Trailers/{itemId}/Similar",
    "/UserFavoriteItems/{itemId}",
    "/UserItems/{itemId}/Rating",
    "/UserItems/{itemId}/UserData",
    "/UserPlayedItems/{itemId}",
    "/Users/{userId}",
    "/Users/{userId}/Policy",
    "/Videos/{itemId}/AdditionalParts",
    "/Videos/{itemId}/AlternateSources",
    "/Videos/{itemId}/Subtitles",
    "/Videos/{itemId}/Subtitles/{index}",
    "/Videos/{itemId}/Trickplay/{width}/tiles.m3u8",
    "/Videos/{itemId}/Trickplay/{width}/{index}.jpg",
    "/Videos/{itemId}/stream",
    "/Videos/{itemId}/stream.{container}",
    "/Videos/{itemId}/{mediaSourceId}/Subtitles/{index}/subtitles.m3u8",
    "/Videos/{routeItemId}/{routeMediaSourceId}/Subtitles/{routeIndex}/Stream.{routeFormat}",
    "/Videos/{routeItemId}/{routeMediaSourceId}/Subtitles/{routeIndex}/{routeStartPositionTicks}/Stream.{routeFormat}",
    "/Videos/{videoId}/{mediaSourceId}/Attachments/{index}",
];

const UUID_PATH_PARAMETERS: &[&str] = &[
    "channelId",
    "collectionId",
    "id",
    "itemId",
    "packageId",
    "playlistId",
    "pluginId",
    "recordingId",
    "routeItemId",
    "seriesId",
    "userId",
    "videoId",
];

const UUID_QUERY_PARAMETERS: &[(&str, &str)] = &[
    ("adjacentto", "adjacentTo"),
    ("appearsinitemid", "appearsInItemId"),
    ("assemblyguid", "assemblyGuid"),
    ("controllablebyuserid", "controllableByUserId"),
    ("folderid", "folderId"),
    ("itemid", "itemId"),
    ("libraryseriesid", "librarySeriesId"),
    ("mediasourceid", "mediaSourceId"),
    ("parentid", "parentId"),
    ("seasonid", "seasonId"),
    ("seriesid", "seriesId"),
    ("startitemid", "startItemId"),
    ("userid", "userId"),
];

fn template_segment_matches(template: &str, value: &str) -> bool {
    if template.starts_with('{') && template.ends_with('}') {
        return true;
    }
    if let (Some(start), Some(end)) = (template.find('{'), template.rfind('}'))
        && end > start
    {
        let prefix = &template[..start];
        let suffix = &template[end + 1..];
        return value.len() >= prefix.len() + suffix.len()
            && value.starts_with(prefix)
            && value.ends_with(suffix);
    }
    template.eq_ignore_ascii_case(value)
}

fn template_parameter(template: &str) -> Option<&str> {
    template
        .strip_prefix('{')
        .and_then(|inner| inner.strip_suffix('}'))
}

fn static_item_or_user_path(segments: &[&str]) -> bool {
    let is =
        |value: &str, names: &[&str]| names.iter().any(|name| value.eq_ignore_ascii_case(name));
    if segments.len() == 3
        && segments[0].eq_ignore_ascii_case("LiveTv")
        && segments[1].eq_ignore_ascii_case("Recordings")
        && is(segments[2], &["Folders", "Groups", "Series"])
    {
        return true;
    }
    if segments.len() != 2 {
        return false;
    }
    (segments[0].eq_ignore_ascii_case("Items")
        && is(
            segments[1],
            &[
                "Counts",
                "Filters",
                "Filters2",
                "Latest",
                "RemoteSearch",
                "Root",
                "Suggestions",
            ],
        ))
        || (segments[0].eq_ignore_ascii_case("Users")
            && is(
                segments[1],
                &[
                    "AuthenticateByName",
                    "AuthenticateWithQuickConnect",
                    "Configuration",
                    "ForgotPassword",
                    "Me",
                    "New",
                    "Password",
                    "Public",
                ],
            ))
}

fn valid_uuid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok()
}

fn validate_path(path: &str) -> Option<Response> {
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    if static_item_or_user_path(&segments) {
        return None;
    }
    for template in UUID_PATHS {
        let parts: Vec<&str> = template.trim_matches('/').split('/').collect();
        if parts.len() != segments.len()
            || !parts
                .iter()
                .zip(&segments)
                .all(|(part, segment)| template_segment_matches(part, segment))
        {
            continue;
        }
        for (part, segment) in parts.iter().zip(&segments) {
            let Some(name) = template_parameter(part) else {
                continue;
            };
            if UUID_PATH_PARAMETERS.contains(&name) && !valid_uuid(segment) {
                return Some(crate::validation_error(name, segment));
            }
        }
    }
    None
}

fn validate_query(path: &str, query: Option<&str>) -> Option<Response> {
    let query = query?;
    let pairs: Vec<(String, String)> = serde_urlencoded::from_str(query).ok()?;
    for (key, value) in pairs {
        let lower = key.to_ascii_lowercase();
        let canonical = UUID_QUERY_PARAMETERS
            .iter()
            .find_map(|(name, canonical)| (*name == lower).then_some(*canonical))
            .or(
                (lower == "id" && path.eq_ignore_ascii_case("/MusicGenres/InstantMix"))
                    .then_some("id"),
            );
        if let Some(name) = canonical
            && !value.is_empty()
            && !valid_uuid(&value)
        {
            return Some(crate::validation_error(name, &value));
        }
    }
    None
}

/// The parent of a list on these routes must exist: Jellyfin 12.4 throws an argument error
/// (400) for an unknown `parentId`. Other lists ignore it or come back empty.
pub fn checked_parent(request: &Request) -> Option<String> {
    let path = request.uri().path();
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let is = |names: &[&str]| {
        segments.len() == names.len()
            && segments
                .iter()
                .zip(names)
                .all(|(segment, name)| *name == "*" || segment.eq_ignore_ascii_case(name))
    };
    let listed = [
        &["Artists"][..],
        &["Artists", "AlbumArtists"],
        &["Genres"],
        &["MusicGenres"],
        &["Items"],
        &["Users", "*", "Items"],
        &["Items", "Filters"],
        &["Studios"],
        &["Years"],
    ]
    .iter()
    .any(|names| is(names));
    if !listed {
        return None;
    }
    query_value(request, "parentId").filter(|value| valid_uuid(value))
}

/// A query parameter's value, matching the name without regard to case.
pub fn query_value(request: &Request, name: &str) -> Option<String> {
    let pairs: Vec<(String, String)> = serde_urlencoded::from_str(request.uri().query()?).ok()?;
    pairs
        .into_iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

pub fn validate_identifiers(request: &Request) -> Option<Response> {
    let path = request.uri().path();
    validate_path(path).or_else(|| validate_query(path, request.uri().query()))
}

/// Rewrites axum's plain-text "missing field" query rejection into the validation problem
/// details ASP.NET model binding returns for a required parameter.
pub async fn query_rejections(response: Response) -> Response {
    let plain = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/plain"));
    if response.status() != StatusCode::BAD_REQUEST || !plain {
        return response;
    }
    let (parts, body) = response.into_parts();
    let Ok(bytes) = to_bytes(body, 4096).await else {
        return Response::from_parts(parts, Body::empty());
    };
    match missing_field(&bytes) {
        Some(field) => crate::required_error(field),
        None => Response::from_parts(parts, Body::from(bytes)),
    }
}

fn missing_field(body: &[u8]) -> Option<&str> {
    std::str::from_utf8(body)
        .ok()?
        .strip_prefix("Failed to deserialize query string: missing field `")?
        .strip_suffix('`')
}

#[cfg(test)]
mod tests {
    use super::{missing_field, validate_path, validate_query};

    #[test]
    fn names_the_missing_query_field() {
        let body = b"Failed to deserialize query string: missing field `path`";
        assert_eq!(missing_field(body), Some("path"));
        assert_eq!(
            missing_field(b"Failed to deserialize query string: invalid digit"),
            None
        );
    }

    #[test]
    fn rejects_malformed_uuid_path_parameters() {
        assert!(validate_path("/Albums/not-a-guid/InstantMix").is_some());
        assert!(validate_path("/Items/not-a-guid").is_some());
        assert!(validate_path("/Items/Latest").is_none());
        assert!(validate_path("/Users/Me").is_none());
        assert!(validate_path("/Artists/Example Artist").is_none());
        assert!(validate_path("/LiveTv/Recordings/Folders").is_none());
        assert!(validate_path("/LiveTv/Recordings/Series").is_none());
        assert!(validate_path("/Users/authenticatebyname").is_none());
    }

    #[test]
    fn rejects_malformed_uuid_query_parameters() {
        assert!(validate_query("/Artists", Some("userId=not-a-guid")).is_some());
        assert!(validate_query("/Artists", Some("parentId=not-a-guid")).is_some());
        assert!(validate_query("/MusicGenres/InstantMix", Some("id=not-a-guid")).is_some());
        assert!(validate_query("/Artists", Some("id=not-a-guid")).is_none());
    }
}
