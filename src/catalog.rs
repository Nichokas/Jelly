mod collections;
mod discovery;
mod extras;
mod facets;
mod music;
mod playlists;
mod years;

use crate::{
    ApiError, ApiResult, App, artwork,
    auth::User,
    cache::{
        CachedEntry, CatalogSnapshot, ProgressEntry, append_user_data_json, cmp_nocase,
        write_detail_json, write_entry_json,
    },
    library::{MOVIES, MUSIC, TV, search_key, season_name},
};
use axum::{
    Extension, Json, Router,
    extract::{FromRequestParts, Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{FromRow, QueryBuilder, Sqlite};
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

pub fn routes() -> Router<App> {
    Router::new()
        .merge(facets::routes())
        .merge(collections::routes())
        .merge(discovery::routes())
        .merge(extras::routes())
        .merge(playlists::routes())
        .merge(music::routes())
        .merge(years::routes())
        .route("/UserViews", get(views))
        .route("/UserViews/GroupingOptions", get(grouping_options))
        .route("/Library/MediaFolders", get(views))
        .route("/Items", get(list))
        .route("/Shows/{id}/Seasons", get(seasons))
        .route("/Shows/{id}/Episodes", get(episodes))
        .route("/Shows/NextUp", get(next_up))
        .route("/Search/Hints", get(hints))
        .route("/Items/Latest", get(latest))
        .route("/Items/Counts", get(counts))
        .route("/Items/Filters", get(legacy_filters))
        .route("/Items/Filters2", get(filters))
        .route("/UserItems/Resume", get(resume))
        .route("/Items/{id}", get(detail).delete(delete_group))
        .route("/Users/{userId}/Items", get(legacy_list))
        .route("/Users/{userId}/Items/{itemId}", get(legacy_detail))
        .route("/Items/{id}/Ancestors", get(ancestors))
        .route("/UserItems/{id}/UserData", get(user_data).post(update_data))
        .route(
            "/UserItems/{id}/Rating",
            axum::routing::post(rate).delete(rate),
        )
}

async fn delete_group(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    if let Some(status) = collections::delete(&app, &user, &id).await? {
        return Ok(status);
    }
    playlists::delete(State(app), Extension(user), Path(id)).await
}

async fn folders(app: &App, user: &User) -> ApiResult<Vec<Value>> {
    let snap = app.catalog.snapshot(app).await?;
    let mut views = vec![(MOVIES, "Movies", "movies"), (MUSIC, "Music", "music")];
    if snap.has_tv {
        views.push((TV, "TV Shows", "tvshows"));
    }
    if app.catalog.has_visible_playlists(&app.db, &user.id).await? {
        views.push((playlists::FOLDER, "Playlists", "playlists"));
    }
    if snap.has_collections {
        views.push((collections::FOLDER, "Collections", "boxsets"));
    }
    Ok(views
        .into_iter()
        .map(|(id, name, collection)| {
            json!({
                "Name":name, "Id":id, "ServerId":app.server_id, "Type":"CollectionFolder",
                "CollectionType":collection, "IsFolder":true, "MediaType":"Unknown",
                "DisplayPreferencesId":id, "ImageTags":{}, "BackdropImageTags":[]
            })
        })
        .collect())
}

async fn views(State(app): State<App>, Extension(user): Extension<User>) -> ApiResult<Response> {
    let snap = app.catalog.snapshot(&app).await?;
    let has_playlists = app.catalog.has_visible_playlists(&app.db, &user.id).await?;
    let mut list = Vec::with_capacity(5);
    list.push((MOVIES, "Movies", "movies"));
    list.push((MUSIC, "Music", "music"));
    if snap.has_tv {
        list.push((TV, "TV Shows", "tvshows"));
    }
    if has_playlists {
        list.push((playlists::FOLDER, "Playlists", "playlists"));
    }
    if snap.has_collections {
        list.push((collections::FOLDER, "Collections", "boxsets"));
    }
    let mut out = String::with_capacity(list.len() * 240 + 64);
    out.push_str("{\"Items\":[");
    for (i, (id, name, collection)) in list.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"Name\":\"{name}\",\"Id\":\"{id}\",\"ServerId\":\"{}\",\"Type\":\"CollectionFolder\",\"CollectionType\":\"{collection}\",\"IsFolder\":true,\"MediaType\":\"Unknown\",\"DisplayPreferencesId\":\"{id}\",\"ImageTags\":{{}},\"BackdropImageTags\":[]}}",
            app.server_id
        );
    }
    let _ = write!(
        out,
        "],\"TotalRecordCount\":{},\"StartIndex\":0}}",
        list.len()
    );
    Ok(([(header::CONTENT_TYPE, "application/json")], out).into_response())
}

async fn grouping_options(
    State(app): State<App>,
    Extension(user): Extension<User>,
) -> ApiResult<Json<Vec<Value>>> {
    Ok(Json(
        folders(&app, &user)
            .await?
            .into_iter()
            .map(|view| json!({"Id":view["Id"], "Name":view["Name"]}))
            .collect(),
    ))
}

async fn legacy_filters(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Browse,
) -> ApiResult<Response> {
    if let Some(resp) = filters_fast(&app, &user, &query, true).await? {
        return Ok(resp);
    }
    Ok(Json(facets::options(&app, &user, &query, true).await?).into_response())
}

async fn filters(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Browse,
) -> ApiResult<Response> {
    if let Some(resp) = filters_fast(&app, &user, &query, false).await? {
        return Ok(resp);
    }
    let mut sql = filtered(&query, &Page::Library, &user, Projection::Languages);
    sql.push(
        " AND tracks.language IS NOT NULL AND tracks.language NOT IN ('','und')
        AND tracks.kind IN ('Audio','Subtitle') ORDER BY tracks.language",
    );
    let rows: Vec<(String, String)> = sql.build_query_as().fetch_all(&app.db).await?;
    let languages = |kind: &str| {
        rows.iter()
            .filter(|(track, _)| track == kind)
            .map(|(_, language)| json!({"Name":language,"Value":language}))
            .collect::<Vec<_>>()
    };
    let mut options = facets::options(&app, &user, &query, false).await?;
    options["AudioLanguages"] = json!(languages("Audio"));
    options["SubtitleLanguages"] = json!(languages("Subtitle"));
    Ok(Json(options).into_response())
}

async fn counts(State(app): State<App>) -> ApiResult<Response> {
    let snap = app.catalog.snapshot(&app).await?;
    let c = snap.counts;
    let body = format!(
        "{{\"ItemCount\":{},\"ArtistCount\":{},\"AlbumCount\":{},\"MovieCount\":{},\"SongCount\":{},\"SeriesCount\":{},\"EpisodeCount\":{}}}",
        c.total + c.artists + c.albums,
        c.artists,
        c.albums,
        c.movies,
        c.songs,
        c.series,
        c.episodes
    );
    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}

#[derive(FromRow)]
pub struct Item {
    pub id: String,
    name: String,
    kind: String,
    parent_id: String,
    series_id: Option<String>,
    series_name: Option<String>,
    season_name: Option<String>,
    #[sqlx(skip)]
    music: Option<Value>,
    metadata: Option<String>,
    extra_kind: Option<String>,
    extra_owner: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    child_count: Option<i64>,
    pub container: String,
    pub size: i64,
    pub duration_ticks: Option<i64>,
    streams: String,
    external: String,
    position: i64,
    played: bool,
    favorite: bool,
    play_count: i64,
    last_played: Option<String>,
    rating: Option<f64>,
}

impl Item {
    pub fn media_type(&self) -> &'static str {
        match self.kind.as_str() {
            "Audio" => "Audio",
            "Movie" | "Episode" => "Video",
            _ => "Unknown",
        }
    }

    pub fn user_data(&self) -> Value {
        let percent = self
            .duration_ticks
            .filter(|duration| *duration > 0)
            .map(|duration| {
                if self.played && self.position == 0 {
                    100.0
                } else {
                    100.0 * self.position as f64 / duration as f64
                }
            });
        json!({"ItemId":self.id, "Key":self.id, "PlaybackPositionTicks":self.position,
            "Rating":self.rating,"Likes":self.rating.map(|rating| rating>=6.5),
            "Played":self.played, "IsFavorite":self.favorite, "PlayCount":self.play_count,
            "LastPlayedDate":self.last_played, "PlayedPercentage":percent})
    }

    pub fn source(&self) -> ApiResult<Value> {
        if self.child_count.is_some() {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
        let mut streams: Vec<Value> = serde_json::from_str(&self.streams)
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        let attachments = crate::attachments::take(&self.id, &mut streams);
        if self.external != "[]" {
            streams.extend(
                serde_json::from_str::<Vec<Value>>(&self.external)
                    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?,
            );
        }
        let audio = streams
            .iter()
            .find(|stream| stream["Type"] == "Audio")
            .map(|stream| &stream["Index"]);
        let mut source = json!({"Id":self.id, "Name":self.name, "Protocol":"File", "Type":"Default",
            "Container":self.container, "Size":self.size, "RunTimeTicks":self.duration_ticks,
            "IsRemote":false,"SupportsDirectPlay":true,"SupportsDirectStream":false,
            "SupportsTranscoding":false,"DefaultAudioStreamIndex":audio,"MediaStreams":streams,
            "MediaAttachments":attachments,"RequiredHttpHeaders":{},"Formats":[]});
        if self.media_type() == "Video" {
            source["VideoType"] = json!("VideoFile");
        }
        Ok(source)
    }

    fn dto(&self, app: &App, fields: &str) -> ApiResult<Value> {
        let mut dto = json!({"Id":self.id,"Name":self.name,"ServerId":app.server_id,"Type":self.kind,
            "IsFolder":self.child_count.is_some(), "MediaType":self.media_type(), "LocationType":"FileSystem",
            "ParentId":self.parent_id,
            "RunTimeTicks":self.duration_ticks,"UserData":self.user_data(),"ImageTags":{},
            "BackdropImageTags":[],"PlayAccess":"Full"});
        if let Some(metadata) = &self.metadata {
            let values: serde_json::Map<String, Value> = serde_json::from_str(metadata)
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
            for (key, value) in values {
                if fields == "*"
                    || matches!(
                        key.as_str(),
                        "ProductionYear" | "PremiereDate" | "OfficialRating" | "CommunityRating"
                    )
                    || contains(fields, &key)
                    || (key == "GenreItems" && contains(fields, "Genres"))
                {
                    dto[key] = value;
                }
            }
        }
        if let Some(data) = &self.music {
            for (key, value) in data.as_object().unwrap() {
                dto[key] = value.clone();
            }
        }
        if let Some(season) = self.season_number {
            dto["SeriesId"] = json!(self.series_id);
            dto["SeriesName"] = json!(self.series_name);
            dto["IndexNumber"] = json!(self.episode_number.unwrap_or(season));
            if self.episode_number.is_some() {
                dto["SeasonId"] = json!(self.parent_id);
                dto["SeasonName"] = json!(
                    self.season_name
                        .clone()
                        .unwrap_or_else(|| season_name(season))
                );
                dto["ParentIndexNumber"] = json!(season);
            }
        }
        if let Some(kind) = &self.extra_kind {
            extras::describe(&mut dto, kind);
        }
        if let Some(count) = self.child_count {
            dto["ChildCount"] = json!(count);
            dto["DisplayPreferencesId"] = json!(self.id);
            return Ok(dto);
        }
        dto["Container"] = json!(self.container);
        dto["MediaSourceCount"] = json!(1);
        if self.media_type() == "Video" {
            dto["VideoType"] = json!("VideoFile");
        }
        let previews =
            self.media_type() == "Video" && (fields == "*" || contains(fields, "Trickplay"));
        if previews
            || fields == "*"
            || contains(fields, "MediaStreams")
            || contains(fields, "MediaSources")
        {
            let source = self.source()?;
            if previews && let Some(streams) = source["MediaStreams"].as_array() {
                let manifest = crate::trickplay::manifest(&self.id, self.duration_ticks, streams);
                if !manifest.is_null() {
                    dto["Trickplay"] = manifest;
                }
            }
            if fields == "*" || contains(fields, "MediaStreams") {
                dto["MediaStreams"] = source["MediaStreams"].clone();
            }
            if fields == "*" || contains(fields, "MediaSources") {
                dto["MediaSources"] = Value::Array(vec![source]);
            }
        }
        Ok(dto)
    }
}

fn contains(values: &str, value: &str) -> bool {
    values
        .split(',')
        .any(|part| part.trim().eq_ignore_ascii_case(value))
}

#[derive(Default)]
struct Browse {
    album_artists_only: bool,
    related: String,
    id: String,
    enable_images: Option<bool>,
    include_artists: Option<bool>,
    include_genres: Option<bool>,
    name_starts_with_or_greater: String,
    name_less_than: String,
    artists: String,
    artist_ids: String,
    exclude_artist_ids: String,
    album_artist_ids: String,
    contributing_artist_ids: String,
    albums: String,
    album_ids: String,
    exclude_item_ids: String,
    enable_user_data: Option<bool>,
    enable_total_record_count: Option<bool>,
    user_id: Option<String>,
    inherit_from_parent: bool,
    has_trailer: Option<bool>,
    has_theme_song: Option<bool>,
    has_theme_video: Option<bool>,
    has_special_feature: Option<bool>,
    start_index: u32,
    limit: Option<u32>,
    search_term: String,
    parent_id: String,
    include_item_types: String,
    exclude_item_types: String,
    recursive: bool,
    series_id: String,
    season_id: String,
    season: Option<u32>,
    is_special_season: Option<bool>,
    media_types: String,
    has_subtitles: Option<bool>,
    subtitle_languages: String,
    audio_languages: String,
    fields: String,
    is_played: Option<bool>,
    is_favorite: Option<bool>,
    filters: String,
    sort_by: String,
    sort_order: String,
    ids: String,
    genres: String,
    genre_ids: String,
    studios: String,
    studio_ids: String,
    tags: String,
    years: String,
    official_ratings: String,
    person_ids: String,
    person_types: String,
    exclude_person_types: String,
    person: String,
    appears_in_item_id: String,
    name_starts_with: String,
}

impl Browse {
    fn sort_column(&self) -> &'static str {
        match self.sort_by.to_ascii_lowercase().split(',').next() {
            Some("datecreated") => "added",
            Some("dateplayed") => "last_played",
            Some("random") => "random()",
            Some("runtime") => "duration_ticks",
            Some("productionyear") => {
                "coalesce(metadata.summary->>'ProductionYear',(SELECT year FROM music_tracks WHERE item_id=entry.id),(SELECT min(year) FROM music_tracks WHERE album_id=entry.id))"
            }
            Some("artist") => {
                "(SELECT artist FROM music_tracks WHERE item_id=entry.id) COLLATE NOCASE"
            }
            Some("albumartist") => {
                "coalesce((SELECT album_artist FROM music_tracks WHERE item_id=entry.id),(SELECT album_artist FROM music_tracks WHERE album_id=entry.id LIMIT 1)) COLLATE NOCASE"
            }
            Some("album") => {
                "coalesce((SELECT album FROM music_tracks WHERE item_id=entry.id),entry.name) COLLATE NOCASE"
            }
            Some("communityrating") => "metadata.summary->>'CommunityRating'",
            Some("premieredate") => "metadata.summary->>'PremiereDate'",
            Some("indexnumber" | "parentindexnumber") => {
                "coalesce(entry.season_number,(SELECT disc FROM music_tracks WHERE item_id=entry.id)),coalesce(entry.episode_number,(SELECT track FROM music_tracks WHERE item_id=entry.id))"
            }
            _ => "entry.sort_name",
        }
    }

    fn allows_type(&self, kind: &str) -> bool {
        !contains(&self.exclude_item_types, kind)
            && (self.include_item_types.is_empty() || contains(&self.include_item_types, kind))
    }

    fn requests_trailers(&self) -> bool {
        !self.include_item_types.is_empty() && self.allows_type("Trailer")
    }
}

fn decode_query_part(input: &str) -> Result<std::borrow::Cow<'_, str>, ApiError> {
    if !input.as_bytes().iter().any(|&b| b == b'%' || b == b'+') {
        return Ok(std::borrow::Cow::Borrowed(input));
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                let (Some(hi), Some(lo)) = (hi, lo) else {
                    return Err(ApiError(StatusCode::BAD_REQUEST));
                };
                out.push(((hi << 4) | lo) as u8);
                i += 3;
            }
            b'%' => return Err(ApiError(StatusCode::BAD_REQUEST)),
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out)
        .map(std::borrow::Cow::Owned)
        .map_err(|_| ApiError(StatusCode::BAD_REQUEST))
}

fn push_multi(dst: &mut String, val: &str, sep: char) {
    if !dst.is_empty() {
        dst.push(sep);
    }
    dst.push_str(val);
}

fn parse_bool_param(val: &str) -> Result<bool, ApiError> {
    match val {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(ApiError(StatusCode::BAD_REQUEST)),
    }
}

impl FromRequestParts<App> for Browse {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &App,
    ) -> ApiResult<Self> {
        let Some(raw) = parts.uri.query() else {
            return Ok(Self::default());
        };
        if raw.is_empty() {
            return Ok(Self::default());
        }
        let mut q = Self::default();
        let mut seen_single: u64 = 0;
        let bad = || ApiError(StatusCode::BAD_REQUEST);
        for pair in raw.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
            let k = decode_query_part(raw_k)?;
            let v = decode_query_part(raw_v)?;
            let val = v.as_ref();
            macro_rules! single {
                ($bit:expr) => {{
                    let mask = 1u64 << $bit;
                    if (seen_single & mask) != 0 {
                        return Err(bad());
                    }
                    seen_single |= mask;
                }};
            }
            match k.as_ref() {
                "id" | "Id" => {
                    single!(0);
                    q.id = val.to_owned();
                }
                "enableImages" | "EnableImages" => {
                    single!(1);
                    q.enable_images = Some(parse_bool_param(val)?);
                }
                "includeArtists" | "IncludeArtists" => {
                    single!(2);
                    q.include_artists = Some(parse_bool_param(val)?);
                }
                "includeGenres" | "IncludeGenres" => {
                    single!(3);
                    q.include_genres = Some(parse_bool_param(val)?);
                }
                "nameStartsWithOrGreater" | "NameStartsWithOrGreater" => {
                    single!(4);
                    q.name_starts_with_or_greater = val.to_owned();
                }
                "nameLessThan" | "NameLessThan" => {
                    single!(5);
                    q.name_less_than = val.to_owned();
                }
                "artists" | "Artists" => push_multi(&mut q.artists, val, '|'),
                "artistIds" | "ArtistIds" => push_multi(&mut q.artist_ids, val, ','),
                "excludeArtistIds" | "ExcludeArtistIds" => {
                    push_multi(&mut q.exclude_artist_ids, val, ',')
                }
                "albumArtistIds" | "AlbumArtistIds" => {
                    push_multi(&mut q.album_artist_ids, val, ',')
                }
                "contributingArtistIds" | "ContributingArtistIds" => {
                    push_multi(&mut q.contributing_artist_ids, val, ',')
                }
                "albums" | "Albums" => push_multi(&mut q.albums, val, '|'),
                "albumIds" | "AlbumIds" => push_multi(&mut q.album_ids, val, ','),
                "excludeItemIds" | "ExcludeItemIds" => {
                    push_multi(&mut q.exclude_item_ids, val, ',')
                }
                "enableUserData" | "EnableUserData" => {
                    single!(6);
                    q.enable_user_data = Some(parse_bool_param(val)?);
                }
                "enableTotalRecordCount" | "EnableTotalRecordCount" => {
                    single!(7);
                    q.enable_total_record_count = Some(parse_bool_param(val)?);
                }
                "userId" | "UserId" => {
                    single!(8);
                    q.user_id = Some(val.to_owned());
                }
                "inheritFromParent" | "InheritFromParent" => {
                    single!(9);
                    q.inherit_from_parent = parse_bool_param(val)?;
                }
                "hasTrailer" | "HasTrailer" => {
                    single!(10);
                    q.has_trailer = Some(parse_bool_param(val)?);
                }
                "hasThemeSong" | "HasThemeSong" => {
                    single!(11);
                    q.has_theme_song = Some(parse_bool_param(val)?);
                }
                "hasThemeVideo" | "HasThemeVideo" => {
                    single!(12);
                    q.has_theme_video = Some(parse_bool_param(val)?);
                }
                "hasSpecialFeature" | "HasSpecialFeature" => {
                    single!(13);
                    q.has_special_feature = Some(parse_bool_param(val)?);
                }
                "startIndex" | "StartIndex" => {
                    single!(14);
                    q.start_index = val.parse().map_err(|_| bad())?;
                }
                "limit" | "Limit" => {
                    single!(15);
                    q.limit = Some(val.parse().map_err(|_| bad())?);
                }
                "searchTerm" | "SearchTerm" => {
                    single!(16);
                    q.search_term = val.to_owned();
                }
                "parentId" | "ParentId" => {
                    single!(17);
                    q.parent_id = val.to_owned();
                }
                "includeItemTypes" | "IncludeItemTypes" => {
                    push_multi(&mut q.include_item_types, val, ',')
                }
                "excludeItemTypes" | "ExcludeItemTypes" => {
                    push_multi(&mut q.exclude_item_types, val, ',')
                }
                "recursive" | "Recursive" => {
                    single!(18);
                    q.recursive = parse_bool_param(val)?;
                }
                "seriesId" | "SeriesId" => {
                    single!(19);
                    q.series_id = val.to_owned();
                }
                "seasonId" | "SeasonId" => {
                    single!(20);
                    q.season_id = val.to_owned();
                }
                "season" | "Season" => {
                    single!(21);
                    q.season = Some(val.parse().map_err(|_| bad())?);
                }
                "isSpecialSeason" | "IsSpecialSeason" => {
                    single!(22);
                    q.is_special_season = Some(parse_bool_param(val)?);
                }
                "mediaTypes" | "MediaTypes" => push_multi(&mut q.media_types, val, ','),
                "hasSubtitles" | "HasSubtitles" => {
                    single!(23);
                    q.has_subtitles = Some(parse_bool_param(val)?);
                }
                "subtitleLanguages" | "SubtitleLanguages" => {
                    push_multi(&mut q.subtitle_languages, val, ',')
                }
                "audioLanguages" | "AudioLanguages" => push_multi(&mut q.audio_languages, val, ','),
                "fields" | "Fields" => push_multi(&mut q.fields, val, ','),
                "isPlayed" | "IsPlayed" => {
                    single!(24);
                    q.is_played = Some(parse_bool_param(val)?);
                }
                "isFavorite" | "IsFavorite" => {
                    single!(25);
                    q.is_favorite = Some(parse_bool_param(val)?);
                }
                "filters" | "Filters" => push_multi(&mut q.filters, val, ','),
                "sortBy" | "SortBy" => push_multi(&mut q.sort_by, val, ','),
                "sortOrder" | "SortOrder" => push_multi(&mut q.sort_order, val, ','),
                "ids" | "Ids" => push_multi(&mut q.ids, val, ','),
                "genres" | "Genres" => push_multi(&mut q.genres, val, '|'),
                "genreIds" | "GenreIds" => push_multi(&mut q.genre_ids, val, ','),
                "studios" | "Studios" => push_multi(&mut q.studios, val, '|'),
                "studioIds" | "StudioIds" => push_multi(&mut q.studio_ids, val, ','),
                "tags" | "Tags" => push_multi(&mut q.tags, val, '|'),
                "years" | "Years" => push_multi(&mut q.years, val, ','),
                "officialRatings" | "OfficialRatings" => {
                    push_multi(&mut q.official_ratings, val, '|')
                }
                "personIds" | "PersonIds" => push_multi(&mut q.person_ids, val, ','),
                "personTypes" | "PersonTypes" => push_multi(&mut q.person_types, val, ','),
                "excludePersonTypes" | "ExcludePersonTypes" => {
                    push_multi(&mut q.exclude_person_types, val, ',')
                }
                "person" | "Person" => {
                    single!(26);
                    q.person = val.to_owned();
                }
                "appearsInItemId" | "AppearsInItemId" => {
                    single!(27);
                    q.appears_in_item_id = val.to_owned();
                }
                "nameStartsWith" | "NameStartsWith" => {
                    single!(28);
                    q.name_starts_with = val.to_owned();
                }
                _ => {}
            }
        }
        Ok(q)
    }
}

enum Page {
    Library,
    Seasons,
    Episodes,
    NextUp,
    Hints,
    Latest,
    Resume,
    Similar { id: String, kind: String },
}

const COLUMNS: &str = "SELECT entry.id,entry.name,entry.kind,entry.parent_id,entry.series_id,entry.season_number,entry.episode_number,
    (SELECT name FROM entries WHERE id=entry.series_id) series_name,
    CASE WHEN entry.kind='Episode' THEN (SELECT name FROM entries WHERE id=entry.parent_id) END season_name,
    CASE WHEN entry.kind IN ('Season','Series') THEN (SELECT count(*) FROM entries WHERE parent_id=entry.id) END child_count,
    coalesce(container,'') container,coalesce(size,0) size,duration_ticks,
    coalesce(position,0) position, coalesce(played,0) played, coalesce(favorite,0) favorite,
    coalesce(play_count,0) play_count,last_played,rating,";

const STREAMS: &str = "streams, (SELECT json_group_array(json(stream) ORDER BY stream_index)
    FROM subtitles WHERE owner=entry.id) external";

const EXTRA_COLUMNS: &str = "(SELECT kind FROM extras WHERE child=entry.id) extra_kind,
    (SELECT owner FROM extras WHERE child=entry.id) extra_owner,";

enum Projection {
    Items,
    Count,
    Languages,
    Facets,
    FacetCount,
    FilterOptions,
}

fn item_columns(fields: &str) -> (&'static str, &'static str) {
    let details = [
        "OriginalTitle",
        "Overview",
        "Taglines",
        "Genres",
        "GenreItems",
        "Tags",
        "Studios",
        "People",
        "ProviderIds",
    ]
    .iter()
    .any(|key| contains(fields, key));
    let metadata = if details {
        "metadata.details metadata,"
    } else {
        "metadata.summary metadata,"
    };
    let streams = if contains(fields, "MediaSources")
        || contains(fields, "MediaStreams")
        || contains(fields, "Trickplay")
    {
        STREAMS
    } else {
        "'' streams, '[]' external"
    };
    (metadata, streams)
}

fn filtered(
    query: &Browse,
    page: &Page,
    user: &User,
    projection: Projection,
) -> QueryBuilder<'static, Sqlite> {
    let groups = music::groups(query, page);
    let mut sql = QueryBuilder::new("");
    if groups {
        music::catalog(&mut sql, query);
    }
    sql.push(match projection {
        Projection::Items => COLUMNS,
        Projection::Count => "SELECT count(*)",
        Projection::Languages => "SELECT DISTINCT tracks.kind, tracks.language",
        Projection::Facets | Projection::FilterOptions => {
            "SELECT DISTINCT facet.kind,facet.entity_id,facet.name"
        }
        Projection::FacetCount => "SELECT count(DISTINCT facet.entity_id)",
    });
    let items = matches!(projection, Projection::Items);
    if items {
        let (metadata, streams) = item_columns(&query.fields);
        sql.push(if !query.ids.is_empty() || query.requests_trailers() {
            EXTRA_COLUMNS
        } else {
            "NULL extra_kind,NULL extra_owner,"
        });
        sql.push(metadata).push(streams);
    }
    let resume = matches!(page, Page::Resume) || contains(&query.filters, "IsResumable");
    let favorite = query
        .is_favorite
        .or(contains(&query.filters, "IsFavorite").then_some(true));
    let played = query
        .is_played
        .or(contains(&query.filters, "IsPlayed").then_some(true))
        .or(contains(&query.filters, "IsUnplayed").then_some(false));
    sql.push(if groups {
        " FROM catalog entry"
    } else {
        " FROM entries entry"
    });
    match projection {
        Projection::Items => sql.push(
            " LEFT JOIN items ON items.id=entry.id LEFT JOIN metadata ON metadata.owner=entry.id",
        ),
        Projection::Languages => sql.push(" JOIN track_languages tracks ON tracks.owner=entry.id"),
        Projection::Facets | Projection::FacetCount => {
            sql.push(" JOIN facets facet ON facet.owner=entry.id")
        }
        Projection::FilterOptions=>sql.push(" JOIN (
            SELECT owner,kind,entity_id,name FROM facets
            UNION ALL SELECT item_id,'Genre',genre_id,genre FROM music_tracks WHERE genre_id IS NOT NULL
            UNION ALL SELECT item_id,'Year','',CAST(year AS TEXT) FROM music_tracks WHERE year IS NOT NULL
        ) facet ON facet.owner=entry.id"),
        Projection::Count => &mut sql,
    };
    if items || resume || favorite.is_some() || played.is_some() {
        sql.push(" LEFT JOIN progress ON item_id=entry.id AND user_id=")
            .push_bind(user.id.clone());
    }
    if let Page::Similar { id, .. } = page {
        sql.push(
            " JOIN (SELECT candidate.owner, count(DISTINCT candidate.entity_id) score
            FROM facets seed JOIN facets candidate ON seed.entity_id=candidate.entity_id
            WHERE seed.owner=",
        )
        .push_bind(id.clone())
        .push(
            " AND seed.kind IN ('Genre','Tag','Studio','Person') GROUP BY candidate.owner)
            related ON related.owner=entry.id",
        );
    }
    sql.push(" WHERE 1");
    extras::restrict(&mut sql, query);
    facets::restrict(&mut sql, query);
    music::restrict(&mut sql, query, groups);
    if let Some(value) = query.has_subtitles {
        sql.push(" AND (entry.id IN (SELECT owner FROM track_languages WHERE kind='Subtitle'))=")
            .push_bind(value);
    }
    for (kind, languages) in [
        ("Subtitle", &query.subtitle_languages),
        ("Audio", &query.audio_languages),
    ] {
        if !languages.is_empty() {
            sql.push(" AND entry.id IN (SELECT owner FROM track_languages WHERE kind=")
                .push_bind(kind)
                .push(" AND language COLLATE NOCASE IN (");
            let mut params = sql.separated(",");
            for language in languages.split(',') {
                params.push_bind(language.trim().to_owned());
            }
            sql.push("))");
        }
    }
    if resume {
        sql.push(" AND position>0");
    }
    if let Some(value) = favorite {
        sql.push(" AND coalesce(favorite,0)=").push_bind(value);
    }
    if let Some(value) = played {
        sql.push(" AND coalesce(played,0)=").push_bind(value);
    }
    let parent = query.parent_id.replace('-', "").to_ascii_lowercase();
    let recursive = query.recursive
        || matches!(
            page,
            Page::Latest | Page::Resume | Page::Hints | Page::NextUp
        );
    match parent.as_str() {
        "" => (),
        TV if recursive => {
            sql.push(" AND entry.kind IN ('Series','Season','Episode')");
        }
        MOVIES | MUSIC | TV => {
            sql.push(" AND entry.parent_id=").push_bind(parent);
        }
        _ => {
            sql.push(" AND (entry.parent_id=").push_bind(parent.clone());
            if recursive {
                sql.push(" OR entry.series_id=").push_bind(parent.clone());
            }
            sql.push(" OR entry.id IN (SELECT item_id FROM music_tracks WHERE ")
                .push_bind(parent.clone())
                .push(" IN (album_id,artist_id,album_artist_id,genre_id))");
            if groups {
                sql.push(" OR entry.kind IN ('MusicArtist','MusicAlbum','MusicGenre')");
            }
            sql.push(" OR entry.id IN (SELECT entry_id FROM collection_items WHERE collection_id=")
                .push_bind(parent)
                .push("))");
        }
    }
    if !query.series_id.is_empty() {
        sql.push(" AND entry.series_id=")
            .push_bind(query.series_id.replace('-', ""));
    }
    if !query.season_id.is_empty() {
        sql.push(" AND entry.parent_id=")
            .push_bind(query.season_id.replace('-', ""));
    }
    if let Some(season) = query.season {
        sql.push(" AND entry.season_number=").push_bind(season);
    }
    if let Some(specials) = query.is_special_season {
        sql.push(" AND (entry.season_number=0)=")
            .push_bind(specials);
    }
    match page {
        Page::Similar { id, kind } => {
            sql.push(" AND entry.kind=")
                .push_bind(kind.clone())
                .push(" AND entry.id<>")
                .push_bind(id.clone());
        }
        Page::Seasons => {
            sql.push(" AND entry.kind='Season'");
        }
        Page::Episodes => {
            sql.push(" AND entry.kind='Episode'");
        }
        Page::Latest => {
            sql.push(" AND entry.kind NOT IN ('Series','Season')");
        }
        Page::NextUp => {
            sql.push(" AND entry.id IN (SELECT id FROM (
                SELECT episode.id, row_number() OVER (PARTITION BY episode.series_id ORDER BY episode.season_number,episode.episode_number,episode.id) AS next
                FROM entries episode LEFT JOIN progress history ON history.item_id=episode.id AND history.user_id=")
                .push_bind(user.id.clone()).push(" WHERE episode.kind='Episode' AND episode.season_number>0 AND coalesce(history.played,0)=0
                AND episode.series_id IN (SELECT seen.series_id FROM progress JOIN entries seen ON seen.id=progress.item_id WHERE progress.user_id=")
                .push_bind(user.id.clone()).push(" AND (played OR position>0))) WHERE next=1)");
        }
        _ => (),
    }
    for (kind, media) in [
        ("Movie", "Video"),
        ("Audio", "Audio"),
        ("Series", "Unknown"),
        ("Season", "Unknown"),
        ("Episode", "Video"),
    ] {
        let with_trailers = kind == "Movie" && query.requests_trailers();
        if (!query.media_types.is_empty() && !contains(&query.media_types, media))
            || (!query.allows_type(kind) && !with_trailers)
        {
            sql.push(" AND entry.kind!=").push_bind(kind);
        }
    }
    if matches!(projection, Projection::Items | Projection::Count) {
        for (value, op) in [
            (&query.name_starts_with_or_greater, ">="),
            (&query.name_less_than, "<"),
        ] {
            if !value.is_empty() {
                sql.push(" AND entry.name COLLATE NOCASE ")
                    .push(op)
                    .push_bind(value.clone());
            }
        }
        if !query.name_starts_with.is_empty() {
            sql.push(" AND instr(lower(entry.name),lower(")
                .push_bind(query.name_starts_with.clone())
                .push("))=1");
        }
    }
    if !query.search_term.is_empty() {
        if query.search_term.chars().nth(2).is_some() {
            let phrase = format!("\"{}\"", query.search_term.replace('"', "\"\""));
            sql.push(" AND (entry.rowid IN (SELECT rowid FROM titles WHERE titles MATCH ")
                .push_bind(phrase)
                .push(")");
            if groups {
                sql.push(" OR (entry.rowid IS NULL AND instr(entry.search_name,")
                    .push_bind(query.search_term.clone())
                    .push(")>0)");
            }
            sql.push(")");
        } else {
            sql.push(" AND (instr(entry.search_name,")
                .push_bind(query.search_term.clone())
                .push(")>0 OR instr(entry.joined_name,")
                .push_bind(query.search_term.clone())
                .push(")>0)");
        }
    }
    for (values, predicate) in [
        (&query.ids, " AND entry.id IN ("),
        (&query.exclude_item_ids, " AND entry.id NOT IN ("),
    ] {
        if values.is_empty() {
            continue;
        }
        sql.push(predicate);
        let mut ids = sql.separated(",");
        for id in values.split(',') {
            ids.push_bind(id.trim().replace('-', "").to_ascii_lowercase());
        }
        sql.push(")");
    }
    sql
}

fn has_any_facet(
    entry: &CachedEntry,
    kind: &'static str,
    names: &str,
    ids: &str,
    delim: char,
) -> bool {
    entry.facets.iter().any(|f| {
        if f.kind != kind {
            return false;
        }
        let name_ok = names.is_empty()
            || names
                .split(delim)
                .any(|v| v.trim().eq_ignore_ascii_case(&f.name));
        let id_ok = ids.is_empty()
            || ids.split([',', '|']).any(|v| {
                let v = v.trim();
                if v.contains('-') {
                    v.replace('-', "").eq_ignore_ascii_case(&f.entity_id)
                } else {
                    v.eq_ignore_ascii_case(&f.entity_id)
                }
            });
        name_ok && id_ok
    })
}

fn can_use_fast_catalog(snap: &CatalogSnapshot, query: &Browse, page: &Page) -> bool {
    if matches!(page, Page::NextUp | Page::Similar { .. }) {
        return false;
    }
    if music::groups(query, page) && snap.counts.songs > 0 {
        return false;
    }
    if query.has_trailer.is_some()
        || query.has_theme_song.is_some()
        || query.has_theme_video.is_some()
        || query.has_special_feature.is_some()
        || query.requests_trailers()
        || !query.ids.is_empty()
        || !query.artists.is_empty()
        || !query.artist_ids.is_empty()
        || !query.exclude_artist_ids.is_empty()
        || !query.album_artist_ids.is_empty()
        || !query.contributing_artist_ids.is_empty()
        || !query.albums.is_empty()
        || !query.album_ids.is_empty()
        || query.album_artists_only
        || !query.related.is_empty()
        || !query.person_types.is_empty()
        || !query.exclude_person_types.is_empty()
    {
        return false;
    }
    if !query.parent_id.is_empty() {
        let parent = query.parent_id.replace('-', "").to_ascii_lowercase();
        if !matches!(parent.as_str(), MOVIES | MUSIC | TV) {
            let is_known_folder = snap
                .by_id
                .get(&parent)
                .is_some_and(|&i| matches!(snap.entries[i].kind, "Series" | "Season"));
            if !is_known_folder {
                return false;
            }
        }
    }
    if matches!(page, Page::Library) {
        if query.sort_by.is_empty()
            && !query.parent_id.is_empty()
            && query.parent_id.replace('-', "") != MUSIC
            && query.include_item_types.eq_ignore_ascii_case("Audio")
        {
            return false;
        }
        if let Some(sort) = query.sort_by.to_ascii_lowercase().split(',').next()
            && matches!(
                sort,
                "random" | "artist" | "albumartist" | "album" | "indexnumber" | "parentindexnumber"
            )
        {
            return false;
        }
    }
    true
}

#[inline]
fn bytes_contains(haystack: &[u8], needle: &[u8]) -> bool {
    let n = needle.len();
    if n == 0 {
        return true;
    }
    if haystack.len() < n {
        return false;
    }
    let first = needle[0];
    if n == 1 {
        return haystack.contains(&first);
    }
    let last = needle[n - 1];
    let end = haystack.len() - n;
    let mut i = 0;
    while i <= end {
        if haystack[i] == first
            && haystack[i + n - 1] == last
            && (n <= 2 || haystack[i + 1..i + n - 1] == needle[1..n - 1])
        {
            return true;
        }
        i += 1;
    }
    false
}

fn collect_fast_candidates(
    snap: &CatalogSnapshot,
    query: &Browse,
    page: &Page,
    progress: Option<&HashMap<String, ProgressEntry>>,
) -> Vec<usize> {
    let resume = matches!(page, Page::Resume) || contains(&query.filters, "IsResumable");
    let favorite = query
        .is_favorite
        .or(contains(&query.filters, "IsFavorite").then_some(true));
    let played = query
        .is_played
        .or(contains(&query.filters, "IsPlayed").then_some(true))
        .or(contains(&query.filters, "IsUnplayed").then_some(false));
    let recursive = query.recursive
        || matches!(
            page,
            Page::Latest | Page::Resume | Page::Hints | Page::NextUp
        );
    let parent = query.parent_id.replace('-', "").to_ascii_lowercase();
    let series_id = if query.series_id.is_empty() {
        String::new()
    } else {
        query.series_id.replace('-', "").to_ascii_lowercase()
    };
    let season_id = if query.season_id.is_empty() {
        String::new()
    } else {
        query.season_id.replace('-', "").to_ascii_lowercase()
    };

    // Choose narrowest pre-indexed candidate slice!
    let mut already_searched = false;
    let mut already_genre = false;
    let mut already_studio = false;
    let mut already_person = false;
    let mut already_year = false;
    let search_hits: Vec<usize>;
    let base: &[usize] = if !query.search_term.is_empty()
        && series_id.is_empty()
        && season_id.is_empty()
        && query.person_ids.is_empty()
        && query.studio_ids.is_empty()
        && query.genre_ids.is_empty()
    {
        already_searched = true;
        let term = query.search_term.as_bytes();
        let blob = snap.search_blob.as_bytes();
        search_hits = snap
            .search_spans
            .iter()
            .filter_map(|sp| {
                let s = &blob[sp.start as usize..(sp.start + sp.len) as usize];
                if bytes_contains(s, term) {
                    return Some(sp.entry_idx as usize);
                }
                if sp.joined_len > 0 {
                    let j =
                        &blob[sp.joined_start as usize..(sp.joined_start + sp.joined_len) as usize];
                    if bytes_contains(j, term) {
                        return Some(sp.entry_idx as usize);
                    }
                }
                None
            })
            .collect();
        &search_hits
    } else if !series_id.is_empty() {
        snap.by_series.get(&series_id).map_or(&[], Vec::as_slice)
    } else if !season_id.is_empty() {
        snap.by_parent.get(&season_id).map_or(&[], Vec::as_slice)
    } else if !query.person_ids.is_empty() && !query.person_ids.contains([',', '|']) {
        already_person = query.person.is_empty();
        snap.facet_by_id
            .get(&(
                "Person",
                query
                    .person_ids
                    .trim()
                    .replace('-', "")
                    .to_ascii_lowercase(),
            ))
            .map_or(&[], Vec::as_slice)
    } else if !query.studio_ids.is_empty() && !query.studio_ids.contains([',', '|']) {
        already_studio = query.studios.is_empty();
        snap.facet_by_id
            .get(&(
                "Studio",
                query
                    .studio_ids
                    .trim()
                    .replace('-', "")
                    .to_ascii_lowercase(),
            ))
            .map_or(&[], Vec::as_slice)
    } else if !query.genre_ids.is_empty() && !query.genre_ids.contains([',', '|']) {
        already_genre = query.genres.is_empty();
        snap.facet_by_id
            .get(&(
                "Genre",
                query.genre_ids.trim().replace('-', "").to_ascii_lowercase(),
            ))
            .map_or(&[], Vec::as_slice)
    } else if !query.genres.is_empty() && !query.genres.contains('|') {
        already_genre = query.genre_ids.is_empty();
        snap.facet_by_name
            .get(&("Genre", query.genres.trim().to_ascii_lowercase()))
            .map_or(&[], Vec::as_slice)
    } else if !query.years.is_empty() && !query.years.contains(',') {
        already_year = true;
        snap.facet_by_name
            .get(&("Year", query.years.trim().to_ascii_lowercase()))
            .map_or(&[], Vec::as_slice)
    } else if matches!(page, Page::Latest) && parent.is_empty() {
        &snap.by_added_desc
    } else if parent == MOVIES {
        &snap.movies_by_sort
    } else if !parent.is_empty() && !(parent == TV && recursive) && !recursive {
        snap.by_parent.get(&parent).map_or(&[], Vec::as_slice)
    } else if query.include_item_types.eq_ignore_ascii_case("Movie")
        && query.exclude_item_types.is_empty()
    {
        &snap.movies_by_sort
    } else {
        &snap.non_extra_by_sort
    };

    let exclude_ids: Vec<String> = if query.exclude_item_ids.is_empty() {
        Vec::new()
    } else {
        query
            .exclude_item_ids
            .split(',')
            .map(|id| id.trim().replace('-', "").to_ascii_lowercase())
            .collect()
    };
    let name_starts_lower = if query.name_starts_with.is_empty() {
        String::new()
    } else {
        query.name_starts_with.to_ascii_lowercase()
    };

    let mut out = Vec::with_capacity(base.len().min(256));
    for &idx in base {
        let e = &snap.entries[idx];
        if e.is_extra {
            continue;
        }
        // Page kind constraints
        match page {
            Page::Seasons if e.kind != "Season" => continue,
            Page::Episodes if e.kind != "Episode" => continue,
            Page::Latest if matches!(e.kind, "Series" | "Season") => continue,
            _ => {}
        }
        // Kind & media_types constraints
        if (!query.media_types.is_empty() && !contains(&query.media_types, e.media_type))
            || !query.allows_type(e.kind)
        {
            continue;
        }
        // Parent constraints
        match parent.as_str() {
            "" => {}
            TV if recursive => {
                if !matches!(e.kind, "Series" | "Season" | "Episode") {
                    continue;
                }
            }
            MOVIES | MUSIC | TV => {
                if e.raw_parent_id != parent {
                    continue;
                }
            }
            _ => {
                let ok = e.raw_parent_id == parent
                    || (recursive && e.series_id.as_deref() == Some(parent.as_str()));
                if !ok {
                    continue;
                }
            }
        }
        if !series_id.is_empty() && e.series_id.as_deref() != Some(series_id.as_str()) {
            continue;
        }
        if !season_id.is_empty() && e.raw_parent_id != season_id {
            continue;
        }
        if let Some(s) = query.season
            && e.season_number != Some(i64::from(s))
        {
            continue;
        }
        if let Some(specials) = query.is_special_season
            && (e.season_number == Some(0)) != specials
        {
            continue;
        }
        // Facet filters
        if !already_genre
            && (!query.genres.is_empty() || !query.genre_ids.is_empty())
            && !has_any_facet(e, "Genre", &query.genres, &query.genre_ids, '|')
        {
            continue;
        }
        if !already_studio
            && (!query.studios.is_empty() || !query.studio_ids.is_empty())
            && !has_any_facet(e, "Studio", &query.studios, &query.studio_ids, '|')
        {
            continue;
        }
        if !already_person
            && (!query.person.is_empty() || !query.person_ids.is_empty())
            && !has_any_facet(e, "Person", &query.person, &query.person_ids, '|')
        {
            continue;
        }
        if !query.tags.is_empty() && !has_any_facet(e, "Tag", &query.tags, "", '|') {
            continue;
        }
        if !query.official_ratings.is_empty()
            && !has_any_facet(e, "OfficialRating", &query.official_ratings, "", '|')
        {
            continue;
        }
        if !already_year
            && !query.years.is_empty()
            && !has_any_facet(e, "Year", &query.years, "", ',')
        {
            continue;
        }
        // Subtitle / language filters
        if let Some(want_subs) = query.has_subtitles {
            let has_subs = e.playback.as_ref().is_some_and(|p| p.has_subtitles);
            if has_subs != want_subs {
                continue;
            }
        }
        if !query.subtitle_languages.is_empty() {
            let ok = e.playback.as_ref().is_some_and(|p| {
                p.tracks.iter().any(|t| {
                    t.kind == crate::cache::TrackKind::Subtitle
                        && t.language.as_deref().is_some_and(|l| {
                            query
                                .subtitle_languages
                                .split(',')
                                .any(|want| want.trim().eq_ignore_ascii_case(l))
                        })
                })
            });
            if !ok {
                continue;
            }
        }
        if !query.audio_languages.is_empty() {
            let ok = e.playback.as_ref().is_some_and(|p| {
                p.tracks.iter().any(|t| {
                    t.kind == crate::cache::TrackKind::Audio
                        && t.language.as_deref().is_some_and(|l| {
                            query
                                .audio_languages
                                .split(',')
                                .any(|want| want.trim().eq_ignore_ascii_case(l))
                        })
                })
            });
            if !ok {
                continue;
            }
        }
        // Progress filters
        if resume || favorite.is_some() || played.is_some() {
            let p = progress.and_then(|m| m.get(&e.id));
            if resume && p.is_none_or(|p| p.position <= 0) {
                continue;
            }
            if let Some(fav) = favorite
                && p.is_some_and(|p| p.favorite) != fav
            {
                continue;
            }
            if let Some(pl) = played
                && p.is_some_and(|p| p.played) != pl
            {
                continue;
            }
        }
        // Name & search filters
        if !query.name_starts_with_or_greater.is_empty()
            && cmp_nocase(&e.name, &query.name_starts_with_or_greater).is_lt()
        {
            continue;
        }
        if !query.name_less_than.is_empty() && !cmp_nocase(&e.name, &query.name_less_than).is_lt() {
            continue;
        }
        if !name_starts_lower.is_empty()
            && !e.name.to_ascii_lowercase().starts_with(&name_starts_lower)
        {
            continue;
        }
        if !already_searched && !query.search_term.is_empty() {
            let term = query.search_term.as_bytes();
            let matched = bytes_contains(e.search_name.as_bytes(), term)
                || e.joined_name
                    .as_deref()
                    .is_some_and(|j| bytes_contains(j.as_bytes(), term));
            if !matched {
                continue;
            }
        }
        if !exclude_ids.is_empty() && exclude_ids.iter().any(|ex| ex == &e.id) {
            continue;
        }
        out.push(idx);
    }
    out
}

async fn filters_fast(
    app: &App,
    user: &User,
    query: &Browse,
    legacy: bool,
) -> ApiResult<Option<Response>> {
    let snap = app.catalog.snapshot(app).await?;
    if !can_use_fast_catalog(&snap, query, &Page::Library) || !query.search_term.is_empty() {
        return Ok(None);
    }
    let needs_progress = contains(&query.filters, "IsResumable")
        || query.is_favorite.is_some()
        || contains(&query.filters, "IsFavorite")
        || query.is_played.is_some()
        || contains(&query.filters, "IsPlayed")
        || contains(&query.filters, "IsUnplayed");
    if !needs_progress
        && query.parent_id.is_empty()
        && query.exclude_item_types.is_empty()
        && query.media_types.is_empty()
        && query.genres.is_empty()
        && query.genre_ids.is_empty()
        && query.studios.is_empty()
        && query.studio_ids.is_empty()
        && query.person.is_empty()
        && query.person_ids.is_empty()
        && query.tags.is_empty()
        && query.years.is_empty()
        && query.official_ratings.is_empty()
        && query.has_subtitles.is_none()
        && query.subtitle_languages.is_empty()
        && query.audio_languages.is_empty()
        && query.exclude_item_ids.is_empty()
        && query.name_starts_with.is_empty()
        && query.name_starts_with_or_greater.is_empty()
        && query.name_less_than.is_empty()
        && query.series_id.is_empty()
        && query.season_id.is_empty()
        && query.season.is_none()
        && query.is_special_season.is_none()
    {
        if query.include_item_types.is_empty() {
            let body = if legacy {
                snap.filters_legacy_all_json.clone()
            } else {
                snap.filters2_all_json.clone()
            };
            return Ok(Some(
                ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
            ));
        } else if query.include_item_types.eq_ignore_ascii_case("Movie") {
            let body = if legacy {
                snap.filters_legacy_movie_json.clone()
            } else {
                snap.filters2_movie_json.clone()
            };
            return Ok(Some(
                ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
            ));
        }
    }

    let indices: Vec<usize> = if needs_progress {
        app.catalog
            .with_user_progress(&app.db, &user.id, |prog| {
                collect_fast_candidates(&snap, query, &Page::Library, Some(prog))
            })
            .await?
    } else {
        collect_fast_candidates(&snap, query, &Page::Library, None)
    };

    let mut genres: Vec<(&str, &str)> = Vec::new();
    let mut seen_genres = std::collections::HashSet::<(&str, &str)>::new();
    let mut tags: Vec<&str> = Vec::new();
    let mut seen_tags = std::collections::HashSet::<&str>::new();
    let mut ratings: Vec<&str> = Vec::new();
    let mut seen_ratings = std::collections::HashSet::<&str>::new();
    let mut years = BTreeSet::<i32>::new();
    let mut audio_langs = BTreeSet::<&str>::new();
    let mut sub_langs = BTreeSet::<&str>::new();

    for idx in indices {
        let e = &snap.entries[idx];
        for f in &e.facets {
            match f.kind {
                "Genre" => {
                    if seen_genres.insert((f.entity_id.as_str(), f.name.as_str())) {
                        genres.push((f.entity_id.as_str(), f.name.as_str()));
                    }
                }
                "Tag" => {
                    if seen_tags.insert(f.name.as_str()) {
                        tags.push(f.name.as_str());
                    }
                }
                "OfficialRating" if legacy => {
                    if seen_ratings.insert(f.name.as_str()) {
                        ratings.push(f.name.as_str());
                    }
                }
                "Year" if legacy => {
                    if let Ok(y) = f.name.parse::<i32>() {
                        years.insert(y);
                    }
                }
                _ => {}
            }
        }
        if !legacy && let Some(pb) = &e.playback {
            for l in &pb.audio_languages {
                audio_langs.insert(l.as_str());
            }
            for l in &pb.subtitle_languages {
                sub_langs.insert(l.as_str());
            }
        }
    }
    genres.sort_by(|a, b| cmp_nocase(a.1, b.1).then_with(|| a.0.cmp(b.0)));
    tags.sort_by(|a, b| cmp_nocase(a, b));
    let result = if legacy {
        ratings.sort_by(|a, b| cmp_nocase(a, b));
        let years_vec: Vec<i32> = years.into_iter().rev().collect();
        let genre_names: Vec<&str> = genres.iter().map(|(_, n)| *n).collect();
        json!({"Genres": genre_names, "Tags": tags, "Years": years_vec, "OfficialRatings": ratings})
    } else {
        let genre_objs: Vec<Value> = genres
            .iter()
            .map(|(id, name)| json!({"Id": id, "Name": name}))
            .collect();
        let audio: Vec<Value> = audio_langs
            .into_iter()
            .map(|l| json!({"Name": l, "Value": l}))
            .collect();
        let subs: Vec<Value> = sub_langs
            .into_iter()
            .map(|l| json!({"Name": l, "Value": l}))
            .collect();
        json!({"Genres": genre_objs, "Tags": tags, "AudioLanguages": audio, "SubtitleLanguages": subs})
    };
    Ok(Some(Json(result).into_response()))
}

async fn browse_fast(
    app: &App,
    user: &User,
    query: &Browse,
    page: &Page,
    original_term: &str,
) -> ApiResult<Option<Response>> {
    let snap = app.catalog.snapshot(app).await?;
    if !can_use_fast_catalog(&snap, query, page) {
        return Ok(None);
    }

    let limit = query
        .limit
        .unwrap_or(match page {
            Page::Seasons | Page::Episodes => 500,
            Page::Library => 100,
            _ => 20,
        })
        .min(500) as usize;
    let start = query.start_index as usize;
    let desc = matches!(page, Page::Library) && contains(&query.sort_order, "Descending");
    let sort_key = match page {
        Page::Latest => "datecreated",
        Page::Resume => "dateplayed",
        Page::Seasons | Page::Episodes => "season_episode",
        Page::Hints => "sortname",
        Page::Library => match query.sort_by.to_ascii_lowercase().split(',').next() {
            Some("datecreated") => "datecreated",
            Some("dateplayed") => "dateplayed",
            Some("runtime") => "runtime",
            Some("productionyear") => "productionyear",
            Some("communityrating") => "communityrating",
            Some("premieredate") => "premieredate",
            _ => "sortname",
        },
        _ => return Ok(None),
    };

    // Ultra-fast O(1) slice path when browsing an unfiltered pre-sorted index!
    let no_extra_filters = query.genres.is_empty()
        && query.genre_ids.is_empty()
        && query.studios.is_empty()
        && query.studio_ids.is_empty()
        && query.person.is_empty()
        && query.person_ids.is_empty()
        && query.tags.is_empty()
        && query.years.is_empty()
        && query.official_ratings.is_empty()
        && query.has_subtitles.is_none()
        && query.subtitle_languages.is_empty()
        && query.audio_languages.is_empty()
        && query.is_favorite.is_none()
        && query.is_played.is_none()
        && query.filters.is_empty()
        && query.media_types.is_empty()
        && query.exclude_item_types.is_empty()
        && query.exclude_item_ids.is_empty()
        && query.name_starts_with.is_empty()
        && query.name_starts_with_or_greater.is_empty()
        && query.name_less_than.is_empty()
        && query.series_id.is_empty()
        && query.season_id.is_empty()
        && query.season.is_none()
        && query.is_special_season.is_none();
    let is_simple_unfiltered = no_extra_filters && query.search_term.is_empty();
    let parent_norm = if no_extra_filters && !query.parent_id.is_empty() {
        query.parent_id.replace('-', "").to_ascii_lowercase()
    } else {
        String::new()
    };

    let presorted_slice: Option<&[usize]> = if is_simple_unfiltered {
        match (
            page,
            sort_key,
            desc,
            parent_norm.as_str(),
            query.include_item_types.as_str(),
        ) {
            (Page::Library, "sortname", false, MOVIES, "" | "Movie" | "movie") => {
                Some(&snap.movies_by_sort)
            }
            (Page::Library, "sortname", false, "", "Movie" | "movie") => Some(&snap.movies_by_sort),
            (Page::Library, "productionyear", true, MOVIES | "", "Movie" | "movie")
            | (Page::Library, "productionyear", true, MOVIES, "") => {
                Some(&snap.movies_by_year_desc)
            }
            (Page::Library, "sortname", false, "", "") => Some(&snap.non_extra_by_sort),
            (Page::Latest, "datecreated", false, "", "") => Some(&snap.by_added_desc),
            _ => None,
        }
    } else {
        None
    };

    // Single-pass zero-sort top-K search when scanning search_spans in sortname ASC order.
    let is_fast_pure_search = no_extra_filters
        && !query.search_term.is_empty()
        && matches!(page, Page::Library | Page::Hints)
        && sort_key == "sortname"
        && !desc
        && (parent_norm.is_empty() || parent_norm == MOVIES)
        && (query.include_item_types.is_empty()
            || query.include_item_types.eq_ignore_ascii_case("Movie"));

    let wants_people = contains(&query.fields, "People");
    let enable_images = query.enable_images != Some(false);
    let enable_user_data = query.enable_user_data != Some(false);
    let count_enabled = query.enable_total_record_count != Some(false);

    let render_page = |page_indices: &[usize],
                       total: usize,
                       prog: &HashMap<String, ProgressEntry>|
     -> Option<String> {
        if wants_people && page_indices.iter().any(|&i| snap.entries[i].has_people) {
            return None;
        }
        if matches!(page, Page::Hints) {
            let mut out = String::with_capacity(page_indices.len() * 256 + 64);
            out.push_str("{\"SearchHints\":[");
            for (pos, &idx) in page_indices.iter().enumerate() {
                if pos > 0 {
                    out.push(',');
                }
                let e = &snap.entries[idx];
                let idx_num = e
                    .season_number
                    .map(|s| e.episode_number.unwrap_or(s))
                    .or(e.music_track);
                let parent_idx = if e.season_number.is_some() && e.episode_number.is_some() {
                    e.season_number
                } else {
                    e.music_disc
                };
                let hint = json!({
                    "ItemId": e.id,
                    "Id": e.id,
                    "Name": e.name,
                    "MatchedTerm": original_term,
                    "Album": e.music_album,
                    "AlbumId": e.music_album_id,
                    "AlbumArtist": e.music_album_artist,
                    "Artists": e.music_artists_json.as_deref()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .unwrap_or_else(|| json!([])),
                    "Type": e.kind,
                    "MediaType": e.media_type,
                    "IsFolder": e.child_count.is_some(),
                    "Series": e.series_name,
                    "IndexNumber": idx_num,
                    "ParentIndexNumber": parent_idx,
                    "PrimaryImageTag": if enable_images { e.primary_image_tag.as_deref() } else { None },
                });
                out.push_str(&hint.to_string());
            }
            let _ = write!(out, "],\"TotalRecordCount\":{total}}}");
            return Some(out);
        }
        let mut out = String::with_capacity(page_indices.len() * 640 + 64);
        if matches!(page, Page::Latest) {
            out.push('[');
        } else {
            out.push_str("{\"Items\":[");
        }
        for (pos, &idx) in page_indices.iter().enumerate() {
            if pos > 0 {
                out.push(',');
            }
            let e = &snap.entries[idx];
            let p = if enable_user_data {
                prog.get(&e.id)
            } else {
                None
            };
            write_entry_json(
                &mut out,
                e,
                &query.fields,
                enable_images,
                enable_user_data,
                p,
            );
        }
        if matches!(page, Page::Latest) {
            out.push(']');
        } else {
            let reported_total = if count_enabled { total } else { 0 };
            let _ = write!(
                out,
                "],\"TotalRecordCount\":{reported_total},\"StartIndex\":{start}}}"
            );
        }
        Some(out)
    };

    let body: Option<String> = app
        .catalog
        .with_user_progress(&app.db, &user.id, |prog| {
            if let Some(slice) = presorted_slice {
                let total = if matches!(page, Page::Latest) {
                    slice.len().min(limit)
                } else {
                    slice.len()
                };
                let end = start.saturating_add(limit).min(slice.len());
                let page_slice = if start < slice.len() {
                    &slice[start..end]
                } else {
                    &[]
                };
                return render_page(page_slice, total, prog);
            }

            if is_fast_pure_search {
                let need = start.saturating_add(limit);
                let mut prefix_hits = Vec::with_capacity(need.min(128));
                let mut other_hits = Vec::with_capacity(need.min(128));
                let mut prefix_total = 0usize;
                let mut other_total = 0usize;
                let term_bytes = query.search_term.as_bytes();
                let blob = snap.search_blob.as_bytes();
                let check_parent_movies = parent_norm == MOVIES;
                let check_kind_movie = query.include_item_types.eq_ignore_ascii_case("Movie");
                for sp in &snap.search_spans {
                    let s = &blob[sp.start as usize..(sp.start + sp.len) as usize];
                    let mut matched = bytes_contains(s, term_bytes);
                    let mut is_prefix = matched && s.starts_with(term_bytes);
                    if !is_prefix && sp.joined_len > 0 {
                        let j = &blob
                            [sp.joined_start as usize..(sp.joined_start + sp.joined_len) as usize];
                        if j.starts_with(term_bytes) {
                            matched = true;
                            is_prefix = true;
                        } else if !matched && bytes_contains(j, term_bytes) {
                            matched = true;
                        }
                    }
                    if !matched {
                        continue;
                    }
                    let idx = sp.entry_idx as usize;
                    if check_kind_movie && snap.entries[idx].kind != "Movie" {
                        continue;
                    }
                    if check_parent_movies && snap.entries[idx].raw_parent_id != MOVIES {
                        continue;
                    }
                    if is_prefix {
                        prefix_total += 1;
                        if prefix_hits.len() < need {
                            prefix_hits.push(idx);
                        }
                    } else {
                        other_total += 1;
                        if other_hits.len() < need {
                            other_hits.push(idx);
                        }
                    }
                }
                let total = prefix_total + other_total;
                let mut page_vec = Vec::with_capacity(limit.min(total));
                if start < prefix_total {
                    let p_end = need.min(prefix_hits.len());
                    page_vec.extend_from_slice(&prefix_hits[start..p_end]);
                    let rem = limit.saturating_sub(page_vec.len());
                    if rem > 0 {
                        let o_end = rem.min(other_hits.len());
                        page_vec.extend_from_slice(&other_hits[..o_end]);
                    }
                } else {
                    let o_start = start - prefix_total;
                    if o_start < other_hits.len() {
                        let o_end = (o_start + limit).min(other_hits.len());
                        page_vec.extend_from_slice(&other_hits[o_start..o_end]);
                    }
                }
                return render_page(&page_vec, total, prog);
            }

            let mut matched = collect_fast_candidates(&snap, query, page, Some(prog));
            let has_search =
                matches!(page, Page::Library | Page::Hints) && !query.search_term.is_empty();
            let already_sorted = !has_search
                && !desc
                && ((sort_key == "sortname" && query.series_id.is_empty())
                    || (sort_key == "season_episode" && !query.series_id.is_empty())
                    || (matches!(page, Page::Latest)
                        && sort_key == "datecreated"
                        && query.parent_id.is_empty()));

            if has_search && !desc && sort_key == "sortname" && query.series_id.is_empty() {
                // `matched` is already in sortname ASC order; stable O(N) partition puts prefix hits first!
                let term = query.search_term.as_str();
                let mut prefix = Vec::new();
                let mut other = Vec::with_capacity(matched.len());
                for idx in matched {
                    let e = &snap.entries[idx];
                    if e.search_name.starts_with(term)
                        || e.joined_name
                            .as_deref()
                            .is_some_and(|j| j.starts_with(term))
                    {
                        prefix.push(idx);
                    } else {
                        other.push(idx);
                    }
                }
                prefix.extend(other);
                matched = prefix;
            } else if !already_sorted {
                let term = query.search_term.as_str();
                let cmp = |&a_idx: &usize, &b_idx: &usize| {
                    let a = &snap.entries[a_idx];
                    let b = &snap.entries[b_idx];
                    if has_search {
                        let a_pre = a.search_name.starts_with(term)
                            || a.joined_name
                                .as_deref()
                                .is_some_and(|j| j.starts_with(term));
                        let b_pre = b.search_name.starts_with(term)
                            || b.joined_name
                                .as_deref()
                                .is_some_and(|j| j.starts_with(term));
                        match b_pre.cmp(&a_pre) {
                            std::cmp::Ordering::Equal => {}
                            ord => return ord,
                        }
                    }
                    let primary = match sort_key {
                        "datecreated" => {
                            let ord = a.added.cmp(&b.added);
                            if matches!(page, Page::Latest) {
                                ord.reverse()
                            } else {
                                ord
                            }
                        }
                        "dateplayed" => {
                            let al = prog.get(&a.id).and_then(|p| p.last_played.as_deref());
                            let bl = prog.get(&b.id).and_then(|p| p.last_played.as_deref());
                            let ord = al.cmp(&bl);
                            if matches!(page, Page::Resume) {
                                ord.reverse()
                            } else {
                                ord
                            }
                        }
                        "runtime" => a.duration_ticks.cmp(&b.duration_ticks),
                        "productionyear" => a.production_year.cmp(&b.production_year),
                        "communityrating" => match (a.community_rating, b.community_rating) {
                            (None, None) => std::cmp::Ordering::Equal,
                            (None, Some(_)) => std::cmp::Ordering::Less,
                            (Some(_), None) => std::cmp::Ordering::Greater,
                            (Some(x), Some(y)) => x.total_cmp(&y),
                        },
                        "premieredate" => a.premiere_date.cmp(&b.premiere_date),
                        "season_episode" => a
                            .season_number
                            .cmp(&b.season_number)
                            .then_with(|| a.episode_number.cmp(&b.episode_number)),
                        _ => a.sort_name.cmp(&b.sort_name),
                    };
                    let primary = if desc { primary.reverse() } else { primary };
                    primary
                        .then_with(|| {
                            if sort_key == "sortname" {
                                cmp_nocase(&a.name, &b.name)
                            } else {
                                std::cmp::Ordering::Equal
                            }
                        })
                        .then_with(|| a.id.cmp(&b.id))
                };
                let needed = start.saturating_add(limit);
                if needed > 0 && needed < matched.len() / 2 {
                    matched.select_nth_unstable_by(needed - 1, cmp);
                    matched[..needed].sort_unstable_by(cmp);
                } else {
                    matched.sort_unstable_by(cmp);
                }
            }

            let total = if matches!(page, Page::Latest) {
                matched.len().min(limit)
            } else {
                matched.len()
            };
            let end = start.saturating_add(limit).min(matched.len());
            let page_slice = if start < matched.len() {
                &matched[start..end]
            } else {
                &[]
            };
            render_page(page_slice, total, prog)
        })
        .await?;

    Ok(body.map(|json| ([(header::CONTENT_TYPE, "application/json")], json).into_response()))
}

async fn browse_response(
    app: &App,
    user: &User,
    mut query: Browse,
    page: Page,
) -> ApiResult<Response> {
    if let Some(id) = &query.user_id {
        check_legacy_user(user, id)?;
    }
    let term = search_key(&query.search_term);
    let original_term = std::mem::replace(&mut query.search_term, term);
    if let Some(resp) = browse_fast(app, user, &query, &page, &original_term).await? {
        return Ok(resp);
    }
    query.search_term = original_term;
    Ok(browse(app, user, query, page).await?.into_response())
}

async fn browse(app: &App, user: &User, mut query: Browse, page: Page) -> ApiResult<Json<Value>> {
    if let Some(id) = &query.user_id {
        check_legacy_user(user, id)?;
    }
    let term = search_key(&query.search_term);
    let original_term = std::mem::replace(&mut query.search_term, term);
    let mut sql = filtered(&query, &page, user, Projection::Items);
    let sort = match page {
        Page::Similar { .. } => "related.score DESC,entry.sort_name",
        Page::Latest => "added DESC",
        Page::Resume => "last_played DESC",
        Page::Seasons | Page::Episodes => "entry.season_number, entry.episode_number",
        Page::NextUp | Page::Hints => "entry.sort_name",
        Page::Library
            if query.sort_by.is_empty()
                && !query.parent_id.is_empty()
                && query.parent_id.replace('-', "") != MUSIC
                && query.include_item_types.eq_ignore_ascii_case("Audio") =>
        {
            "(SELECT disc FROM music_tracks WHERE item_id=entry.id),(SELECT track FROM music_tracks WHERE item_id=entry.id),entry.sort_name"
        }
        Page::Library => query.sort_column(),
    };
    sql.push(" ORDER BY ");
    if matches!(page, Page::Library | Page::Hints) && !query.search_term.is_empty() {
        sql.push("CASE WHEN instr(entry.search_name,")
            .push_bind(query.search_term.clone())
            .push(")=1 OR instr(entry.joined_name,")
            .push_bind(query.search_term.clone())
            .push(")=1 THEN 0 ELSE 1 END, ");
    }
    sql.push(sort);
    if matches!(page, Page::Library) && contains(&query.sort_order, "Descending") {
        sql.push(" DESC");
    }
    if sort == "entry.sort_name" {
        sql.push(", entry.name");
    }
    let limit = query
        .limit
        .unwrap_or(match page {
            Page::Seasons | Page::Episodes => 500,
            Page::Library => 100,
            _ => 20,
        })
        .min(500);
    sql.push(", entry.id LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(query.start_index);
    let mut tx = app.db.begin().await?;
    let mut rows = sql.build_query_as::<Item>().fetch_all(&mut *tx).await?;
    music::attach(&mut tx, rows.iter_mut()).await?;
    let total: i64 = if query.enable_total_record_count == Some(false) {
        0
    } else if matches!(page, Page::Latest)
        || (query.start_index == 0 && rows.len() < limit as usize)
    {
        rows.len() as i64
    } else {
        filtered(&query, &page, user, Projection::Count)
            .build_query_scalar()
            .fetch_one(&mut *tx)
            .await?
    };
    tx.commit().await?;
    let mut items: Vec<Value> = rows
        .iter()
        .map(|item| item.dto(app, &query.fields))
        .collect::<ApiResult<_>>()?;
    if query.enable_images != Some(false) {
        artwork::attach(app, &mut items).await?;
    } else {
        for item in &mut items {
            if let Some(map) = item.as_object_mut() {
                map.remove("ImageTags");
                map.remove("BackdropImageTags");
            }
        }
    }
    if query.enable_user_data == Some(false) {
        for item in &mut items {
            if let Some(fields) = item.as_object_mut() {
                fields.remove("UserData");
            }
        }
    }
    if matches!(page, Page::Hints) {
        for item in &mut items {
            *item = json!({"ItemId":item["Id"],"Id":item["Id"],"Name":item["Name"],"MatchedTerm":original_term,
                "Album":item["Album"],"AlbumId":item["AlbumId"],"AlbumArtist":item["AlbumArtist"],"Artists":item.get("Artists").cloned().unwrap_or_else(||json!([])),
                "Type":item["Type"],"MediaType":item["MediaType"],"IsFolder":item["IsFolder"],"Series":item["SeriesName"],
                "IndexNumber":item["IndexNumber"],"ParentIndexNumber":item["ParentIndexNumber"],"PrimaryImageTag":item["ImageTags"]["Primary"]});
        }
        return Ok(Json(json!({"SearchHints":items,"TotalRecordCount":total})));
    }
    if matches!(page, Page::Latest) {
        return Ok(Json(Value::Array(items)));
    }
    Ok(Json(
        json!({"Items":items,"TotalRecordCount":total,"StartIndex":query.start_index}),
    ))
}

async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Browse,
) -> ApiResult<Response> {
    if query.include_item_types.eq_ignore_ascii_case("Playlist")
        || query.parent_id.replace('-', "") == playlists::FOLDER
    {
        return Ok(playlists::list(&app, &user, &query).await?.into_response());
    }
    if query.include_item_types.eq_ignore_ascii_case("BoxSet")
        || query.parent_id.replace('-', "") == collections::FOLDER
    {
        return Ok(collections::list(&app, &user, &query)
            .await?
            .into_response());
    }
    browse_response(&app, &user, query, Page::Library).await
}

async fn seasons(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    mut query: Browse,
) -> ApiResult<Response> {
    query.series_id = id;
    browse_response(&app, &user, query, Page::Seasons).await
}

async fn episodes(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    mut query: Browse,
) -> ApiResult<Response> {
    query.series_id = id;
    browse_response(&app, &user, query, Page::Episodes).await
}

async fn next_up(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Browse,
) -> ApiResult<Response> {
    browse_response(&app, &user, query, Page::NextUp).await
}

async fn hints(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Browse,
) -> ApiResult<Response> {
    browse_response(&app, &user, query, Page::Hints).await
}

async fn latest(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Browse,
) -> ApiResult<Response> {
    browse_response(&app, &user, query, Page::Latest).await
}

async fn resume(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Browse,
) -> ApiResult<Response> {
    browse_response(&app, &user, query, Page::Resume).await
}

pub async fn find(app: &App, user: &User, id: &str) -> ApiResult<Item> {
    let mut sql = QueryBuilder::new(COLUMNS);
    sql.push(EXTRA_COLUMNS);
    sql.push("metadata.details metadata,").push(STREAMS).push(" FROM entries entry LEFT JOIN items ON items.id=entry.id LEFT JOIN metadata ON metadata.owner=entry.id LEFT JOIN progress ON item_id=entry.id AND user_id=")
        .push_bind(&user.id)
        .push(" WHERE entry.id=")
        .push_bind(id.replace('-', ""));
    let mut db = app.db.acquire().await?;
    let mut item: Item = sql
        .build_query_as()
        .fetch_optional(&mut *db)
        .await?
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    if item.kind == "Audio" {
        music::attach(&mut db, std::iter::once(&mut item)).await?;
    }
    Ok(item)
}

fn check_legacy_user(user: &User, user_id: &str) -> ApiResult<()> {
    if !uuid::Uuid::parse_str(user_id).is_ok_and(|uuid| uuid.simple().to_string() == user.id) {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    Ok(())
}

async fn legacy_list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(user_id): Path<String>,
    query: Browse,
) -> ApiResult<Response> {
    check_legacy_user(&user, &user_id)?;
    list(State(app), Extension(user), query).await
}

async fn legacy_detail(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path((user_id, id)): Path<(String, String)>,
) -> ApiResult<Response> {
    check_legacy_user(&user, &user_id)?;
    detail(State(app), Extension(user), Path(id)).await
}

async fn ancestors(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<Value>>> {
    let mut ancestors = Vec::new();
    let mut parent = match find(&app, &user, &id).await {
        Ok(item) => item.parent_id,
        Err(ApiError(StatusCode::NOT_FOUND))
            if music::detail(&app, &user, &id).await?.is_some() =>
        {
            MUSIC.into()
        }
        Err(ApiError(StatusCode::NOT_FOUND))
            if collections::detail(&app, &user, &id).await?.is_some() =>
        {
            collections::FOLDER.into()
        }
        Err(ApiError(StatusCode::NOT_FOUND))
            if playlists::detail(&app, &user, &id).await?.is_some() =>
        {
            playlists::FOLDER.into()
        }
        Err(error) => return Err(error),
    };
    while !matches!(
        parent.as_str(),
        MOVIES | MUSIC | TV | playlists::FOLDER | collections::FOLDER
    ) {
        if let Some(Json(folder)) = music::detail(&app, &user, &parent).await? {
            ancestors.push(folder);
            parent = MUSIC.into();
            break;
        }
        let folder = find(&app, &user, &parent).await?;
        ancestors.push(folder.dto(&app, "")?);
        parent = folder.parent_id;
    }
    artwork::attach(&app, &mut ancestors).await?;
    ancestors.extend(
        folders(&app, &user)
            .await?
            .into_iter()
            .filter(|view| view["Id"] == parent),
    );
    Ok(Json(ancestors))
}

async fn detail(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    if matches!(
        id.as_str(),
        MOVIES | MUSIC | TV | playlists::FOLDER | collections::FOLDER
    ) && let Some(folder) = folders(&app, &user)
        .await?
        .into_iter()
        .find(|folder| folder["Id"] == id)
    {
        return Ok(Json(folder).into_response());
    }
    let snap = app.catalog.snapshot(&app).await?;
    if let Some(entry) = snap.get(&id) {
        let json = app
            .catalog
            .with_user_progress(&app.db, &user.id, |prog| {
                let extra = entry
                    .playback
                    .as_ref()
                    .map_or(0, |pb| pb.streams_json.len() * 2 + 256);
                let mut out = String::with_capacity(
                    entry.detail_prefix_base.len() + entry.images_fragment.len() + extra + 256,
                );
                write_detail_json(&mut out, entry, prog.get(&entry.id));
                out
            })
            .await?;
        if !entry.has_people {
            return Ok(([(header::CONTENT_TYPE, "application/json")], json).into_response());
        }
        let mut item: Value =
            serde_json::from_str(&json).map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        artwork::attach_entities(&app, std::slice::from_mut(&mut item)).await?;
        return Ok(Json(item).into_response());
    }
    if let Some(playlist) = playlists::detail(&app, &user, &id).await? {
        return Ok(playlist.into_response());
    }
    if let Some(collection) = collections::detail(&app, &user, &id).await? {
        return Ok(collection.into_response());
    }
    if let Some(group) = music::detail(&app, &user, &id).await? {
        return Ok(group.into_response());
    }
    Ok(facets::by_id(&app, &id).await?.into_response())
}

pub async fn user_data(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let snap = app.catalog.snapshot(&app).await?;
    let entry = snap.get(&id).ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let json = app
        .catalog
        .with_user_progress(&app.db, &user.id, |prog| {
            let mut out = String::with_capacity(256);
            append_user_data_json(
                &mut out,
                &entry.id,
                entry.duration_ticks,
                prog.get(&entry.id),
            );
            out
        })
        .await?;
    Ok(([(header::CONTENT_TYPE, "application/json")], json).into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserQuery {
    #[serde(alias = "UserId")]
    user_id: Option<String>,
    #[serde(alias = "Likes")]
    likes: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
struct UserDataUpdate {
    rating: Option<f64>,
    likes: Option<bool>,
    is_favorite: Option<bool>,
    played: Option<bool>,
    play_count: Option<i32>,
    playback_position_ticks: Option<i64>,
    last_played_date: Option<String>,
}

async fn rate(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(query): Query<UserQuery>,
    method: axum::http::Method,
) -> ApiResult<Response> {
    let likes = query.likes.filter(|_| method == axum::http::Method::POST);
    let update = UserDataUpdate {
        likes,
        ..Default::default()
    };
    save_data(app, user, id, query, update, true).await
}

async fn update_data(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(query): Query<UserQuery>,
    Json(update): Json<UserDataUpdate>,
) -> ApiResult<Response> {
    save_data(app, user, id, query, update, false).await
}

async fn save_data(
    app: App,
    user: User,
    id: String,
    query: UserQuery,
    update: UserDataUpdate,
    replace_rating: bool,
) -> ApiResult<Response> {
    if query
        .user_id
        .is_some_and(|target| target.replace('-', "") != user.id)
    {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    let rating = update
        .rating
        .or_else(|| update.likes.map(|liked| if liked { 10.0 } else { 1.0 }));
    if rating.is_some_and(|value| !(0.0..=10.0).contains(&value))
        || update.play_count.is_some_and(|value| value < 0)
        || update
            .playback_position_ticks
            .is_some_and(|value| value < 0)
        || update
            .last_played_date
            .as_deref()
            .is_some_and(|date| chrono::DateTime::parse_from_rfc3339(date).is_err())
    {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let clean_id = id.replace('-', "");
    let result = sqlx::query(
        "INSERT INTO progress(user_id,item_id,rating,favorite,played,play_count,position,last_played)
         SELECT ?1,id,?2,coalesce(?3,0),coalesce(?4,0),coalesce(?5,0),coalesce(?6,0),?7
         FROM items WHERE id=?8
         ON CONFLICT(user_id,item_id) DO UPDATE SET
            rating=CASE WHEN ?9 THEN ?2 ELSE coalesce(?2,rating) END,
            favorite=coalesce(?3,favorite), played=coalesce(?4,played),
            play_count=coalesce(?5,play_count), position=coalesce(?6,position),
            last_played=coalesce(?7,last_played)"
    )
    .bind(&user.id)
    .bind(rating)
    .bind(update.is_favorite)
    .bind(update.played)
    .bind(update.play_count)
    .bind(update.playback_position_ticks)
    .bind(&update.last_played_date)
    .bind(&clean_id)
    .bind(replace_rating)
    .execute(&app.db)
    .await?;
    if result.rows_affected() == 0 {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    app.catalog.update_progress(&user.id, &clean_id, |entry| {
        if replace_rating {
            entry.rating = rating;
        } else if let Some(r) = rating {
            entry.rating = Some(r);
        }
        if let Some(fav) = update.is_favorite {
            entry.favorite = fav;
        }
        if let Some(p) = update.played {
            entry.played = p;
        }
        if let Some(pc) = update.play_count {
            entry.play_count = i64::from(pc);
        }
        if let Some(pos) = update.playback_position_ticks {
            entry.position = pos;
        }
        if let Some(lp) = update.last_played_date {
            entry.last_played = Some(lp);
        }
    });
    user_data(State(app), Extension(user), Path(id)).await
}
