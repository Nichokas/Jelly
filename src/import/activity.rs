use super::*;
use sha2::{Digest, Sha256};
use sqlx::Row;

#[derive(FromRow, serde::Serialize)]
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
        // A restore can reuse both IDs and timestamps. Fingerprint the source fields
        // before mapping local IDs, and retain only the latest 500 entries.
        let Json(previous): Json<BTreeMap<i64, String>> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key='jellyfin_activity_events'")
                .fetch_optional(&mut *tx)
                .await?
                .unwrap_or_default();
        let mut current = BTreeMap::new();
        let mut copied = 0;
        for row in events.iter().rev() {
            let id: i64 = row.try_get("Id")?;
            // A temporary decoding or validation failure must not erase a successful import.
            if let Some(saved) = previous.get(&id) {
                current.insert(id, saved.clone());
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
            let mut digest = Sha256::new();
            serde_json::to_writer(&mut digest, &event)?;
            let fingerprint = format!("{:x}", digest.finalize());
            if current.get(&id) == Some(&fingerprint) {
                continue;
            }
            current.insert(id, fingerprint);
            let created = time.as_millisecond();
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
