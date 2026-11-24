use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use tokio::{net::TcpStream, sync::watch, time::timeout};
use tokio_tungstenite::accept_hdr_async_with_config;
use tungstenite::{
    handshake::server::{ErrorResponse, Request, Response},
    http::{header::SEC_WEBSOCKET_PROTOCOL, HeaderValue, StatusCode},
    Message,
};

use crate::{
    config::WEB_SOCKET_CONFIG,
    protocol::{relayable, SUBPROTOCOL},
};

type PeerMap = Arc<Mutex<HashMap<SocketAddr, watch::Sender<Option<Arc<Message>>>>>>;

#[allow(clippy::result_large_err)] // Tungstenite requires this callback's error type.
fn negotiate(request: &Request, mut response: Response) -> Result<Response, ErrorResponse> {
    let supports_v2 = request
        .headers()
        .get_all(SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(|header| header.split(','))
        .any(|protocol| protocol.trim() == SUBPROTOCOL);
    if !supports_v2 {
        let mut response = ErrorResponse::new(Some("The relay requires copy-sync.v2".into()));
        *response.status_mut() = StatusCode::BAD_REQUEST;
        return Err(response);
    }
    response.headers_mut().insert(
        SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static(SUBPROTOCOL),
    );
    Ok(response)
}

async fn handle_connection(peers: PeerMap, stream: TcpStream, addr: SocketAddr) {
    let handshake = accept_hdr_async_with_config(stream, negotiate, Some(WEB_SOCKET_CONFIG));
    let mut ws = match timeout(Duration::from_secs(15), handshake).await {
        Ok(Ok(ws)) => ws,
        Ok(Err(error)) => {
            eprintln!("Could not accept {addr}: {error}");
            return;
        }
        Err(_) => return,
    };

    // Each peer only queues its latest pending clipboard value.
    let (sender, mut outgoing) = watch::channel::<Option<Arc<Message>>>(None);
    peers.lock().unwrap().insert(addr, sender);

    loop {
        tokio::select! {
            incoming = ws.next() => match incoming {
                Some(Ok(message)) if relayable(&message) => {
                    let message = Arc::new(message);
                    for (&peer, sender) in peers.lock().unwrap().iter() {
                        if peer != addr {
                            sender.send_replace(Some(message.clone()));
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => {}
                Some(Err(error)) => {
                    eprintln!("Connection from {addr} closed: {error}");
                    break;
                }
            },
            changed = outgoing.changed() => {
                if changed.is_err() {
                    break;
                }
                let message = outgoing.borrow_and_update().clone();
                if let Some(message) = message {
                    if !matches!(
                        timeout(Duration::from_secs(15), ws.send(message.as_ref().clone())).await,
                        Ok(Ok(()))
                    ) {
                        break;
                    }
                }
            }
        }
    }

    peers.lock().unwrap().remove(&addr);
}

pub async fn start(port: u16) {
    let addr = format!("[::]:{port}");
    let peers = PeerMap::default();
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("Failed to create server");

    while let Ok((stream, addr)) = listener.accept().await {
        tokio::spawn(handle_connection(peers.clone(), stream, addr));
    }
}
