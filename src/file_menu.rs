use std::{
    ffi::OsString,
    fs,
    io::{self, Write},
    os::{
        linux::net::SocketAddrExt,
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::PermissionsExt,
            net::{SocketAddr, UnixListener as StdListener, UnixStream as StdStream},
        },
    },
    path::PathBuf,
    time::Duration,
};

use rustix::process::geteuid;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{oneshot, watch},
    task::{spawn_blocking, JoinSet},
    time::timeout,
};

use crate::{
    file_transfer::{FileRequest, FileRequests},
    notify::notify,
};

const MAX_PATH_BYTES: u64 = 4096;
const LOCAL_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn serve(requests: watch::Receiver<Option<FileRequests>>) -> io::Result<()> {
    let listener = StdListener::bind_addr(&socket_address()?).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("could not listen for file requests: {error}"),
        )
    })?;
    listener.set_nonblocking(true)?;
    let listener = UnixListener::from_std(listener)?;
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            client = listener.accept(), if clients.len() < 16 => {
                let (client, _) = client?;
                clients.spawn(handle_client(client, requests.clone()));
            }
            _ = clients.join_next(), if !clients.is_empty() => {}
        }
    }
}

async fn handle_client(mut client: UnixStream, requests: watch::Receiver<Option<FileRequests>>) {
    if !matches!(client.peer_cred(), Ok(cred) if cred.uid() == geteuid().as_raw()) {
        return;
    }
    let result = submit(&mut client, requests).await;
    let mut response = Vec::new();
    match result {
        Ok(()) => response.push(0),
        Err(error) => {
            response.push(1);
            response.extend(error.to_string().as_bytes());
        }
    }
    let _ = timeout(LOCAL_TIMEOUT, client.write_all(&response)).await;
}

async fn submit(
    client: &mut UnixStream,
    requests: watch::Receiver<Option<FileRequests>>,
) -> io::Result<()> {
    let mut bytes = Vec::new();
    timeout(
        LOCAL_TIMEOUT,
        client.take(MAX_PATH_BYTES + 1).read_to_end(&mut bytes),
    )
    .await??;
    let path = PathBuf::from(OsString::from_vec(bytes));
    if !path.is_absolute() || path.as_os_str().len() as u64 > MAX_PATH_BYTES {
        return Err(io::Error::other("invalid local file path"));
    }
    let (response, result) = oneshot::channel();
    let requests = requests
        .borrow()
        .clone()
        .ok_or_else(|| io::Error::other("the paired device is disconnected"))?;
    requests
        .try_send(FileRequest { path, response })
        .map_err(|error| match error {
            tokio::sync::mpsc::error::TrySendError::Full(_) => {
                io::Error::other("another file is being sent")
            }
            tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                io::Error::other("the paired device is disconnected")
            }
        })?;
    result
        .await
        .map_err(|_| io::Error::other("disconnected during file transfer"))?
}

pub async fn send_file(path: PathBuf, show_notification: bool) -> io::Result<()> {
    let result = send_request(&path).await;
    match &result {
        Ok(()) => {
            println!("Sent {}", path.display());
            if show_notification {
                notify("File sent via copy-sync", &path.display().to_string());
            }
        }
        Err(error) if show_notification => {
            notify("copy-sync could not send the file", &error.to_string())
        }
        Err(_) => {}
    }
    result
}

async fn send_request(path: &std::path::Path) -> io::Result<()> {
    let path = std::path::absolute(path)?;
    let address = socket_address()?;
    let stream = spawn_blocking(move || {
        let stream = StdStream::connect_addr(&address)?;
        stream.set_nonblocking(true)?;
        Ok::<_, io::Error>(stream)
    })
    .await?
    .map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("could not reach copy-sync: {error}. Run copy-sync start first"),
        )
    })?;
    let mut stream = UnixStream::from_std(stream)?;
    if stream.peer_cred()?.uid() != geteuid().as_raw() {
        return Err(io::Error::other(
            "the local copy-sync service belongs to a different user",
        ));
    }
    timeout(LOCAL_TIMEOUT, async {
        stream.write_all(path.as_os_str().as_bytes()).await?;
        stream.shutdown().await
    })
    .await??;
    let mut response = Vec::new();
    stream.take(16 * 1024).read_to_end(&mut response).await?;
    match response.split_first() {
        Some((0, [])) => Ok(()),
        Some((1, detail)) => Err(io::Error::other(
            String::from_utf8_lossy(detail).into_owned(),
        )),
        _ => Err(io::Error::other(
            "copy-sync stopped before confirming the transfer",
        )),
    }
}

fn socket_address() -> io::Result<SocketAddr> {
    let config = dirs::config_dir()
        .ok_or_else(|| io::Error::other("could not determine the configuration directory"))?;
    let hash = Sha256::digest(config.as_os_str().as_bytes());
    let name = format!(
        "copy-sync-files-{}-{}",
        geteuid().as_raw(),
        hex::encode(hash)
    );
    SocketAddr::from_abstract_name(name)
}

pub fn install() -> io::Result<()> {
    let directory = dirs::data_dir()
        .ok_or_else(|| io::Error::other("could not determine the user data directory"))?
        .join("kio/servicemenus");
    fs::create_dir_all(&directory)?;
    let executable = std::env::current_exe()?;
    let executable = executable
        .to_str()
        .ok_or_else(|| io::Error::other("the copy-sync executable path is not UTF-8"))?;
    let mut command = String::from("\"");
    for character in executable.chars() {
        match character {
            '%' => command.push('%'),
            '"' | '`' | '$' | '\\' => command.push('\\'),
            _ => {}
        }
        command.push(character);
    }
    command.push('"');
    let desktop_value = command
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    let desktop_entry = include_str!("../assets/copy-sync-send-file.desktop").replacen(
        "@COPY_SYNC@",
        &desktop_value,
        1,
    );
    let path = directory.join("copy-sync-send-file.desktop");
    let mut file = tempfile::NamedTempFile::new_in(&directory)?;
    file.write_all(desktop_entry.as_bytes())?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o700))?;
    file.persist(&path)?;
    println!("Installed Dolphin service menu at {}", path.display());
    Ok(())
}
