use std::{io, net::SocketAddr, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use tokio::{
    task::spawn_blocking,
    time::{interval_at, sleep, timeout, Instant, MissedTickBehavior},
};
use tungstenite::Message;

use crate::{
    clipboard::Clipboard,
    discovery::{self, Advertisement},
    identity::{Device, Peer, Role},
    notify::notify,
    protocol::ClipboardContent,
    transport::{self, Mode, Session, WebSocket},
};

const RECONNECT_DELAY: Duration = Duration::from_secs(2);
const PING_INTERVAL: Duration = Duration::from_secs(10);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(35);
const SEND_TIMEOUT: Duration = Duration::from_secs(15);

pub async fn start(port: Option<u16>, address: Option<SocketAddr>) -> io::Result<()> {
    let device = Device::open()?;
    let peer = device.peer.as_ref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no paired device; run copy-sync pair --help",
        )
    })?;
    match peer.role {
        Role::Listener if address.is_some() => {
            return Err(io::Error::other(
                "--addr can only be used on the device that initiated pairing",
            ));
        }
        Role::Dialer if port.is_some() => {
            return Err(io::Error::other(
                "--port can only be used on the device that accepted pairing",
            ));
        }
        _ => {}
    }
    let clipboard = Clipboard::open().await?;

    let connection = async {
        match peer.role {
            Role::Listener => listen(&device, peer, &clipboard, port.unwrap_or(5120)).await,
            Role::Dialer => connect(&device, peer, &clipboard, address).await,
        }
    };
    let mut changes = clipboard.changes.clone();
    tokio::select! {
        result = connection => result,
        _ = async { while changes.changed().await.is_ok() {} } => {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "clipboard worker stopped"))
        }
    }
}

async fn listen(device: &Device, peer: &Peer, clipboard: &Clipboard, port: u16) -> io::Result<()> {
    let acceptor = transport::acceptor(&device.identity, Some(peer.fingerprint))?;
    let listener = transport::listen(port)?;
    let port = listener.local_addr()?.port();
    let _advertisement = Advertisement::publish(&device.identity, port, Mode::Sync).map_err(|error| {
        eprintln!("Could not advertise over mDNS: {error}. The paired device can still use start --addr.");
    }).ok();
    println!("Listening for {} on port {port}", peer.name);
    loop {
        let (stream, address) = listener.accept().await?;
        match transport::accept(&acceptor, stream, Mode::Sync).await {
            Ok(session) => sync_with(session, peer, clipboard).await?,
            Err(error) => eprintln!("Connection from {address} declined: {error}"),
        }
    }
}

async fn connect(
    device: &Device,
    peer: &Peer,
    clipboard: &Clipboard,
    address: Option<SocketAddr>,
) -> io::Result<()> {
    let connector = transport::connector(&device.identity, Some(peer.fingerprint))?;
    println!("Looking for {}", peer.name);
    let mut last_error = None;
    loop {
        let connection = if let Some(address) = address {
            transport::dial(&connector, address, Mode::Sync).await
        } else {
            match discovery::scan(Mode::Sync, device.identity.fingerprint).await {
                Ok(devices) => {
                    let addresses = devices
                        .into_iter()
                        .filter(|device| device.fingerprint == peer.fingerprint)
                        .flat_map(|device| device.addresses);
                    transport::dial_discovered(&connector, addresses, Mode::Sync).await
                }
                Err(error) => Err(error),
            }
        };
        match connection {
            Ok(session) => {
                last_error = None;
                sync_with(session, peer, clipboard).await?;
            }
            Err(error) => {
                let message = error.to_string();
                if last_error.as_deref() != Some(message.as_str()) {
                    eprintln!("Waiting for {}: {message}", peer.name);
                    last_error = Some(message);
                }
            }
        }
        sleep(RECONNECT_DELAY).await;
    }
}

async fn sync_with(session: Session, peer: &Peer, clipboard: &Clipboard) -> io::Result<()> {
    println!("Connected: {}", peer.name);
    match run(session.websocket, clipboard).await {
        Ok(()) => eprintln!("Disconnected from {}", peer.name),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Err(error),
        Err(error) => eprintln!("Connection to {} closed: {error}", peer.name),
    }
    Ok(())
}

async fn run(mut ws: WebSocket, clipboard: &Clipboard) -> io::Result<()> {
    let mut changes = clipboard.changes.clone();
    let mut sent_revision = changes.borrow_and_update().revision;
    let mut last_received = Instant::now();
    let mut heartbeat = interval_at(last_received + PING_INTERVAL, PING_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            changed = changes.changed() => {
                changed.map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe, error))?;
                let change = changes.borrow_and_update().clone();
                if change.revision != sent_revision {
                    if let Some(content) = change.content {
                        match content.to_message() {
                            Ok(message) => {
                                timeout(SEND_TIMEOUT, ws.send(message))
                                    .await?
                                    .map_err(io::Error::other)?;
                                sent_revision = change.revision;
                            }
                            Err(error) => eprintln!("Could not send clipboard: {error}"),
                        }
                    }
                }
            }
            incoming = ws.next() => {
                match incoming {
                    Some(Ok(message @ (Message::Text(_) | Message::Binary(_)))) => {
                        receive(message, clipboard).await?;
                    }
                    Some(Ok(Message::Ping(_))) => {
                        timeout(SEND_TIMEOUT, ws.flush()).await?.map_err(io::Error::other)?;
                    }
                    Some(Ok(Message::Close(_))) | None => return Ok(()),
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return Err(io::Error::other(error)),
                }
                last_received = Instant::now();
            }
            _ = heartbeat.tick() => {
                if last_received.elapsed() >= CONNECTION_TIMEOUT {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "peer stopped responding"));
                }
                timeout(SEND_TIMEOUT, ws.send(Message::Ping(Vec::new())))
                    .await?.map_err(io::Error::other)?;
            }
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
