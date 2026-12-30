//! An HTTPS service, or a loopback gateway that serves the same paths in its place.
use super::tag;
use crate::{ApiError, ApiResult, image_store::ImageStore, tmdb::Http};
use axum::http::StatusCode;
use reqwest::Url;
use serde_json::Value;
use sqlx::SqliteConnection;
use std::{env, net::SocketAddr};

const UPSTREAM: ApiError = ApiError(StatusCode::BAD_GATEWAY);
const INVALID: ApiError = ApiError(StatusCode::BAD_REQUEST);
const MAX_JSON: usize = 2 * 1024 * 1024;
const MAX_IMAGE: usize = 8 * 1024 * 1024;

pub(crate) struct Remote {
    /// The real API origin, such as `https://www.omdbapi.com`.
    origin: &'static str,
    /// Hosts whose image URLs this provider may download.
    image_hosts: &'static [&'static str],
    gateway: Option<SocketAddr>,
    pub key: Option<String>,
    http: Http,
}

pub(super) fn image_url(url: &str, hosts: &[&str]) -> bool {
    Url::parse(url).is_ok_and(|url| {
        url.scheme() == "https"
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url.host_str().is_some_and(|host| hosts.contains(&host))
    })
}

impl Remote {
    /// Reads `JFRS_<NAME>_GATEWAY`, a loopback address, and `JFRS_<NAME>_KEY`. A provider
    /// without a key turns on with `JFRS_<NAME>=1`. Returns `None` when neither is set.
    pub fn configured(
        name: &str,
        origin: &'static str,
        image_hosts: &'static [&'static str],
        needs_key: bool,
    ) -> anyhow::Result<Option<Self>> {
        let key = env::var(format!("JFRS_{name}_KEY"))
            .ok()
            .filter(|key| !key.trim().is_empty());
        let gateway = match env::var(format!("JFRS_{name}_GATEWAY")) {
            Ok(address) => {
                let address: SocketAddr = address.parse()?;
                anyhow::ensure!(
                    address.ip().is_loopback() && key.is_none(),
                    "{name} gateway must use loopback without JFRS_{name}_KEY"
                );
                Some(address)
            }
            Err(_) => None,
        };
        let enabled = gateway.is_some()
            || if needs_key {
                key.is_some()
            } else {
                env::var(format!("JFRS_{name}")).as_deref() == Ok("1")
            };
        if !enabled {
            return Ok(None);
        }
        Ok(Some(Self {
            origin,
            image_hosts,
            gateway,
            key,
            http: Http::new()?,
        }))
    }

    pub fn is_gateway(&self) -> bool {
        self.gateway.is_some()
    }

    /// Where to send a request for `url`, an address on the real service.
    fn resolve(&self, url: &Url) -> String {
        match self.gateway {
            Some(address) => {
                let mut local = format!("http://{address}{}", url.path());
                if let Some(query) = url.query() {
                    local.push('?');
                    local.push_str(query);
                }
                local
            }
            None => url.to_string(),
        }
    }

    pub async fn bytes(&self, path: &str, params: &[(&str, &str)]) -> ApiResult<Vec<u8>> {
        let url = Url::parse_with_params(&format!("{}{path}", self.origin), params)
            .map_err(|_| INVALID)?;
        self.http
            .fetch(self.http.client.get(self.resolve(&url)), MAX_JSON)
            .await
    }

    pub async fn json(&self, path: &str, params: &[(&str, &str)]) -> ApiResult<Value> {
        serde_json::from_slice(&self.bytes(path, params).await?).map_err(|_| UPSTREAM)
    }

    /// Whether `url` is an HTTPS address on one of this provider's image hosts.
    pub fn serves(&self, url: &str) -> bool {
        image_url(url, self.image_hosts)
    }

    pub async fn picture(&self, kind: &str, url: &str) -> ApiResult<Picture> {
        if !self.serves(url) {
            return Err(INVALID);
        }
        let url = Url::parse(url).map_err(|_| INVALID)?;
        let bytes = self
            .http
            .fetch(self.http.client.get(self.resolve(&url)), MAX_IMAGE)
            .await?;
        Picture::new(kind, bytes)
    }
}

/// A downloaded image whose bytes decode to a bounded JPEG, PNG or WebP.
pub(crate) struct Picture {
    pub kind: String,
    pub path: String,
    pub bytes: Vec<u8>,
}

impl Picture {
    pub fn new(kind: &str, bytes: Vec<u8>) -> ApiResult<Self> {
        let format = image::guess_format(&bytes).map_err(|_| UPSTREAM)?;
        let extension = match format {
            image::ImageFormat::Jpeg => "jpg",
            image::ImageFormat::Png => "png",
            image::ImageFormat::WebP => "webp",
            _ => return Err(UPSTREAM),
        };
        let (width, height) = image::ImageReader::with_format(std::io::Cursor::new(&bytes), format)
            .into_dimensions()
            .map_err(|_| UPSTREAM)?;
        if width == 0
            || height == 0
            || width > 8192
            || height > 8192
            || u64::from(width) * u64::from(height) > 12_000_000
        {
            return Err(UPSTREAM);
        }
        Ok(Self {
            kind: kind.into(),
            path: format!("remote.{extension}"),
            bytes,
        })
    }

    /// Stores the image for a scanned entry.
    pub async fn save(
        self,
        db: &mut SqliteConnection,
        images: &ImageStore,
        owner: &str,
    ) -> sqlx::Result<()> {
        let sql = "INSERT OR REPLACE INTO downloaded_images(owner,image_type,path,tag,size,data) VALUES(?,?,?,?,?,?)";
        self.insert(db, images, sql, owner).await
    }

    /// Stores the image for a person, studio, genre, artist or album.
    pub async fn save_entity(
        self,
        db: &mut SqliteConnection,
        images: &ImageStore,
        entity: &str,
    ) -> sqlx::Result<()> {
        let sql = "INSERT OR REPLACE INTO entity_images(entity_id,image_type,path,tag,size,data) VALUES(?,?,?,?,?,?)";
        self.insert(db, images, sql, entity).await
    }

    async fn insert(
        self,
        db: &mut SqliteConnection,
        images: &ImageStore,
        sql: &'static str,
        owner: &str,
    ) -> sqlx::Result<()> {
        let (tag, size) = (tag(&self.bytes), self.bytes.len() as i64);
        let data = images.keep(&tag, self.bytes).await;
        sqlx::query(sql)
            .bind(owner)
            .bind(self.kind)
            .bind(self.path)
            .bind(tag)
            .bind(size)
            .bind(data)
            .execute(db)
            .await?;
        Ok(())
    }
}
