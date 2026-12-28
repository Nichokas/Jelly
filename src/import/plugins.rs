use super::*;
use crate::plugins::intro_skipper as intro;
use futures_util::TryStreamExt;

impl Source {
    pub(super) async fn plugins(
        &mut self,
        app: &App,
        titles: &HashMap<String, String>,
    ) -> Result<()> {
        let root = self.data.canonicalize()?;
        let directory = root.join("plugins");
        let mut installed = false;
        let mut found = false;
        if directory.is_dir() && directory.canonicalize()?.starts_with(&root) {
            for entry in std::fs::read_dir(&directory)? {
                let entry = entry?;
                let folder = entry.file_name();
                let folder = folder.to_string_lossy();
                let kind = entry.file_type()?;
                if kind.is_symlink() {
                    if !entry
                        .path()
                        .canonicalize()
                        .is_ok_and(|path| path.starts_with(&root) && path.is_dir())
                    {
                        self.report.warn(format!("Skipped plugin link {folder}."));
                        continue;
                    }
                } else if !kind.is_dir() {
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
                let meta = entry
                    .path()
                    .join("meta.json")
                    .canonicalize()
                    .ok()
                    .filter(|path| path.starts_with(&root))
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
        if !installed {
            if found
                || root.join("data/introskipper/introskipper-v2.db").is_file()
                || directory
                    .join("configurations")
                    .join(intro::CONFIGURATION_FILE)
                    .is_file()
            {
                self.report
                    .warn("Skipped plugin Intro Skipper. No active version was found.");
            }
            return Ok(());
        }
        if let Err(error) = self.intro_skipper(app, titles, &root).await {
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
        root: &Path,
    ) -> Result<()> {
        let mut tx = app.db.begin().await?;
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
            && let Ok(path) = root
                .join("plugins/configurations")
                .join(intro::CONFIGURATION_FILE)
                .canonicalize()
            && path.starts_with(root)
            && let Some(bytes) = self.read(app, &path)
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
        let mut copied = 0;
        let file = root.join("data/introskipper/introskipper-v2.db");
        if file.is_file() {
            let file = file.canonicalize()?;
            ensure!(
                file.starts_with(root),
                "Unexpected Intro Skipper database location."
            );
            let db = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(
                    SqliteConnectOptions::new()
                        .filename(&file)
                        .read_only(true)
                        .immutable(!file.with_extension("db-wal").exists()),
                )
                .await?;
            {
                let mut disabled =
                    sqlx::query_scalar::<_, String>("SELECT ItemId FROM DisabledItems").fetch(&db);
                while let Some(item) = disabled.try_next().await? {
                    let Some(id) = titles.get(&simple(&item)) else {
                        continue;
                    };
                    if installed {
                        sqlx::query("DELETE FROM intro_skipper_segments WHERE item_id=? AND source='Jellyfin'")
                            .bind(id).execute(&mut *tx).await?;
                        continue;
                    }
                    let path: Option<String> =
                        sqlx::query_scalar("SELECT path FROM items WHERE id=?")
                            .bind(id)
                            .fetch_optional(&mut *tx)
                            .await?;
                    if let Some(path) = path {
                        let paths = config["PathExclusions"].as_array_mut().unwrap();
                        if paths.iter().any(|value| value == &path) {
                            continue;
                        }
                        if paths.len() >= 256 {
                            self.report.warn("Intro Skipper supports only 256 path exclusions. Skipped the remaining disabled items.");
                            break;
                        }
                        paths.push(json!(path));
                    }
                }
            }
            // A partial source may lack whole episodes or credits while detection is running.
            let mut previous = None;
            let mut segments = sqlx::query_as::<_,(String,i64,i64,i64)>(
                "SELECT ItemId,Type,StartTicks,EndTicks
                 FROM Segments WHERE Type IN (0,1) AND State=0 AND StartTicks>=0 AND EndTicks>StartTicks
                   AND NOT EXISTS(SELECT 1 FROM DisabledItems d WHERE d.ItemId=Segments.ItemId)
                 ORDER BY ItemId,Type")
                .fetch(&db);
            while let Some((item, kind, start, end)) = segments.try_next().await? {
                let Some(id) = titles.get(&simple(&item)) else {
                    continue;
                };
                let kind = if kind == 0 { "Intro" } else { "Outro" };
                if imported && previous != Some((id, kind)) {
                    sqlx::query("DELETE FROM intro_skipper_segments WHERE item_id=? AND kind=? AND source='Jellyfin'")
                        .bind(id).bind(kind).execute(&mut *tx).await?;
                    previous = Some((id, kind));
                }
                let result = sqlx::query(
                    "INSERT OR IGNORE INTO intro_skipper_segments
                     (item_id,kind,start_ticks,end_ticks,source,size,mtime_ns,duration_ticks,settings_hash)
                     SELECT id,?,?,?,'Jellyfin',size,mtime_ns,coalesce(duration_ticks,0),'' FROM items WHERE id=?")
                    .bind(kind).bind(start).bind(end).bind(id).execute(&mut *tx).await?;
                copied += result.rows_affected() as usize;
            }
        }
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
