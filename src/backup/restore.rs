use super::{
    Admin, ApiError, ApiResult, App, MISSING, UNAVAILABLE, backup_directory, directory, read,
};
use crate::image_store::ImageStore;
use anyhow::{Context, ensure};
use axum::{Json, extract::State, http::StatusCode};
use serde::Deserialize;
use sqlx::{
    Connection, SqliteConnection,
    sqlite::{SqliteConnectOptions, SqliteJournalMode},
};
use std::path::{Path, PathBuf};
use tokio::fs;
use uuid::Uuid;

const PENDING: &str = "restore.pending";

#[derive(Deserialize)]
pub(super) struct Request {
    #[serde(rename = "ArchiveFileName", alias = "archiveFileName")]
    archive: PathBuf,
}

fn enabled() -> bool {
    std::env::var("JFRS_RESTORE").as_deref() == Ok("1")
}

async fn verify(file: &Path, root: &Path, server_id: &str) -> anyhow::Result<()> {
    ensure!(
        fs::symlink_metadata(file).await?.is_file(),
        "Invalid restore file"
    );
    let options = SqliteConnectOptions::new()
        .filename(file)
        .read_only(true)
        .immutable(true);
    let mut db = SqliteConnection::connect_with(&options).await?;
    let result: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&mut db)
        .await?;
    ensure!(
        result == "ok"
            && sqlx::query("PRAGMA foreign_key_check")
                .fetch_optional(&mut db)
                .await?
                .is_none(),
        "Snapshot integrity check failed"
    );
    let (id, media): (String, String) = sqlx::query_as(
        "SELECT (SELECT value FROM settings WHERE key='id'),
                (SELECT value FROM settings WHERE key='root')",
    )
    .fetch_one(&mut db)
    .await?;
    ensure!(
        id == server_id && Path::new(&media) == root,
        "Snapshot belongs to another server or media root"
    );
    sqlx::query(
        "SELECT users.id,users.password_hash,items.id,items.path,progress.position,
                sessions.token_hash,quick_connect.code
         FROM users,items,progress,sessions,quick_connect LIMIT 0",
    )
    .execute(&mut db)
    .await?;
    db.close().await?;
    Ok(())
}

pub(super) async fn stage(
    _: Admin,
    State(app): State<App>,
    Json(request): Json<Request>,
) -> ApiResult<StatusCode> {
    if !enabled() {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    let dir = directory(&app, false).await?;
    let path = dir.join(request.archive);
    if path.parent() != Some(dir.as_path()) {
        return Err(MISSING);
    }
    if read(&path).await?.is_none() {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let temp = dir.join(format!("{}.partial", Uuid::new_v4()));
    let result = async {
        fs::copy(&path, &temp).await.map_err(|_| UNAVAILABLE)?;
        verify(&temp, &app.root, &app.server_id)
            .await
            .map_err(|_| ApiError(StatusCode::BAD_REQUEST))?;
        // Publish exactly one complete snapshot even when two administrators race.
        fs::hard_link(&temp, dir.join(PENDING))
            .await
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::AlreadyExists => ApiError(StatusCode::CONFLICT),
                _ => UNAVAILABLE,
            })?;
        Ok(StatusCode::NO_CONTENT)
    }
    .await;
    let _ = fs::remove_file(temp).await;
    result
}

/// Run before the first connection pool opens. Only the staged copy is modified.
pub async fn apply_pending(file: &Path, root: &Path, images: &ImageStore) -> anyhow::Result<()> {
    if !enabled() || !fs::try_exists(file).await? {
        return Ok(());
    }
    let file = fs::canonicalize(file).await?;
    let dir = match backup_directory(&file, false).await {
        Ok(dir) => dir,
        Err(ApiError(StatusCode::NOT_FOUND)) => return Ok(()),
        Err(_) => anyhow::bail!("Invalid backup directory"),
    };
    let pending = dir.join(PENDING);
    if !fs::try_exists(&pending).await? {
        return Ok(());
    }
    // Switching out of WAL checkpoints committed writes and fails if another server is active.
    let options = SqliteConnectOptions::new()
        .filename(&file)
        .journal_mode(SqliteJournalMode::Delete);
    let mut current = SqliteConnection::connect_with(&options).await?;
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&mut current)
        .await?;
    ensure!(mode == "delete", "Unable to checkpoint active database");
    let id: String = sqlx::query_scalar("SELECT value FROM settings WHERE key='id'")
        .fetch_one(&mut current)
        .await?;
    verify(&pending, root, &id).await?;
    let mut restored =
        SqliteConnection::connect_with(&options.filename(&pending).foreign_keys(true)).await?;
    // Revocations since the backup must not be undone by restoring old sessions.
    sqlx::raw_sql("DELETE FROM sessions; DELETE FROM quick_connect;")
        .execute(&mut restored)
        .await?;
    restored.close().await?;
    // Jelly deletes picture files that the restored database does not name.
    images
        .put_back(&mut current)
        .await
        .context("Cannot add the pictures to the previous database")?;
    current.close().await?;
    let rollback = dir.join(format!("before-restore-{}.sqlite", Uuid::new_v4()));
    fs::hard_link(&file, &rollback)
        .await
        .context("Cannot preserve original database")?;
    fs::rename(&pending, &file)
        .await
        .context("Cannot install restored database")?;
    eprintln!(
        "Restored database. Previous database retained at {}",
        rollback.display()
    );
    Ok(())
}
