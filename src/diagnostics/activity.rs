use super::Admin;
use crate::{ApiError, App, scan::Stats};
use axum::{
    Json,
    extract::{Query, State},
};
use jiff::Timestamp;
use serde_json::{Value, json};
use sqlx::{QueryBuilder, SqliteConnection};

pub(crate) async fn migrate(db: &mut SqliteConnection) -> sqlx::Result<()> {
    for column in ["user_id", "short_overview", "item_id"] {
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('activity_log') WHERE name = ?)",
        )
        .bind(column)
        .fetch_one(&mut *db)
        .await?;
        if !present {
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE activity_log ADD COLUMN {column} TEXT"
            )))
            .execute(&mut *db)
            .await?;
        }
    }
    Ok(())
}

// Account events are committed together with the change that caused them.
pub(crate) async fn user_event(
    db: &mut SqliteConnection,
    id: &str,
    kind: &str,
    name: String,
    remote: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO activity_log(created_ms, kind, name, overview, severity, user_id, short_overview)
        VALUES (?,?,?,'','Information',?,?)")
        .bind(Timestamp::now().as_millisecond()).bind(kind).bind(name).bind(id)
        .bind(remote.map(|ip| format!("IP address: {ip}")))
        .execute(&mut *db).await?;
    trim(db).await
}

pub(crate) async fn password_changed(
    db: &mut SqliteConnection,
    id: &str,
    name: &str,
) -> sqlx::Result<()> {
    user_event(
        db,
        id,
        "UserPasswordChanged",
        format!("Password has been changed for user {name}"),
        None,
    )
    .await
}

pub(crate) async fn download(
    app: &App,
    user: &crate::auth::User,
    id: &str,
    filename: &str,
) -> sqlx::Result<()> {
    let mut tx = app.db.begin().await?;
    sqlx::query(
        "INSERT INTO activity_log(created_ms, kind, name, overview, severity, user_id, short_overview, item_id)
         SELECT ?, 'UserDownloadingContent', ? || ' is downloading ' || coalesce(e.name, ?),
                '', 'Information', s.user_id, 'App: ' || s.client || ', Device: ' || s.device_name, ?
         FROM sessions s LEFT JOIN entries e ON e.id = ? WHERE s.id = ?",
    )
    .bind(Timestamp::now().as_millisecond())
    .bind(&user.name)
    .bind(filename)
    .bind(id)
    .bind(id)
    .bind(user.session_id())
    .execute(&mut *tx)
    .await?;
    trim(&mut tx).await?;
    tx.commit().await
}

async fn trim(db: &mut SqliteConnection) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM activity_log WHERE id <= (SELECT max(id) - 500 FROM activity_log)")
        .execute(db)
        .await?;
    Ok(())
}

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
    .bind(Timestamp::now().as_millisecond())
    .bind(kind)
    .bind(name)
    .bind(overview)
    .bind(severity)
    .execute(&mut *tx)
    .await?;
    trim(&mut tx).await?;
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
    user_id: Option<String>,
    short_overview: Option<String>,
    item_id: Option<String>,
}

pub(super) async fn entries(
    _: Admin,
    State(app): State<App>,
    Query(params): Query<Vec<(String, String)>>,
) -> crate::Reply<Json<Value>> {
    let mut start = 0usize;
    let mut limit = 500usize;
    let mut columns = Vec::new();
    let mut orders = Vec::new();
    let mut sql = QueryBuilder::new(
        "SELECT a.*, u.name AS username FROM activity_log a LEFT JOIN users u ON a.user_id=u.id WHERE 1",
    );
    for (key, value) in &params {
        // ASP.NET model binding names the parameter whose value it could not bind.
        let bad = || crate::validation_error(key, value);
        match key.to_ascii_lowercase().as_str() {
            "startindex" => start = value.parse().map_err(|_| bad())?,
            "limit" => limit = value.parse().map_err(|_| bad())?,
            "mindate" | "maxdate" => {
                let time = crate::dates::timestamp(value).ok_or_else(bad)?;
                sql.push(if key.eq_ignore_ascii_case("mindate") {
                    " AND created_ms >= "
                } else {
                    " AND created_ms <= "
                })
                .push_bind(time.as_millisecond());
            }
            "name" | "overview" | "username" | "shortoverview" => {
                sql.push(match key.to_ascii_lowercase().as_str() {
                    "name" => " AND instr(lower(a.name),",
                    "username" => " AND instr(lower(u.name),",
                    "shortoverview" => " AND instr(lower(short_overview),",
                    _ => " AND instr(lower(overview),",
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
            "hasuserid" if value.eq_ignore_ascii_case("true") => {
                sql.push(" AND a.user_id IS NOT NULL");
            }
            "hasuserid" if value.eq_ignore_ascii_case("false") => {
                sql.push(" AND a.user_id IS NULL");
            }
            "hasuserid" => return Err(bad()),
            "itemid" if !value.is_empty() => {
                let id = uuid::Uuid::parse_str(value).map_err(|_| bad())?;
                sql.push(" AND a.item_id = ")
                    .push_bind(id.simple().to_string());
            }
            "sortby" => {
                for key in value.split(',') {
                    columns.push(match key.trim().to_ascii_lowercase().as_str() {
                        "name" => "a.name",
                        "overiew" | "overview" => "overview",
                        "type" => "kind",
                        "datecreated" => "created_ms",
                        "logseverity" => "severity",
                        "shortoverview" => "short_overview",
                        "username" => "u.name",
                        _ => return Err(bad()),
                    });
                }
            }
            "sortorder" => {
                for order in value.split(',') {
                    orders.push(match order.trim().to_ascii_lowercase().as_str() {
                        "descending" => " DESC",
                        "ascending" => " ASC",
                        _ => return Err(bad()),
                    });
                }
            }
            _ => (),
        }
    }
    sql.push(" ORDER BY ");
    if columns.is_empty() {
        columns.push("created_ms");
        orders.clear();
    }
    for (index, column) in columns.iter().enumerate() {
        let order = orders
            .get(index)
            .or(orders.last())
            .copied()
            .unwrap_or(" DESC");
        sql.push(*column).push(order).push(", ");
    }
    sql.push("a.id")
        .push(orders.last().copied().unwrap_or(" DESC"));
    let rows = sql
        .build_query_as::<Entry>()
        .fetch_all(&app.db)
        .await
        .map_err(ApiError::from)?;
    let total = rows.len();
    let mut items = Vec::new();
    for row in rows.into_iter().skip(start).take(limit) {
        let date = Timestamp::from_millisecond(row.created_ms).map_err(|_| super::UNAVAILABLE)?;
        let mut item = json!({
            "Id":row.id, "Name":row.name, "Type":row.kind,
            "Severity":row.severity, "Date":crate::dates::rfc3339(date),
            "UserId":row.user_id.unwrap_or_else(|| uuid::Uuid::nil().simple().to_string())
        });
        if !row.overview.is_empty() {
            item["Overview"] = json!(row.overview);
        }
        if let Some(short) = row.short_overview {
            item["ShortOverview"] = json!(short);
        }
        if let Some(id) = row.item_id {
            item["ItemId"] = json!(id);
        }
        items.push(item);
    }
    Ok(Json(
        json!({"Items":items,"TotalRecordCount":total,"StartIndex":start}),
    ))
}
