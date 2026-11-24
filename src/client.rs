use std::{io, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use tokio::{
    net::TcpStream,
    task::spawn_blocking,
    time::{sleep, timeout},
};
use tokio_tungstenite::{connect_async_with_config, MaybeTlsStream, WebSocketStream};
use tungstenite::{
    client::IntoClientRequest,
    http::{header::SEC_WEBSOCKET_PROTOCOL, HeaderValue, Uri},
    Message,
};

use crate::{
    clipboard::Clipboard,
    config::{RETRY_CONNECT_INTERVAL_IN_SECONDS, WEB_SOCKET_CONFIG},
    notify::notify,
    protocol::{ClipboardContent, SUBPROTOCOL},
};

pub async fn start(addr: String) -> io::Result<()> {
    let uri = addr.parse::<Uri>().map_err(io::Error::other)?;
    uri.clone()
        .into_client_request()
        .map_err(io::Error::other)?;
    let clipboard = Clipboard::open().await?;

    loop {
        if clipboard.changes.has_changed().is_err() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "clipboard worker stopped",
            ));
        }
        match connect(uri.clone()).await {
            Ok(ws) => {
                println!("Connected: {addr}");
                if let Err(error) = run(ws, &clipboard).await {
                    if error.kind() == io::ErrorKind::BrokenPipe {
                        return Err(error);
                    }
                    eprintln!("Connection closed: {error}");
                }
                continue;
            }
            Err(error) => eprintln!("Could not connect to {addr}: {error}"),
        }
        sleep(Duration::from_secs(RETRY_CONNECT_INTERVAL_IN_SECONDS)).await;
    }
}

async fn connect(uri: Uri) -> io::Result<WebSocketStream<MaybeTlsStream<TcpStream>>> {
    let mut request = uri.into_client_request().map_err(io::Error::other)?;
    request.headers_mut().insert(
        SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static(SUBPROTOCOL),
    );
    let (mut ws, response) = timeout(
        Duration::from_secs(15),
        connect_async_with_config(request, Some(WEB_SOCKET_CONFIG)),
    )
    .await?
    .map_err(io::Error::other)?;
    if response.headers().get(SEC_WEBSOCKET_PROTOCOL)
        != Some(&HeaderValue::from_static(SUBPROTOCOL))
    {
        let _ = ws.close(None).await;
        return Err(io::Error::other("the relay must support copy-sync.v2"));
    }
    Ok(ws)
}

async fn run(
    mut ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    clipboard: &Clipboard,
) -> io::Result<()> {
    let mut changes = clipboard.changes.clone();
    let mut sent_revision = changes.borrow_and_update().revision;
    loop {
        tokio::select! {
            changed = changes.changed() => {
                changed.map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe, error))?;
                let change = changes.borrow_and_update().clone();
                if change.revision != sent_revision {
                    if let Some(content) = change.content {
                        match content.to_message() {
                            Ok(message) => {
                                timeout(Duration::from_secs(15), ws.send(message))
                                    .await?
                                    .map_err(io::Error::other)?;
                                sent_revision = change.revision;
                            }
                            Err(error) => eprintln!("Could not send clipboard: {error}"),
                        }
                    }
                }
            }
            incoming = ws.next() => match incoming {
                Some(Ok(message @ (Message::Text(_) | Message::Binary(_)))) => {
                    receive(message, clipboard).await?;
                }
                Some(Ok(Message::Close(_))) | None => return Ok(()),
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(io::Error::other(error)),
            },
        }
    }
}

async fn receive(message: Message, clipboard: &Clipboard) -> io::Result<()> {
    let revision = clipboard.changes.borrow().revision;
    let content = match spawn_blocking(move || ClipboardContent::from_message(message)).await? {
        Ok(content) => Arc::new(content),
        Err(error) => {
            eprintln!("Discarding invalid clipboard message: {error}");
            return Ok(());
        }
    };
    match clipboard.write_if_current(content.clone(), revision).await {
        Ok(true) if matches!(content.as_ref(), ClipboardContent::Image(_)) => {
            spawn_blocking(|| notify("Image copied to the clipboard"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Err(error),
        Err(error) => eprintln!("Could not write clipboard: {error}"),
    }
    Ok(())
}
