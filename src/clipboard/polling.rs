use std::{
    io,
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

use tokio::sync::{oneshot, watch};

use super::{advance, publish, Change, ClipboardContent, Write};

const POLL_INTERVAL: Duration = Duration::from_millis(500);

pub(super) type Sender = mpsc::Sender<Write>;

pub(super) trait NativeClipboard {
    fn change_count(&self) -> u64;
    fn read(&mut self) -> io::Result<Option<ClipboardContent>>;
    fn write(&mut self, content: &ClipboardContent, expected_count: u64)
        -> io::Result<Option<u64>>;
}

pub(super) fn start<C: NativeClipboard>(
    open: impl FnOnce() -> io::Result<C> + Send + 'static,
    updates: watch::Sender<Change>,
    ready: oneshot::Sender<io::Result<()>>,
) -> io::Result<Sender> {
    let (sender, commands) = mpsc::channel::<Write>();
    thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || {
            let mut clipboard = match open() {
                Ok(clipboard) => clipboard,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            let mut count = clipboard.change_count();
            let _ = ready.send(Ok(()));
            let mut next_poll = Instant::now() + POLL_INTERVAL;

            loop {
                let now = Instant::now();
                if now >= next_poll {
                    observe(&mut clipboard, &mut count, &updates);
                    next_poll = now + POLL_INTERVAL;
                }
                match commands.recv_timeout(next_poll.saturating_duration_since(Instant::now())) {
                    Ok(write) => {
                        observe(&mut clipboard, &mut count, &updates);
                        let result = if updates.borrow().revision == write.revision {
                            clipboard.write(&write.content, count).map(|written_count| {
                                if let Some(written_count) = written_count {
                                    count = written_count;
                                    advance(&updates);
                                }
                                written_count.is_some()
                            })
                        } else {
                            Ok(false)
                        };
                        let _ = write.done.send(result);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        })?;
    Ok(sender)
}

fn observe(clipboard: &mut impl NativeClipboard, count: &mut u64, updates: &watch::Sender<Change>) {
    let current_count = clipboard.change_count();
    if current_count == *count {
        return;
    }
    *count = current_count;
    let revision = advance(updates);
    match clipboard.read() {
        Ok(Some(content)) if clipboard.change_count() == current_count => {
            publish(updates, revision, content);
        }
        Ok(_) => {}
        Err(error) => eprintln!("Could not read clipboard: {error}"),
    }
}
