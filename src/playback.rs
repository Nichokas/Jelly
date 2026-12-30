mod conditions;
mod plan;
mod profiles;
mod tracks;
use crate::{ApiError, ApiResult, App, auth::User, catalog, transcode::Params, versions};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use plan::{AudioChoice, Wish};
use profiles::{Delivery, Device, Fields};
use serde_json::{Value, json};
pub(crate) use tracks::{language_code, short_language_code};
use uuid::Uuid;

pub fn routes() -> Router<App> {
    Router::new().route("/Items/{id}/PlaybackInfo", get(sources).post(info))
}

/// What a client asked for. A query parameter wins over the same member of the body.
struct Ask {
    user: Option<String>,
    source: Option<String>,
    start: i64,
    wish: Wish,
    device: Option<Device>,
}

impl Ask {
    fn read(query: &Params, body: &Value) -> ApiResult<Self> {
        let empty = json!({});
        let body = match Fields::of(body)? {
            Some(body) => body,
            None => Fields::of(&empty)?.ok_or(ApiError(StatusCode::BAD_REQUEST))?,
        };
        let text = |name| ApiResult::Ok(query.get(name).map(str::to_owned).or(body.text(name)?));
        let int = |name| -> ApiResult<Option<i64>> {
            Ok(query
                .number::<i32>(name)?
                .map(i64::from)
                .or(body.int(name)?))
        };
        let flag = |name, default| -> ApiResult<bool> {
            let value = match query.get(name) {
                None => None,
                Some(value) => Some(
                    value
                        .to_ascii_lowercase()
                        .parse()
                        .map_err(|_| ApiError(StatusCode::BAD_REQUEST))?,
                ),
            };
            Ok(value.or(body.flag(name)?).unwrap_or(default))
        };
        // Live channels open on their own here, but a malformed flag is still an error.
        flag("AutoOpenLiveStream", false)?;
        Ok(Self {
            // The access check already resolved an account that the query names.
            user: match query.get("UserId") {
                Some(_) => None,
                None => body.text("UserId")?,
            },
            source: text("MediaSourceId")?.filter(|id| !id.trim().is_empty()),
            start: query
                .number::<i64>("StartTimeTicks")?
                .or(body.number("StartTimeTicks")?)
                .unwrap_or(0),
            wish: Wish {
                limit: int("MaxStreamingBitrate")?,
                audio: int("AudioStreamIndex")?,
                subtitle: int("SubtitleStreamIndex")?,
                channels: int("MaxAudioChannels")?,
                direct_play: flag("EnableDirectPlay", true)?,
                direct_stream: flag("EnableDirectStream", true)?,
                transcoding: flag("EnableTranscoding", true)?,
                copy_video: flag("AllowVideoStreamCopy", true)?,
                copy_audio: flag("AllowAudioStreamCopy", true)?,
                burn_subtitles: body
                    .flag("AlwaysBurnInSubtitleWhenTranscoding")?
                    .unwrap_or(false),
            },
            device: body.child("DeviceProfile")?.map(Device::read).transpose()?,
        })
    }
}

/// Request context a conversion URL carries back to the server.
struct Client<'a> {
    base_url: &'a str,
    session: String,
    device: Option<String>,
    token: Option<String>,
}

fn capped_bitrate(client: Option<i64>, remote_limit: i64) -> Option<i64> {
    match (client, remote_limit) {
        (_, ..=0) => client,
        (Some(requested), cap) => Some(requested.min(cap)),
        (None, cap) => Some(cap),
    }
}

/// `GET /Items/{id}/PlaybackInfo` lists the sources without a device, so nothing is negotiated.
async fn sources(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(query): Query<Vec<(String, String)>>,
) -> crate::Reply<Json<Value>> {
    let user_id = Params(query).get("UserId").map(str::to_owned);
    let query = Params(
        user_id
            .map(|id| ("UserId".to_owned(), id))
            .into_iter()
            .collect(),
    );
    let client = Client {
        base_url: &app.base_url,
        session: Uuid::new_v4().simple().to_string(),
        device: None,
        token: None,
    };
    answer(&app, user, &id, Ask::read(&query, &Value::Null)?, client).await
}

async fn info(
    Extension(peer): Extension<crate::configuration::ClientAddress>,
    State(app): State<App>,
    Extension(user): Extension<User>,
    (token, headers): (
        Option<Extension<crate::auth::AccessToken>>,
        axum::http::HeaderMap,
    ),
    Path(id): Path<String>,
    Query(query): Query<Vec<(String, String)>>,
    body: Bytes,
) -> crate::Reply<Json<Value>> {
    let body = match body.trim_ascii() {
        [] => Value::Null,
        body => {
            let Json(body) =
                Json::from_bytes(body).map_err(|_| ApiError(StatusCode::BAD_REQUEST))?;
            body
        }
    };
    let mut ask = Ask::read(&Params(query), &body)?;
    ask.wish.limit = ask
        .wish
        .limit
        .or(ask.device.as_ref().and_then(|device| device.bitrate));
    if !peer.in_network {
        ask.wish.limit = capped_bitrate(ask.wish.limit, app.runtime.remote_limit() as i64);
    }
    let client = Client {
        base_url: &app.base_url,
        session: Uuid::new_v4().simple().to_string(),
        device: crate::auth::parameter(&headers, "DeviceId").map(std::borrow::Cow::into_owned),
        token: token.map(|Extension(token)| token.0),
    };
    answer(&app, user, &id, ask, client).await
}

async fn answer(
    app: &App,
    caller: User,
    id: &str,
    ask: Ask,
    client: Client<'_>,
) -> crate::Reply<Json<Value>> {
    let user = match &ask.user {
        Some(user) => caller.acting_for(app, Some(user)).await?,
        None => caller,
    };
    let item = match catalog::find(app, &user, id).await {
        Err(ApiError(StatusCode::NOT_FOUND)) => {
            if user.watches_live_tv(app) {
                let live =
                    match crate::livetv::channel_sources(app, id, ask.source.as_deref()).await {
                        Err(ApiError(StatusCode::NOT_FOUND)) => {
                            crate::recordings::playback_sources(app, &user, id).await
                        }
                        result => result,
                    };
                match live {
                    Err(ApiError(StatusCode::NOT_FOUND)) => {}
                    live => {
                        let live = if ask.wish.direct_play {
                            live?
                        } else {
                            Vec::new()
                        };
                        return Ok(playback_response(live, client.session));
                    }
                }
            }
            // Jellyfin 12.4 fails to cast an item without media sources.
            return Err(match catalog::item_kind(app, &user, id).await? {
                Some(_) => crate::exception(StatusCode::BAD_REQUEST),
                None => ApiError(StatusCode::NOT_FOUND).into(),
            });
        }
        result => result?,
    };
    // Jellyfin reports `PlayAccess: None` for this account; Jelly also withholds the sources.
    if !user.can_play() {
        return Ok(Json(json!({"MediaSources":[],"ErrorCode":"NotAllowed"})));
    }
    if item.media_type() == "Unknown" {
        return Err(crate::exception(StatusCode::BAD_REQUEST));
    }
    let config = user.configuration(app).await?;
    let mut items = vec![];
    if item.media_type() == "Video" {
        for id in versions::alternates(app, &item.id).await? {
            match catalog::find(app, &user, &id).await {
                Ok(version) => items.push(version),
                // A version the account may not see does not keep it from the others.
                Err(ApiError(StatusCode::NOT_FOUND)) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    let requested = item.id.clone();
    items.insert(0, item);
    let mut names: Vec<Value> = items.iter().map(|item| json!({"Path":item.path})).collect();
    versions::label(&mut names);
    let names: std::collections::HashMap<String, Value> = (items.iter().zip(names))
        .filter_map(|(item, mut named)| Some((item.id.clone(), named.get_mut("Name")?.take())))
        .collect();
    items.retain(|item| {
        ask.source
            .as_ref()
            .is_none_or(|source| source.eq_ignore_ascii_case(&item.id))
    });
    if user.unknown && ask.device.is_some() && !items.is_empty() {
        return Err(crate::exception(StatusCode::NOT_FOUND));
    }
    let mut sources = Vec::new();
    for item in &items {
        let mut source = negotiate(app, &user, &requested, item, &ask, &config, &client).await?;
        if let Some(name) = names.get(&item.id) {
            source["Name"] = name.clone();
        }
        sources.push(source);
    }
    if user.unknown {
        sources.iter_mut().for_each(forget_preferences);
    }
    Ok(playback_response(sources, client.session))
}

/// Removes the default tracks and scores that follow a user's language preferences from a
/// media source, or from an item that carries its own `MediaStreams`.
pub(crate) fn forget_preferences(source: &mut Value) {
    let Some(fields) = source.as_object_mut() else {
        return;
    };
    fields.remove("DefaultAudioStreamIndex");
    fields.remove("DefaultSubtitleStreamIndex");
    if let Some(streams) = fields.get_mut("MediaStreams").and_then(Value::as_array_mut) {
        for track in streams.iter_mut().filter_map(Value::as_object_mut) {
            track.remove("Score");
        }
    }
}

fn playback_response(sources: Vec<Value>, session: String) -> Json<Value> {
    if sources.is_empty() {
        return Json(json!({"MediaSources":[],"ErrorCode":"NoCompatibleStream"}));
    }
    Json(json!({"MediaSources":sources,"PlaySessionId":session}))
}

/// Fetch saved choices for a page in one query. Only remembered indices need
/// translating back from FFmpeg order, so most items need no subtitle lookup.
pub(crate) async fn catalog_tracks(app: &App, user: &User, items: &mut [Value]) -> ApiResult<()> {
    let ids: Vec<_> = items
        .iter()
        .flat_map(|item| {
            item["MediaSources"]
                .as_array()
                .into_iter()
                .flatten()
                .chain(item["MediaStreams"].is_array().then_some(item))
        })
        .filter_map(|source| source["Id"].as_str())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let config = user.configuration(app).await?;
    let saved = sqlx::query_as::<_, (String, Option<i32>, Option<i32>, sqlx::types::Json<Vec<u32>>)>(
        "SELECT item_id, audio, subtitle,
         (SELECT json_group_array(stream_index ORDER BY stream_index) FROM subtitles WHERE owner=item_id)
         FROM track_selections WHERE user_id=? AND item_id IN (SELECT value FROM json_each(?))",
    )
    .bind(&user.id)
    .bind(sqlx::types::Json(ids))
    .fetch_all(&app.db)
    .await?;
    let saved: std::collections::HashMap<_, _> = saved
        .into_iter()
        .map(|(id, a, s, indices)| {
            (
                id,
                ((a, s), crate::streams::StreamOrder::from_indices(indices.0)),
            )
        })
        .collect();
    let empty = Default::default();
    let apply = |source: &mut Value| -> ApiResult<()> {
        let Some(id) = source["Id"].as_str() else {
            return Ok(());
        };
        let (selection, order) = saved.get(id).unwrap_or(&empty);
        apply_tracks(&config, source, order, *selection)?;
        Ok(())
    };
    for item in items.iter_mut() {
        let video = item["MediaType"] == "Video";
        if let Some(sources) = item["MediaSources"].as_array_mut() {
            for source in sources {
                source["SupportsTranscoding"] = json!(if video {
                    user.video_transcoding
                } else {
                    user.audio_transcoding
                });
                if video {
                    source["SupportsDirectStream"] = json!(user.can_remux());
                    apply(source)?;
                }
            }
        }
        if !video {
            continue;
        }
        if item["MediaStreams"].is_array() {
            // The item itself only exposes the streams, not default indices.
            let mut source = json!({"Id":item["Id"]});
            source["MediaStreams"] = item["MediaStreams"].take();
            apply(&mut source)?;
            item["MediaStreams"] = source["MediaStreams"].take();
        }
    }
    Ok(())
}

/// Apply the same per-user defaults to item detail and PlaybackInfo.
async fn select_tracks(
    app: &App,
    user: &User,
    config: &Value,
    source: &mut Value,
    order: &crate::streams::StreamOrder,
) -> ApiResult<AudioChoice> {
    let saved = sqlx::query_as::<_, (Option<i32>, Option<i32>)>(
        "SELECT audio, subtitle FROM track_selections WHERE user_id=? AND item_id=?",
    )
    .bind(&user.id)
    .bind(
        source["Id"]
            .as_str()
            .ok_or(ApiError(StatusCode::INTERNAL_SERVER_ERROR))?,
    )
    .fetch_optional(&app.db)
    .await?
    .unwrap_or_default();
    apply_tracks(config, source, order, saved)
}

fn apply_tracks(
    config: &Value,
    source: &mut Value,
    order: &crate::streams::StreamOrder,
    (audio, subtitle): (Option<i32>, Option<i32>),
) -> ApiResult<AudioChoice> {
    let streams = source["MediaStreams"]
        .as_array()
        .ok_or(ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    let public = |index: i32| {
        if index < 0 {
            index
        } else {
            order.public(index as u32) as i32
        }
    };
    let audio = audio.map(public).filter(|&index| {
        config["RememberAudioSelections"] == true
            && streams
                .iter()
                .any(|t| t["Type"] == "Audio" && t["Index"] == index)
    });
    let subtitle = subtitle.map(public).filter(|&index| {
        config["RememberSubtitleSelections"] == true
            && config["SubtitleMode"] != "None"
            && (index == -1
                || streams.iter().any(|t| {
                    t["Type"] == "Subtitle"
                        && t["Index"] == index
                        && (config["SubtitleMode"] != "OnlyForced" || t["IsForced"] == true)
                }))
    });
    tracks::select(source, config, audio, subtitle);
    Ok(AudioChoice {
        remembered: audio.is_some(),
        default_track: audio.is_none() && config["PlayDefaultAudioTrack"] == true,
        language: audio.is_none()
            && !tracks::languages(&config["AudioLanguagePreference"]).is_empty(),
    })
}

/// One media source as `device` can play it, or as the file is when the client sent no profile.
async fn negotiate(
    app: &App,
    user: &User,
    requested: &str,
    item: &catalog::Item,
    ask: &Ask,
    config: &Value,
    client: &Client<'_>,
) -> ApiResult<Value> {
    let (mut json, order) = item.source_with_order(app, user)?;
    let music = item.media_type() == "Audio";
    let choice = if music {
        AudioChoice::default()
    } else {
        select_tracks(app, user, config, &mut json, &order).await?
    };
    let encoder = app.encoder.is_some();
    let can_convert = encoder
        && if music {
            user.audio_transcoding
        } else {
            user.video_transcoding
        };
    let can_remux = music || encoder && user.can_remux();
    json["SupportsTranscoding"] = json!(can_convert);
    json["SupportsDirectStream"] = json!(can_remux);
    let Some(device) = &ask.device else {
        return Ok(json);
    };
    let mut wish = ask.wish;
    if !ask
        .source
        .as_ref()
        .is_some_and(|id| id.eq_ignore_ascii_case(&item.id))
    {
        // A stream index belongs to the source the client named.
        (wish.audio, wish.subtitle) = (None, None);
    }
    let mut source = plan::Source {
        counts: Default::default(),
        music,
        container: item.container_names().to_owned(),
        bitrate: json["Bitrate"].as_i64(),
        tracks: json["MediaStreams"]
            .as_array()
            .into_iter()
            .flatten()
            .map(conditions::Track::read)
            .collect(),
        default_audio: json["DefaultAudioStreamIndex"].as_i64(),
        default_subtitle: json["DefaultSubtitleStreamIndex"].as_i64(),
        choice,
        can_play: true,
        can_remux,
        can_convert,
    };
    let plan = plan::decide(device, &wish, &mut source)?;
    json["SupportsDirectPlay"] = json!(source.can_play);
    json["SupportsDirectStream"] = json!(source.can_remux);
    json["SupportsTranscoding"] = json!(source.can_convert);
    let dashed =
        Uuid::parse_str(requested).map_or_else(|_| requested.to_owned(), |id| id.to_string());
    if let Some(plan) = plan {
        present(
            &mut json,
            plan,
            &source,
            &dashed,
            ask,
            client,
            encoder
                && (user.audio_transcoding
                    || !music && (user.video_transcoding || user.can_remux())),
        );
    }
    for attachment in json["MediaAttachments"]
        .as_array_mut()
        .into_iter()
        .flatten()
    {
        attachment["DeliveryUrl"] = json!(format!(
            "{}/Videos/{dashed}/{}/Attachments/{}",
            app.base_url, item.id, attachment["Index"]
        ));
    }
    Ok(json)
}

/// Writes a decision into the media source it was made for.
fn present(
    json: &mut Value,
    mut plan: plan::Plan,
    source: &plan::Source,
    item: &str,
    ask: &Ask,
    client: &Client<'_>,
    may_convert: bool,
) {
    let direct = plan.direct();
    let convertible = may_convert && (plan.converts_to.is_some() || plan.targeted());
    json["SupportsDirectPlay"] = json!(direct);
    json["SupportsDirectStream"] = json!(direct);
    json["SupportsTranscoding"] = json!(convertible);
    if let Some((container, protocol)) = &plan.converts_to {
        json["TranscodingContainer"] = json!(container);
        json["TranscodingSubProtocol"] = json!(protocol.as_str().to_ascii_lowercase());
    }
    let id = json["Id"].as_str().unwrap_or_default().to_owned();
    if !direct && convertible {
        plan.converted();
        let tag = json["ETag"].as_str().unwrap_or_default().to_owned();
        let mut url = plan.url(&plan::Request {
            base_url: client.base_url,
            item,
            source: &id,
            tag: &tag,
            session: &client.session,
            device: client.device.as_deref(),
            token: client.token.as_deref(),
            start: ask.start,
        });
        for (on, option) in [
            (!ask.wish.copy_video, "&allowVideoStreamCopy=false"),
            (!ask.wish.copy_audio, "&allowAudioStreamCopy=false"),
            (
                ask.wish.burn_subtitles && !source.music,
                "&alwaysBurnInSubtitleWhenTranscoding=true",
            ),
        ] {
            if on {
                url.push_str(option);
            }
        }
        json["TranscodingUrl"] = json!(url);
    }
    let streams = json["MediaStreams"].as_array_mut().into_iter().flatten();
    for (stream, track) in streams.zip(&source.tracks) {
        if track.kind == conditions::TrackKind::Audio && track.channels.is_some() {
            stream["Channels"] = json!(track.channels);
        }
        if track.kind != conditions::TrackKind::Subtitle {
            continue;
        }
        let (method, format) = plan.deliver(track);
        stream["DeliveryMethod"] = json!(method.as_str());
        if method == Delivery::External {
            let start = plan.subtitle_start(ask.start);
            let key = client
                .token
                .as_ref()
                .map(|token| format!("?ApiKey={token}"))
                .unwrap_or_default();
            stream["DeliveryUrl"] = json!(format!(
                "{}/Videos/{item}/{id}/Subtitles/{}/{start}/Stream.{}{key}",
                client.base_url,
                track.index,
                format.unwrap_or_default()
            ));
            stream["IsExternalUrl"] = json!(false);
        }
    }
    if !source.music {
        json["Container"] = json!(plan.source_container);
    }
    for (name, index) in [
        ("DefaultAudioStreamIndex", plan.audio_index),
        ("DefaultSubtitleStreamIndex", plan.subtitle_index),
    ] {
        match index {
            Some(index) => json[name] = json!(index),
            None => {
                json.as_object_mut().and_then(|fields| fields.remove(name));
            }
        }
    }
}

#[cfg(test)]
#[test]
fn remote_bitrate_preserves_stricter_client_limits() {
    assert_eq!(capped_bitrate(None, 0), None);
    assert_eq!(capped_bitrate(Some(500_000), 0), Some(500_000));
    assert_eq!(capped_bitrate(None, 800_000), Some(800_000));
    assert_eq!(capped_bitrate(Some(500_000), 800_000), Some(500_000));
    assert_eq!(capped_bitrate(Some(2_000_000), 800_000), Some(800_000));
}
