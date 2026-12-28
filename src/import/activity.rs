use super::*;
use sqlx::Row;

#[derive(FromRow)]
#[sqlx(rename_all = "PascalCase")]
struct Event {
    name: String,
    overview: Option<String>,
    short_overview: Option<String>,
    #[sqlx(rename = "Type")]
    kind: String,
    user_id: String,
    item_id: Option<String>,
    date_created: String,
    log_severity: i64,
}

impl Source {
    pub(super) async fn activity(
        &mut self,
        app: &App,
        titles: &HashMap<String, String>,
    ) -> Result<()> {
        let mut source = self.db.begin().await?;
        let total: i64 = sqlx::query_scalar("SELECT count(*) FROM ActivityLogs")
            .fetch_one(&mut *source)
            .await?;
        let events = sqlx::query("SELECT * FROM ActivityLogs ORDER BY Id DESC LIMIT 500")
            .fetch_all(&mut *source)
            .await?;
        source.commit().await?;
        let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
        // A restored Jellyfin database can reuse IDs. Remember only the latest source window,
        // including creation times, so repaired rows can be retried without a growing cursor log.
        let Json(previous): Json<BTreeMap<i64, i64>> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key='jellyfin_activity_events'")
                .fetch_optional(&mut *tx)
                .await?
                .unwrap_or_default();
        let mut current = BTreeMap::new();
        let mut copied = 0;
        for row in events.iter().rev() {
            let id: i64 = row.try_get("Id")?;
            // A temporary decoding or validation failure must not erase a successful import.
            if let Some(&created) = previous.get(&id) {
                current.insert(id, created);
            }
            let event = match Event::from_row(row) {
                Ok(event) => event,
                Err(sqlx::Error::ColumnDecode { .. }) => continue,
                Err(error) => return Err(error.into()),
            };
            let Some(time) = date(&event.date_created) else {
                continue;
            };
            let Some(severity) = [
                "Trace",
                "Debug",
                "Information",
                "Warning",
                "Error",
                "Critical",
                "None",
            ]
            .get(event.log_severity as usize) else {
                continue;
            };
            let created = time.as_millisecond();
            if current.insert(id, created) == Some(created) {
                continue;
            }
            let item = event
                .item_id
                .as_deref()
                .and_then(|id| titles.get(&simple(id)));
            sqlx::query("INSERT INTO activity_log(created_ms,kind,name,overview,severity,user_id,short_overview,item_id)
                VALUES (?,?,?,coalesce(?,''),?,?,?,?)")
                .bind(created).bind(&event.kind).bind(&event.name)
                .bind(&event.overview).bind(*severity).bind(self.accounts.get(&simple(&event.user_id)))
                .bind(&event.short_overview).bind(item)
                .execute(&mut *tx).await?;
            copied += 1;
        }
        if current != previous {
            sqlx::query("INSERT OR REPLACE INTO settings VALUES ('jellyfin_activity_events',?)")
                .bind(Json(current))
                .execute(&mut *tx)
                .await?;
        }
        if copied > 0 {
            sqlx::query("DELETE FROM activity_log WHERE id IN (SELECT id FROM activity_log ORDER BY created_ms DESC,id DESC LIMIT -1 OFFSET 500)")
                .execute(&mut *tx).await?;
        }
        tx.commit().await?;
        self.report.add("activity log entries", copied);
        self.report.add(
            "activity log entries skipped",
            usize::try_from(total)?.saturating_sub(copied),
        );
        Ok(())
    }
}
