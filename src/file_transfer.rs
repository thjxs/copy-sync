use std::{
    future::pending,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use tempfile::{NamedTempFile, TempPath};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, oneshot},
    task::spawn_blocking,
    time::Instant,
};
use tungstenite::Message;

use crate::notify::notify;

const PREFIX: &[u8] = b"copy-sync.file\0";
const START: u8 = 0;
const DATA: u8 = 1;
const FINISH: u8 = 2;
const CANCEL: u8 = 3;
const SAVED: u8 = 4;
const FAILED: u8 = 5;
const CHUNK_BYTES: usize = 256 * 1024;
const MAX_NAME_BYTES: usize = 1024;
const RECEIPT_TIMEOUT: Duration = Duration::from_secs(35);

pub type FileRequests = mpsc::Sender<FileRequest>;

pub struct FileRequest {
    pub path: PathBuf,
    pub response: oneshot::Sender<io::Result<()>>,
}

enum Outgoing {
    Sending {
        file: File,
        response: oneshot::Sender<io::Result<()>>,
    },
    AwaitingReceipt {
        response: oneshot::Sender<io::Result<()>>,
        since: Instant,
    },
}

#[derive(Default)]
pub struct Transfers {
    outgoing: Option<Outgoing>,
    incoming: Option<io::Result<Download>>,
    read_buffer: Vec<u8>,
}

impl Transfers {
    pub async fn begin(&mut self, request: FileRequest) -> Option<Message> {
        let FileRequest { path, response } = request;
        let prepared = if self.outgoing.is_some() {
            Err(io::Error::other("another file is being sent"))
        } else {
            open_file(&path).await
        };
        match prepared {
            Ok((file, name)) => {
                self.outgoing = Some(Outgoing::Sending { file, response });
                self.read_buffer.resize(CHUNK_BYTES, 0);
                Some(frame(START, name.as_bytes()))
            }
            Err(error) => {
                let _ = response.send(Err(error));
                None
            }
        }
    }

    pub async fn read_chunk(&mut self) -> io::Result<usize> {
        match &mut self.outgoing {
            Some(Outgoing::Sending { file, .. }) => file.read(&mut self.read_buffer).await,
            _ => pending().await,
        }
    }

    pub fn outgoing_frame(&mut self, read: io::Result<usize>) -> Message {
        if let Ok(count @ 1..) = read {
            return frame(DATA, &self.read_buffer[..count]);
        }
        let Some(Outgoing::Sending { response, .. }) = self.outgoing.take() else {
            unreachable!("only an active file transfer reads chunks");
        };
        match read {
            Ok(_) => {
                self.outgoing = Some(Outgoing::AwaitingReceipt {
                    response,
                    since: Instant::now(),
                });
                frame(FINISH, &[])
            }
            Err(error) => {
                let _ = response.send(Err(error));
                frame(CANCEL, &[])
            }
        }
    }

    pub fn receipt_expired(&self) -> bool {
        matches!(&self.outgoing, Some(Outgoing::AwaitingReceipt { since, .. })
            if since.elapsed() >= RECEIPT_TIMEOUT)
    }

    pub fn is_file_message(bytes: &[u8]) -> bool {
        bytes.starts_with(PREFIX)
    }

    pub async fn receive(&mut self, bytes: &[u8]) -> io::Result<Option<Message>> {
        let (kind, payload) = bytes[PREFIX.len()..]
            .split_first()
            .ok_or_else(|| io::Error::other("missing file message type"))?;
        match (*kind, payload) {
            (START, name) if self.incoming.is_none() && name.len() <= MAX_NAME_BYTES => {
                self.incoming = Some(Download::open(name).await);
            }
            (DATA, data) if !data.is_empty() && data.len() <= CHUNK_BYTES => {
                match self.incoming.as_mut() {
                    Some(Ok(download)) => {
                        if let Err(error) = download.file.write_all(data).await {
                            self.incoming = Some(Err(error));
                        }
                    }
                    Some(Err(_)) => {}
                    None => return Err(io::Error::other("received file data before its name")),
                }
            }
            (FINISH, []) => {
                let incoming = self
                    .incoming
                    .take()
                    .ok_or_else(|| io::Error::other("received an unexpected end of file"))?;
                let saved = match incoming {
                    Ok(download) => download.save().await,
                    Err(error) => Err(error),
                };
                return Ok(Some(match saved {
                    Ok(path) => {
                        println!("Received file: {}", path.display());
                        spawn_blocking(move || {
                            notify("Received file from copy-sync", &path.display().to_string())
                        });
                        frame(SAVED, &[])
                    }
                    Err(error) => {
                        eprintln!("Could not save incoming file: {error}");
                        frame(FAILED, b"the paired device could not save the file")
                    }
                }));
            }
            (CANCEL, []) if self.incoming.is_some() => {
                self.incoming = None;
            }
            (SAVED, []) | (FAILED, _) if payload.len() <= 1024 => {
                let Some(Outgoing::AwaitingReceipt { response, .. }) = self.outgoing.take() else {
                    return Err(io::Error::other("received an unexpected file receipt"));
                };
                let result = if *kind == SAVED {
                    Ok(())
                } else {
                    Err(io::Error::other(
                        String::from_utf8_lossy(payload).into_owned(),
                    ))
                };
                let _ = response.send(result);
            }
            _ => return Err(io::Error::other("invalid file message")),
        }
        Ok(None)
    }
}

fn frame(kind: u8, payload: &[u8]) -> Message {
    let mut bytes = Vec::with_capacity(PREFIX.len() + 1 + payload.len());
    bytes.extend_from_slice(PREFIX);
    bytes.push(kind);
    bytes.extend_from_slice(payload);
    Message::Binary(bytes)
}

async fn open_file(path: &Path) -> io::Result<(File, String)> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("select a regular file to send"))?
        .to_string_lossy()
        .into_owned();
    if name.len() > MAX_NAME_BYTES || !tokio::fs::metadata(path).await?.is_file() {
        return Err(io::Error::other("select a regular file to send"));
    }
    Ok((File::open(path).await?, name))
}

struct Download {
    file: File,
    temporary: TempPath,
    directory: PathBuf,
    name: String,
}

impl Download {
    async fn open(name: &[u8]) -> io::Result<Self> {
        let name = std::str::from_utf8(name).map_err(io::Error::other)?;
        if !valid_file_name(name) {
            return Err(io::Error::other("invalid incoming file name"));
        }
        let directory = dirs::download_dir()
            .or_else(|| dirs::home_dir().map(|home| home.join("Downloads")))
            .ok_or_else(|| io::Error::other("could not determine the downloads directory"))?;
        tokio::fs::create_dir_all(&directory).await?;
        let (file, temporary) = NamedTempFile::new_in(&directory)?.into_parts();
        Ok(Self {
            file: File::from_std(file),
            temporary,
            directory,
            name: name.into(),
        })
    }

    async fn save(self) -> io::Result<PathBuf> {
        let Self {
            mut file,
            mut temporary,
            directory,
            name,
        } = self;
        file.flush().await?;
        file.sync_all().await?;
        drop(file);
        spawn_blocking(move || {
            for index in 0..1000 {
                let path = if index == 0 {
                    directory.join(&name)
                } else {
                    // Reserve space for the numeric prefix on filesystems with 255-byte names.
                    let end = name
                        .char_indices()
                        .find(|(offset, character)| offset + character.len_utf8() > 248)
                        .map_or(name.len(), |(offset, _)| offset);
                    directory.join(format!("{index} - {}", &name[..end]))
                };
                match temporary.persist_noclobber(&path) {
                    Ok(()) => return Ok(path),
                    Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                        temporary = error.path;
                    }
                    Err(error) => return Err(error.error),
                }
            }
            Err(io::Error::other("too many files with the same name"))
        })
        .await?
    }
}

fn valid_file_name(name: &str) -> bool {
    if name.contains('\0')
        || Path::new(name).file_name().and_then(|name| name.to_str()) != Some(name)
    {
        return false;
    }
    #[cfg(windows)]
    if name.contains([':', '<', '>', '"', '|', '?', '*'])
        || name.ends_with(['.', ' '])
        || name.chars().any(char::is_control)
    {
        return false;
    }
    true
}
