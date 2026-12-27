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
        let mut source = self.db.begin().await?;
        let total: i64 = sqlx::query_scalar("SELECT count(*) FROM ActivityLogs")
            .fetch_one(&mut *source)
            .await?;
        let events = sqlx::query_as::<_, Event>(
            "SELECT * FROM ActivityLogs WHERE Id>? ORDER BY Id DESC LIMIT 500",
        )
        .bind(last)
        .fetch_all(&mut *source)
        .await?;
        source.commit().await?;
        let mut copied = 0;
        for event in events.iter().rev() {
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
            copied += 1;
        }
        if let Some(latest) = events.first() {
            sqlx::query("INSERT OR REPLACE INTO settings VALUES ('jellyfin_activity',?)")
                .bind(latest.id.to_string())
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM activity_log WHERE id IN (SELECT id FROM activity_log ORDER BY created_ms DESC,id DESC LIMIT -1 OFFSET 500)")
                .execute(&mut *tx).await?;
        }
        tx.commit().await?;
        self.report.add("activity log entries", copied);
        self.report
            .add("activity log entries skipped", total as usize - copied);
        Ok(())
    }
}
