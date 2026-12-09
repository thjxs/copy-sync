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
            let mut pending_revision = None;
            let _ = ready.send(Ok(()));
            let mut next_poll = Instant::now() + POLL_INTERVAL;

            loop {
                let now = Instant::now();
                if now >= next_poll {
                    observe(&mut clipboard, &mut count, &mut pending_revision, &updates);
                    next_poll = now + POLL_INTERVAL;
                }
                match commands.recv_timeout(next_poll.saturating_duration_since(Instant::now())) {
                    Ok(write) => {
                        observe(&mut clipboard, &mut count, &mut pending_revision, &updates);
                        let result = if pending_revision.is_none()
                            && updates.borrow().revision == write.revision
                        {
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

fn observe(
    clipboard: &mut impl NativeClipboard,
    count: &mut u64,
    pending_revision: &mut Option<u64>,
    updates: &watch::Sender<Change>,
) {
    let current_count = clipboard.change_count();
    if current_count != *count {
        *count = current_count;
        *pending_revision = Some(advance(updates));
    }
    let Some(revision) = pending_revision.take() else {
        return;
    };
    match clipboard.read() {
        Ok(Some(content)) if clipboard.change_count() == current_count => {
            publish(updates, revision, content);
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            *pending_revision = Some(revision);
        }
        Err(error) => eprintln!("Could not read clipboard: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BusyClipboard {
        busy: bool,
    }

    impl NativeClipboard for BusyClipboard {
        fn change_count(&self) -> u64 {
            1
        }

        fn read(&mut self) -> io::Result<Option<ClipboardContent>> {
            if self.busy {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            Ok(Some(ClipboardContent::Text("copied".into())))
        }

        fn write(&mut self, _: &ClipboardContent, _: u64) -> io::Result<Option<u64>> {
            unreachable!()
        }
    }

    #[test]
    fn a_busy_clipboard_is_read_again_without_a_new_change_count() {
        let (updates, changes) = watch::channel(Change::default());
        let mut clipboard = BusyClipboard { busy: true };
        let mut count = 0;
        let mut pending_revision = None;

        observe(&mut clipboard, &mut count, &mut pending_revision, &updates);
        let revision = changes.borrow().revision;
        assert_eq!(pending_revision, Some(revision));
        assert!(changes.borrow().content.is_none());

        clipboard.busy = false;
        observe(&mut clipboard, &mut count, &mut pending_revision, &updates);
        assert!(pending_revision.is_none());
        assert_eq!(changes.borrow().revision, revision);
        assert_eq!(
            changes.borrow().content.as_deref(),
            Some(&ClipboardContent::Text("copied".into()))
        );
    }
}
