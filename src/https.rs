use anyhow::{Context, ensure};
use axum::{
    extract::{Request, State},
    http::{
        StatusCode, header,
        uri::{Authority, Scheme},
    },
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
};
use p12_keystore::{KeyStore, Pkcs12ImportPolicy};
use std::{net::SocketAddr, num::NonZeroU16, sync::Arc};
use tokio::net::TcpListener;
use tokio_rustls::{
    TlsAcceptor,
    rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer},
};

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(default, rename_all = "PascalCase", deny_unknown_fields)]
pub struct Listener {
    pub internal_http_port: NonZeroU16,
    pub public_http_port: NonZeroU16,
    pub internal_https_port: NonZeroU16,
    pub public_https_port: NonZeroU16,
    pub enable_https: bool,
    pub require_https: bool,
    pub certificate_path: String,
    pub certificate_password: String,
}

impl Default for Listener {
    fn default() -> Self {
        Self {
            internal_http_port: NonZeroU16::new(8096).unwrap(),
            public_http_port: NonZeroU16::new(8096).unwrap(),
            internal_https_port: NonZeroU16::new(8920).unwrap(),
            public_https_port: NonZeroU16::new(8920).unwrap(),
            enable_https: false,
            require_https: false,
            certificate_path: String::new(),
            certificate_password: String::new(),
        }
    }
}

impl Listener {
    pub async fn bind(&self, address: SocketAddr) -> anyhow::Result<(TcpListener, TlsAcceptor)> {
        use std::io::Read;
        let path = std::path::Path::new(&self.certificate_path);
        ensure!(path.is_file(), "Expected a PKCS #12 file");
        const MAX_BYTES: u64 = 4 * 1024 * 1024;
        let mut data = Vec::new();
        std::fs::File::open(path)?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut data)?;
        ensure!(
            data.len() <= MAX_BYTES as usize,
            "PKCS #12 file exceeds 4 MiB"
        );
        let store = KeyStore::from_pkcs12(
            &data,
            &self.certificate_password,
            Pkcs12ImportPolicy::Strict,
        )?;
        let (_, chain) = store
            .private_key_chain()
            .context("Certificate needs a private key")?;
        let certs = chain
            .certs()
            .iter()
            .map(|cert| cert.as_der().to_vec().into())
            .collect();
        let key = PrivatePkcs8KeyDer::from(chain.key().as_der().to_vec());
        let config = ServerConfig::builder_with_provider(Arc::new(
            tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key.into())?;
        let listener = TcpListener::bind(SocketAddr::new(
            address.ip(),
            self.internal_https_port.get(),
        ))
        .await?;
        Ok((listener, TlsAcceptor::from(Arc::new(config))))
    }
}

pub async fn redirect(State(port): State<NonZeroU16>, request: Request, next: Next) -> Response {
    if request.extensions().get::<Scheme>() == Some(&Scheme::HTTPS) {
        return next.run(request).await;
    }
    let Some(host) = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|host| host.parse::<Authority>().ok())
        .filter(|host| !host.as_str().contains('@'))
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let path = request
        .uri()
        .path_and_query()
        .map_or("/", |path| path.as_str());
    Redirect::temporary(&format!("https://{}:{port}{path}", host.host())).into_response()
}
