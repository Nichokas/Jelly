use serde_json::json;
use std::net::SocketAddr;
use tokio::net::UdpSocket;

pub fn enabled() -> bool {
    std::env::var("JFRS_AUTO_DISCOVERY").as_deref() == Ok("1")
}

pub async fn start(app: &crate::App, address: SocketAddr) -> anyhow::Result<()> {
    if !enabled() {
        return Ok(());
    }
    let socket = UdpSocket::bind(SocketAddr::new(address.ip(), 7359)).await?;
    let crate::Json(info) =
        crate::configuration::info(axum::extract::State(app.clone()), axum::Extension(address))
            .await
            .map_err(|_| anyhow::anyhow!("Cannot read the server name for discovery"))?;
    tokio::spawn(async move {
        let mut buffer = [0; 64];
        while let Ok((size, peer)) = socket.recv_from(&mut buffer).await {
            if !buffer[..size].eq_ignore_ascii_case(b"who is JellyfinServer?")
                || !crate::in_network(peer.ip().to_canonical())
            {
                continue;
            }
            let mut advertised = address;
            if address.ip().is_unspecified() {
                // Ask the kernel which interface reaches this client, without sending a packet.
                let Ok(route) = UdpSocket::bind(SocketAddr::new(address.ip(), 0)).await else {
                    continue;
                };
                if route.connect(peer).await.is_err() {
                    continue;
                }
                let Ok(local) = route.local_addr() else {
                    continue;
                };
                advertised.set_ip(local.ip());
            }
            let reply = json!({
                "Address":format!("http://{advertised}"), "Id":info["Id"],
                "Name":info["ServerName"], "EndpointAddress":peer.ip()
            });
            let _ = socket.send_to(reply.to_string().as_bytes(), peer).await;
        }
    });
    Ok(())
}
