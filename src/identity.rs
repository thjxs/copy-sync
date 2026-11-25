use std::{fs, io, path::PathBuf};

use rcgen::generate_simple_self_signed;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use x509_parser::parse_x509_certificate;

pub type Fingerprint = [u8; 32];

#[derive(Serialize, Deserialize)]
struct IdentityFile {
    certificate: String,
    private_key: String,
}

pub struct Identity {
    pub certificate: CertificateDer<'static>,
    pub private_key: PrivateKeyDer<'static>,
    pub fingerprint: Fingerprint,
    pub name: String,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Dialer,
    Listener,
}

#[derive(Deserialize, Serialize)]
pub struct Peer {
    pub fingerprint: Fingerprint,
    pub name: String,
    pub role: Role,
}

pub struct Device {
    pub identity: Identity,
    pub peer: Option<Peer>,
    directory: PathBuf,
}

impl Device {
    pub fn open() -> io::Result<Self> {
        let directory = dirs::config_dir()
            .ok_or_else(|| io::Error::other("could not determine the configuration directory"))?
            .join("copy-sync");
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&directory)?;

        let path = directory.join("identity.json");
        let file = match read_optional(&path)? {
            Some(file) => file,
            None => {
                let generated = generate_simple_self_signed(vec!["copy-sync.local".into()])
                    .map_err(io::Error::other)?;
                let file = IdentityFile {
                    certificate: hex::encode(generated.cert.der()),
                    private_key: hex::encode(generated.signing_key.serialize_der()),
                };
                let temporary = write_temporary(&directory, &file)?;
                match temporary.persist_noclobber(&path) {
                    Ok(_) => file,
                    Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                        read_required(&path)?
                    }
                    Err(error) => return Err(error.error),
                }
            }
        };

        let certificate =
            CertificateDer::from(hex::decode(file.certificate).map_err(io::Error::other)?);
        let private_key =
            PrivateKeyDer::try_from(hex::decode(file.private_key).map_err(io::Error::other)?)
                .map_err(io::Error::other)?;
        let fingerprint = public_key_fingerprint(certificate.as_ref())?;
        let name = crate::discovery::device_name(&hostname::get()?.to_string_lossy());
        let peer = read_optional(&directory.join("peer.json"))?;

        Ok(Self {
            identity: Identity {
                certificate,
                private_key,
                fingerprint,
                name,
            },
            peer,
            directory,
        })
    }

    pub fn remember(&self, peer: &Peer) -> io::Result<()> {
        write_temporary(&self.directory, peer)?
            .persist(self.directory.join("peer.json"))
            .map_err(|error| error.error)?;
        Ok(())
    }
}

pub fn public_key_fingerprint(certificate: &[u8]) -> io::Result<Fingerprint> {
    let (trailing, certificate) = parse_x509_certificate(certificate)
        .map_err(|_| io::Error::other("invalid device certificate"))?;
    if !trailing.is_empty() {
        return Err(io::Error::other(
            "invalid trailing data in device certificate",
        ));
    }
    Ok(Sha256::digest(certificate.public_key().raw).into())
}

fn read_optional<T: DeserializeOwned>(path: &std::path::Path) -> io::Result<Option<T>> {
    match read_required(path) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_required<T: DeserializeOwned>(path: &std::path::Path) -> io::Result<T> {
    let file = fs::File::open(path)?;
    serde_json::from_reader(file).map_err(io::Error::other)
}

fn write_temporary(
    directory: &std::path::Path,
    value: &impl Serialize,
) -> io::Result<tempfile::NamedTempFile> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(file.as_file_mut(), value)?;
    file.as_file().sync_all()?;
    Ok(file)
}
