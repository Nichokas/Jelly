use super::*;
use futures_util::TryStreamExt;

#[derive(FromRow)]
struct Group {
    id: String,
    name: Option<String>,
    playlist: bool,
    locked: bool,
    data: Option<Json<Value>>,
    children: Json<Vec<Option<String>>>,
}

impl Source {
    pub(super) async fn groups(
        &mut self,
        app: &App,
        titles: &HashMap<String, String>,
    ) -> Result<()> {
        let mut groups = sqlx::query_as::<_, Group>(
            "SELECT b.Id id, b.Name name, b.Type='MediaBrowser.Controller.Playlists.Playlist' playlist,
                b.IsLocked locked, b.Data data,
                (SELECT json_group_array(ChildId ORDER BY SortOrder)
                 FROM LinkedChildren WHERE ParentId=b.Id) children
             FROM BaseItems b WHERE b.Type IN ('MediaBrowser.Controller.Playlists.Playlist',
                 'MediaBrowser.Controller.Entities.Movies.BoxSet')",
        )
        .fetch(&self.db);
        let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
        while let Some(group) = groups.try_next().await? {
            let (label, skipped, member, missing) = if group.playlist {
                (
                    "playlists",
                    "skipped playlists",
                    "playlist entries",
                    "skipped playlist entries",
                )
            } else {
                (
                    "collections",
                    "skipped collections",
                    "collection members",
                    "skipped collection members",
                )
            };
            let Some(name) = group.name.as_deref().filter(|name| !name.trim().is_empty()) else {
                self.report.add(skipped, 1);
                continue;
            };
            let id = simple(&group.id);
            if group.playlist {
                let data = group.data.unwrap_or_default().0;
                let Some(owner) = data["OwnerUserId"]
                    .as_str()
                    .and_then(|user| self.accounts.get(&simple(user)))
                else {
                    self.report.add(skipped, 1);
                    continue;
                };
                let result = sqlx::query(
                    "INSERT INTO playlists(id,owner_id,name,media_type,is_public) VALUES (?,?,?,?,?)
                     ON CONFLICT(id) DO NOTHING",
                )
                .bind(&id)
                .bind(owner)
                .bind(name)
                .bind(data["PlaylistMediaType"].as_str().unwrap_or("Unknown"))
                .bind(data["OpenAccess"].as_bool().unwrap_or(false))
                .execute(&mut *tx)
                .await?;
                if result.rows_affected() == 0 {
                    self.report.add(skipped, 1);
                    continue;
                }
                for share in data["Shares"].as_array().into_iter().flatten() {
                    let Some(user) = share["UserId"]
                        .as_str()
                        .and_then(|user| self.accounts.get(&simple(user)))
                    else {
                        continue;
                    };
                    sqlx::query("INSERT OR IGNORE INTO playlist_users(playlist_id,user_id,can_edit) VALUES (?,?,?)")
                        .bind(&id)
                        .bind(user)
                        .bind(share["CanEdit"].as_bool().unwrap_or(false))
                        .execute(&mut *tx)
                        .await?;
                }
            } else {
                let result = sqlx::query(
                    "INSERT INTO collections(id,name,is_locked)
                     SELECT ?1,?2,?3 WHERE NOT EXISTS (SELECT 1 FROM collections WHERE name=?2)
                     ON CONFLICT(id) DO NOTHING",
                )
                .bind(&id)
                .bind(name)
                .bind(group.locked)
                .execute(&mut *tx)
                .await?;
                if result.rows_affected() == 0 {
                    self.report.add(skipped, 1);
                    continue;
                }
            }
            let entries: Vec<_> = group
                .children
                .iter()
                .flatten()
                .filter_map(|child| titles.get(&simple(child)))
                .collect();
            let insert = if group.playlist {
                "INSERT INTO playlist_entries(playlist_id,ordinal,entry_id,item_id)
                 SELECT ?,e.key,lower(hex(randomblob(16))),i.id FROM json_each(?) e JOIN items i ON i.id=e.value"
            } else {
                "INSERT OR IGNORE INTO collection_items(collection_id,entry_id) SELECT ?,value FROM json_each(?)"
            };
            let copied = sqlx::query(insert)
                .bind(&id)
                .bind(Json(entries))
                .execute(&mut *tx)
                .await?
                .rows_affected() as usize;
            self.report.add(label, 1);
            self.report.add(member, copied);
            self.report.add(missing, group.children.len() - copied);
        }
        tx.commit().await?;
        Ok(())
    }
}
