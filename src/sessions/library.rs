//! Notify connected clients about a committed media scan. Resolve visibility at delivery
//! time because both the session and its library permissions may have changed since the scan.
use crate::{
    App,
    access::Limits,
    library::{MOVIES, MUSIC, TV},
};
use serde_json::json;
use sqlx::QueryBuilder;
use std::collections::BTreeSet;

const MAX_BATCH: usize = 2000;

#[derive(Default)]
pub(crate) struct Changes {
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub removed: Vec<(String, String)>,
}

impl Changes {
    pub fn publish(self, app: &App) {
        let total = self.added.len() + self.updated.len() + self.removed.len();
        if total == 0 {
            return;
        }
        let app = app.clone();
        tokio::spawn(async move {
            if total < MAX_BATCH {
                let seconds = sqlx::query_scalar::<_,u32>(
                    "SELECT coalesce(value->>'LibraryUpdateDuration',30) FROM settings WHERE key='configuration'"
                ).fetch_one(&app.db).await.unwrap_or(30);
                tokio::time::sleep(std::time::Duration::from_secs(seconds.into())).await;
            }
            for session in app.sessions.live() {
                if app.sessions.view(&session).is_some_and(|v| v.connected) {
                    let _ = self.deliver(&app, &session).await;
                }
            }
        });
    }

    async fn deliver(&self, app: &App, session: &str) -> sqlx::Result<()> {
        let Some(limits) = sqlx::query_as::<_, Limits>(
            "SELECT users.* FROM users JOIN sessions ON sessions.user_id=users.id
             WHERE sessions.id=? AND expires_at>unixepoch() AND NOT users.is_disabled",
        )
        .bind(session)
        .fetch_optional(&app.db)
        .await?
        else {
            return Ok(());
        };
        let hidden = limits.document(&app.db).await?;
        let mut added = Vec::new();
        let mut updated = Vec::new();
        let mut folders = BTreeSet::new();
        let mut collections = BTreeSet::new();
        for (ids, output, is_new) in [
            (&self.added, &mut added, true),
            (&self.updated, &mut updated, false),
        ] {
            for chunk in ids.chunks(MAX_BATCH) {
                let mut query = QueryBuilder::new(
                    "SELECT id,parent_id,kind FROM entries WHERE id IN (SELECT value FROM json_each(",
                );
                query.push_bind(json!(chunk).to_string()).push(")) AND id NOT IN (SELECT child FROM extras) AND id NOT IN (SELECT alternate FROM video_versions)");
                crate::access::restrict(&mut query, hidden.as_ref(), "id");
                for (id, parent, kind) in query
                    .build_query_as::<(String, String, String)>()
                    .fetch_all(&app.db)
                    .await?
                {
                    output.push(id);
                    if is_new {
                        collections.insert(
                            match kind.as_str() {
                                "Episode" => TV,
                                "Audio" => MUSIC,
                                _ => parent.as_str(),
                            }
                            .to_owned(),
                        );
                        folders.insert(parent);
                    }
                }
            }
        }
        // Deleted rows no longer carry the metadata required to prove visibility.
        let mut removed = Vec::new();
        let mut removed_from = BTreeSet::new();
        if hidden.is_none() {
            for (id, parent) in &self.removed {
                removed.push(id);
                removed_from.insert(parent);
                if [MOVIES, MUSIC, TV].contains(&parent.as_str()) {
                    collections.insert(parent.clone());
                }
            }
        }
        if added.is_empty() && updated.is_empty() && removed.is_empty() {
            return Ok(());
        }
        super::send_event(app, session, "LibraryChanged", json!({
            "IsEmpty":false,
            "ItemsAdded":added,"ItemsUpdated":updated,"ItemsRemoved":removed,
            "FoldersAddedTo":folders,"FoldersRemovedFrom":removed_from,"CollectionFolders":collections
        })).await;
        Ok(())
    }
}
