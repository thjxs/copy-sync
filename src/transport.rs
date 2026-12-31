use std::{io, net::SocketAddr, sync::Arc, time::Duration};

use futures_util::{stream, StreamExt};
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    client::Resumption,
    crypto::{
        aws_lc_rs, verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms,
    },
    pki_types::{CertificateDer, ServerName, UnixTime},
    server::danger::{ClientCertVerified, ClientCertVerifier},
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, Error, ServerConfig,
    SignatureScheme,
};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{
    net::{TcpListener, TcpStream, ToSocketAddrs},
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};
use tokio_tungstenite::{accept_hdr_async_with_config, client_async_with_config, WebSocketStream};
use tungstenite::{
    client::IntoClientRequest,
    handshake::server::{Callback, ErrorResponse, Request, Response},
    http::{header::SEC_WEBSOCKET_PROTOCOL, HeaderMap, HeaderValue, StatusCode},
    protocol::WebSocketConfig,
};

use crate::{
    config::MAX_IMAGE_BYTES,
    identity::{public_key_fingerprint, Fingerprint, Identity},
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const FILE_TRANSFER_HEADER: &str = "x-copy-sync-file-transfer";
const FILE_TRANSFER_VERSION: &str = "1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Pair,
    Sync,
}

impl Mode {
    pub fn protocol(self) -> &'static str {
        match self {
            Self::Pair => "copy-sync.pair.v1",
            Self::Sync => "copy-sync.sync.v1",
        }
    }
}

pub type WebSocket = WebSocketStream<TlsStream<TcpStream>>;

pub struct Session {
    pub websocket: WebSocket,
    pub fingerprint: Fingerprint,
    pub supports_files: bool,
}

pub fn listen(port: u16) -> io::Result<TcpListener> {
    let address = SocketAddr::from(([0u16; 8], port));
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_only_v6(false)?;
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    socket.listen(16)?;
    TcpListener::from_std(socket.into())
}

pub fn acceptor(identity: &Identity, expected: Option<Fingerprint>) -> io::Result<TlsAcceptor> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let verifier = Arc::new(DeviceVerifier {
        expected,
        algorithms: provider.signature_verification_algorithms,
    });
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![identity.certificate.clone()],
            identity.private_key.clone_key(),
        )
        .map_err(io::Error::other)?;
    config.send_tls13_tickets = 0;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

pub fn connector(identity: &Identity, expected: Option<Fingerprint>) -> io::Result<TlsConnector> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let verifier = Arc::new(DeviceVerifier {
        expected,
        algorithms: provider.signature_verification_algorithms,
    });
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(
            vec![identity.certificate.clone()],
            identity.private_key.clone_key(),
        )
        .map_err(io::Error::other)?;
    config.resumption = Resumption::disabled();
    Ok(TlsConnector::from(Arc::new(config)))
}

pub async fn accept(acceptor: &TlsAcceptor, stream: TcpStream, mode: Mode) -> io::Result<Session> {
    timeout(HANDSHAKE_TIMEOUT, async {
        stream.set_nodelay(true)?;
        let tls: TlsStream<_> = acceptor.accept(stream).await?.into();
        let fingerprint = remote_fingerprint(&tls)?;
        let mut supports_files = false;
        let callback = SyncHandshake {
            mode,
            supports_files: &mut supports_files,
        };
        let websocket = accept_hdr_async_with_config(tls, callback, Some(websocket_config(mode)))
            .await
            .map_err(io::Error::other)?;
        Ok(Session {
            websocket,
            fingerprint,
            supports_files,
        })
    })
    .await?
}

pub async fn dial(
    connector: &TlsConnector,
    address: impl ToSocketAddrs,
    mode: Mode,
) -> io::Result<Session> {
    timeout(HANDSHAKE_TIMEOUT, async {
        let stream = TcpStream::connect(address).await?;
        stream.set_nodelay(true)?;
        let name = ServerName::try_from("copy-sync.local").map_err(io::Error::other)?;
        let tls: TlsStream<_> = connector.connect(name, stream).await?.into();
        let fingerprint = remote_fingerprint(&tls)?;
        let protocol = HeaderValue::from_static(mode.protocol());
        let mut request = "wss://copy-sync.local/"
            .into_client_request()
            .map_err(io::Error::other)?;
        request
            .headers_mut()
            .insert(SEC_WEBSOCKET_PROTOCOL, protocol.clone());
        if mode == Mode::Sync {
            request.headers_mut().insert(
                FILE_TRANSFER_HEADER,
                HeaderValue::from_static(FILE_TRANSFER_VERSION),
            );
        }
        let (websocket, response) =
            client_async_with_config(request, tls, Some(websocket_config(mode)))
                .await
                .map_err(io::Error::other)?;
        if response.headers().get(SEC_WEBSOCKET_PROTOCOL) != Some(&protocol) {
            return Err(io::Error::other(
                "the peer did not accept the copy-sync protocol",
            ));
        }
        Ok(Session {
            websocket,
            fingerprint,
            supports_files: mode == Mode::Sync && supports_file_transfer(response.headers()),
        })
    })
    .await?
}

fn supports_file_transfer(headers: &HeaderMap) -> bool {
    headers
        .get(FILE_TRANSFER_HEADER)
        .is_some_and(|version| version == FILE_TRANSFER_VERSION)
}

pub async fn dial_discovered(
    connector: &TlsConnector,
    addresses: impl IntoIterator<Item = SocketAddr>,
    mode: Mode,
) -> io::Result<Session> {
    let mut attempts = stream::iter(addresses)
        .map(|address| dial(connector, address, mode))
        .buffer_unordered(4);
    let mut last_error = io::Error::new(io::ErrorKind::NotFound, "peer has no discovered address");
    while let Some(attempt) = attempts.next().await {
        match attempt {
            Ok(session) => return Ok(session),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

fn websocket_config(mode: Mode) -> WebSocketConfig {
    let limit = match mode {
        Mode::Sync => MAX_IMAGE_BYTES,
        Mode::Pair => 2048,
    };
    WebSocketConfig {
        max_message_size: Some(limit),
        max_frame_size: Some(limit),
        accept_unmasked_frames: false,
        ..WebSocketConfig::default()
    }
}

fn remote_fingerprint(tls: &TlsStream<TcpStream>) -> io::Result<Fingerprint> {
    let certificate = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|certificates| certificates.first())
        .ok_or_else(|| io::Error::other("peer did not present a device certificate"))?;
    public_key_fingerprint(certificate.as_ref())
}

struct SyncHandshake<'a> {
    mode: Mode,
    supports_files: &'a mut bool,
}

impl Callback for SyncHandshake<'_> {
    fn on_request(
        self,
        request: &Request,
        mut response: Response,
    ) -> Result<Response, ErrorResponse> {
        let protocol = HeaderValue::from_static(self.mode.protocol());
        if request.headers().get(SEC_WEBSOCKET_PROTOCOL) != Some(&protocol) {
            let mut response = ErrorResponse::new(Some("Unsupported copy-sync protocol".into()));
            *response.status_mut() = StatusCode::BAD_REQUEST;
            return Err(response);
        }
        response
            .headers_mut()
            .insert(SEC_WEBSOCKET_PROTOCOL, protocol);
        *self.supports_files = self.mode == Mode::Sync && supports_file_transfer(request.headers());
        if *self.supports_files {
            response.headers_mut().insert(
                FILE_TRANSFER_HEADER,
                HeaderValue::from_static(FILE_TRANSFER_VERSION),
            );
        }
        Ok(response)
    }
}

#[derive(Debug)]
struct DeviceVerifier {
    expected: Option<Fingerprint>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl DeviceVerifier {
    fn verify_device(&self, certificate: &CertificateDer<'_>) -> Result<(), Error> {
        let fingerprint = public_key_fingerprint(certificate.as_ref())
            .map_err(|_| Error::InvalidCertificate(CertificateError::BadEncoding))?;
        if self
            .expected
            .is_some_and(|expected| fingerprint != expected)
        {
            return Err(Error::InvalidCertificate(CertificateError::UnknownIssuer));
        }
        Ok(())
    }
}

// Pair mode accepts the presented key for user verification. Both modes still
// verify TLS handshake signatures to prove possession of that key.
impl ServerCertVerifier for DeviceVerifier {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.verify_device(certificate)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, certificate, signature, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, certificate, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

impl ClientCertVerifier for DeviceVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        certificate: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        self.verify_device(certificate)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        ServerCertVerifier::verify_tls12_signature(self, message, certificate, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        ServerCertVerifier::verify_tls13_signature(self, message, certificate, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ServerCertVerifier::supported_verify_schemes(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::SinkExt;
    use rustls::pki_types::PrivateKeyDer;
    use tungstenite::{protocol::Role, Message};

    #[tokio::test]
    async fn pairing_limits_messages_to_two_kibibytes() {
        let (client, server) = tokio::io::duplex(8192);
        let mut sender = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut receiver = WebSocketStream::from_raw_socket(
            server,
            Role::Server,
            Some(websocket_config(Mode::Pair)),
        )
        .await;

        let message = Message::Text("a".repeat(2048));
        sender.send(message.clone()).await.unwrap();
        assert_eq!(receiver.next().await.unwrap().unwrap(), message);

        sender.send(Message::Text("a".repeat(2049))).await.unwrap();
        assert!(matches!(
            receiver.next().await,
            Some(Err(tungstenite::Error::Capacity(_)))
        ));
    }

    fn identity() -> Identity {
        let cert = rcgen::generate_simple_self_signed(vec!["copy-sync.local".into()]).unwrap();
        let certificate = cert.cert.der().clone();
        Identity {
            fingerprint: public_key_fingerprint(certificate.as_ref()).unwrap(),
            certificate,
            private_key: PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap(),
            name: String::new(),
        }
    }

    async fn handshake(
        acceptor: &TlsAcceptor,
        connector: &TlsConnector,
        client_mode: Mode,
    ) -> (io::Result<Session>, io::Result<Session>) {
        let listener = listen(0).unwrap();
        let address = SocketAddr::from(([127, 0, 0, 1], listener.local_addr().unwrap().port()));
        let server = async {
            let (stream, _) = listener.accept().await.unwrap();
            accept(acceptor, stream, Mode::Sync).await
        };
        tokio::join!(server, dial(connector, address, client_mode))
    }

    #[tokio::test]
    async fn sync_requires_the_stored_key_on_both_sides() {
        let server = identity();
        let client = identity();
        let stranger = identity();
        let acceptor = acceptor(&server, Some(client.fingerprint)).unwrap();
        let trusted = connector(&client, Some(server.fingerprint)).unwrap();
        let (accepted, connected) = handshake(&acceptor, &trusted, Mode::Sync).await;
        assert_eq!(accepted.unwrap().fingerprint, client.fingerprint);
        assert_eq!(connected.unwrap().fingerprint, server.fingerprint);

        let wrong_client = connector(&stranger, Some(server.fingerprint)).unwrap();
        let (accepted, connected) = handshake(&acceptor, &wrong_client, Mode::Sync).await;
        assert!(accepted.is_err() && connected.is_err());

        let wrong_server = connector(&client, Some(stranger.fingerprint)).unwrap();
        let (accepted, connected) = handshake(&acceptor, &wrong_server, Mode::Sync).await;
        assert!(accepted.is_err() && connected.is_err());
    }

    #[tokio::test]
    async fn pairing_messages_cannot_enter_a_sync_session() {
        let server = identity();
        let client = identity();
        let acceptor = acceptor(&server, Some(client.fingerprint)).unwrap();
        let connector = connector(&client, Some(server.fingerprint)).unwrap();
        let (accepted, connected) = handshake(&acceptor, &connector, Mode::Pair).await;
        assert!(accepted.is_err() && connected.is_err());
    }
}
