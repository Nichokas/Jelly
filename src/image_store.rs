//! Picture files beside the database, in `<database>.images`.
//!
//! A picture's tag depends only on its bytes, so a file named after the tag never changes and
//! equal pictures share one. A row whose `data` is empty has its bytes here. Rows that still hold
//! them come from an older version, a restored backup or a full disk. `take_in` moves those.
use crate::{ApiError, ApiResult, App};
use axum::{body::Bytes, http::StatusCode};
use sqlx::{Connection, SqliteConnection, SqlitePool};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::{
    sync::{OwnedRwLockReadGuard, RwLock},
    task::spawn_blocking,
};
use uuid::Uuid;

/// A table with a `tag` and the `data` it names.
struct Table {
    name: &'static str,
    key: &'static [&'static str],
    /// A JSON array of key values that sorts before every row.
    before: &'static str,
}

const fn by_row(name: &'static str) -> Table {
    Table {
        name,
        key: &["rowid"],
        before: "[0]",
    }
}

const TABLES: [Table; 6] = [
    by_row("downloaded_images"),
    by_row("entity_images"),
    by_row("extracted_images"),
    by_row("image_blobs"),
    by_row("chapter_images"),
    Table {
        name: "trickplay_sheets",
        key: &["item_id", "layout", "idx"],
        before: r#"["","",-1]"#,
    },
];

impl Table {
    /// The key columns, and the same values taken from the JSON array in the first parameter.
    fn key(&self) -> (String, String) {
        let values: Vec<_> = (0..self.key.len()).map(|n| format!("?1->>{n}")).collect();
        (self.key.join(","), values.join(","))
    }
}
/// A file no row names yet may belong to a transaction that has not been committed.
const GRACE: Duration = Duration::from_secs(24 * 3600);

#[derive(Clone)]
pub struct ImageStore {
    root: Arc<PathBuf>,
    /// Keeps `sweep` away while a copy of the database is made. The copy can name files that the
    /// database itself has dropped since.
    copies: Arc<RwLock<()>>,
}

impl ImageStore {
    pub fn beside(database: &Path) -> Self {
        let mut root = database.as_os_str().to_owned();
        root.push(".images");
        Self {
            root: Arc::new(root.into()),
            copies: Arc::default(),
        }
    }

    /// Until this is dropped, no picture file is deleted.
    pub async fn hold(&self) -> OwnedRwLockReadGuard<()> {
        self.copies.clone().read_owned().await
    }

    /// A turn to add or delete files, so that `sweep` never deletes one that a writer has just
    /// decided to reuse. It is a lock on a file because `jelly import` can run beside the server.
    fn turn(&self) -> io::Result<fs::File> {
        let mut options = fs::File::options();
        let turn = options
            .create(true)
            .append(true)
            .open(self.root.join("lock"))?;
        turn.lock()?;
        Ok(turn)
    }

    /// `None` for a tag that is not a plain file name. Jelly's own are 32 hexadecimal digits.
    fn path(&self, tag: &str) -> Option<PathBuf> {
        (tag.len() > 2 && tag.bytes().all(|byte| byte.is_ascii_alphanumeric()))
            .then(|| self.root.join(&tag[..2]).join(tag))
    }

    /// Stores the bytes and returns what the row should hold: nothing, or the bytes themselves
    /// if they are not safely in a file.
    pub async fn keep(&self, tag: &str, bytes: Vec<u8>) -> Vec<u8> {
        let (store, name, bytes) = (self.clone(), tag.to_owned(), Bytes::from(bytes));
        let copy = bytes.clone();
        let error = match spawn_blocking(move || store.write(&name, &copy)).await {
            Ok(Ok(())) => return Vec::new(),
            Ok(Err(error)) => error,
            Err(stopped) => stopped.into(),
        };
        eprintln!("Keeping image {tag} in the database: {error}");
        bytes.into()
    }

    fn write(&self, tag: &str, bytes: &[u8]) -> io::Result<()> {
        let path = self.path(tag).ok_or(io::ErrorKind::InvalidInput)?;
        let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.recursive(true).create(folder)?;
        let _turn = self.turn()?;
        if let Ok(file) = fs::File::options().append(true).open(&path)
            && file.metadata()?.len() == bytes.len() as u64
        {
            file.set_modified(SystemTime::now())?;
            // Whoever wrote it may have stopped before this.
            file.sync_all()?;
        } else {
            Self::create(folder, &path, bytes)?;
        }
        // The row loses its copy next, so every name on the way to the file must be on the disk.
        #[cfg(unix)]
        {
            let beside = self.root.parent().filter(|path| *path != Path::new(""));
            for folder in [folder, &self.root, beside.unwrap_or(Path::new("."))] {
                fs::File::open(folder)?.sync_all()?;
            }
        }
        Ok(())
    }

    fn create(folder: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let partial = folder.join(format!("{}.partial", Uuid::new_v4().simple()));
        let written = (|| {
            let mut file = fs::File::create_new(&partial)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::rename(&partial, path)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&partial);
        }
        written
    }

    /// The bytes of a picture, given the `data` of its row.
    pub async fn load(&self, tag: &str, data: Vec<u8>) -> ApiResult<Vec<u8>> {
        if !data.is_empty() {
            return Ok(data);
        }
        let path = self.path(tag).ok_or(ApiError(StatusCode::NOT_FOUND))?;
        tokio::fs::read(path)
            .await
            .map_err(|_| ApiError(StatusCode::NOT_FOUND))
    }

    /// The length of a picture, given the length of its row's `data`.
    pub async fn size(&self, tag: &str, stored: i64) -> i64 {
        if stored != 0 {
            return stored;
        }
        let Some(path) = self.path(tag) else {
            return 0;
        };
        let length = tokio::fs::metadata(path).await.map_or(0, |file| file.len());
        i64::try_from(length).unwrap_or(0)
    }

    /// Moves pictures out of the database, a few at a time so other writers get their turn.
    /// Stopping halfway loses nothing, and the next call goes on from there.
    pub async fn take_in(&self, db: &SqlitePool) -> sqlx::Result<()> {
        for table in TABLES {
            let (name, (key, values)) = (table.name, table.key());
            let mut last = table.before.to_owned();
            loop {
                let rows: Vec<(String, Option<String>, Vec<u8>)> =
                    sqlx::query_as(sqlx::AssertSqlSafe(format!(
                        "SELECT json_array({key}),tag,data FROM {name}
                     WHERE ({key})>({values}) AND length(data)>0 ORDER BY {key} LIMIT 4"
                    )))
                    .bind(&last)
                    .fetch_all(db)
                    .await?;
                let Some((end, ..)) = rows.last() else { break };
                last.clone_from(end);
                for (row, tag, data) in rows {
                    let tag = tag.unwrap_or_else(|| crate::providers::tag(&data));
                    if !self.keep(&tag, data).await.is_empty() {
                        continue;
                    }
                    // The key can belong to a new row by now, which has another tag or no picture.
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "UPDATE {name} SET data=x'',tag=?2
                         WHERE ({key})=({values}) AND coalesce(tag,?2)=?2 AND length(data)>0"
                    )))
                    .bind(row)
                    .bind(tag)
                    .execute(db)
                    .await?;
                }
            }
        }
        Ok(())
    }

    /// Puts the pictures back into the rows of a database copy, so it is complete on its own.
    /// Fails if a file cannot be read. A file that no longer exists is only reported, because
    /// failing would make every later backup impossible.
    pub async fn put_back(&self, copy: &mut SqliteConnection) -> sqlx::Result<()> {
        let mut missing = 0;
        // One transaction, because a hard disk takes several turns to commit each.
        let mut copy = copy.begin().await?;
        for table in TABLES {
            let (name, (key, values)) = (table.name, table.key());
            // A copy from an older version may lack the table or its tags.
            let known: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?) WHERE name='tag')",
            )
            .bind(name)
            .fetch_one(&mut *copy)
            .await?;
            if !known {
                continue;
            }
            let rows: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT json_array({key}),tag FROM {name} WHERE length(data)=0 AND tag IS NOT NULL"
            )))
            .fetch_all(&mut *copy)
            .await?;
            for (row, tag) in rows {
                let file = match self.path(&tag) {
                    Some(path) => tokio::fs::read(path).await,
                    None => Err(io::ErrorKind::NotFound.into()),
                };
                let data = match file {
                    Ok(data) => data,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        missing += 1;
                        continue;
                    }
                    Err(error) => return Err(sqlx::Error::Io(error)),
                };
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE {name} SET data=?2 WHERE ({key})=({values})"
                )))
                .bind(row)
                .bind(data)
                .execute(&mut *copy)
                .await?;
            }
        }
        if missing > 0 {
            eprintln!("{missing} pictures have no file and are missing from the copy");
        }
        copy.commit().await
    }

    /// Deletes the files no row has named for a day.
    pub async fn sweep(&self, app: &App) -> ApiResult<()> {
        let failed = |_| ApiError(StatusCode::INTERNAL_SERVER_ERROR);
        let _no_copies = self.copies.write().await;
        let store = self.clone();
        let files = spawn_blocking(move || store.list()).await.map_err(failed)?;
        let tags =
            TABLES.map(|table| format!("SELECT tag FROM {} WHERE tag IS NOT NULL", table.name));
        let used: HashSet<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(tags.join(" UNION ")))
            .fetch_all(&app.db)
            .await?
            .into_iter()
            .collect();
        let store = self.clone();
        spawn_blocking(move || {
            for path in files {
                let name = path.file_name().and_then(OsStr::to_str);
                if name.is_some_and(|name| used.contains(name)) {
                    continue;
                }
                // The age comes last. A writer that reuses the file renews it before its row.
                let Ok(_turn) = store.turn() else { continue };
                if is_old(&path) {
                    let _ = fs::remove_file(path);
                }
            }
        })
        .await
        .map_err(failed)
    }

    fn list(&self) -> Vec<PathBuf> {
        let entries = |folder: &Path| fs::read_dir(folder).into_iter().flatten().flatten();
        entries(&self.root)
            .filter(|folder| folder.file_type().is_ok_and(|kind| kind.is_dir()))
            .flat_map(|folder| entries(&folder.path()))
            .map(|file| file.path())
            .collect()
    }
}

fn is_old(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .ok()
        .filter(fs::Metadata::is_file)
        .and_then(|file| file.modified().ok()?.elapsed().ok())
        .is_some_and(|age| age > GRACE)
}
