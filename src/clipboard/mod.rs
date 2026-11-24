use std::{io, sync::Arc};

use tokio::sync::{oneshot, watch};

use crate::protocol::ClipboardContent;

#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "linux")]
use wayland as platform;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows as platform;

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod polling;

#[derive(Clone, Default)]
pub struct Change {
    pub revision: u64,
    pub content: Option<Arc<ClipboardContent>>,
}

pub struct Clipboard {
    pub changes: watch::Receiver<Change>,
    commands: platform::Sender,
}

pub(super) struct Write {
    revision: u64,
    content: Arc<ClipboardContent>,
    done: oneshot::Sender<io::Result<bool>>,
}

impl Clipboard {
    pub async fn open() -> io::Result<Self> {
        let (updates, changes) = watch::channel(Change::default());
        let (ready, started) = oneshot::channel();
        let commands = platform::start(updates, ready)?;
        started.await.map_err(worker_stopped)??;
        Ok(Self { changes, commands })
    }

    pub async fn write_if_current(
        &self,
        content: Arc<ClipboardContent>,
        revision: u64,
    ) -> io::Result<bool> {
        let (done, result) = oneshot::channel();
        self.commands
            .send(Write {
                revision,
                content,
                done,
            })
            .map_err(worker_stopped)?;
        result.await.map_err(worker_stopped)?
    }
}

fn advance(updates: &watch::Sender<Change>) -> u64 {
    let mut revision = 0;
    updates.send_modify(|change| {
        revision = change.revision.wrapping_add(1);
        *change = Change {
            revision,
            content: None,
        };
    });
    revision
}

fn publish(updates: &watch::Sender<Change>, revision: u64, content: ClipboardContent) {
    updates.send_if_modified(|change| {
        if change.revision != revision {
            return false;
        }
        change.content = Some(Arc::new(content));
        true
    });
}

fn worker_stopped(_: impl std::fmt::Debug) -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "clipboard worker stopped")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_delayed_read_cannot_replace_a_newer_clipboard_change() {
        let (updates, changes) = watch::channel(Change::default());
        let first = advance(&updates);
        let second = advance(&updates);
        publish(&updates, second, ClipboardContent::Text("new".into()));
        publish(&updates, first, ClipboardContent::Text("old".into()));

        assert_eq!(changes.borrow().revision, second);
        assert_eq!(
            changes.borrow().content.as_deref(),
            Some(&ClipboardContent::Text("new".into()))
        );
    }
}
