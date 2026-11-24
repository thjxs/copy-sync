use std::{
    io,
    os::fd::AsFd,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use calloop::{channel, EventLoop};
use calloop_wayland_source::WaylandSource;
use rustix::pipe::{pipe_with, PipeFlags};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::unix::pipe,
    runtime::Handle,
    sync::{oneshot, watch},
    task::JoinHandle,
    time::timeout,
};
use wayland_client::{
    delegate_noop, event_created_child,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{wl_registry::WlRegistry, wl_seat::WlSeat},
    Connection, Dispatch, Proxy, QueueHandle,
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self as device, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self as offer, ExtDataControlOfferV1},
    ext_data_control_source_v1::{self as source, ExtDataControlSourceV1},
};

use crate::config::{MAX_IMAGE_BYTES, MAX_TEXT_BYTES};

use super::{advance, publish, Change, ClipboardContent, Write};

const PNG: &str = "image/png";
const TEXT: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
const PIPE_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) type Sender = channel::Sender<Write>;
type OfferTypes = Mutex<Vec<String>>;

struct WaylandClipboard {
    manager: ExtDataControlManagerV1,
    device: ExtDataControlDeviceV1,
    updates: Arc<watch::Sender<Change>>,
    runtime: Handle,
    owner_mime: String,
    read: Option<JoinHandle<()>>,
    ready: bool,
    device_finished: bool,
}

pub(super) fn start(
    updates: watch::Sender<Change>,
    ready: oneshot::Sender<io::Result<()>>,
) -> io::Result<Sender> {
    let (sender, commands) = channel::channel();
    let runtime = Handle::current();
    thread::Builder::new()
        .name("wayland-clipboard".into())
        .spawn(move || {
            let (mut event_loop, mut clipboard) = match open(updates, runtime, commands) {
                Ok(result) => result,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            let signal = event_loop.get_signal();
            let _ = ready.send(Ok(()));
            if let Err(error) = event_loop.run(None, &mut clipboard, |clipboard| {
                if clipboard.device_finished {
                    signal.stop();
                }
            }) {
                eprintln!("Wayland clipboard stopped: {error}");
            }
            if let Some(read) = clipboard.read.take() {
                read.abort();
            }
        })?;
    Ok(sender)
}

fn open(
    updates: watch::Sender<Change>,
    runtime: Handle,
    commands: channel::Channel<Write>,
) -> io::Result<(EventLoop<'static, WaylandClipboard>, WaylandClipboard)> {
    let connection = Connection::connect_to_env().map_err(io::Error::other)?;
    let (globals, mut queue) = registry_queue_init(&connection).map_err(io::Error::other)?;
    let handle = queue.handle();
    let manager: ExtDataControlManagerV1 = globals.bind(&handle, 1..=1, ()).map_err(|error| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("Wayland clipboard requires ext-data-control-v1: {error}"),
        )
    })?;
    let seat: WlSeat = globals.bind(&handle, 1..=1, ()).map_err(io::Error::other)?;
    let device = manager.get_data_device(&seat, &handle, ());
    let mut clipboard = WaylandClipboard {
        manager,
        device,
        updates: Arc::new(updates),
        runtime,
        owner_mime: format!("application/x-copy-sync-{}", ulid::Ulid::new()),
        read: None,
        ready: false,
        device_finished: false,
    };
    queue.roundtrip(&mut clipboard).map_err(io::Error::other)?;
    if clipboard.device_finished {
        return Err(io::Error::other("Wayland clipboard device is unavailable"));
    }
    clipboard.ready = true;

    let event_loop = EventLoop::<WaylandClipboard>::try_new().map_err(io::Error::other)?;
    let loop_handle = event_loop.handle();
    let signal = event_loop.get_signal();
    WaylandSource::new(connection, queue)
        .insert(loop_handle.clone())
        .map_err(|error| io::Error::other(error.to_string()))?;
    loop_handle
        .insert_source(commands, move |event, (), clipboard| match event {
            channel::Event::Msg(write) => clipboard.write(write, &handle),
            channel::Event::Closed => signal.stop(),
        })
        .map_err(|error| io::Error::other(error.to_string()))?;
    Ok((event_loop, clipboard))
}

impl WaylandClipboard {
    fn selection(&mut self, selection: Option<ExtDataControlOfferV1>) {
        if let Some(read) = self.read.take() {
            read.abort();
        }
        let Some(offer) = selection else {
            advance(&self.updates);
            return;
        };
        let types = offer.data::<OfferTypes>().unwrap().lock().unwrap();
        if self.ready && !types.contains(&self.owner_mime) {
            let revision = advance(&self.updates);
            let mime = [PNG]
                .into_iter()
                .chain(TEXT)
                .find(|mime| types.iter().any(|offered| offered == mime));
            if let Some(mime) = mime {
                if let Err(error) = self.receive(&offer, mime, revision) {
                    eprintln!("Could not request Wayland clipboard content: {error}");
                }
            }
        }
        offer.destroy();
    }

    fn receive(
        &mut self,
        offer: &ExtDataControlOfferV1,
        mime: &'static str,
        revision: u64,
    ) -> io::Result<()> {
        let (read, write) = pipe_with(PipeFlags::CLOEXEC)?;
        offer.receive(mime.to_owned(), write.as_fd());
        let updates = self.updates.clone();
        self.read = Some(self.runtime.spawn(async move {
            let result = timeout(PIPE_TIMEOUT, async {
                let limit = if mime == PNG {
                    MAX_IMAGE_BYTES
                } else {
                    MAX_TEXT_BYTES
                };
                let mut reader = pipe::Receiver::from_file(read.into())?.take(limit as u64 + 1);
                let mut bytes = Vec::new();
                reader.read_to_end(&mut bytes).await?;
                if bytes.len() > limit {
                    return Err(io::Error::other("Wayland clipboard content is too large"));
                }
                if mime == PNG {
                    Ok(ClipboardContent::Image(bytes))
                } else {
                    String::from_utf8(bytes)
                        .map(ClipboardContent::Text)
                        .map_err(io::Error::other)
                }
            })
            .await;
            match result {
                Ok(Ok(content)) => publish(&updates, revision, content),
                Ok(Err(error)) => eprintln!("Could not read Wayland clipboard: {error}"),
                Err(_) => eprintln!("Timed out reading Wayland clipboard"),
            }
        }));
        Ok(())
    }

    fn write(&mut self, write: Write, handle: &QueueHandle<Self>) {
        if self.device_finished || self.updates.borrow().revision != write.revision {
            let _ = write.done.send(Ok(false));
            return;
        }
        if let Some(read) = self.read.take() {
            read.abort();
        }
        let mime_types: &[&str] = match write.content.as_ref() {
            ClipboardContent::Text(_) => &TEXT,
            ClipboardContent::Image(_) => &[PNG],
        };
        let source = self.manager.create_data_source(handle, write.content);
        for mime in mime_types {
            source.offer((*mime).to_owned());
        }
        source.offer(self.owner_mime.clone());
        self.device.set_selection(Some(&source));
        advance(&self.updates);
        let _ = write.done.send(Ok(true));
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for WaylandClipboard {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(WaylandClipboard: ignore WlSeat);
delegate_noop!(WaylandClipboard: ignore ExtDataControlManagerV1);

impl Dispatch<ExtDataControlDeviceV1, ()> for WaylandClipboard {
    event_created_child!(WaylandClipboard, ExtDataControlDeviceV1, [
        device::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, OfferTypes::default())
    ]);

    fn event(
        state: &mut Self,
        device: &ExtDataControlDeviceV1,
        event: device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            device::Event::Selection { id } => state.selection(id),
            device::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
            device::Event::Finished => {
                device.destroy();
                state.device_finished = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtDataControlOfferV1, OfferTypes> for WaylandClipboard {
    fn event(
        _: &mut Self,
        _: &ExtDataControlOfferV1,
        event: offer::Event,
        types: &OfferTypes,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let offer::Event::Offer { mime_type } = event {
            types.lock().unwrap().push(mime_type);
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, Arc<ClipboardContent>> for WaylandClipboard {
    fn event(
        state: &mut Self,
        source: &ExtDataControlSourceV1,
        event: source::Event,
        content: &Arc<ClipboardContent>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            source::Event::Send { mime_type, fd } => {
                let content = content.clone();
                state.runtime.spawn(async move {
                    let bytes = match content.as_ref() {
                        ClipboardContent::Text(text) if TEXT.contains(&mime_type.as_str()) => {
                            text.as_bytes()
                        }
                        ClipboardContent::Image(bytes) if mime_type == PNG => bytes,
                        _ => return,
                    };
                    let result = timeout(PIPE_TIMEOUT, async {
                        let mut writer = pipe::Sender::from_file(fd.into())?;
                        writer.write_all(bytes).await
                    })
                    .await;
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) if error.kind() == io::ErrorKind::BrokenPipe => {}
                        Ok(Err(error)) => eprintln!("Could not write Wayland clipboard: {error}"),
                        Err(_) => eprintln!("Timed out writing Wayland clipboard"),
                    }
                });
            }
            source::Event::Cancelled => source.destroy(),
            _ => {}
        }
    }
}
