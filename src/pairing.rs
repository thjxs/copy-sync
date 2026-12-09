use std::{
    io::{self, IsTerminal, Write},
    net::SocketAddr,
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::time::timeout;
use tungstenite::Message;

use crate::{
    discovery::{self, AdvertisedDevice, Advertisement},
    identity::{Device, Peer, Role},
    transport::{self, Mode, Session, WebSocket},
};

const PAIRING_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PairMessage {
    Hello { name: String },
    Approval { accepted: bool },
    Stored,
}

pub async fn discover() -> io::Result<()> {
    let device = Device::open()?;
    let nearby = discovery::scan(Mode::Pair, device.identity.fingerprint).await?;
    if nearby.is_empty() {
        println!(
            "No devices are waiting to pair. Run copy-sync pair --listen on the other device."
        );
    }
    for peer in nearby {
        println!(
            "{}  {}  {}",
            peer.name,
            &hex::encode(peer.fingerprint)[..12],
            peer.addresses[0]
        );
    }
    Ok(())
}

pub async fn listen(port: u16) -> io::Result<()> {
    require_terminal()?;
    let device = Device::open()?;
    let acceptor = transport::acceptor(&device.identity, None)?;
    let listener = transport::listen(port)?;
    let port = listener.local_addr()?.port();
    let advertisement = Advertisement::publish(&device.identity, port, Mode::Pair)
        .map_err(|error| {
            eprintln!(
                "Could not advertise pairing over mDNS: {error}. You can still pair by address."
            );
        })
        .ok();
    println!("Waiting to pair as {} on port {port}", device.identity.name);
    println!(
        "Local public-key fingerprint: {}",
        hex::encode(device.identity.fingerprint)
    );

    let session = loop {
        let (stream, address) = listener.accept().await?;
        match transport::accept(&acceptor, stream, Mode::Pair).await {
            Ok(session) => break session,
            Err(error) => eprintln!("Pairing connection from {address} failed: {error}"),
        }
    };
    drop(advertisement);
    drop(listener);
    confirm(&device, session, Role::Listener).await
}

pub async fn dial(name: Option<String>, address: Option<SocketAddr>) -> io::Result<()> {
    require_terminal()?;
    let device = Device::open()?;
    let session = if let Some(address) = address {
        let connector = transport::connector(&device.identity, None)?;
        transport::dial(&connector, address, Mode::Pair).await?
    } else {
        let name = name.ok_or_else(|| io::Error::other("specify a device name or --addr"))?;
        let nearby = discovery::scan(Mode::Pair, device.identity.fingerprint).await?;
        let peer = select_device(&nearby, &name)?;
        let connector = transport::connector(&device.identity, Some(peer.fingerprint))?;
        transport::dial_discovered(&connector, peer.addresses.iter().copied(), Mode::Pair).await?
    };
    confirm(&device, session, Role::Dialer).await
}

fn select_device<'a>(
    nearby: &'a [AdvertisedDevice],
    query: &str,
) -> io::Result<&'a AdvertisedDevice> {
    let query = query.to_ascii_lowercase();
    let mut matches = nearby.iter().filter(|device| {
        device.name.eq_ignore_ascii_case(&query)
            || (query.len() >= 8 && hex::encode(device.fingerprint).starts_with(&query))
    });
    let Some(device) = matches.next() else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "device not found; run discover or use pair --addr IP:PORT",
        ));
    };
    if matches.any(|other| other.fingerprint != device.fingerprint) {
        return Err(io::Error::other(
            "device name is ambiguous; use a fingerprint from discover",
        ));
    }
    Ok(device)
}

async fn confirm(device: &Device, session: Session, role: Role) -> io::Result<()> {
    let Session {
        mut websocket,
        fingerprint,
        ..
    } = session;
    if fingerprint == device.identity.fingerprint {
        return Err(io::Error::other(
            "the remote device presented this device's own key",
        ));
    }
    send(
        &mut websocket,
        PairMessage::Hello {
            name: device.identity.name.clone(),
        },
    )
    .await?;
    let PairMessage::Hello { name } = receive(&mut websocket).await? else {
        return Err(io::Error::other("expected a pairing greeting"));
    };
    let name = discovery::device_name(&name);
    println!(
        "Local public-key fingerprint: {}",
        hex::encode(device.identity.fingerprint)
    );
    println!(
        "Peer {name} public-key fingerprint: {}",
        hex::encode(fingerprint)
    );
    if let Some(previous) = &device.peer {
        if previous.fingerprint != fingerprint {
            println!("Pairing will replace the saved peer {}.", previous.name);
        }
    }
    print!("Compare the peer fingerprint with the local fingerprint on the other terminal. Trust this key? [y/N] ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    let accepted = answer.trim().eq_ignore_ascii_case("y");
    send(&mut websocket, PairMessage::Approval { accepted }).await?;
    if !accepted {
        return Err(io::Error::other("pairing declined locally"));
    }
    match receive(&mut websocket).await? {
        PairMessage::Approval { accepted: true } => {}
        PairMessage::Approval { accepted: false } => {
            return Err(io::Error::other("pairing declined by peer"))
        }
        _ => return Err(io::Error::other("expected the peer's pairing decision")),
    }

    device.remember(&Peer {
        fingerprint,
        name: name.clone(),
        role,
    })?;
    send(&mut websocket, PairMessage::Stored).await?;
    if !matches!(receive(&mut websocket).await?, PairMessage::Stored) {
        return Err(io::Error::other(
            "the peer did not confirm saving the pairing",
        ));
    }
    println!("Paired with {name}. Run copy-sync start on both devices.");
    Ok(())
}

async fn send(websocket: &mut WebSocket, message: PairMessage) -> io::Result<()> {
    let message = Message::Text(serde_json::to_string(&message)?);
    timeout(PAIRING_TIMEOUT, websocket.send(message))
        .await?
        .map_err(io::Error::other)
}

async fn receive(websocket: &mut WebSocket) -> io::Result<PairMessage> {
    match timeout(PAIRING_TIMEOUT, websocket.next()).await? {
        Some(Ok(Message::Text(text))) => serde_json::from_str(&text).map_err(io::Error::other),
        Some(Err(error)) => Err(io::Error::other(error)),
        _ => Err(io::Error::other(
            "pairing ended before both devices confirmed",
        )),
    }
}

fn require_terminal() -> io::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other(
            "pairing requires an interactive terminal on both devices",
        ));
    }
    Ok(())
}
