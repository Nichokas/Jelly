//! Jellyfin samples the catalog, including watched items. An explicit user
//! scopes the sample to that user's recursive library. Without one the pool
//! also contains navigation, metadata entities and extras.
use super::*;

fn known(values: &str, choices: &[&str]) -> String {
    choices
        .iter()
        .copied()
        .filter(|v| contains(values, v))
        .collect::<Vec<_>>()
        .join(",")
}

pub(super) async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Browse,
) -> ApiResult<Json<Value>> {
    let global = query.user_id.is_none() || anonymous(&app, &user, &query).await?;
    if !global && let Some(id) = &query.user_id {
        check_legacy_user(&user, id)?;
    }
    let mut q = Browse {
        recursive: true,
        include_item_types: known(&query.include_item_types, &ITEM_KINDS),
        media_types: known(
            &query.media_types,
            &["Unknown", "Video", "Audio", "Photo", "Book"],
        ),
        sort_by: "Random".into(),
        enable_total_record_count: Some(query.enable_total_record_count.unwrap_or(false)),
        enable_user_data: Some(!global),
        limit: Some(query.limit.unwrap_or(500)),
        start_index: query.start_index,
        ..Default::default()
    };
    // Trailers are extras, outside the user library even when requested explicitly.
    if !global {
        q.exclude_item_types = "Trailer,Video".into();
    }
    hierarchy::prepare(&app, &user, &mut q).await?;
    q.hierarchy.global_suggestions = global;
    if global && (q.media_types.is_empty() || contains(&q.media_types, "Unknown")) {
        for mut folder in root_folders(&app, &user).await? {
            as_folder(&mut folder);
            let kind = folder["Type"].as_str().unwrap_or_default();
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
    if !query.enable_total_record_count.unwrap_or(false) {
        page["TotalRecordCount"] = json!(page["Items"].as_array().unwrap().len());
    }
    Ok(Json(page))
}

// Keep metadata sampling inside the same SQL query as the library. Both
// sources below have already been restricted to the caller's visible files.
pub(super) fn append_facets(sql: &mut QueryBuilder<'static, Sqlite>, q: &Browse, user: &User) {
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
                ", '',NULL,NULL,NULL FROM (
                SELECT entity_id id,name FROM facets WHERE owner IN visible_entries AND kind=",
            )
            .push_bind(kind);
        if kind == "Person" {
            sql.push(" UNION ALL SELECT id,name FROM members WHERE kind='MusicArtist'");
        } else if kind == "Genre" && user.sees_folder(playlists::FOLDER) {
            // Audio tracks use MusicGenre. A playlist additionally exposes their general Genre.
            sql.push(" UNION ALL SELECT m.genre_id,m.genre FROM songs m
                JOIN playlist_entries pe ON pe.item_id=m.item_id JOIN playlists p ON p.id=pe.playlist_id
                WHERE m.genre_id IS NOT NULL AND (p.is_public OR p.owner_id=")
                .push_bind(user.id.clone())
                .push(" OR EXISTS (SELECT 1 FROM playlist_users u WHERE u.playlist_id=p.id AND u.user_id=")
                .push_bind(user.id.clone()).push("))");
        }
        sql.push(") GROUP BY lower(name)");
    }
}
