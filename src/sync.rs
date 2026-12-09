use std::{collections::VecDeque, io, net::SocketAddr, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use tokio::{
    sync::{mpsc, watch},
    task::spawn_blocking,
    time::{interval_at, sleep, timeout, Instant, MissedTickBehavior},
};
use tungstenite::Message;

use crate::{
    clipboard::Clipboard,
    discovery::{self, Advertisement},
    file_transfer::{FileRequest, FileRequests, Transfers},
    identity::{Device, Peer, Role},
    notify::notify,
    protocol::ClipboardContent,
    transport::{self, Mode, Session, WebSocket},
};

const RECONNECT_DELAY: Duration = Duration::from_secs(2);
const PING_INTERVAL: Duration = Duration::from_secs(10);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(35);
const SEND_TIMEOUT: Duration = Duration::from_secs(15);
type LocalFiles = watch::Sender<Option<FileRequests>>;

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
    let (file_requests, local_clients) = watch::channel(None);
    #[cfg(target_os = "linux")]
    let local = crate::file_menu::serve(local_clients);
    #[cfg(not(target_os = "linux"))]
    let local = async {
        let _ = local_clients;
        std::future::pending().await
    };

    let connection = async {
        match peer.role {
            Role::Listener => {
                listen(
                    &device,
                    peer,
                    &clipboard,
                    &file_requests,
                    port.unwrap_or(5120),
                )
                .await
            }
            Role::Dialer => connect(&device, peer, &clipboard, &file_requests, address).await,
        }
    };
    let mut changes = clipboard.changes.clone();
    tokio::select! {
        result = connection => result,
        result = local => result,
        _ = async { while changes.changed().await.is_ok() {} } => {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "clipboard worker stopped"))
        }
    }
}

async fn listen(
    device: &Device,
    peer: &Peer,
    clipboard: &Clipboard,
    file_requests: &LocalFiles,
    port: u16,
) -> io::Result<()> {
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
            Ok(session) => sync_with(session, peer, clipboard, file_requests).await?,
            Err(error) => eprintln!("Connection from {address} declined: {error}"),
        }
    }
}

async fn connect(
    device: &Device,
    peer: &Peer,
    clipboard: &Clipboard,
    file_requests: &LocalFiles,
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
                sync_with(session, peer, clipboard, file_requests).await?;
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

async fn sync_with(
    session: Session,
    peer: &Peer,
    clipboard: &Clipboard,
    file_requests: &LocalFiles,
) -> io::Result<()> {
    println!("Connected: {}", peer.name);
    let (requests, incoming_requests) = mpsc::channel(1);
    file_requests.send_replace(Some(requests));
    let result = run(session, clipboard, incoming_requests).await;
    file_requests.send_replace(None);
    match result {
        Ok(()) => eprintln!("Disconnected from {}", peer.name),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Err(error),
        Err(error) => eprintln!("Connection to {} closed: {error}", peer.name),
    }
    Ok(())
}

enum Write {
    Frame(Message),
    Flush,
}

async fn run(
    session: Session,
    clipboard: &Clipboard,
    requests: mpsc::Receiver<FileRequest>,
) -> io::Result<()> {
    let (mut sink, source) = session.websocket.split();
    let (outgoing, mut writes) = mpsc::channel(1);
    let writer = async {
        while let Some(write) = writes.recv().await {
            let result = match write {
                Write::Frame(message) => timeout(SEND_TIMEOUT, sink.send(message)).await?,
                Write::Flush => timeout(SEND_TIMEOUT, sink.flush()).await?,
            };
            result.map_err(io::Error::other)?;
        }
        Ok(())
    };
    tokio::select! {
        result = writer => result,
        result = exchange(source, clipboard, requests, outgoing, session.supports_files) => result,
    }
}

async fn exchange(
    mut source: futures_util::stream::SplitStream<WebSocket>,
    clipboard: &Clipboard,
    mut requests: mpsc::Receiver<FileRequest>,
    outgoing: mpsc::Sender<Write>,
    supports_files: bool,
) -> io::Result<()> {
    let mut files = Transfers::default();
    let mut outbox = VecDeque::new();
    let mut changes = clipboard.changes.clone();
    let mut sent_revision = changes.borrow_and_update().revision;
    let mut last_received = Instant::now();
    let mut heartbeat = interval_at(last_received + PING_INTERVAL, PING_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        if outbox.len() > 8 {
            return Err(io::Error::other("peer is not reading pending messages"));
        }
        tokio::select! {
            permit = outgoing.reserve(), if !outbox.is_empty() => {
                permit.map_err(io::Error::other)?.send(outbox.pop_front().unwrap());
            }
            Some(request) = requests.recv(), if outbox.is_empty() => {
                if !supports_files {
                    let _ = request.response.send(Err(io::Error::other(
                        "the paired device must update copy-sync to receive files",
                    )));
                } else if let Some(message) = files.begin(request).await {
                    outbox.push_back(Write::Frame(message));
                }
            }
            chunk = files.read_chunk(), if outbox.is_empty() => {
                outbox.push_back(Write::Frame(files.outgoing_frame(chunk)));
            }
            changed = changes.changed(), if outbox.is_empty() => {
                changed.map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe, error))?;
                let change = changes.borrow_and_update().clone();
                if change.revision != sent_revision {
                    if let Some(content) = change.content {
                        match content.to_message() {
                            Ok(message) => {
                                outbox.push_back(Write::Frame(message));
                                sent_revision = change.revision;
                            }
                            Err(error) => eprintln!("Could not send clipboard: {error}"),
                        }
                    }
                }
            }
            incoming = source.next() => {
                match incoming {
                    Some(Ok(Message::Binary(bytes))) if supports_files && Transfers::is_file_message(&bytes) => {
                        if let Some(message) = files.receive(&bytes).await? {
                            outbox.push_back(Write::Frame(message));
                        }
                    }
                    Some(Ok(message @ (Message::Text(_) | Message::Binary(_)))) => {
                        receive(message, clipboard).await?;
                    }
                    Some(Ok(Message::Ping(_))) => {
                        if !outbox.iter().any(|write| matches!(write, Write::Flush)) {
                            outbox.push_back(Write::Flush);
                        }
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
                if files.receipt_expired() {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "peer did not confirm the file transfer"));
                }
                outbox.push_back(Write::Frame(Message::Ping(Vec::new())));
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
            spawn_blocking(|| {
                notify(
                    "Received image from copy-sync",
                    "Image copied to the clipboard",
                )
            });
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Err(error),
        Err(error) => eprintln!("Could not write clipboard: {error}"),
    }
    Ok(())
}
