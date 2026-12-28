use super::*;

#[derive(FromRow)]
#[sqlx(rename_all = "PascalCase")]
struct Event {
    id: i64,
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
        let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
        // Jellyfin assigns increasing ids even when it prunes the log. Save the cursor
        // with the events so a failed import can resume without duplicating them.
        let last: i64 = sqlx::query_scalar(
            "SELECT coalesce((SELECT CAST(value AS INTEGER) FROM settings WHERE key='jellyfin_activity'),0)",
        ).fetch_one(&mut *tx).await?;
        let retry: String = sqlx::query_scalar(
            "SELECT coalesce((SELECT value FROM settings WHERE key='jellyfin_activity_retry'),'[]')",
        ).fetch_one(&mut *tx).await?;
        let mut source = self.db.begin().await?;
        let total: i64 = sqlx::query_scalar("SELECT count(*) FROM ActivityLogs")
            .fetch_one(&mut *source)
            .await?;
        let events = sqlx::query_as::<_, Event>(
            "SELECT * FROM ActivityLogs WHERE Id>?1
             UNION ALL SELECT * FROM ActivityLogs WHERE Id<=?1 AND Id IN (SELECT value FROM json_each(?2))
             ORDER BY Id DESC LIMIT 500",
        )
        .bind(last)
        .bind(&retry)
        .fetch_all(&mut *source)
        .await?;
        source.commit().await?;
        let mut skipped = Vec::new();
        for event in events.iter().rev() {
            let Some(time) = date(&event.date_created) else {
                skipped.push(event.id);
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
                skipped.push(event.id);
                continue;
            };
            let item = event
                .item_id
                .as_deref()
                .and_then(|id| titles.get(&simple(id)));
            sqlx::query("INSERT INTO activity_log(created_ms,kind,name,overview,severity,user_id,short_overview,item_id)
                VALUES (?,?,?,coalesce(?,''),?,?,?,?)")
                .bind(time.as_millisecond()).bind(&event.kind).bind(&event.name)
                .bind(&event.overview).bind(*severity).bind(self.accounts.get(&simple(&event.user_id)))
                .bind(&event.short_overview).bind(item)
                .execute(&mut *tx).await?;
        }
        let copied = events.len() - skipped.len();
        if !skipped.is_empty() || retry != "[]" {
            sqlx::query("INSERT OR REPLACE INTO settings VALUES ('jellyfin_activity_retry',?)")
                .bind(Json(skipped))
                .execute(&mut *tx)
                .await?;
        }
        if let Some(latest) = events.first().filter(|event| event.id > last) {
            sqlx::query("INSERT OR REPLACE INTO settings VALUES ('jellyfin_activity',?)")
                .bind(latest.id.to_string())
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
