use super::*;
use crate::plugins::intro_skipper as intro;
use futures_util::TryStreamExt;
use sqlx::{ConnectOptions, Connection};

impl Source {
    pub(super) async fn plugins(
        &mut self,
        app: &App,
        titles: &HashMap<String, String>,
    ) -> Result<()> {
        let root = self.data.canonicalize()?;
        let directory = root
            .join("plugins")
            .canonicalize()
            .ok()
            .filter(|dir| dir.starts_with(&root) && dir.is_dir());
        let config_file = directory.as_ref().and_then(|dir| {
            dir.join("configurations")
                .join(intro::CONFIGURATION_FILE)
                .canonicalize()
                .ok()
                .filter(|path| path.starts_with(dir) && path.is_file())
        });
        let mut installed = false;
        let mut found = false;
        if let Some(directory) = directory {
            for entry in std::fs::read_dir(&directory)? {
                let entry = entry?;
                let folder = entry.file_name();
                let folder = folder.to_string_lossy();
                let kind = entry.file_type()?;
                if !kind.is_dir() && !kind.is_symlink() {
                    continue;
                }
                if folder == "configurations" {
                    continue;
                }
                if folder
                    .rsplit_once('_')
                    .filter(|(_, version)| {
                        version.split('.').all(|part| part.parse::<u32>().is_ok())
                    })
                    .map_or(folder.as_ref(), |(name, _)| name)
                    != intro::NAME
                {
                    self.report.warn(format!("Skipped plugin {folder}."));
                    continue;
                }
                found = true;
                let Some(plugin) = entry.path().canonicalize().ok().filter(|path| {
                    path.starts_with(&directory) && path != &directory && path.is_dir()
                }) else {
                    self.report.warn(format!("Skipped plugin link {folder}."));
                    continue;
                };
                let meta = plugin
                    .join("meta.json")
                    .canonicalize()
                    .ok()
                    .filter(|path| path.parent() == Some(plugin.as_path()))
                    .and_then(|path| self.read(app, &path))
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
                installed |= meta.is_some_and(|meta| {
                    meta["guid"]
                        .as_str()
                        .is_some_and(|id| simple(id) == intro::ID)
                        && meta["status"] == "Active"
                });
            }
        }
        let database = root
            .join("data/introskipper/introskipper-v2.db")
            .canonicalize()
            .ok()
            .filter(|path| path.starts_with(&root) && path.is_file());
        if !installed {
            if found || database.is_some() || config_file.is_some() {
                self.report
                    .warn("Skipped plugin Intro Skipper. No active version was found.");
            }
            return Ok(());
        }
        if let Err(error) = self
            .intro_skipper(app, titles, config_file.as_deref(), database.as_deref())
            .await
        {
            self.report
                .warn(format!("Skipped plugin Intro Skipper. {error}"));
        }
        Ok(())
    }

    fn intro_settings(&mut self, bytes: &[u8]) -> Result<Value> {
        let mut config = intro::defaults();
        let text = std::str::from_utf8(bytes)?;
        let doc = Document::parse(text.trim_start_matches('\u{feff}'))?;
        for node in doc.root_element().children().filter(Node::is_element) {
            let Some(field) = config.get_mut(node.tag_name().name()) else {
                continue;
            };
            let text = node.text().unwrap_or_default();
            *field = match field {
                Value::Array(_) => {
                    let mut entries = node
                        .children()
                        .filter(Node::is_element)
                        .filter_map(|n| n.text());
                    let values = entries.by_ref().take(256).map(|s| json!(s)).collect();
                    if entries.next().is_some() {
                        self.report.warn(format!(
                            "Kept the first 256 Intro Skipper {} entries.",
                            node.tag_name().name()
                        ));
                    }
                    Value::Array(values)
                }
                Value::String(_) => json!(text),
                _ => serde_json::from_str(text.trim())?,
            };
        }
        intro::update(config).map_err(|_| anyhow::anyhow!("Invalid Intro Skipper settings"))
    }

    async fn intro_skipper(
        &mut self,
        app: &App,
        titles: &HashMap<String, String>,
        config_file: Option<&Path>,
        database: Option<&Path>,
    ) -> Result<()> {
        // Stage on a private connection so large plugin databases can spill to disk
        // without holding Jelly's writer or changing the pool's temporary storage.
        let mut conn = app.db.connect_options().connect().await?;
        sqlx::raw_sql("PRAGMA temp_store=FILE;
            CREATE TEMP TABLE detections(item_id TEXT, kind TEXT, start_ticks INTEGER, end_ticks INTEGER)")
            .execute(&mut conn).await?;
        if let Some(file) = database {
            let db = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(
                    SqliteConnectOptions::new()
                        .filename(file)
                        .read_only(true)
                        .immutable(!file.with_extension("db-wal").exists()),
                )
                .await?;
            // Without DisabledItems we cannot tell which detections to exclude.
            let complete: bool = sqlx::query_scalar(
                "SELECT count(*)=2 FROM sqlite_schema WHERE type='table'
                 AND name COLLATE NOCASE IN ('DisabledItems','Segments')",
            )
            .fetch_one(&db)
            .await?;
            if !complete {
                self.report.warn(
                    "Skipped Intro Skipper detections. Missing DisabledItems or Segments table.",
                );
            } else {
                let mut staging = conn.begin().await?;
                let mut rows = sqlx::query_as::<_, (String, Option<i64>, i64, i64)>(
                    "SELECT ItemId,NULL,0,0 FROM DisabledItems
                     UNION ALL
                     SELECT ItemId,Type,StartTicks,EndTicks
                     FROM Segments WHERE Type IN (0,1) AND State=0 AND StartTicks>=0 AND EndTicks>StartTicks
                       AND NOT EXISTS(SELECT 1 FROM DisabledItems d WHERE d.ItemId=Segments.ItemId)",
                )
                .fetch(&db);
                while let Some((item, kind, start, end)) = rows.try_next().await? {
                    let Some(id) = titles.get(&simple(&item)) else {
                        continue;
                    };
                    let kind = kind.map(|k| if k == 0 { "Intro" } else { "Outro" });
                    sqlx::query("INSERT INTO temp.detections VALUES (?,?,?,?)")
                        .bind(id)
                        .bind(kind)
                        .bind(start)
                        .bind(end)
                        .execute(&mut *staging)
                        .await?;
                }
                staging.commit().await?;
            }
        }

        let mut tx = conn.begin().await?;
        let installed: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM settings WHERE key=?)")
                .bind(intro::installed_key())
                .fetch_one(&mut *tx)
                .await?;
        let imported: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM settings WHERE key='jellyfin_intro_skipper')",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !installed && imported {
            self.report
                .warn("Skipped plugin Intro Skipper. It is not installed in Jelly.");
            return Ok(());
        }
        let mut config = intro::defaults();
        if !installed
            && let Some(path) = config_file
            && let Some(bytes) = self.read(app, path)
        {
            config = self.intro_settings(&bytes).unwrap_or_else(|_| {
                self.report.warn(
                    "Invalid Intro Skipper settings. Used defaults with automatic detection off.",
                );
                let mut defaults = intro::defaults();
                defaults["AutoDetectIntros"] = json!(false);
                defaults
            });
        }
        if !installed {
            let mut disabled = sqlx::query_scalar::<_, String>(
                "SELECT i.path FROM temp.detections d JOIN items i ON i.id=d.item_id WHERE d.kind IS NULL")
                .fetch(&mut *tx);
            let paths = config["PathExclusions"].as_array_mut().unwrap();
            while let Some(path) = disabled.try_next().await? {
                if paths.iter().any(|value| value == &path) {
                    continue;
                }
                if paths.len() >= 256 {
                    self.report.warn("Intro Skipper supports only 256 path exclusions. Skipped the remaining disabled items.");
                    break;
                }
                paths.push(json!(path));
            }
        } else {
            sqlx::query(
                "DELETE FROM intro_skipper_segments WHERE source='Jellyfin'
                AND item_id IN (SELECT item_id FROM temp.detections WHERE kind IS NULL)",
            )
            .execute(&mut *tx)
            .await?;
        }
        // A partial source may lack whole episodes or credits while detection is running.
        if imported {
            sqlx::query("DELETE FROM intro_skipper_segments WHERE source='Jellyfin'
                AND (item_id,kind) IN (SELECT item_id,kind FROM temp.detections WHERE kind IS NOT NULL)")
                .execute(&mut *tx).await?;
        }
        let copied = sqlx::query(
            "INSERT OR IGNORE INTO intro_skipper_segments
             (item_id,kind,start_ticks,end_ticks,source,size,mtime_ns,duration_ticks,settings_hash)
             SELECT i.id,d.kind,d.start_ticks,d.end_ticks,'Jellyfin',i.size,i.mtime_ns,coalesce(i.duration_ticks,0),''
             FROM temp.detections d JOIN items i ON i.id=d.item_id WHERE d.kind IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM intro_skipper_segments local
                   WHERE local.item_id=d.item_id AND local.kind=d.kind AND local.source<>'Jellyfin')")
            .execute(&mut *tx).await?.rows_affected() as usize;
        if !installed {
            sqlx::query("INSERT INTO settings VALUES (?,?),(?,?)")
                .bind(intro::installed_key())
                .bind(json!(intro::descriptor()).to_string())
                .bind(format!("dashboard:{}:config", intro::ID))
                .bind(config.to_string())
                .execute(&mut *tx)
                .await?;
        }
        if !imported {
            sqlx::query("INSERT INTO settings VALUES ('jellyfin_intro_skipper','1')")
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        self.report.add("Intro Skipper segments", copied);
        Ok(())
    }
}
