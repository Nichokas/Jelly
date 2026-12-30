use crate::{ApiError, ApiResult};
use axum::{
    extract::Request,
    http::{HeaderMap, StatusCode, uri::Scheme},
};
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

#[derive(Clone, Copy)]
pub(crate) struct ClientAddress {
    pub ip: IpAddr,
    pub in_network: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Address {
    Host(IpAddr),
    Subnet(IpNet),
}

fn matches(addresses: &[Address], ip: IpAddr) -> bool {
    addresses.iter().any(|addr| match addr {
        Address::Host(host) => host.to_canonical() == ip,
        Address::Subnet(net) => net.contains(&ip),
    })
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub(super) struct Network {
    #[serde(default)]
    pub base_url: String,
    pub enable_remote_access: bool,
    known_proxies: Vec<Address>,
    local_network_subnets: Vec<Address>,
    #[serde(rename = "RemoteIPFilter")]
    remote_ip_filter: Vec<Address>,
    #[serde(rename = "IsRemoteIPFilterBlacklist")]
    is_remote_ip_filter_blacklist: bool,
}

impl Network {
    pub async fn load(db: &sqlx::SqlitePool) -> sqlx::Result<Self> {
        let policy: Option<sqlx::types::Json<Self>> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key='network'")
                .fetch_optional(db)
                .await?;
        if let Some(policy) = policy {
            return Ok(policy.0);
        }
        // Older databases and Jellyfin imports have just the remote access switch.
        let value: Option<String> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key='remote_access'")
                .fetch_optional(db)
                .await?;
        Ok(Self {
            base_url: sqlx::query_scalar("SELECT value FROM settings WHERE key='base_url'")
                .fetch_optional(db)
                .await?
                .unwrap_or_default(),
            enable_remote_access: value.as_deref() != Some("false"),
            ..Self::default()
        })
    }

    pub fn apply(&self, peer: IpAddr, request: &mut Request) -> ApiResult<()> {
        let mut ip = peer.to_canonical();
        if matches(&self.known_proxies, ip) {
            let scheme = {
                let headers = request.headers();
                let mut protocols = forwarded(headers, "x-forwarded-proto");
                let mut protocol = protocols.next();
                // Each proxy appends its peer. Anything left of the first untrusted hop
                // was supplied by that hop, including any purported local address.
                for (index, address) in forwarded(headers, "x-forwarded-for").enumerate() {
                    if !matches(&self.known_proxies, ip) {
                        break;
                    }
                    ip = address
                        .parse::<IpAddr>()
                        .or_else(|_| address.parse::<std::net::SocketAddr>().map(|a| a.ip()))
                        .map_err(|_| ApiError(StatusCode::BAD_REQUEST))?
                        .to_canonical();
                    if index > 0 {
                        protocol = protocols.next().or(protocol);
                    }
                }
                protocol.and_then(|value| value.parse::<Scheme>().ok())
            };
            if let Some(scheme) = scheme.filter(|s| *s == Scheme::HTTP || *s == Scheme::HTTPS) {
                request.extensions_mut().insert(scheme);
            }
        }
        let in_network = if self.local_network_subnets.is_empty() {
            crate::in_network(ip)
        } else {
            ip.is_loopback() || matches(&self.local_network_subnets, ip)
        };
        if !in_network
            && (!self.enable_remote_access
                || (!self.remote_ip_filter.is_empty()
                    && matches(&self.remote_ip_filter, ip) == self.is_remote_ip_filter_blacklist))
        {
            return Err(ApiError(StatusCode::FORBIDDEN));
        }
        request
            .extensions_mut()
            .insert(ClientAddress { ip, in_network });
        Ok(())
    }
}

fn forwarded<'a>(headers: &'a HeaderMap, name: &'static str) -> impl Iterator<Item = &'a str> {
    headers.get_all(name).iter().rev().flat_map(|value| {
        value
            .to_str()
            .unwrap_or_default()
            .rsplit(',')
            .map(str::trim)
    })
}
