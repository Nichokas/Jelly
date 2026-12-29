//! Jellyfin samples the catalog, including watched items. An explicit user
//! scopes the sample to that user's recursive library. Without one the pool
//! also contains navigation, metadata entities and extras.
use super::*;

// Jellyfin binds repeated query keys and comma-separated values as enum arrays.
// Unrecognized names are ignored. An unnamed Int32 value is still a filter
// and must not turn a request for an unsupported kind into the entire catalog.
fn known(pairs: &[(String, String)], keys: &[&str], choices: &[&str]) -> String {
    let mut filters = Vec::new();
    for (key, value) in pairs {
        if !keys.iter().any(|name| key.eq_ignore_ascii_case(name)) {
            continue;
        }
        for part in value.split(',').map(str::trim) {
            let name = if let Ok(index) = part.parse::<i32>() {
                choices.get(index as usize).copied().unwrap_or(part)
            } else if let Some(name) = choices.iter().find(|name| name.eq_ignore_ascii_case(part)) {
                *name
            } else {
                continue;
            };
            filters.push(match name {
                // PlaylistsFolder is the stored filter kind, ManualPlaylistsFolder the DTO type.
                "PlaylistsFolder" => "ManualPlaylistsFolder",
                "ManualPlaylistsFolder" => "PlaylistsFolder",
                other => other,
            });
        }
    }
    filters.join(",")
}

async fn playlist_view_exists(app: &App) -> ApiResult<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM settings WHERE key='playlist_view')")
            .fetch_one(&app.db)
            .await?,
    )
}

// Resolving a user's library creates a persistent playlist view in Jellyfin.
// Never include it in another user's pool unless their own playlists are visible.
pub(super) async fn materialize_playlist_view(app: &App) -> ApiResult<()> {
    if !playlist_view_exists(app).await? {
        sqlx::query("INSERT OR IGNORE INTO settings VALUES ('playlist_view','1')")
            .execute(&app.db)
            .await?;
    }
    Ok(())
}

pub(super) async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Reply<Json<Value>> {
    let first = |name: &str| {
        pairs
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
    };
    let number = |name: &str| {
        first(name)
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.parse::<i32>()
                    .map_err(|_| crate::validation_error(name, s))
            })
            .transpose()
    };
    let start = number("startIndex")?.unwrap_or(0);
    let limit = number("limit")?.and_then(|n| u32::try_from(n).ok());
    let total = match first("enableTotalRecordCount") {
        Some(v) if v.eq_ignore_ascii_case("true") => true,
        Some(v) if !v.eq_ignore_ascii_case("false") => {
            return Err(crate::validation_error("enableTotalRecordCount", v));
        }
        _ => false,
    };
    // Unlike everywhere else, a request without `userId` asks for no account's view here.
    let named = first("userId")
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .is_some_and(|id| !id.is_nil());
    let global = user.unknown || !named;
    if !global && playlists::has_visible(&app, &user).await? {
        materialize_playlist_view(&app).await?;
    }
    let mut q = Browse {
        recursive: true,
        include_item_types: known(&pairs, &["type", "includeItemTypes"], &ITEM_KINDS),
        media_types: known(
            &pairs,
            &["mediaType", "mediaTypes"],
            &["Unknown", "Video", "Audio", "Photo", "Book"],
        ),
        sort_by: "Random".into(),
        enable_total_record_count: Some(total),
        enable_user_data: Some(!global),
        limit: Some(detail_limit(limit)),
        // The reference echoes a negative start but reads from the first row.
        start_index: start.max(0) as u32,
        ..Default::default()
    };
    // Trailers are extras, outside the user library even when requested explicitly.
    if !global {
        q.exclude_item_types = "Trailer,Video".into();
    }
    hierarchy::prepare(&app, &user, &mut q).await?;
    q.hierarchy.global_suggestions = global;
    // Scoped suggestions only include metadata entities when requested.
    q.hierarchy.suggestion_facets = global
        || (!q.include_item_types.is_empty()
            && ["Person", "Genre", "Studio"]
                .iter()
                .any(|kind| q.allows_type(kind)));
    // The folder and its user view are separate items even when the
    // caller can see both. An empty folder only belongs to the global pool.
    let folders_allowed = q.media_types.is_empty() || contains(&q.media_types, "Unknown");
    if let Some(folder) = q
        .hierarchy
        .nodes
        .iter_mut()
        .find(|n| n["kind"] == "ManualPlaylistsFolder")
    {
        folder["id"] = json!(MANUAL_PLAYLISTS.as_str());
    } else if global
        && folders_allowed
        && user.sees_folder(playlists::FOLDER)
        && q.allows_type("ManualPlaylistsFolder")
    {
        q.hierarchy
            .nodes
            .push(json!({"id":MANUAL_PLAYLISTS.as_str(),
            "name":"Playlists","kind":"ManualPlaylistsFolder","parent":ROOT}));
    }
    if global && folders_allowed {
        for folder in folders(&app, &user).await? {
            let kind = folder["Type"].as_str().unwrap_or_default();
            if folder["Id"] == playlists::FOLDER && !playlist_view_exists(&app).await? {
                continue;
            }
            if q.allows_type(kind) && !q.hierarchy.nodes.iter().any(|n| n["id"] == folder["Id"]) {
                q.hierarchy.nodes.push(
                    json!({"id":folder["Id"],"name":folder["Name"],"kind":kind,"parent":ROOT}),
                );
            }
        }
        for (kind, name, id) in [
            ("UserRootFolder", "Media Folders", ROOT.to_owned()),
            ("AggregateFolder", "root", AGGREGATE.clone()),
        ] {
            if q.allows_type(kind) {
                q.hierarchy
                    .nodes
                    .push(json!({"id":id,"name":name,"kind":kind,"parent":ROOT}));
            }
        }
    }
    let Json(mut page) = browse(&app, &user, q, Page::Library).await?;
    let items = page["Items"].as_array_mut().unwrap();
    // Jellyfin sends suggestions with every field, like a detail page.
    for item in &mut *items {
        let id = item["Id"].as_str().unwrap_or_default().to_owned();
        match super::detail(State(app.clone()), Extension(user.clone()), Path(id)).await {
            Ok(Json(mut detail)) => {
                // Lists name the playlist folder and its view apart, though both open one page.
                detail["Type"] = item["Type"].clone();
                *item = detail;
            }
            // Deleted between the sample and the lookup.
            Err(ApiError(StatusCode::NOT_FOUND)) => {}
            Err(error) => return Err(error.into()),
        }
        if global {
            super::strip_user_fields(item);
            let counted = item["SongCount"].is_number();
            if let Some(fields) = item.as_object_mut() {
                fields.remove("RecursiveItemCount");
                if !counted {
                    fields.remove("ChildCount");
                }
            }
            crate::playback::forget_preferences(item);
            if let Some(sources) = item.get_mut("MediaSources").and_then(Value::as_array_mut) {
                sources
                    .iter_mut()
                    .for_each(crate::playback::forget_preferences);
            }
        }
    }
    if !global {
        // The ordinary genre list omits UserData. Suggestions use the same
        // name-derived keys as the corresponding detail pages.
        for item in &mut *items {
            if let Some(kind @ ("Genre" | "Studio" | "Person" | "MusicGenre")) =
                item["Type"].as_str()
            {
                let key = format!("{kind}-{}", item["Name"].as_str().unwrap());
                if item["UserData"].is_null() {
                    item["UserData"] = blank_user_data(item["Id"].as_str().unwrap());
                }
                item["UserData"]["Key"] = json!(key);
            }
        }
    }
    if !total {
        page["TotalRecordCount"] = json!(items.len());
    }
    page["StartIndex"] = json!(start);
    Ok(Json(page))
}

// Keep metadata sampling inside the same SQL query as the library. Both
// sources below have already been restricted to the caller's visible files.
pub(super) fn append_facets(sql: &mut QueryBuilder<Sqlite>, q: &Browse, user: &User) {
    if !q.media_types.is_empty() && !contains(&q.media_types, "Unknown") {
        return;
    }
    for kind in ["Genre", "Studio", "Person"] {
        if !q.allows_type(kind) {
            continue;
        }
        sql.push(" UNION ALL SELECT NULL,min(id),min(name),lower(name),NULL,lower(name),")
            .push_bind(kind)
            .push(
                ", '',NULL,NULL,NULL,NULL,NULL FROM (
                SELECT entity_id id,name FROM facets WHERE owner IN visible_entries AND kind=",
            )
            .push_bind(kind);
        if kind == "Person" {
            sql.push(
                " UNION ALL SELECT id,name FROM members WHERE kind='MusicArtist'
                  UNION ALL SELECT entity_id,name FROM album_people WHERE item_id IN visible_entries",
            );
        } else if kind == "Genre" && user.sees_folder(playlists::FOLDER) {
            // Audio tracks use MusicGenre. A playlist additionally exposes their general Genre.
            sql.push(" UNION ALL SELECT id,name FROM music_tags WHERE role='Genre' AND item_id IN (
                SELECT m.item_id FROM songs m
                JOIN playlist_entries pe ON pe.item_id=m.item_id JOIN playlists p ON p.id=pe.playlist_id
                WHERE (p.is_public OR p.owner_id=")
                .push_bind(user.id.clone())
                .push(" OR EXISTS (SELECT 1 FROM playlist_users u WHERE u.playlist_id=p.id AND u.user_id=")
                .push_bind(user.id.clone()).push(")))");
        }
        sql.push(") GROUP BY lower(name)");
    }
}
