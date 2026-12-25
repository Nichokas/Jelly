//! `GET /Items/{itemId}/Download` and `GET /Items/{itemId}/File`.
//!
//! Both serve the original media file of a library item, looked up by id only.
//! The path comes from the database and opens through `open_media`, so a
//! request can never name a file. `Download` adds an attachment disposition
//! with the file's own name, as Jellyfin does, and needs the account's
//! `EnableContentDownloading` policy. Players such as Finamp stream from
//! `File`, so that one needs only the right to play. Both answer 403 before
//! any lookup, so a denied account learns nothing about which ids exist.

use super::{get_only, mime, open_media, send_file};
use crate::{ApiError, App, auth::User};
use axum::{
    Extension, Router,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::Response,
};
use tokio::task;
use uuid::Uuid;

#[derive(Clone, Copy)]
enum Disposition {
    Attachment,
    Inline,
}

pub fn routes() -> Router<App> {
    Router::new()
        .route(
            "/Items/{itemId}/Download",
            get_only(serve).layer(Extension(Disposition::Attachment)),
        )
        .route(
            "/Items/{itemId}/File",
            get_only(serve).layer(Extension(Disposition::Inline)),
        )
}

async fn serve(
    State(app): State<App>,
    Extension(disposition): Extension<Disposition>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    method: Method,
    headers: HeaderMap,
) -> crate::Reply<Response> {
    let allowed = match disposition {
        Disposition::Attachment => user.can_download(&app),
        Disposition::Inline => user.can_play(),
    };
    if !allowed {
        return Err(ApiError(StatusCode::FORBIDDEN).into());
    }
    let id = Uuid::parse_str(&id)
        .map_err(|_| ApiError(StatusCode::NOT_FOUND))?
        .simple()
        .to_string();
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT path, container FROM items WHERE id = ?")
            .bind(&id)
            .fetch_optional(&app.db)
            .await
            .map_err(ApiError::from)?;
    let row = match row {
        None => crate::catalog::files::get(&app, &user, &id)
            .await?
            .filter(|file| !matches!(file.kind.as_str(), "PhotoAlbum" | "Folder"))
            .map(|file| (file.path.clone(), file.container())),
        row => row,
    };
    let Some((path, container)) = row else {
        // Jellyfin throws for a known item without a file: `Download` reports an argument
        // error and `File` a missing resource.
        if crate::artwork::owner_name(&app, &id).await?.is_none() {
            return Err(ApiError(StatusCode::NOT_FOUND).into());
        }
        return Err(crate::exception(match disposition {
            Disposition::Attachment => StatusCode::BAD_REQUEST,
            Disposition::Inline => StatusCode::NOT_FOUND,
        }));
    };
    let name = std::path::Path::new(&path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("download")
        .to_owned();
    let media_dir = app.media_dir.clone();
    let (file, size) = task::spawn_blocking(move || open_media(&media_dir, &path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    let mut response = Response::builder();
    if let Disposition::Attachment = disposition {
        response = response.header(header::CONTENT_DISPOSITION, attachment(&name));
    }
    let response = send_file(file, size, mime(&container), &method, &headers, response).await?;
    if matches!(disposition, Disposition::Attachment)
        && method == Method::GET
        && response.status().is_success()
    {
        crate::diagnostics::activity::download(&app, &user, &id, &name)
            .await
            .map_err(ApiError::from)?;
    }
    Ok(response)
}

/// RFC 6266 value with an ASCII fallback, quoted only when it has to be, and an RFC 8187 UTF-8 name.
fn attachment(name: &str) -> String {
    let name = &name.replace('"', "");
    let fallback: String = name
        .chars()
        .map(|c| match c {
            ' '..='~' if c != '\\' => c,
            _ => '_',
        })
        .collect();
    let token = |byte: u8| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte);
    let fallback = if !fallback.is_empty() && fallback.bytes().all(token) {
        fallback
    } else {
        format!("\"{fallback}\"")
    };
    let mut encoded = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("attachment; filename={fallback}; filename*=UTF-8''{encoded}")
}

#[cfg(test)]
mod tests {
    use super::attachment;

    #[test]
    fn attachment_names_are_header_safe() {
        assert_eq!(
            attachment("A film.mp4"),
            "attachment; filename=\"A film.mp4\"; filename*=UTF-8''A%20film.mp4"
        );
        assert_eq!(
            attachment("Ça \"va\"\\.flac"),
            "attachment; filename=\"_a va_.flac\"; filename*=UTF-8''%C3%87a%20va%5C.flac"
        );
    }
}
