use std::{
    collections::HashMap,
    io,
    net::{SocketAddr, SocketAddrV6},
    time::Duration,
};

use mdns_sd::{ResolvedService, ScopedIp, ServiceDaemon, ServiceEvent, ServiceInfo};
use tokio::time::{timeout_at, Instant};

use crate::{
    identity::{Fingerprint, Identity},
    transport::Mode,
};

const SERVICE_TYPE: &str = "_copy-sync._tcp.local.";
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);

pub struct AdvertisedDevice {
    pub fingerprint: Fingerprint,
    pub name: String,
    pub addresses: Vec<SocketAddr>,
}

pub struct Advertisement {
    daemon: Daemon,
    fullname: String,
}

impl Advertisement {
    pub fn publish(identity: &Identity, port: u16, mode: Mode) -> io::Result<Self> {
        let key = hex::encode(identity.fingerprint);
        let instance = format!("{}-{}", &key[..20], mode.protocol());
        let hostname = format!("copy-sync-{}.local.", &key[..20]);
        let properties = [
            ("id", key.as_str()),
            ("name", identity.name.as_str()),
            ("protocol", mode.protocol()),
        ];
        let service = ServiceInfo::new(
            SERVICE_TYPE,
            &instance,
            &hostname,
            "",
            port,
            &properties[..],
        )
        .map_err(io::Error::other)?
        .enable_addr_auto();
        let fullname = service.get_fullname().to_owned();
        let daemon = Daemon::open()?;
        daemon.0.register(service).map_err(io::Error::other)?;
        Ok(Self { daemon, fullname })
    }
}

impl Drop for Advertisement {
    fn drop(&mut self) {
        let _ = self.daemon.0.unregister(&self.fullname);
    }
}

struct Daemon(ServiceDaemon);

impl Daemon {
    fn open() -> io::Result<Self> {
        ServiceDaemon::new().map(Self).map_err(io::Error::other)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}

pub async fn scan(mode: Mode, own_fingerprint: Fingerprint) -> io::Result<Vec<AdvertisedDevice>> {
    let daemon = Daemon::open()?;
    let events = daemon.0.browse(SERVICE_TYPE).map_err(io::Error::other)?;
    let until = Instant::now() + DISCOVERY_TIMEOUT;
    let mut devices = HashMap::new();
    loop {
        match timeout_at(until, events.recv_async()).await {
            Ok(Ok(ServiceEvent::ServiceResolved(service))) => {
                if let Some(device) = resolve(&service, mode, own_fingerprint) {
                    devices.insert(service.fullname, device);
                }
            }
            Ok(Ok(ServiceEvent::ServiceRemoved(_, fullname))) => {
                devices.remove(&fullname);
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => return Err(io::Error::other(error)),
            Err(_) => break,
        }
    }
    let mut devices: Vec<_> = devices.into_values().collect();
    devices.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.fingerprint.cmp(&b.fingerprint))
    });
    Ok(devices)
}

fn resolve(
    service: &ResolvedService,
    mode: Mode,
    own_fingerprint: Fingerprint,
) -> Option<AdvertisedDevice> {
    if service.get_property_val_str("protocol")? != mode.protocol() || service.port == 0 {
        return None;
    }
    let mut fingerprint = Fingerprint::default();
    hex::decode_to_slice(service.get_property_val_str("id")?, &mut fingerprint).ok()?;
    if fingerprint == own_fingerprint {
        return None;
    }
    let name = device_name(service.get_property_val_str("name")?);
    let mut addresses: Vec<_> = service
        .get_addresses()
        .iter()
        .filter_map(|ip| match ip {
            ScopedIp::V4(ip) => Some(SocketAddr::from((*ip.addr(), service.port))),
            ScopedIp::V6(ip) => {
                Some(SocketAddrV6::new(*ip.addr(), service.port, 0, ip.scope_id().index).into())
            }
            _ => None,
        })
        .collect();
    addresses.sort_unstable();
    addresses.dedup();
    if addresses.is_empty() {
        return None;
    }
    Some(AdvertisedDevice {
        fingerprint,
        name,
        addresses,
    })
}

pub fn device_name(name: &str) -> String {
    let name: String = name
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(48)
        .collect();
    if name.is_empty() {
        "copy-sync".into()
    } else {
        name
    }
}
