//! The first movie in a merge is the visible title. Each other file keeps its own
//! item ID so splitting a group restores its metadata and playback history.
use crate::{ApiError, ApiResult, App, auth::User, catalog, diagnostics::Admin};
use axum::{
    Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{delete, post},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};
use uuid::Uuid;

const MAIN_MOVIE: &str = "SELECT coalesce(v.main,e.id) FROM entries e
    LEFT JOIN video_versions v ON v.alternate=e.id
    WHERE e.id=? AND e.kind='Movie' AND NOT EXISTS(SELECT 1 FROM extras WHERE child=e.id)";
const INVALID: ApiError = ApiError(StatusCode::BAD_REQUEST);
const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);

pub fn routes() -> Router<App> {
    Router::new()
        .route("/Videos/MergeVersions", post(merge))
        .route("/Videos/{itemId}/AlternateSources", delete(split))
}

async fn merge(
    _: Admin,
    State(app): State<App>,
    Query(params): Query<Vec<(String, String)>>,
) -> ApiResult<StatusCode> {
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for (key, values) in params {
        if key.eq_ignore_ascii_case("ids") {
            for value in values.split(',') {
                let id = Uuid::parse_str(value.trim()).map_err(|_| INVALID)?;
                if seen.insert(id) {
                    ids.push(id.simple().to_string());
                }
            }
        }
    }
    if ids.len() < 2 {
        return Err(INVALID);
    }
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let mut roots = Vec::new();
    for id in ids {
        let root: String = sqlx::query_scalar(MAIN_MOVIE)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(INVALID)?;
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    let main = &roots[0];
    for other in &roots[1..] {
        sqlx::query("UPDATE video_versions SET main=? WHERE main=?")
            .bind(main)
            .bind(other)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO video_versions(main,alternate) VALUES(?,?)")
            .bind(main)
            .bind(other)
            .execute(&mut *tx)
            .await?;
    }
    catalog::refresh_library_roots(&mut tx).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn split(_: Admin, State(app): State<App>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let main: String = sqlx::query_scalar(MAIN_MOVIE)
        .bind(id.replace('-', ""))
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(MISSING)?;
    sqlx::query("DELETE FROM video_versions WHERE main=? AND NOT found")
        .bind(main)
        .execute(&mut *tx)
        .await?;
    // The files found beside a split title belong to it again.
    crate::library::regroup(&mut tx).await?;
    // Names can depend on the group, so the next scan gives them anew.
    sqlx::query("DELETE FROM settings WHERE key='artwork'")
        .execute(&mut *tx)
        .await?;
    catalog::refresh_library_roots(&mut tx).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The session middleware checks the path item. An alternate can have its own rating or tags.
pub async fn resolve(
    app: &App,
    user: Option<&User>,
    id: &str,
    selected: Option<&str>,
) -> ApiResult<String> {
    let id = id.replace('-', "");
    let Some(source) = selected.filter(|s| !s.is_empty()) else {
        return Ok(id);
    };
    let source = source.replace('-', "").to_ascii_lowercase();
    if source == id {
        return Ok(id);
    }
    sqlx::query("SELECT 1 FROM video_versions WHERE main=? AND alternate=?")
        .bind(id)
        .bind(&source)
        .fetch_optional(&app.db)
        .await?
        .ok_or(MISSING)?;
    crate::access::check(&app.db, user.and_then(User::hidden), &source).await?;
    Ok(source)
}

/// The version a client played: it names the shown item and the played version separately.
pub async fn played_version(app: &App, item: &str, source: Option<&str>) -> ApiResult<String> {
    let source = source
        .unwrap_or_default()
        .replace('-', "")
        .to_ascii_lowercase();
    if source.is_empty() || source == item {
        return Ok(item.to_owned());
    }
    let related: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM video_versions v WHERE v.alternate IN (?1,?2)
            AND (v.main IN (?1,?2) OR EXISTS(SELECT 1 FROM video_versions o
                WHERE o.main=v.main AND o.alternate IN (?1,?2) AND o.alternate<>v.alternate)))",
    )
    .bind(item)
    .bind(&source)
    .fetch_one(&app.db)
    .await?;
    Ok(if related { source } else { item.to_owned() })
}

pub async fn alternates(app: &App, main: &str) -> ApiResult<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT alternate FROM video_versions WHERE main=? ORDER BY rowid")
            .bind(main)
            .fetch_all(&app.db)
            .await?,
    )
}

const DELIMITERS: [char; 4] = [' ', '-', '_', '.'];

/// Names each version by what its file name adds to the others, such as `1080p`.
pub fn label(sources: &mut [Value]) {
    if sources.len() < 2 {
        return;
    }
    let paths: Vec<PathBuf> = sources
        .iter()
        .map(|source| source["Path"].as_str().unwrap_or_default().into())
        .collect();
    let names: Vec<Vec<char>> = paths
        .iter()
        .map(|path| path.file_stem().unwrap_or_default().to_string_lossy())
        .map(|stem| stem.chars().collect())
        .collect();
    let shared = shared_prefix(&names);
    // Versions in one folder may also differ from the folder's name alone.
    let folder = paths[0].parent().and_then(|folder| {
        let together = paths.iter().all(|path| path.parent() == Some(folder));
        let name = folder.file_name()?.to_string_lossy();
        together.then(|| name.chars().collect::<Vec<_>>())
    });
    let after = |name: &[char], length: usize| {
        let rest: String = name[length..].iter().collect();
        let rest = rest.trim_start_matches(DELIMITERS);
        (!rest.trim().is_empty()).then(|| rest.to_owned())
    };
    for (source, name) in sources.iter_mut().zip(&names) {
        let label = after(name, shared).or_else(|| {
            let folder = folder.as_ref()?;
            let starts = folder.len() < name.len()
                && folder.iter().zip(name).all(|(a, b)| same_letter(*a, *b));
            starts.then(|| after(name, folder.len()))?
        });
        if let Some(label) = label {
            source["Name"] = json!(label);
        }
    }
}

fn same_letter(a: char, b: char) -> bool {
    a.to_uppercase().eq(b.to_uppercase())
}

/// How many characters all names share, up to the last delimiter so that no word is cut.
fn shared_prefix(names: &[Vec<char>]) -> usize {
    let first = &names[0];
    let everywhere = |at: usize, matches: &dyn Fn(char) -> bool| {
        names
            .iter()
            .all(|name| name.get(at).is_some_and(|c| matches(*c)))
    };
    let shared = (0..first.len())
        .take_while(|&at| everywhere(at, &|c| same_letter(c, first[at])))
        .count();
    if names.iter().any(|name| name.len() == shared) {
        return shared;
    }
    let digit = |c: char| c.is_ascii_digit();
    let decimal_point = |at: usize| {
        at > 0 && first[at] == '.' && digit(first[at - 1]) && everywhere(at + 1, &digit)
    };
    let last = |wanted: &dyn Fn(usize) -> bool| (0..shared).rev().find(|&at| wanted(at));
    last(&|at| DELIMITERS[1..].contains(&first[at]) && !decimal_point(at))
        .or_else(|| last(&|at| first[at] == ' '))
        .map_or(0, |at| at + 1)
}

pub async fn attach(app: &App, user: &User, items: &mut [Value]) -> ApiResult<()> {
    let ids: Vec<_> = items
        .iter()
        .filter(|i| matches!(i["Type"].as_str(), Some("Movie" | "Episode")))
        .filter_map(|i| i["Id"].as_str())
        .collect();
    if ids.is_empty()
        || !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM video_versions)")
            .fetch_one(&app.db)
            .await?
    {
        return Ok(());
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT main,alternate FROM video_versions WHERE main IN (SELECT value FROM json_each(?)) ORDER BY rowid",
    ).bind(json!(ids).to_string()).fetch_all(&app.db).await?;
    let mut groups = HashMap::<String, Vec<String>>::new();
    for (main, alternate) in rows {
        groups.entry(main).or_default().push(alternate);
    }
    for item in items {
        let Some(ids) = item["Id"].as_str().and_then(|id| groups.get(id)) else {
            continue;
        };
        item["MediaSourceCount"] = json!(1 + ids.len());
        if let Some(sources) = item.get_mut("MediaSources").and_then(Value::as_array_mut) {
            for id in ids {
                match catalog::find(app, user, id).await {
                    Ok(version) => sources.push(version.source(app, user)?),
                    // The account may see the title but not this version.
                    Err(ApiError(StatusCode::NOT_FOUND)) => (),
                    Err(error) => return Err(error),
                }
            }
            label(sources);
            item["MediaSourceCount"] = json!(sources.len());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(paths: &[&str]) -> Vec<String> {
        let mut sources: Vec<Value> = paths
            .iter()
            .map(|path| json!({"Path":path, "Name":"whole"}))
            .collect();
        label(&mut sources);
        let name = |source: &Value| source["Name"].as_str().unwrap().to_owned();
        sources.iter().map(name).collect()
    }

    #[test]
    fn versions_are_named_by_what_differs() {
        let cases: [(&[&str], &[&str]); 6] = [
            (&["F/F.mkv"], &["whole"]),
            (&["F/F - 1080p.mkv", "F/f - 720p.mkv"], &["1080p", "720p"]),
            (&["F/F.mkv", "F/F [Remux].mkv"], &["whole", "[Remux]"]),
            (
                &["F/F Greyscale.mkv", "F/F Greyish.mkv"],
                &["Greyscale", "Greyish"],
            ),
            (&["F/F - 2.35.mkv", "F/F - 2.40.mkv"], &["2.35", "2.40"]),
            (
                &["F/F (2020).mkv", "F/F (2020) - 4K.mkv"],
                &["(2020)", "4K"],
            ),
        ];
        for (paths, expected) in cases {
            assert_eq!(labels(paths), expected, "{paths:?}");
        }
    }
}
