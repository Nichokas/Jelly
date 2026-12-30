use serde_json::json;
use std::{net::SocketAddr, sync::atomic::Ordering::Relaxed};
use tokio::net::UdpSocket;

pub async fn start(app: &crate::App, address: SocketAddr) {
    if std::env::var("JFRS_AUTO_DISCOVERY").as_deref() != Ok("1") {
        return;
    }
    let socket = match UdpSocket::bind(SocketAddr::new(address.ip(), 7359)).await {
        Ok(socket) => socket,
        Err(error) => {
            eprintln!("LAN discovery unavailable: {error}");
            return;
        }
    };
    let runtime = app.runtime.clone();
    let id = app.server_id.clone();
    runtime.discovery.store(true, Relaxed);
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
                "Address":format!("http://{advertised}"), "Id":id,
                "Name":*runtime.server_name.read().unwrap(), "EndpointAddress":advertised.ip()
            });
            let _ = socket.send_to(reply.to_string().as_bytes(), peer).await;
        }
        runtime.discovery.store(false, Relaxed);
    });
}
