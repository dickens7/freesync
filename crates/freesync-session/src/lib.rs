use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use freesync_identity::{
    DeviceIdentity, TrustStore, TrustedDevice, device_id_for_public_key, is_valid_public_key,
};
use getrandom::fill;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, DigitallySignedStruct, Error as TlsError, ServerConfig, SignatureScheme,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};

pub const SESSION_PROTOCOL_VERSION: u32 = 5;
pub const MAX_HANDSHAKE_BYTES: usize = 16 * 1024;
pub const MAX_FRAME_PAYLOAD: usize = 8 * 1024 * 1024;
const SESSION_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const ED25519_OID: &str = "1.3.101.112";
// File/2 is an optional v5 encoding for chunks only. The enclosing
// frame provides the length: UUID bytes, big-endian u64 offset, raw data.
pub const BINARY_FILE_CHUNK: u8 = 2;
pub const FILE_CHUNK_BYTES: usize = 64 * 1024;
const CHUNK_HEADER_LENGTH: usize = 16 + 8;
const FRAME_MAGIC: [u8; 4] = *b"FSYN";
const FRAME_HEADER_LENGTH: usize = 20;
const SESSION_DOMAIN: &[u8] = b"FreeSync authenticated session v5";

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("session IO failed: {0}")]
    Io(#[from] io::Error),
    #[error("TLS setup failed: {0}")]
    Tls(#[from] TlsError),
    #[error("TLS certificate generation failed: {0}")]
    Certificate(#[from] rcgen::Error),
    #[error("session protocol failed: {0}")]
    Protocol(String),
    #[error("session identity verification failed")]
    IdentityVerification,
    #[error("trust store failed: {0}")]
    Identity(#[from] freesync_identity::IdentityError),
    #[error("random source failed: {0}")]
    Random(#[from] getrandom::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Channel {
    Control = 1,
    Input = 2,
    Clipboard = 3,
    File = 4,
    Heartbeat = 5,
}

impl TryFrom<u8> for Channel {
    type Error = SessionError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Control),
            2 => Ok(Self::Input),
            3 => Ok(Self::Clipboard),
            4 => Ok(Self::File),
            5 => Ok(Self::Heartbeat),
            _ => Err(SessionError::Protocol(format!("unknown channel {value}"))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFrame {
    pub channel: Channel,
    pub message_type: u8,
    pub sequence: u64,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPeer {
    pub session_id: String,
    pub device_id: String,
    pub device_name: String,
    pub public_key: [u8; 32],
    pub binary_file_chunks: bool,
    pub supports_scroll: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
enum SessionMessage {
    Hello {
        protocol_version: u32,
        session_id: String,
        device_id: String,
        device_name: String,
        public_key: [u8; 32],
        client_nonce: [u8; 32],
        #[serde(default)]
        binary_file_chunks: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        supports_scroll: bool,
    },
    Challenge {
        protocol_version: u32,
        session_id: String,
        device_id: String,
        device_name: String,
        public_key: [u8; 32],
        server_nonce: [u8; 32],
        #[serde(default)]
        binary_file_chunks: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        supports_scroll: bool,
        signature: Vec<u8>,
    },
    Confirm {
        session_id: String,
        signature: Vec<u8>,
    },
    Ready {
        session_id: String,
        signature: Vec<u8>,
    },
    Error {
        reason: String,
    },
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionTranscript {
    protocol_version: u32,
    binary_file_chunks: bool,
    supports_scroll: bool,
    session_id: String,
    initiator_device_id: String,
    responder_device_id: String,
    initiator_public_key: [u8; 32],
    responder_public_key: [u8; 32],
    client_nonce: [u8; 32],
    server_nonce: [u8; 32],
}

impl SessionTranscript {
    fn signing_payload(&self, step: &[u8]) -> Vec<u8> {
        let mut payload = SESSION_DOMAIN.to_vec();
        payload.push(0);
        payload.extend_from_slice(step);
        payload.push(0);
        payload.extend_from_slice(&self.protocol_version.to_be_bytes());
        payload.push(u8::from(self.binary_file_chunks));
        payload.extend_from_slice(&(self.session_id.len() as u32).to_be_bytes());
        payload.extend_from_slice(self.session_id.as_bytes());
        payload.extend_from_slice(&(self.initiator_device_id.len() as u32).to_be_bytes());
        payload.extend_from_slice(self.initiator_device_id.as_bytes());
        payload.extend_from_slice(&(self.responder_device_id.len() as u32).to_be_bytes());
        payload.extend_from_slice(self.responder_device_id.as_bytes());
        payload.extend_from_slice(&self.initiator_public_key);
        payload.extend_from_slice(&self.responder_public_key);
        payload.extend_from_slice(&self.client_nonce);
        payload.extend_from_slice(&self.server_nonce);
        // Keep the exact v5 transcript when either endpoint lacks scrolling.
        // An enabled extension is included in every handshake proof.
        if self.supports_scroll {
            payload.extend_from_slice(b"\0scroll-v1");
        }
        payload
    }
}

pub struct Session {
    peer: SessionPeer,
    reader: SessionReader,
    writer: SessionWriter,
}

/// Independently progress reads when the peer applies write backpressure.
/// The sequence and partial-frame state stay with the corresponding half.
pub struct SessionReader {
    stream: tokio::io::ReadHalf<TlsStream<TcpStream>>,
    last_received_sequence: u64,
    receiving: FrameReader,
}

pub struct SessionWriter {
    stream: tokio::io::WriteHalf<TlsStream<TcpStream>>,
    next_sequence: u64,
}

impl Session {
    fn new(stream: TlsStream<TcpStream>, peer: SessionPeer) -> Self {
        let (read, write) = tokio::io::split(stream);
        Self {
            peer,
            reader: SessionReader {
                stream: read,
                last_received_sequence: 0,
                receiving: FrameReader::default(),
            },
            writer: SessionWriter {
                stream: write,
                next_sequence: 0,
            },
        }
    }

    pub fn peer(&self) -> &SessionPeer {
        &self.peer
    }

    pub fn into_split(self) -> (SessionPeer, SessionReader, SessionWriter) {
        (self.peer, self.reader, self.writer)
    }

    pub async fn send(
        &mut self,
        channel: Channel,
        message_type: u8,
        payload: &[u8],
    ) -> Result<u64, SessionError> {
        self.writer.send(channel, message_type, payload).await
    }
    pub async fn receive(&mut self) -> Result<SessionFrame, SessionError> {
        self.reader.receive().await
    }

    pub async fn close(mut self) -> Result<(), SessionError> {
        self.writer.stream.shutdown().await?;
        Ok(())
    }
}

impl SessionWriter {
    pub async fn send(
        &mut self,
        channel: Channel,
        message_type: u8,
        payload: &[u8],
    ) -> Result<u64, SessionError> {
        if payload.len() > MAX_FRAME_PAYLOAD {
            return Err(SessionError::Protocol(
                "frame payload is too large".to_owned(),
            ));
        }
        self.next_sequence = self
            .next_sequence
            .checked_add(1)
            .ok_or_else(|| SessionError::Protocol("frame sequence exhausted".to_owned()))?;
        let sequence = self.next_sequence;
        write_frame(&mut self.stream, channel, message_type, sequence, payload).await?;
        Ok(sequence)
    }
}

impl SessionReader {
    pub async fn receive(&mut self) -> Result<SessionFrame, SessionError> {
        let frame = self.receiving.read(&mut self.stream).await?;
        if frame.sequence <= self.last_received_sequence {
            return Err(SessionError::Protocol(
                "non-increasing frame sequence".to_owned(),
            ));
        }
        self.last_received_sequence = frame.sequence;
        Ok(frame)
    }
}

pub fn build_server_config(identity: &DeviceIdentity) -> Result<Arc<ServerConfig>, SessionError> {
    Ok(Arc::new(server_config(identity)?))
}

pub async fn accept(
    stream: TcpStream,
    identity: &DeviceIdentity,
    device_name: &str,
    trust_store: &TrustStore,
) -> Result<Session, SessionError> {
    let config = build_server_config(identity)?;
    accept_with_config(stream, identity, device_name, trust_store, config).await
}

pub async fn accept_with_config(
    stream: TcpStream,
    identity: &DeviceIdentity,
    device_name: &str,
    trust_store: &TrustStore,
    config: Arc<ServerConfig>,
) -> Result<Session, SessionError> {
    timeout(
        SESSION_HANDSHAKE_TIMEOUT,
        accept_inner(stream, identity, device_name, trust_store, config, true),
    )
    .await
    .map_err(|_| SessionError::Protocol("session accept handshake timed out".to_owned()))?
}

async fn accept_inner(
    stream: TcpStream,
    identity: &DeviceIdentity,
    device_name: &str,
    trust_store: &TrustStore,
    config: Arc<ServerConfig>,
    local_scroll_support: bool,
) -> Result<Session, SessionError> {
    stream.set_nodelay(true)?;
    let acceptor = TlsAcceptor::from(config);
    let mut stream = acceptor.accept(stream).await?;
    let hello = read_message(&mut stream).await?;
    let (
        session_id,
        peer_device_id,
        peer_device_name,
        peer_public_key,
        client_nonce,
        binary_file_chunks,
        supports_scroll,
    ) = match hello {
        SessionMessage::Hello {
            protocol_version,
            session_id,
            device_id,
            device_name,
            public_key,
            client_nonce,
            binary_file_chunks,
            supports_scroll,
        } if protocol_version == SESSION_PROTOCOL_VERSION
            && !session_id.trim().is_empty()
            && session_id.len() <= 128
            && is_valid_public_key(&public_key)
            && device_id_for_public_key(&public_key) == device_id
            && trust_store.is_trusted(&device_id, &public_key)? =>
        {
            (
                session_id,
                device_id,
                device_name,
                public_key,
                client_nonce,
                binary_file_chunks,
                supports_scroll,
            )
        }
        SessionMessage::Hello { .. } => {
            write_message(
                &mut stream,
                &SessionMessage::Error {
                    reason: "untrusted or invalid session identity".to_owned(),
                },
            )
            .await?;
            return Err(SessionError::IdentityVerification);
        }
        _ => {
            write_message(
                &mut stream,
                &SessionMessage::Error {
                    reason: "expected session hello".to_owned(),
                },
            )
            .await?;
            return Err(SessionError::Protocol("expected session hello".to_owned()));
        }
    };

    let supports_scroll = supports_scroll && local_scroll_support;
    let mut server_nonce = [0_u8; 32];
    fill(&mut server_nonce)?;
    let transcript = SessionTranscript {
        protocol_version: SESSION_PROTOCOL_VERSION,
        binary_file_chunks,
        supports_scroll,
        session_id: session_id.clone(),
        initiator_device_id: peer_device_id.clone(),
        responder_device_id: identity.device_id(),
        initiator_public_key: peer_public_key,
        responder_public_key: identity.public_key(),
        client_nonce,
        server_nonce,
    };
    write_message(
        &mut stream,
        &SessionMessage::Challenge {
            protocol_version: SESSION_PROTOCOL_VERSION,
            session_id: session_id.clone(),
            device_id: identity.device_id(),
            device_name: device_name.to_owned(),
            public_key: identity.public_key(),
            server_nonce,
            binary_file_chunks,
            supports_scroll,
            signature: identity
                .sign(&transcript.signing_payload(b"challenge"))
                .to_vec(),
        },
    )
    .await?;

    match read_message(&mut stream).await? {
        SessionMessage::Confirm {
            session_id: received_session,
            signature,
        } if received_session == session_id
            && verify_signature(
                &peer_public_key,
                &transcript.signing_payload(b"confirm"),
                &signature,
            )
            && trust_store.is_trusted(&peer_device_id, &peer_public_key)? =>
        {
            write_message(
                &mut stream,
                &SessionMessage::Ready {
                    session_id: session_id.clone(),
                    signature: identity
                        .sign(&transcript.signing_payload(b"ready"))
                        .to_vec(),
                },
            )
            .await?;
        }
        _ => {
            write_message(
                &mut stream,
                &SessionMessage::Error {
                    reason: "session confirmation failed".to_owned(),
                },
            )
            .await?;
            return Err(SessionError::IdentityVerification);
        }
    }

    Ok(Session::new(
        TlsStream::Server(stream),
        SessionPeer {
            session_id,
            device_id: peer_device_id,
            device_name: peer_device_name,
            public_key: peer_public_key,
            binary_file_chunks,
            supports_scroll,
        },
    ))
}

pub async fn connect(
    address: SocketAddr,
    identity: &DeviceIdentity,
    device_name: &str,
    expected_peer: &TrustedDevice,
    trust_store: &TrustStore,
) -> Result<Session, SessionError> {
    timeout(
        SESSION_HANDSHAKE_TIMEOUT,
        connect_inner(
            address,
            identity,
            device_name,
            expected_peer,
            trust_store,
            true,
        ),
    )
    .await
    .map_err(|_| SessionError::Protocol("session connect handshake timed out".to_owned()))?
}

async fn connect_inner(
    address: SocketAddr,
    identity: &DeviceIdentity,
    device_name: &str,
    expected_peer: &TrustedDevice,
    trust_store: &TrustStore,
    supports_scroll: bool,
) -> Result<Session, SessionError> {
    if !is_valid_public_key(&expected_peer.public_key)
        || !trust_store.is_trusted(&expected_peer.device_id, &expected_peer.public_key)?
    {
        return Err(SessionError::IdentityVerification);
    }
    let stream = TcpStream::connect(address).await?;
    stream.set_nodelay(true)?;
    let connector = TlsConnector::from(Arc::new(client_config(&expected_peer.public_key)?));
    let server_name = ServerName::try_from("freesync.local")
        .map_err(|_| SessionError::Protocol("invalid TLS server name".to_owned()))?;
    let mut stream = connector.connect(server_name, stream).await?;
    let session_id = uuid::Uuid::new_v4().to_string();
    let mut client_nonce = [0_u8; 32];
    fill(&mut client_nonce)?;
    write_message(
        &mut stream,
        &SessionMessage::Hello {
            protocol_version: SESSION_PROTOCOL_VERSION,
            session_id: session_id.clone(),
            device_id: identity.device_id(),
            device_name: device_name.to_owned(),
            public_key: identity.public_key(),
            client_nonce,
            binary_file_chunks: true,
            supports_scroll,
        },
    )
    .await?;

    let (peer_device_name, peer_public_key, transcript, binary_file_chunks, negotiated_scroll) =
        match read_message(&mut stream).await? {
            SessionMessage::Challenge {
                protocol_version,
                session_id: received_session,
                device_id,
                device_name: peer_device_name,
                public_key,
                server_nonce,
                binary_file_chunks,
                supports_scroll: peer_scroll,
                signature,
            } if protocol_version == SESSION_PROTOCOL_VERSION
                && received_session == session_id
                && device_id == expected_peer.device_id
                && public_key == expected_peer.public_key
                && (!peer_scroll || supports_scroll) =>
            {
                let transcript = SessionTranscript {
                    protocol_version,
                    binary_file_chunks,
                    supports_scroll: peer_scroll,
                    session_id: session_id.clone(),
                    initiator_device_id: identity.device_id(),
                    responder_device_id: device_id,
                    initiator_public_key: identity.public_key(),
                    responder_public_key: public_key,
                    client_nonce,
                    server_nonce,
                };
                if !verify_signature(
                    &public_key,
                    &transcript.signing_payload(b"challenge"),
                    &signature,
                ) {
                    return Err(SessionError::IdentityVerification);
                }
                (
                    peer_device_name,
                    public_key,
                    transcript,
                    binary_file_chunks,
                    peer_scroll,
                )
            }
            SessionMessage::Error { reason } => return Err(SessionError::Protocol(reason)),
            _ => return Err(SessionError::IdentityVerification),
        };
    write_message(
        &mut stream,
        &SessionMessage::Confirm {
            session_id: session_id.clone(),
            signature: identity
                .sign(&transcript.signing_payload(b"confirm"))
                .to_vec(),
        },
    )
    .await?;
    match read_message(&mut stream).await? {
        SessionMessage::Ready {
            session_id: received_session,
            signature,
        } if received_session == session_id
            && verify_signature(
                &peer_public_key,
                &transcript.signing_payload(b"ready"),
                &signature,
            ) => {}
        SessionMessage::Error { reason } => return Err(SessionError::Protocol(reason)),
        _ => return Err(SessionError::IdentityVerification),
    }

    Ok(Session::new(
        TlsStream::Client(stream),
        SessionPeer {
            session_id,
            device_id: expected_peer.device_id.clone(),
            device_name: peer_device_name,
            public_key: peer_public_key,
            binary_file_chunks,
            supports_scroll: negotiated_scroll,
        },
    ))
}

fn validate_chunk_length(length: usize) -> Result<(), SessionError> {
    if !(CHUNK_HEADER_LENGTH + 1..=CHUNK_HEADER_LENGTH + FILE_CHUNK_BYTES).contains(&length) {
        return Err(SessionError::Protocol(
            "invalid binary file chunk length".into(),
        ));
    }
    Ok(())
}

fn validate_chunk_offset(offset: u64, length: usize) -> Result<(), SessionError> {
    if offset.checked_add(length as u64).is_none() {
        return Err(SessionError::Protocol(
            "binary file chunk offset overflow".into(),
        ));
    }
    Ok(())
}

pub fn encode_file_chunk(
    buffer: &mut Vec<u8>,
    transfer_id: &str,
    offset: u64,
    data: &[u8],
) -> Result<(), SessionError> {
    validate_chunk_length(CHUNK_HEADER_LENGTH + data.len())?;
    validate_chunk_offset(offset, data.len())?;
    let uuid = uuid::Uuid::try_parse(transfer_id)
        .map_err(|_| SessionError::Protocol("invalid transfer UUID".into()))?;
    buffer.clear();
    buffer.extend_from_slice(uuid.as_bytes());
    buffer.extend_from_slice(&offset.to_be_bytes());
    buffer.extend_from_slice(data);
    Ok(())
}

pub fn decode_file_chunk(mut payload: Vec<u8>) -> Result<(String, u64, Vec<u8>), SessionError> {
    validate_chunk_length(payload.len())?;
    let id = uuid::Uuid::from_bytes(payload[..16].try_into().expect("validated UUID length"));
    let offset = u64::from_be_bytes(
        payload[16..CHUNK_HEADER_LENGTH]
            .try_into()
            .expect("validated offset length"),
    );
    validate_chunk_offset(offset, payload.len() - CHUNK_HEADER_LENGTH)?;
    payload.drain(..CHUNK_HEADER_LENGTH);
    Ok((id.to_string(), offset, payload))
}

async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    channel: Channel,
    message_type: u8,
    sequence: u64,
    payload: &[u8],
) -> Result<(), SessionError> {
    let length = u32::try_from(payload.len())
        .map_err(|_| SessionError::Protocol("frame payload length overflow".to_owned()))?;
    let mut header = [0_u8; FRAME_HEADER_LENGTH];
    header[..4].copy_from_slice(&FRAME_MAGIC);
    header[4..6].copy_from_slice(&(SESSION_PROTOCOL_VERSION as u16).to_be_bytes());
    header[6] = channel as u8;
    header[7] = message_type;
    header[8..16].copy_from_slice(&sequence.to_be_bytes());
    header[16..20].copy_from_slice(&length.to_be_bytes());
    writer.write_all(&header).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

// receive() races the outbound queue and heartbeat in select!. Keep every
// completed read in the session even if the current future is dropped.
#[derive(Default)]
struct FrameReader {
    header: [u8; FRAME_HEADER_LENGTH],
    payload: Vec<u8>,
    filled: usize,
}

impl FrameReader {
    async fn read<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<SessionFrame, SessionError> {
        while self.filled < FRAME_HEADER_LENGTH {
            let n = reader.read(&mut self.header[self.filled..]).await?;
            if n == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
            }
            self.filled += n;
        }
        let header = &self.header;
        if header[..4] != FRAME_MAGIC {
            return Err(SessionError::Protocol("invalid frame magic".to_owned()));
        }
        let version = u16::from_be_bytes([header[4], header[5]]) as u32;
        if version != SESSION_PROTOCOL_VERSION {
            return Err(SessionError::Protocol(
                "unsupported frame version".to_owned(),
            ));
        }
        let length = u32::from_be_bytes([header[16], header[17], header[18], header[19]]) as usize;
        if length > MAX_FRAME_PAYLOAD {
            return Err(SessionError::Protocol(
                "frame payload is too large".to_owned(),
            ));
        }
        let channel = Channel::try_from(header[6])?;
        if channel == Channel::File && header[7] == BINARY_FILE_CHUNK {
            validate_chunk_length(length)?;
        }
        self.payload.resize(length, 0);
        while self.filled < FRAME_HEADER_LENGTH + length {
            let offset = self.filled - FRAME_HEADER_LENGTH;
            let n = reader.read(&mut self.payload[offset..]).await?;
            if n == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
            }
            self.filled += n;
        }
        self.filled = 0;
        let payload = std::mem::take(&mut self.payload);
        Ok(SessionFrame {
            channel,
            message_type: header[7],
            sequence: u64::from_be_bytes(header[8..16].try_into().expect("fixed frame header")),
            payload,
        })
    }
}

async fn write_message<S: AsyncWrite + Unpin>(
    stream: &mut S,
    message: &SessionMessage,
) -> Result<(), SessionError> {
    let mut data =
        serde_json::to_vec(message).map_err(|error| SessionError::Protocol(error.to_string()))?;
    if data.len() >= MAX_HANDSHAKE_BYTES {
        return Err(SessionError::Protocol(
            "handshake message is too large".to_owned(),
        ));
    }
    data.push(b'\n');
    stream.write_all(&data).await?;
    stream.flush().await?;
    Ok(())
}

// Read one newline-delimited handshake message without buffering past '\n'.
// Using a temporary BufReader would silently discard early post-handshake frames
// delivered in the same TLS record.
async fn read_message<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> Result<SessionMessage, SessionError> {
    let mut data = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await.map_err(SessionError::Io)?;
        if n == 0 {
            return Err(SessionError::Protocol(
                "unexpected EOF during session handshake".to_owned(),
            ));
        }
        data.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
        if data.len() >= MAX_HANDSHAKE_BYTES {
            return Err(SessionError::Protocol(
                "invalid handshake message length".to_owned(),
            ));
        }
    }
    serde_json::from_slice(&data).map_err(|error| SessionError::Protocol(error.to_string()))
}

fn verify_signature(public_key: &[u8; 32], message: &[u8], signature: &[u8]) -> bool {
    let Ok(signature) = <[u8; 64]>::try_from(signature) else {
        return false;
    };
    freesync_identity::verify_signature(public_key, message, &signature)
}

fn server_config(identity: &DeviceIdentity) -> Result<ServerConfig, SessionError> {
    let key_der = identity.pkcs8_der()?;
    let key_pair: rcgen::KeyPair = key_der.as_slice().try_into()?;
    let params = rcgen::CertificateParams::new(vec!["freesync.local".to_owned()])?;
    let certificate = params.self_signed(&key_pair)?;
    let certificate = CertificateDer::from(certificate.der().to_vec());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));
    Ok(
        ServerConfig::builder_with_provider(
            Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
        )
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)?,
    )
}

fn client_config(expected_public_key: &[u8; 32]) -> Result<ClientConfig, SessionError> {
    Ok(
        ClientConfig::builder_with_provider(
            Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
        )
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCertificateVerifier {
            expected_public_key: *expected_public_key,
        }))
        .with_no_client_auth(),
    )
}

#[derive(Debug)]
struct PinnedCertificateVerifier {
    expected_public_key: [u8; 32],
}

impl ServerCertVerifier for PinnedCertificateVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let (rest, certificate) = x509_parser::parse_x509_certificate(end_entity.as_ref())
            .map_err(|_| TlsError::General("invalid TLS server certificate".to_owned()))?;
        if !rest.is_empty() {
            return Err(TlsError::General(
                "TLS server certificate contains trailing bytes".to_owned(),
            ));
        }
        let spki = certificate.public_key();
        if spki.algorithm.algorithm.to_id_string() != ED25519_OID
            || spki.subject_public_key.unused_bits != 0
        {
            return Err(TlsError::General(
                "TLS server certificate is not a valid Ed25519 key".to_owned(),
            ));
        }
        let public_key = &spki.subject_public_key.data;
        if !is_valid_public_key(&self.expected_public_key)
            || public_key.as_ref() != self.expected_public_key.as_slice()
        {
            return Err(TlsError::General(
                "TLS server public key does not match trusted device".to_owned(),
            ));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::General("TLS 1.2 is disabled".to_owned()))
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        if _dss.scheme != SignatureScheme::ED25519 {
            return Err(TlsError::General(
                "unsupported TLS signature scheme".to_owned(),
            ));
        }
        rustls::crypto::verify_tls13_signature(
            _message,
            _cert,
            _dss,
            &rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn stores() -> (
        DeviceIdentity,
        DeviceIdentity,
        TrustStore,
        TrustStore,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let first = DeviceIdentity::from_secret_bytes([41; 32]);
        let second = DeviceIdentity::from_secret_bytes([42; 32]);
        let first_path = std::env::temp_dir().join(format!(
            "freesync-session-first-{}.json",
            uuid::Uuid::new_v4()
        ));
        let second_path = std::env::temp_dir().join(format!(
            "freesync-session-second-{}.json",
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_file(&first_path);
        let _ = std::fs::remove_file(&second_path);
        let first_store = TrustStore::new(first_path.clone());
        let second_store = TrustStore::new(second_path.clone());
        first_store
            .add(TrustedDevice {
                device_id: second.device_id(),
                device_name: "Second".to_owned(),
                public_key: second.public_key(),
            })
            .unwrap();
        second_store
            .add(TrustedDevice {
                device_id: first.device_id(),
                device_name: "First".to_owned(),
                public_key: first.public_key(),
            })
            .unwrap();
        (
            first,
            second,
            first_store,
            second_store,
            first_path,
            second_path,
        )
    }

    #[test]
    fn v5_hello_and_challenge_without_capabilities_keep_legacy_defaults() {
        let key = [0u8; 32];
        let payload = serde_json::json!({
            "protocol_version": 5,
            "session_id": "s",
            "device_id": "d",
            "device_name": "peer",
            "public_key": key,
            "client_nonce": key,
        });
        let hello = serde_json::json!({"type":"Hello", "payload":payload});
        assert!(matches!(
            serde_json::from_value::<SessionMessage>(hello).unwrap(),
            SessionMessage::Hello {
                binary_file_chunks: false,
                supports_scroll: false,
                ..
            }
        ));
        let challenge = serde_json::json!({
            "type":"Challenge",
            "payload":{
                "protocol_version": 5,
                "session_id": "s",
                "device_id": "d",
                "device_name": "peer",
                "public_key": key,
                "server_nonce": key,
                "signature": [],
            },
        });
        assert!(matches!(
            serde_json::from_value::<SessionMessage>(challenge).unwrap(),
            SessionMessage::Challenge {
                binary_file_chunks: false,
                supports_scroll: false,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn binary_chunk_rejects_invalid_frame_size_before_allocating() {
        for length in [
            0,
            CHUNK_HEADER_LENGTH - 1,
            CHUNK_HEADER_LENGTH,
            CHUNK_HEADER_LENGTH + FILE_CHUNK_BYTES + 1,
        ] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, Channel::File, BINARY_FILE_CHUNK, 1, &[])
                .await
                .unwrap();
            bytes[16..20].copy_from_slice(&(length as u32).to_be_bytes());
            let mut decoder = FrameReader::default();
            assert!(matches!(
                decoder.read(&mut bytes.as_slice()).await,
                Err(SessionError::Protocol(_))
            ));
            assert_eq!(decoder.payload.capacity(), 0);
            assert!(decode_file_chunk(vec![0; length]).is_err());
        }
    }

    #[test]
    fn binary_chunk_checks_offset_overflow_and_transfer_id() {
        let id = uuid::Uuid::new_v4().to_string();
        let mut data = Vec::new();
        assert!(encode_file_chunk(&mut data, "bogus", 0, &[1]).is_err());
        assert!(encode_file_chunk(&mut data, &id, 0, &[]).is_err());
        assert!(encode_file_chunk(&mut data, &id, 0, &vec![9; FILE_CHUNK_BYTES + 1]).is_err());
        assert!(encode_file_chunk(&mut data, &id, u64::MAX, &[9]).is_err());
        encode_file_chunk(&mut data, &id, u64::MAX - 1, &[9]).unwrap();
        assert_eq!(
            decode_file_chunk(data.clone()).unwrap(),
            (id, u64::MAX - 1, vec![9])
        );
        data[16..24].copy_from_slice(&u64::MAX.to_be_bytes());
        assert!(decode_file_chunk(data).is_err());
    }

    #[tokio::test]
    async fn interrupted_receive_keeps_partial_header_and_body() {
        let (mut tx, mut rx) = tokio::io::duplex(128);
        let mut bytes = Vec::new();
        write_frame(&mut bytes, Channel::Input, 1, 5, b"hello")
            .await
            .unwrap();
        let mut decoder = FrameReader::default();
        for part in [&bytes[..9], &bytes[9..22]] {
            tx.write_all(part).await.unwrap();
            tokio::select! {
                biased;
                _ = decoder.read(&mut rx) => panic!("incomplete frame was accepted"),
                _ = std::future::ready(()) => {}
            }
        }
        tx.write_all(&bytes[22..]).await.unwrap();
        write_frame(&mut tx, Channel::Heartbeat, 1, 6, &[])
            .await
            .unwrap();
        let frame = decoder.read(&mut rx).await.unwrap();
        assert_eq!(frame.sequence, 5);
        assert_eq!(frame.payload, b"hello");
        assert_eq!(decoder.read(&mut rx).await.unwrap().sequence, 6);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn optional_scroll_negotiation_keeps_sessions_with_legacy_peers_usable() {
        for (initiator_scroll, responder_scroll) in [(true, false), (false, true)] {
            let (first, second, first_store, second_store, first_path, second_path) = stores();
            let second_for_server = second.clone();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let config = build_server_config(&second_for_server).unwrap();
                let mut session = accept_inner(
                    stream,
                    &second_for_server,
                    "Second",
                    &second_store,
                    config,
                    responder_scroll,
                )
                .await
                .unwrap();
                assert!(!session.peer().supports_scroll);
                assert_eq!(session.receive().await.unwrap().payload, b"usable");
                session.send(Channel::Heartbeat, 2, b"ok").await.unwrap();
            });
            let mut client = connect_inner(
                address,
                &first,
                "First",
                &TrustedDevice {
                    device_id: second.device_id(),
                    device_name: "Second".into(),
                    public_key: second.public_key(),
                },
                &first_store,
                initiator_scroll,
            )
            .await
            .unwrap();
            assert!(!client.peer().supports_scroll);
            client.send(Channel::Control, 1, b"usable").await.unwrap();
            assert_eq!(client.receive().await.unwrap().payload, b"ok");
            server.await.unwrap();
            let _ = std::fs::remove_file(first_path);
            let _ = std::fs::remove_file(second_path);
        }
    }

    #[test]
    fn inactive_scroll_extension_keeps_legacy_v5_handshake_encoding() {
        let hello = SessionMessage::Hello {
            protocol_version: 5,
            session_id: "s".into(),
            device_id: "i".into(),
            device_name: "peer".into(),
            public_key: [0; 32],
            client_nonce: [1; 32],
            binary_file_chunks: true,
            supports_scroll: false,
        };
        assert!(
            !serde_json::to_string(&hello)
                .unwrap()
                .contains("supports_scroll")
        );
        let mut transcript = SessionTranscript {
            protocol_version: 5,
            binary_file_chunks: true,
            supports_scroll: false,
            session_id: "s".into(),
            initiator_device_id: "i".into(),
            responder_device_id: "r".into(),
            initiator_public_key: [0; 32],
            responder_public_key: [1; 32],
            client_nonce: [2; 32],
            server_nonce: [3; 32],
        };
        let legacy = transcript.signing_payload(b"challenge");
        assert!(legacy.ends_with(&[3; 32]));
        transcript.supports_scroll = true;
        assert_eq!(
            transcript.signing_payload(b"challenge"),
            [legacy.as_slice(), b"\0scroll-v1"].concat()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn trusted_devices_establish_tls_session_and_exchange_frames() {
        let (first, second, first_store, second_store, first_path, second_path) = stores();
        let second_for_server = second.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut session = accept(stream, &second_for_server, "Second", &second_store)
                .await
                .unwrap();
            assert!(session.peer().binary_file_chunks);
            assert!(session.peer().supports_scroll);
            let frame = session.receive().await.unwrap();
            assert_eq!(frame.channel, Channel::Control);
            assert_eq!(frame.payload, b"hello");
            session.send(Channel::Heartbeat, 2, b"pong").await.unwrap();
        });
        let mut client = connect(
            address,
            &first,
            "First",
            &TrustedDevice {
                device_id: second.device_id(),
                device_name: "Second".to_owned(),
                public_key: second.public_key(),
            },
            &first_store,
        )
        .await
        .unwrap();
        assert!(client.peer().binary_file_chunks);
        assert!(client.peer().supports_scroll);
        client.send(Channel::Control, 1, b"hello").await.unwrap();
        let frame = client.receive().await.unwrap();
        assert_eq!(frame.channel, Channel::Heartbeat);
        assert_eq!(frame.payload, b"pong");
        server.await.unwrap();
        let _ = std::fs::remove_file(first_path);
        let _ = std::fs::remove_file(second_path);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn untrusted_device_is_rejected_before_session_ready() {
        let (_first, second, first_store, second_store, first_path, second_path) = stores();
        let stranger = DeviceIdentity::from_secret_bytes([43; 32]);
        let second_for_server = second.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            accept(stream, &second_for_server, "Second", &second_store).await
        });
        let result = connect(
            address,
            &stranger,
            "Stranger",
            &TrustedDevice {
                device_id: second.device_id(),
                device_name: "Second".to_owned(),
                public_key: second.public_key(),
            },
            &first_store,
        )
        .await;
        assert!(result.is_err());
        let _ = server.await;
        let _ = std::fs::remove_file(first_path);
        let _ = std::fs::remove_file(second_path);
    }

    #[tokio::test]
    async fn read_message_does_not_discard_pipelined_post_handshake_frame() {
        let (mut tx, mut rx) = tokio::io::duplex(512);
        let ready = SessionMessage::Ready {
            session_id: "sess-1".to_owned(),
            signature: vec![1, 2, 3],
        };
        write_message(&mut tx, &ready).await.unwrap();
        // Immediately pipeline a binary session frame right after the handshake line.
        write_frame(&mut tx, Channel::Control, 1, 1, b"first-frame")
            .await
            .unwrap();

        let msg = read_message(&mut rx).await.unwrap();
        assert!(matches!(msg, SessionMessage::Ready { .. }));

        let mut reader = FrameReader::default();
        let frame = reader.read(&mut rx).await.unwrap();
        assert_eq!(frame.channel, Channel::Control);
        assert_eq!(frame.sequence, 1);
        assert_eq!(frame.payload, b"first-frame");
    }

    #[tokio::test]
    async fn read_message_rejects_oversized_line_before_oom() {
        let (mut tx, mut rx) = tokio::io::duplex(MAX_HANDSHAKE_BYTES + 256);
        let oversized = vec![b'a'; MAX_HANDSHAKE_BYTES + 64];
        tx.write_all(&oversized).await.unwrap();
        let result = read_message(&mut rx).await;
        assert!(matches!(result, Err(SessionError::Protocol(_))));
    }
}
