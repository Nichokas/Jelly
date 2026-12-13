use super::Admin;
use crate::{ApiError, ApiResult, App, scan::Stats};
use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::QueryBuilder;

pub(super) async fn record(app: &App, stats: &Stats, kind: &str, name: &str) -> sqlx::Result<()> {
    let overview = format!(
        "added={}, updated={}, unchanged={}, removed={}, probe_failures={}",
        stats.added, stats.updated, stats.unchanged, stats.removed, stats.probe_failures
    );
    let severity = if stats.probe_failures == 0 {
        "Information"
    } else {
        "Warning"
    };
    let mut tx = app.db.begin().await?;
    sqlx::query(
        "INSERT INTO activity_log(created_ms, kind, name, overview, severity) VALUES (?,?,?,?,?)",
    )
    .bind(Utc::now().timestamp_millis())
    .bind(kind)
    .bind(name)
    .bind(overview)
    .bind(severity)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM activity_log WHERE id <= (SELECT max(id) - 500 FROM activity_log)")
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

#[derive(sqlx::FromRow)]
struct Entry {
    id: i64,
    created_ms: i64,
    kind: String,
    name: String,
    overview: String,
    severity: String,
}

pub(super) async fn entries(
    _: Admin,
    State(app): State<App>,
    Query(params): Query<Vec<(String, String)>>,
) -> ApiResult<Json<Value>> {
    let bad = ApiError(StatusCode::BAD_REQUEST);
    let mut start = 0usize;
    let mut limit = 500usize;
    let mut columns = Vec::new();
    let mut orders = Vec::new();
    let mut sql = QueryBuilder::new("SELECT * FROM activity_log WHERE 1");
    for (key, value) in &params {
        match key.to_ascii_lowercase().as_str() {
            "startindex" => {
                start = value
                    .parse()
                    .map_err(|_| ApiError(StatusCode::BAD_REQUEST))?
            }
            "limit" => {
                limit = value
                    .parse()
                    .map_err(|_| ApiError(StatusCode::BAD_REQUEST))?
            }
            "mindate" | "maxdate" => {
                let time = DateTime::parse_from_rfc3339(value)
                    .map_err(|_| ApiError(StatusCode::BAD_REQUEST))?;
                sql.push(if key.eq_ignore_ascii_case("mindate") {
                    " AND created_ms >= "
                } else {
                    " AND created_ms <= "
                })
                .push_bind(time.timestamp_millis());
            }
            "name" | "overview" => {
                sql.push(if key.eq_ignore_ascii_case("name") {
                    " AND instr(lower(name),"
                } else {
                    " AND instr(lower(overview),"
                })
                .push_bind(value.to_lowercase())
                .push(")>0");
            }
            "type" | "severity" => {
                sql.push(if key.eq_ignore_ascii_case("type") {
                    " AND kind = "
                } else {
                    " AND severity = "
                })
                .push_bind(value)
                .push(" COLLATE NOCASE");
            }
            // Startup and scan events belong to the server, with no associated item or user.
            "hasuserid" if value.eq_ignore_ascii_case("true") => {
                sql.push(" AND 0");
            }
            "hasuserid" if !value.eq_ignore_ascii_case("false") => return Err(bad),
            "itemid" | "username" | "shortoverview" if !value.is_empty() => {
                sql.push(" AND 0");
            }
            "sortby" => {
                for key in value.split(',') {
                    columns.push(match key.trim().to_ascii_lowercase().as_str() {
                        "name" => "name",
                        "overiew" | "overview" => "overview",
                        "type" => "kind",
                        "datecreated" => "created_ms",
                        "logseverity" => "severity",
                        "shortoverview" | "username" => "NULL",
                        _ => return Err(bad),
                    });
                }
            }
            "sortorder" => {
                for order in value.split(',') {
                    orders.push(match order.trim().to_ascii_lowercase().as_str() {
                        "descending" => " DESC",
                        "ascending" => " ASC",
                        _ => return Err(bad),
                    });
                }
            }
            _ => (),
        }
    }
    sql.push(" ORDER BY ");
    if columns.is_empty() {
        columns.push("created_ms");
    }
    for (index, column) in columns.iter().enumerate() {
        let order = orders
            .get(index)
            .or(orders.last())
            .copied()
            .unwrap_or(" DESC");
        sql.push(*column).push(order).push(", ");
    }
    sql.push("id")
        .push(orders.last().copied().unwrap_or(" DESC"));
    let rows = sql.build_query_as::<Entry>().fetch_all(&app.db).await?;
    let total = rows.len();
    let mut items = Vec::new();
    for row in rows.into_iter().skip(start).take(limit) {
        let date = DateTime::from_timestamp_millis(row.created_ms).ok_or(super::UNAVAILABLE)?;
        items.push(json!({
            "Id":row.id, "Name":row.name, "Type":row.kind, "Overview":row.overview,
            "Severity":row.severity, "Date":date.to_rfc3339(), "UserId":uuid::Uuid::nil().to_string()
        }));
    }
    Ok(Json(
        json!({"Items":items,"TotalRecordCount":total,"StartIndex":start}),
    ))
}
